//! Server commands exercised through the same FreeChat packets as the game.

use std::collections::{HashMap, HashSet};

use crate::{
    chunk::{ChunkCoords, EntityMap, InstanceID, TickMode},
    database::{open_test_sqlite, test_suite, DbImpl},
    entity::{Combatant, Entity, EntityID, Player, NPC},
    net::{
        packet::{Packet, PacketID::*, *},
        ClientMap, ClientMessage, ClientMetadata, ClientType, FFClient,
    },
    server::shard::chat::send_freechat_message,
    state::ShardServerState,
    tabledata::tdata_init,
    util, Position,
};

const PLAYER_POS: Position = Position {
    x: 200_000,
    y: 200_000,
    z: 0,
};

#[test]
fn user_command_toggles_server_visibility_and_rejects_normal_accounts(){
    let mut f=fixture(crate::defines::CN_ACCOUNT_LEVEL__GM as i16,1);let player=f.state.get_player(1).unwrap();let mut npc=NPC::new(99001,870,PLAYER_POS,0,player.get_instance_id()).unwrap();npc.hidden=true;
    assert!(npc.visible_to(player));f.chat("/user");assert!(f.state.get_player(1).unwrap().user_view);assert!(!npc.visible_to(f.state.get_player(1).unwrap()));
    let packets=drain(&mut f.rx);assert!(packets.iter().any(|p|p.id()==P_FE2CL_USER_VIEW));
    f.chat("/user off");assert!(!f.state.get_player(1).unwrap().user_view);assert!(npc.visible_to(f.state.get_player(1).unwrap()));drain(&mut f.rx);
    f.state.get_player_mut(1).unwrap().perms=99;f.chat("/user on");assert!(!f.state.get_player(1).unwrap().user_view);assert!(system_messages(&drain(&mut f.rx)).iter().any(|s|s.contains("don't have access")));
}

#[test]
fn quest_commands_start_a_mission_and_clear_only_its_completed_flag() {
    let mut f=fixture(50,1);
    let id=1;
    f.state.get_player_mut(1).unwrap().mission_journal.set_mission_completed(id).unwrap();
    f.state.get_player_mut(1).unwrap().mission_journal.set_mission_completed(2).unwrap();
    f.chat("/deletequest 1");
    let journal=&f.state.get_player(1).unwrap().mission_journal;
    assert!(!journal.is_mission_completed(1).unwrap());assert!(journal.is_mission_completed(2).unwrap());
    assert_eq!(system_messages(&drain(&mut f.rx)),["Quest 1 removed from completed missions."]);
    f.chat("/startquest 1");
    let out=drain(&mut f.rx);
    assert!(out.iter().any(|p|p.id()==P_FE2CL_REP_PC_TASK_START_SUCC),"{:?}",system_messages(&out));
    assert!(f.state.get_player(1).unwrap().mission_journal.get_current_tasks().iter().any(|t|t.get_mission_def().mission_id==1));
    f.chat("/startquest 1");assert_eq!(system_messages(&drain(&mut f.rx)),["Quest 1 is already active."]);
}

#[test]
fn quest_commands_reject_access_invalid_ids_and_extra_arguments() {
    let mut f=fixture(51,1);f.chat("/startquest 1");assert_eq!(system_messages(&drain(&mut f.rx)),["You don't have access to that command!"]);
    assert!(f.state.get_player(1).unwrap().mission_journal.get_current_tasks().is_empty());
    let mut f=fixture(50,1);
    for command in ["/startquest 0","/startquest 1 extra","/deletequest -1"] {f.chat(command);assert!(system_messages(&drain(&mut f.rx))[0].starts_with("Usage:"));}
    f.chat("/startquest 999999");assert_eq!(system_messages(&drain(&mut f.rx)),["Unknown mission ID: 999999"]);
}

fn place(state: &mut ShardServerState, entity: Box<dyn Entity>) {
    let id = entity.get_id();
    let coords = ChunkCoords::from_pos_inst(entity.get_position(), InstanceID::default());
    state.entity_map.track(entity, TickMode::Never);
    state.entity_map.update(id, Some(coords), false);
}

