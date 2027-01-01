#![allow(dead_code)]

use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, OnceLock};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use parking_lot::RwLock;

use crate::config::{config_get, GeneralConfig};
use crate::email::Email;
use crate::entity::Player;
use crate::error::*;
use crate::racing::RaceResult;
use crate::state::Account;

#[cfg(not(any(feature = "postgres", feature = "sqlite")))]
compile_error!(
    "A database backend must be enabled for compilation. \
     Use the default features for SQLite, \
     or `--no-default-features --features postgres` for PostgreSQL."
);

#[cfg(all(feature = "postgres", feature = "sqlite"))]
compile_error!(
    "Only one database backend can be enabled for compilation. \
     Use the default features for SQLite, \
     or `--no-default-features --features postgres` for PostgreSQL."
);

#[cfg(feature = "postgres")]
mod postgresql;
#[cfg(feature = "sqlite")]
mod sqlite;

#[cfg(test)]
pub(crate) mod test_suite;
#[cfg(all(test, feature = "sqlite"))]
mod mentor_persistence_tests;
#[cfg(all(test, feature = "sqlite"))]
mod nano_persistence_tests;
#[cfg(all(test,feature="sqlite"))]
pub(crate) mod native_stage_persistence_tests;

type Int = i32;
type BigInt = i64;
type Bytes = Vec<u8>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuddyMessage {
    pub id: i64,
    pub sender: i64,
    pub text: String,
}

static SQL_CACHE: LazyLock<RwLock<HashMap<String, &'static str>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

fn cache_sql_string(name: &str, s: String) -> &'static str {
    // since the string is immutable, we can leak it so
    // we don't need to hold a read lock on the cache
    let leaked: &'static str = Box::leak(s.into_boxed_str());
    SQL_CACHE.write().insert(name.to_string(), leaked);
    leaked
}

#[cfg(feature = "sqlite")]
fn convert_postgres_to_sqlite(s: String) -> String {
    use regex::Regex;
    static PG_PARAM_REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$([0-9]+)").unwrap());
    PG_PARAM_REGEX.replace_all(&s, "?$1").into_owned()
}

fn read_sql_string(name: &str) -> FFResult<String> {
    #[cfg(feature = "sqlite")]
    let (sql_path, needs_conversion) = {
        let sqlite_path = format!("sql/sqlite/{}.sql", name);
        if std::fs::exists(&sqlite_path).unwrap_or(false) {
            (sqlite_path, false)
        } else {
            (format!("sql/{}.sql", name), true)
        }
    };

    #[cfg(feature = "postgres")]
    let sql_path = format!("sql/{}.sql", name);

    let s = std::fs::read_to_string(&sql_path).map_err(|e| {
        FFError::build(
            Severity::Warning,
            format!("Couldn't read SQL file '{}' @ {}", name, sql_path),
        )
        .with_parent(e.into())
    })?;

    #[cfg(feature = "sqlite")]
    let s = if needs_conversion {
        convert_postgres_to_sqlite(s)
    } else {
        s
    };

    Ok(s)
}

fn get_sql_string(name: &str) -> FFResult<&'static str> {
    if let Some(cached) = SQL_CACHE.read().get(name) {
        return Ok(cached);
    }

    let sql_string = read_sql_string(name)?;
    let interned = cache_sql_string(name, sql_string);
    Ok(interned)
}

#[cfg(feature = "postgres")]
type DbBackend = postgresql::PostgresDatabase;

#[cfg(all(feature = "sqlite", not(feature = "postgres")))]
type DbBackend = sqlite::SqliteDatabase;

static DB: OnceLock<Database<DbBackend>> = OnceLock::new();
static DB_ERROR_SEVERITY: OnceLock<Severity> = OnceLock::new();

pub fn db_error_severity() -> Severity {
    DB_ERROR_SEVERITY.get().copied().unwrap()
}

#[derive(Debug)]
pub struct Database<D> {
    inner: D,
    disconnected: AtomicBool,
    pub(crate) snapshots: tokio::sync::RwLock<()>,
}
impl<D> Database<D> {
    fn new(inner: D) -> Self {
        Self {
            inner,
            disconnected: AtomicBool::new(false),
            snapshots: tokio::sync::RwLock::new(()),
        }
    }
}

/// Opens an isolated SQLite file for tests outside this module.
#[cfg(all(test, feature = "sqlite"))]
pub(crate) async fn open_test_sqlite(db_path: &str) -> Database<sqlite::SqliteDatabase> {
    // Negative transaction tests need the same error severity initialization
    // as a running server, without initializing its global/live database.
    let _ = DB_ERROR_SEVERITY.set(Severity::Warning);
    let cfg = test_suite::build_config(db_path);
    Database::new(sqlite::SqliteDatabase::connect(&cfg.general).await.unwrap())
}