fn player(
    pc_id: i32,
    perms: i16,
    level: i16,
) -> (
    Player,
    FFClient,
    tokio::sync::mpsc::UnboundedReceiver<ClientMessage>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let client = FFClient::new(
        tx,
        ClientMetadata::new(
            "127.0.0.1:39005".parse().unwrap(),
            Some(ClientType::GameClient {
                account_id: pc_id as i64,
                serial_key: 1,
                pc_id: Some(pc_id),
            }),
        ),
    );
    let mut player = Player::new(pc_id as i64, 0);
    player.set_player_id(pc_id);
    player.perms = perms;
    player.set_level(level).unwrap();
    player.set_position(PLAYER_POS);
    player.set_client(client.clone());
    (player, client, rx)
}

struct Fixture {
    state: ShardServerState,
    clients: HashMap<usize, FFClient>,
    rx: tokio::sync::mpsc::UnboundedReceiver<ClientMessage>,
    observer_rx: tokio::sync::mpsc::UnboundedReceiver<ClientMessage>,
}

fn fixture(perms: i16, level: i16) -> Fixture {
    tdata_init().unwrap();
    let mut state = ShardServerState {
        shard_id: None,
        login_server_conn_id: None,
        login_data: HashMap::new(),
        entity_map: EntityMap::default(),
        buyback_lists: HashMap::new(),
        ongoing_trades: HashMap::new(),
        groups: HashMap::new(),
        player_uid_to_id: HashMap::new(),
        pending_entering_uids: HashSet::new(),
        pending_buff_effects: Vec::new(),
        ongoing_races: HashMap::new(),
    };
    let (sender, client, rx) = player(1, perms, level);
    let (mut observer, observer_client, observer_rx) = player(2, 99, 1);
    // A player standing closer than any NPC must not be picked by /whois.
    observer.set_position(Position {
        x: PLAYER_POS.x + 5,
        ..PLAYER_POS
    });
    place(&mut state, Box::new(sender));
    place(&mut state, Box::new(observer));
    Fixture {
        state,
        clients: HashMap::from([(1, client), (2, observer_client)]),
        rx,
        observer_rx,
    }
}

impl Fixture {
    fn chat(&mut self, text: &str) {
        futures::executor::block_on(self.chat_async(text));
    }

    async fn chat_async(&mut self, text: &str) {
        let pkt = Packet::new(
            P_CL2FE_REQ_SEND_FREECHAT_MESSAGE,
            &sP_CL2FE_REQ_SEND_FREECHAT_MESSAGE {
                szFreeChat: util::encode_utf16(text).unwrap(),
                iEmoteCode: 0,
            },
        )
        .unwrap();
        let clients = ClientMap::new(1, &self.clients);
        send_freechat_message(pkt, &clients, &mut self.state).await.unwrap();
    }

    fn level(&self) -> i16 {
        self.state.get_player(1).unwrap().get_level()
    }
}

fn drain(rx: &mut tokio::sync::mpsc::UnboundedReceiver<ClientMessage>) -> Vec<Packet> {
    std::iter::from_fn(|| match rx.try_recv().ok()? {
        ClientMessage::SendPacket(pkt) => Some(pkt),
        _ => None,
    })
    .collect()
}

fn system_messages(packets: &[Packet]) -> Vec<String> {
    packets
        .iter()
        .filter(|p| p.id() == P_FE2CL_PC_MOTD_LOGIN)
        .map(|p| {
            util::parse_utf16(&{ p.get::<sP_FE2CL_PC_MOTD_LOGIN>().unwrap().szSystemMsg }).unwrap()
        })
        .collect()
}

fn level_broadcasts(packets: &[Packet]) -> Vec<(i32, i16)> {
    packets
        .iter()
        .filter(|p| p.id() == P_FE2CL_REP_PC_CHANGE_LEVEL)
        .map(|p| {
            let r = p.get::<sP_FE2CL_REP_PC_CHANGE_LEVEL>().unwrap();
            (r.iPC_ID, r.iPC_Level)
        })
        .collect()
}

#[test]
fn restricted_character_cannot_be_used_to_change_a_stronger_account() {
    let mut f = fixture(30, 5);
    f.state.get_player_mut(2).unwrap().set_character_permissions(1, true);
    for command in ["/perms 2 50", "/perms 2 50 save"] {
        f.chat(command);
        assert!(system_messages(&drain(&mut f.rx))[0].contains("restricted to player access"));
        assert_eq!(f.state.get_player(2).unwrap().perms, 99);
    }
}