#[cfg(all(test, feature = "sqlite"))]
pub(crate) async fn init_isolated_test_db(path: &str) {
    DB.set(open_test_sqlite(path).await)
        .expect("isolated database fixture needs a fresh test process");
}

// A trade or mail transfer writes the participating players and optional mail
// in one transaction. Revalidate under the shard lock immediately before COMMIT.
// Never wait for the shard while holding a DB transaction (other handlers may
// still use the opposite lock order). A stale snapshot is not a DB failure.
#[derive(Clone)]
pub struct Exchange {
    shard: std::sync::Arc<tokio::sync::Mutex<crate::state::ShardServerState>>,
    before: Vec<Player>,
    pub(crate) after: Vec<Player>,
    pub(crate) mail: Option<Email>,
}

pub enum ExchangeResult {
    Busy,
    Changed,
    Committed(tokio::sync::OwnedMutexGuard<crate::state::ShardServerState>),
}

impl Exchange {
    pub(crate) fn new(
        shard: &std::sync::Arc<tokio::sync::Mutex<crate::state::ShardServerState>>,
        players: &[&Player],
    ) -> Self {
        let before: Vec<_> = players.iter().map(|p| (*p).clone()).collect();
        Self { shard: shard.clone(), after: before.clone(), before, mail: None }
    }

    fn validate(&self) -> Result<tokio::sync::OwnedMutexGuard<crate::state::ShardServerState>, ExchangeResult> {
        let state = self.shard.clone().try_lock_owned().map_err(|_| ExchangeResult::Busy)?;
        for player in &self.before {
            if !state.get_player(player.get_player_id()).is_ok_and(|p| p.matches_exchange(player)) {
                return Err(ExchangeResult::Changed);
            }
        }
        Ok(state)
    }

    pub(crate) async fn commit<D: DbImpl>(&self, db: &Database<D>) -> FFResult<()> {
        let _snapshot = db.snapshots.read().await;
        for _ in 0..3 {
            match db.save_exchange(self).await? {
                ExchangeResult::Committed(mut state) => {
                    // Only replace the wallet and main bag. Movement, timers and HP
                    // may have advanced while the database was writing.
                    for player in &self.after {
                        state.get_player_mut(player.get_player_id())?.apply_exchange(player);
                    }
                    return Ok(());
                }
                ExchangeResult::Changed => break,
                ExchangeResult::Busy => drop(self.shard.lock().await),
            }
        }
        Err(FFError::build(Severity::Warning, "Exchange interrupted by a state change".into()))
    }
}

/// Defines the `DbImpl` trait and generates a delegating implementation for `Database<D>`.
macro_rules! define_db_api {
    ($(
        $method:ident(&self $(, $arg:ident : $arg_ty:ty)*) -> $ret:ty;
    )*) => {
        #[async_trait]
        pub trait DbImpl: Send + Sync + Debug {
            $(
                async fn $method(&self $(, $arg: $arg_ty)*) -> FFResult<$ret>;
            )*
        }

        #[async_trait]
        impl<D: DbImpl> DbImpl for Database<D> {
            $(
                async fn $method(&self $(, $arg: $arg_ty)*) -> FFResult<$ret> {
                    const MAX_TRIES: usize = 5;
                    const RETRY_DELAY_BASE_MS: u64 = 250;

                    let was_disconnected = self.disconnected.load(Ordering::Acquire);
                    let tries = if was_disconnected { 1 } else { MAX_TRIES };

                    let mut last_err = None;
                    for attempt in 1..=tries {
                        match self.inner.$method($($arg),*).await {
                            Ok(result) => {
                                self.disconnected.store(false, Ordering::Release);
                                return Ok(result);
                            }
                            Err(e) => {
                                log(Severity::Warning, &format!("Database operation failed: {} (attempt {}/{})", e.get_msg(), attempt, tries));
                                if attempt == tries {
                                    last_err = Some(e);
                                    break;
                                }
                            }
                        }

                        // exponential backoff
                        let delay_ms = RETRY_DELAY_BASE_MS * 2u64.pow((attempt - 1) as u32);
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }

                    if !was_disconnected {
                        self.disconnected.store(true, Ordering::Release);
                        return Err(FFError::build(
                            db_error_severity(),
                            format!("Database connection lost ({} failed attempts)", tries),
                        )
                        .with_parent(last_err.unwrap()));
                    }

                    return Err(last_err.unwrap());
                }
            )*
        }
    };
}