#[test]
fn ordinary_commands_report_privately_and_refresh_nearby_players() {
    let mut f = fixture(99, 5);
    f.clients[&1].meta.write().ping_ms = Some(42.into());
    for (command, expected) in [
        ("/about", "Protocol version:"),
        ("!PiNg", "Your ping is 42 ms"),
        ("/perms .", "has permissions level 99"),
        ("/perms 2 50", "Can only grant weaker permissions"),
    ] {
        f.chat(command);
        assert!(
            system_messages(&drain(&mut f.rx))[0].contains(expected),
            "{command}"
        );
        assert!(drain(&mut f.observer_rx).is_empty());
    }
    assert_eq!(f.state.get_player(2).unwrap().perms, 99);
    for (command, enabled) in [("/registerall", true), ("/unregisterall", false)] {
        f.chat(command);
        let out = drain(&mut f.rx);
        let packet = out
            .iter()
            .find(|p| p.id() == P_FE2CL_REP_PC_REGIST_TRANSPORTATION_LOCATION_SUCC)
            .unwrap();
        let result = packet
            .get::<sP_FE2CL_REP_PC_REGIST_TRANSPORTATION_LOCATION_SUCC>()
            .unwrap();
        let player = f.state.get_player(1).unwrap();
        assert_eq!(player.is_scamper_location_unlocked(13).unwrap(), enabled);
        assert_eq!(player.is_skyway_location_unlocked(34).unwrap(), enabled);
        assert_eq!(
            { result.iWarpLocationFlag },
            player.flags.scamper_flags.get_chunk(0).unwrap()
        );
        assert_eq!(
            { result.aWyvernLocationFlag },
            player.flags.skyway_flags.to_array().unwrap()
        );
        assert!(drain(&mut f.observer_rx).is_empty());
    }
    f.chat("/refresh");
    for out in [drain(&mut f.rx), drain(&mut f.observer_rx)] {
        let ids: Vec<_> = out.iter().map(|p| p.id()).collect();
        assert_eq!(ids, [P_FE2CL_PC_EXIT, P_FE2CL_PC_NEW]);
    }
}

#[test]
fn gm_commands_reject_insufficient_permissions_and_bad_arguments() {
    let mut f = fixture(31, 5);
    for cmd in [
        "/ban_a 2 1h",
        "/ban_i 2 1h",
        "/unban 2",
        "/followme",
        "/unfollowme",
        "/changeai none",
        "/queryai 2",
        "/reload",
    ] {
        f.chat(cmd);
        assert!(
            system_messages(&drain(&mut f.rx))[0].contains("permission"),
            "{cmd}"
        );
    }
    f.state.get_player_mut(1).unwrap().perms = 30;
    for (command, expected) in [
        ("/ban_i . 1h", "You cannot ban yourself"),
        ("/ban_i 900 1h", "Player 900 not found"),
        ("/ban_a x 1d", "Invalid account ID"),
        ("/ban_a 2 1h30", "Invalid duration"),
        ("/ban_a 2 1dhs", "Invalid duration"),
        ("/ban_a 2 0m", "Duration must be non-zero"),
        ("/ban_a 2 99999999999999999d", "Invalid duration"),
        ("/ban_a 2 999999d", "Duration too long"),
        ("/unban x", "Invalid account ID"),
        ("/queryai", "No NPCs nearby"),
        ("/queryai x", "Invalid NPC ID"),
        ("/queryai 900", "NPC 900 not found"),
        ("/user x", "Usage: /user [on|off]"),
    ] {
        f.chat(command);
        assert_eq!(system_messages(&drain(&mut f.rx)), [expected], "{command}");
    }
    assert!(drain(&mut f.observer_rx).is_empty());
}

#[test]
fn follow_commands_respect_existing_ai_and_target() {
    let mut f = fixture(30, 5);
    let mut npc = NPC::new(900, 870, PLAYER_POS, 0, InstanceID::default()).unwrap();
    npc.ai = Some("mob".into());
    place(&mut f.state, Box::new(npc));
    f.chat("/followme");
    f.chat("/unfollowme");
    let npc = f.state.get_npc(900).unwrap();
    assert_eq!(npc.ai.as_deref(), Some("mob"));
    assert_eq!(npc.loose_follow, None);
    f.chat("/changeai none when_loaded");
    f.chat("/followme");
    let npc = f.state.get_npc(900).unwrap();
    assert_eq!(npc.loose_follow, Some(EntityID::Player(1)));
    assert_eq!(npc.ai.as_deref(), Some("follow"));
    drain(&mut f.rx);
    for query in ["/queryai", "/queryai 900"] {
        f.chat(query);
        assert!(system_messages(&drain(&mut f.rx))[0].ends_with("AI script: follow"));
    }
    f.chat("/unfollowme");
    let npc = f.state.get_npc(900).unwrap();
    assert_eq!(npc.ai, None);
    assert_eq!(npc.loose_follow, None);
    assert!(drain(&mut f.observer_rx).is_empty());
}