define_db_api! {
    get_db_version(&self) -> Int;
    find_account_from_username(&self, username: &str) -> Option<Account>;
    find_account_from_player(&self, pc_uid: BigInt) -> Option<Account>;
    create_account(&self, username: &str, password_hashed: &str) -> Account;
    change_account_level(&self, acc_id: BigInt, new_level: Int) -> ();
    // Missing account is a command result, not a connection failure to retry.
    ban_account(&self, acc_id: BigInt, banned_until: SystemTime, ban_reason: &str) -> bool;
    unban_account(&self, acc_id: BigInt) -> bool;
    init_player(&self, acc_id: BigInt, player: &Player) -> ();
    update_player_appearance(&self, player: &Player) -> ();
    update_selected_player(&self, acc_id: BigInt, slot_num: Int) -> ();
    save_player(&self, player: &Player) -> ();
    // Claim and save rewards atomically; false means this character already claimed it.
    redeem_code(&self, player: &Player, code: &str) -> bool;
    is_code_redeemed(&self, pc_uid: BigInt, code: &str) -> bool;
    save_players(&self, players: &[&Player]) -> ();
    save_exchange(&self, exchange: &Exchange) -> ExchangeResult;
    load_player(&self, acc_id: BigInt, pc_uid: BigInt) -> Option<Player>;
    load_players(&self, acc_id: BigInt) -> Vec<Player>;
    has_other_past_player(&self, acc_id: BigInt, pc_uid: BigInt) -> bool;
    delete_player(&self, pc_uid: BigInt) -> ();
    queue_buddy_message(&self, recipient: BigInt, sender: BigInt, text: &str, request_id: &str) -> bool;
    buddy_messages(&self, recipient: BigInt) -> Vec<BuddyMessage>;
    acknowledge_buddy_message(&self, recipient: BigInt, id: BigInt) -> ();
    //
    get_unread_email_count(&self, pc_uid: BigInt) -> Int;
    load_emails(&self, pc_uid: BigInt, page_num: Int) -> Vec<Email>;
    load_email(&self, pc_uid: BigInt, msg_index: Int) -> Option<Email>;
    update_email(&self, email: &Email) -> ();
    delete_emails(&self, pc_uid: BigInt, msg_indices: &[i64]) -> ();
    send_email(&self, email: &Email) -> Int;
    //
    save_race_result(&self, result: &RaceResult) -> ();
    load_best_race_result(&self, ep_id: Int, pc_uid: BigInt) -> Option<RaceResult>;
}

fn format_db_conn_error(parent_error: FFError) -> FFError {
    let expected_error_message =
        "Error occurred while creating a new object: error connecting to server";

    if let Some(parent_parent) = parent_error.get_parent() {
        if parent_parent.get_msg() == expected_error_message {
            // If it's the common case of not being able to connect to the DB,
            // just print a concise, readable error message.
            return FFError::build(
                Severity::Warning,
                "Failed to connect to database".to_string(),
            );
        }
    }

    // If it's some other DB connection error, print the pseudo-stack trace.
    FFError::build(
        Severity::Warning,
        "Unexpected error while connecting to database".to_string(),
    )
    .with_parent(parent_error)
}

async fn db_connect(config: &GeneralConfig) -> FFResult<DbBackend> {
    let _db_impl: Option<FFResult<DbBackend>> = None;

    #[cfg(feature = "postgres")]
    let _db_impl = Some(postgresql::PostgresDatabase::connect(config).await);

    #[cfg(all(feature = "sqlite", not(feature = "postgres")))]
    let _db_impl = Some(sqlite::SqliteDatabase::connect(config).await);

    match _db_impl {
        Some(Ok(db)) => Ok(db),
        Some(Err(parent_error)) => Err(format_db_conn_error(parent_error)),
        None => unreachable!("A backend is guaranteed to be enabled at compile time"),
    }
}

use crate::defines::DB_VERSION;

pub async fn db_init(error_severity: Severity) -> FFResult<&'static Database<DbBackend>> {
    if DB.get().is_some() {
        return Ok(db_get());
    }

    let _ = DB_ERROR_SEVERITY.set(error_severity);

    log(Severity::Info, "Connecting to database...");
    let config = &config_get().general;
    let db_impl = db_connect(config).await?;

    log(
        Severity::Info,
        &format!("Connected to database ({:?})", db_impl),
    );

    let _ = DB.set(Database::new(db_impl));
    let db = db_get();

    let found_version = db.get_db_version().await?;
    if found_version != DB_VERSION {
        return Err(FFError::build(
            error_severity,
            format!(
                "Database version mismatch: server expects {}, but database is at {}. \
                 Migrate the database or use a compatible server version.",
                DB_VERSION, found_version,
            ),
        ));
    }

    Ok(db)
}

pub fn db_get() -> &'static Database<DbBackend> {
    DB.get().expect("Database not initialized")
}