#[test]
fn mob_invisibility_requires_gm_and_only_toggles_the_sender() {
    let mut f = fixture(31, 1);
    let clients = ClientMap::new(1, &f.clients);
    let packet = |id| {
        Packet::new(
            P_CL2FE_GM_REQ_PC_SPECIAL_STATE_SWITCH,
            &sP_CL2FE_GM_REQ_PC_SPECIAL_STATE_SWITCH {
                iPC_ID: id,
                iSpecialStateFlag: crate::defines::CN_SPECIAL_STATE_FLAG__INVISIBLE as i8,
            },
        )
        .unwrap()
    };
    let switch = super::gm::gm_pc_special_state_switch;
    assert!(switch(packet(1), &clients, &mut f.state).is_err());
    f.state.get_player_mut(1).unwrap().perms = 30;
    assert!(switch(packet(2), &clients, &mut f.state).is_err());
    assert!(drain(&mut f.rx).is_empty() && drain(&mut f.observer_rx).is_empty());
    f.state.get_player_mut(1).unwrap().in_menu = true;
    for (invisible, mask) in [(true, 18), (false, 16)] {
        switch(packet(1), &clients, &mut f.state).unwrap();
        let gm = f.state.get_player(1).unwrap();
        let observer = f.state.get_player(2).unwrap();
        assert_eq!(gm.hidden_from_mobs(), invisible);
        assert!(!observer.hidden_from_mobs());
        assert!(gm.visible_to(observer));
        let reply = drain(&mut f.rx);
        // The local player receives both the nearby broadcast and its own acknowledgement.
        assert_eq!(reply.len(), 2);
        assert_eq!(reply[0].id(), P_FE2CL_PC_SPECIAL_STATE_CHANGE);
        assert_eq!(reply[1].id(), P_FE2CL_REP_PC_SPECIAL_STATE_SWITCH_SUCC);
        let change = drain(&mut f.observer_rx);
        assert_eq!(change.len(), 1);
        assert_eq!(change[0].id(), P_FE2CL_PC_SPECIAL_STATE_CHANGE);
        for packet in reply.iter().chain(&change) {
            let ack = packet.get::<sP_FE2CL_REP_PC_SPECIAL_STATE_SWITCH_SUCC>().unwrap();
            assert_eq!((ack.iPC_ID, ack.iReqSpecialStateFlag, ack.iSpecialState), (1, 2, mask));
        }
    }
}

#[test]
fn speed_and_jump_confirm_local_values_only_with_developer_access() {
    let mut f = fixture(50, 1);
    let clients = ClientMap::new(1, &f.clients);
    for (kind, value) in [(6, 900), (7, 750)] {
        let packet = || Packet::new(
            P_CL2FE_GM_REQ_PC_SET_VALUE,
            &sP_CL2FE_GM_REQ_PC_SET_VALUE {
                iPC_ID: 1,
                iSetValueType: kind,
                iSetValue: value,
            },
        ).unwrap();
        f.state.get_player_mut(1).unwrap().perms = 51;
        assert!(super::gm::gm_pc_set_value(packet(), &clients, &mut f.state).is_err());
        assert!(drain(&mut f.rx).is_empty());
        f.state.get_player_mut(1).unwrap().perms = 50;
        super::gm::gm_pc_set_value(packet(), &clients, &mut f.state).unwrap();
        let out = drain(&mut f.rx);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id(), P_FE2CL_GM_REP_PC_SET_VALUE);
        let ack = out[0].get::<sP_FE2CL_GM_REP_PC_SET_VALUE>().unwrap();
        assert_eq!((ack.iPC_ID, ack.iSetValueType, ack.iSetValue), (1, kind, value));
        assert!(drain(&mut f.observer_rx).is_empty());
    }
}

// The server owns one database, one script VM and one set of tables per process.
// Run their mutating commands away from other tests, with a single test-only code.
#[tokio::test]
async fn persistent_commands_use_isolated_accounts_and_rewards() {
    use crate::{
        database::{db_get, init_isolated_test_db},
        scripting::{scripting_get, scripting_init},
    };
    use std::{fs, path::PathBuf, process::Command, time::SystemTime};
    const CHILD: &str = "RUSTYFUSION_CHAT_TEST_ID";
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let work = base.join("target/chat-commands");
    let Ok(id) = std::env::var(CHILD) else {
        let id = uuid::Uuid::new_v4().to_string();
        let root = work.join(&id);
        fs::create_dir_all(&root).unwrap();
        crate::tabledata::copy_test_actors(&root);
        for name in [
            "xdt.json",
            "worldnames.json",
            "paths.json",
            "NPCs.json",
            "mobs.json",
            "gruntwork.json",
            "eggs.json",
        ] {
            fs::copy(base.join("tabledata").join(name), root.join(name)).unwrap();
        }
        let mut drops: serde_json::Value =
            serde_json::from_slice(&fs::read(base.join("tabledata/drops.json")).unwrap()).unwrap();
        drops["CodeItems"] = serde_json::json!([{"Code":"CHATTEST","ItemReferenceIDs":[0]}]);
        fs::write(root.join("drops.json"), serde_json::to_vec(&drops).unwrap()).unwrap();
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(CHILD, &id)
            .output()
            .unwrap();
        fs::remove_dir_all(&root).unwrap();
        let output = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && output.contains("1 passed"),
            "{output}\n{}",
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    };
    let root = work.join(uuid::Uuid::parse_str(&id).unwrap().to_string());
    crate::config::use_isolated_test_tables(&root);
    let mut f = fixture(30, 5);
    scripting_init().unwrap();
    f.chat("/reload");
    assert_eq!(system_messages(&drain(&mut f.rx)), ["Scripts reloaded"]);
    assert!(scripting_get().lock().get_script_count() > 0);
    place(
        &mut f.state,
        Box::new(NPC::new(900, 870, PLAYER_POS, 0, InstanceID::default()).unwrap()),
    );
    f.chat("/changeai mob always");
    f.chat("/changeai none bad_tick");
    f.chat("/changeai missing_script");
    assert_eq!(f.state.get_npc(900).unwrap().ai.as_deref(), Some("mob"));
    assert_eq!(
        system_messages(&drain(&mut f.rx))[2],
        "Unknown AI script: missing_script"
    );

    init_isolated_test_db(root.join("accounts.db").to_str().unwrap()).await;
    let db = db_get();
    let target = db.create_account("target", "unused").await.unwrap();
    let gm = db.create_account("moderator", "unused").await.unwrap();
    // Deliberately swap the runtime IDs relative to the account IDs.
    assert_eq!(target.id, 1);
    for (pc_id, account_id) in [(1, gm.id), (2, target.id)] {
        let player = f.state.get_player_mut(pc_id).unwrap();
        player.get_client().unwrap().set_client_type(ClientType::GameClient {
            account_id,
            serial_key: 1,
            pc_id: Some(pc_id),
        });
        player.first_name = format!("Fixture{pc_id}");
        db.init_player(account_id, player).await.unwrap();
    }

    f.chat_async("/redeem ChAtTest").await;
    let out = drain(&mut f.rx);
    assert_eq!(system_messages(&out), ["You have redeemed code items"]);
    assert!(out
        .iter()
        .any(|packet| packet.id() == P_FE2CL_REP_PC_GIVE_ITEM_SUCC));
    f.chat_async("/redeem chattest").await;
    assert!(system_messages(&drain(&mut f.rx))[0].contains("already redeemed"));
    f.chat_async("/perms 2 80 save").await;
    assert_eq!(f.state.get_player(2).unwrap().perms, 80);
    assert_eq!(
        db.find_account_from_player(2)
            .await
            .unwrap()
            .unwrap()
            .account_level,
        80
    );
    drain(&mut f.rx);
    for (command, expected) in [
        ("/ban_a 2 1d", "You cannot ban yourself"),
        ("/ban_a 999 1d", "Account 999 not found"),
        ("/unban 999", "Account 999 not found"),
        ("/ban_a 1 1h5m repeated spam", "Account 1 banned for"),
        ("/unban 1", "Account 1 unbanned"),
    ] {
        f.chat_async(command).await;
        assert!(
            system_messages(&drain(&mut f.rx))[0].starts_with(expected),
            "{command}"
        );
        let saved = db.find_account_from_player(2).await.unwrap().unwrap();
        assert_eq!(
            saved.banned_until > SystemTime::now(),
            command.starts_with("/ban_a 1 ")
        );
    }

    check_kick_commands(target.id).await;
    f.state.get_player_mut(2).unwrap().set_level(15).unwrap();
    f.chat_async("!BAN_I 2 1d3h5m42s repeated spam").await;
    let saved = db.find_account_from_player(2).await.unwrap().unwrap();
    assert_eq!(saved.ban_reason, "repeated spam");
    assert!(saved.banned_until > SystemTime::now());
    assert!(f.state.get_player(2).is_err());
    assert!(drain(&mut f.observer_rx)
        .iter()
        .any(|p| p.id() == P_FE2CL_REP_PC_EXIT_SUCC));
    wait_for_final_save(target.id, 15).await;
}

async fn check_kick_commands(account: i64) {
    use crate::{entity::PlayerSearchQuery, enums::TargetSearchBy::*};
    for mode in [PlayerID, PlayerUID, PlayerName] {
        let mut f = fixture(40, 1);
        let level = 10 + mode as i16;
        let player = f.state.get_player_mut(2).unwrap();
        player.first_name = "Fixture2".into();
        player.last_name = "Player".into();
        player.set_level(level).unwrap();
        f.state.player_uid_to_id.insert(2, 2);
        let clients = ClientMap::new(1, &f.clients);
        let packet = Packet::new(
            P_CL2FE_GM_REQ_KICK_PLAYER,
            &sP_CL2FE_GM_REQ_KICK_PLAYER {
                iPC_ID: 1,
                eTargetSearchBy: mode as i32,
                iTargetPC_ID: 2,
                iTargetPC_UID: 2,
                szTargetPC_FirstName: util::encode_utf16("Fixture2").unwrap(),
                szTargetPC_LastName: util::encode_utf16("Player").unwrap(),
            },
        ).unwrap();
        super::gm::gm_kick_player(packet, &clients, &mut f.state).unwrap();
        assert!(drain(&mut f.observer_rx).iter().any(|p| p.id() == P_FE2CL_REP_PC_EXIT_SUCC));
        assert!(drain(&mut f.rx).iter().any(|p| p.id() == P_FE2CL_PC_EXIT));
        assert!(!f.state.player_uid_to_id.contains_key(&2));
        for query in [
            PlayerSearchQuery::ByID(2),
            PlayerSearchQuery::ByUID(2),
            PlayerSearchQuery::ByName("Fixture2".into(), "Player".into()),
        ] {
            assert!(query.execute(&f.state).is_none());
        }
        wait_for_final_save(account, level).await;
    }
}

async fn wait_for_final_save(account: i64, level: i16) {
    let db = crate::database::db_get();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while db.load_player(account, 2).await.unwrap().unwrap().get_level() != level {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[test]
fn slash_level_changes_level_and_notifies_self_and_viewers() {
    let mut f = fixture(50, 5);
    f.chat("/level 12");
    assert_eq!(f.level(), 12);
    let own = drain(&mut f.rx);
    assert_eq!(level_broadcasts(&own), [(1, 12)]);
    assert_eq!(system_messages(&own), ["Level changed from 5 to 12"]);
    assert!(own
        .iter()
        .all(|p| p.id() != P_FE2CL_REP_SEND_FREECHAT_MESSAGE_SUCC));
    let seen = drain(&mut f.observer_rx);
    assert_eq!(level_broadcasts(&seen), [(1, 12)]);
    assert!(seen
        .iter()
        .all(|p| p.id() != P_FE2CL_REP_SEND_FREECHAT_MESSAGE_SUCC));

    // Academy alias and the legacy `!` prefix share the handler.
    f.chat("/levelx 36");
    assert_eq!(f.level(), 36);
    f.chat("!level 1");
    assert_eq!(f.level(), 1);
}

#[test]
fn level_rejects_access_arguments_and_bounds_without_changes() {
    let mut f = fixture(51, 5);
    f.chat("/level 10");
    assert_eq!(f.level(), 5);
    let out = drain(&mut f.rx);
    assert!(level_broadcasts(&out).is_empty());
    assert_eq!(
        system_messages(&out),
        ["You don't have access to that command!"]
    );

    let mut f = fixture(30, 5);
    for (cmd, expected) in [
        (
            "/level",
            "/level: no level specified\nUsage: /level <level 1-36>",
        ),
        (
            "/level abc",
            "Invalid level: abc\nUsage: /level <level 1-36>",
        ),
        ("/level 10 20", "Usage: /level <level 1-36>"),
        ("/level 0", "Level out of range [1, 36]"),
        ("/level 37", "Level out of range [1, 36]"),
        ("/level -3", "Level out of range [1, 36]"),
        (
            "/level 99999",
            "Invalid level: 99999\nUsage: /level <level 1-36>",
        ),
    ] {
        f.chat(cmd);
        assert_eq!(f.level(), 5, "{cmd}");
        let out = drain(&mut f.rx);
        assert!(level_broadcasts(&out).is_empty(), "{cmd}");
        assert_eq!(system_messages(&out), [expected], "{cmd}");
        assert!(drain(&mut f.observer_rx).is_empty(), "{cmd}");
    }
    for bound in [1, 36] {
        f.chat(&format!("/level {bound}"));
        assert_eq!(f.level(), bound);
        assert_eq!(level_broadcasts(&drain(&mut f.rx)), [(1, bound)]);
    }
}

#[tokio::test]
async fn level_set_by_command_survives_save_and_relogin() {
    test_suite::ensure_init();
    std::fs::create_dir_all("target/t05").unwrap();
    let path = format!("target/t05/level-{}.db", uuid::Uuid::new_v4());
    let db = open_test_sqlite(&path).await;
    let account = db
        .create_account("t05_level", "unused-test-hash")
        .await
        .unwrap();

    let mut f = fixture(50, 5);
    let uid = f.state.get_player(1).unwrap().get_uid();
    db.init_player(account.id, f.state.get_player(1).unwrap())
        .await
        .unwrap();
    f.chat("/level 17");
    // The shard saves the live player on logout; reopen the database for the
    // next login instead of reading from the in-memory state.
    db.save_player(f.state.get_player(1).unwrap())
        .await
        .unwrap();
    drop(db);
    let db = open_test_sqlite(&path).await;
    let loaded = db.load_player(account.id, uid).await.unwrap().unwrap();
    assert_eq!(loaded.get_level(), 17);
}

#[test]
fn whois_describes_nearest_npc_not_a_player() {
    let mut f = fixture(50, 5);
    f.chat("/whois");
    assert_eq!(
        system_messages(&drain(&mut f.rx)),
        ["[WHOIS] No NPCs found nearby"]
    );

    let far = NPC::new(
        900,
        3470,
        Position {
            x: PLAYER_POS.x + 3000,
            ..PLAYER_POS
        },
        0,
        InstanceID::default(),
    )
    .unwrap();
    let near = NPC::new(
        901,
        3471,
        Position {
            x: PLAYER_POS.x + 100,
            y: PLAYER_POS.y - 200,
            z: 50,
        },
        90,
        InstanceID::default(),
    )
    .unwrap();
    place(&mut f.state, Box::new(far));
    place(&mut f.state, Box::new(near));

    // Arguments are ignored: this is NPC diagnostics, not a user lookup.
    for cmd in ["/whois", "/whois SomePlayer"] {
        f.chat(cmd);
        let lines = system_messages(&drain(&mut f.rx));
        let npc = f.state.get_npc(901).unwrap();
        let chunk = npc.get_chunk_coords();
        assert_eq!(
            lines,
            [
                "[WHOIS] ID: 901".to_string(),
                "[WHOIS] Type: 3471".to_string(),
                format!("[WHOIS] Name: {}", npc.get_name()),
                format!("[WHOIS] HP: {}", npc.get_hp()),
                "[WHOIS] EntityType: NPC".to_string(),
                format!("[WHOIS] X: {}", PLAYER_POS.x + 100),
                format!("[WHOIS] Y: {}", PLAYER_POS.y - 200),
                "[WHOIS] Z: 50".to_string(),
                "[WHOIS] Angle: 90".to_string(),
                format!("[WHOIS] Chunk: {{{}, {}}}", chunk.x, chunk.y),
                format!("[WHOIS] MapNum: {}", InstanceID::default().map_num),
                "[WHOIS] Instance: None".to_string(),
                "[WHOIS] Channel: 1".to_string(),
                format!(
                    "[WHOIS] Distance: {}",
                    PLAYER_POS.distance_to(&npc.get_position())
                ),
            ],
            "{cmd}"
        );
        assert!(drain(&mut f.observer_rx).is_empty(), "{cmd}");
    }
    assert!(f
        .state
        .entity_map
        .get_around_entity(EntityID::Player(1))
        .contains(&EntityID::Player(2)));
}

#[test]
fn whois_requires_access_and_unknown_slash_commands_stay_out_of_chat() {
    let mut f = fixture(99, 5);
    f.chat("/whois");
    assert_eq!(
        system_messages(&drain(&mut f.rx)),
        ["You don't have access to that command!"]
    );

    f.chat("/nosuchcommand 1");
    let out = drain(&mut f.rx);
    assert_eq!(
        system_messages(&out),
        ["Unknown command /nosuchcommand\nUse /help for a list of available commands"]
    );
    assert!(drain(&mut f.observer_rx).is_empty());

    // Ordinary chat is still broadcast.
    f.chat("hello");
    assert!(drain(&mut f.observer_rx)
        .iter()
        .any(|p| p.id() == P_FE2CL_REP_SEND_FREECHAT_MESSAGE_SUCC));
}

#[test]
fn timescale_is_shared_and_rejects_invalid_or_unprivileged_commands() {
    let mut f = fixture(99, 5);
    f.chat("/timescale 2");
    f.chat("/time 1800");
    assert!(drain(&mut f.observer_rx).is_empty());
    assert_eq!(f.state.entity_map.world_rate, None);
    f.state.get_player_mut(1).unwrap().perms = 50;
    for command in ["/timescale", "/timescale -1", "/timescale NaN", "/timescale inf", "/timescale 1 2"] {
        f.chat(command);
        assert_eq!(f.state.entity_map.world_rate, None);
    }
    f.chat("/timescale 1,5");
    assert_eq!(f.state.entity_map.world_rate, Some(1.5));
    let peer = drain(&mut f.observer_rx);
    let rate = peer.iter().find(|p| p.id() == P_FE2CL_WORLD_RATE).unwrap();
    assert_eq!(&rate.read_bytes()[8..], &1.5_f32.to_le_bytes());
    f.chat("/timescale 0");
    assert_eq!(f.state.entity_map.world_rate, Some(0.0));
    drain(&mut f.observer_rx);
    for bad in ["/time", "/time 900", "/time 2400", "/time 1260", "/time 23:59", "/time 0000 1", "/time +100", "/timescale default 1"] {
        f.chat(bad);
        assert!(drain(&mut f.observer_rx).is_empty(), "{bad}");
    }
    f.chat("/time 1800");
    let update = drain(&mut f.observer_rx);
    assert_eq!(update[0].id(), P_FE2CL_WORLD_RATE);
    assert_eq!(&update[0].read_bytes()[4..8], &5_400_000_i32.to_le_bytes());
    assert_eq!(&update[0].read_bytes()[8..], &0_f32.to_le_bytes());
    f.chat("/timescale default");
    assert_eq!(f.state.entity_map.world_rate, None);
    let update = drain(&mut f.observer_rx);
    assert_eq!(update[0].id(), P_FE2CL_WORLD_TIME);
    assert_eq!(&update[0].read_bytes()[4..], &5_400_000_i32.to_le_bytes());
    f.chat("/time 0000");
    assert_eq!(&drain(&mut f.observer_rx)[0].read_bytes()[4..], &0_i32.to_le_bytes());
}

#[test]
fn help_and_redeem_route_for_normal_muted_players_without_broadcast() {
    let mut f = fixture(99, 5);
    f.state.get_player_mut(1).unwrap().freechat_muted = true;
    let expected_commands = super::chat::registered_command_help_for_test();
    assert!(!expected_commands.is_empty());
    for command in ["/help", "!help"] {
        f.chat(command);
        let out = drain(&mut f.rx);
        let lines = system_messages(&out);
        assert_eq!(lines.len(), expected_commands.len() + 1);
        assert_eq!(lines[0], "Available commands");
        assert_eq!(&lines[1..], expected_commands.as_slice(), "Every registered command is advertised exactly once");
        assert!(lines.iter().any(|s| s == "/redeem: Redeem a code item"));
        assert!(lines[1..].windows(2).all(|pair| pair[0] < pair[1]));
        // This was the original /help failure: one oversized UTF-16 packet.
        assert!(util::encode_utf16::<512>(&lines.join("\n")).is_err());
        assert_eq!(out.len(), lines.len(), "Help emits one system packet per line, without an extra broadcast or acknowledgement");
        assert!(out.iter().all(|packet| packet.id() == P_FE2CL_PC_MOTD_LOGIN));
        assert!(lines.iter().all(|line| util::encode_utf16::<512>(line).is_ok()));
    }
    for (command, expected) in [("/redeem", "/redeem: No code specified"),
        ("/redeem unknown", "/redeem: Unknown code"),
        ("/redeem a b", "Usage: /redeem <code>")] {
        f.chat(command);
        assert_eq!(system_messages(&drain(&mut f.rx)), [expected]);
    }
    assert!(drain(&mut f.observer_rx).is_empty());
}
