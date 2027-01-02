use super::*;
use crate::{entity::Player, enums::CombatantTeam};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Definition {
    key: String,
    title: String,
    description: String,
    secret: bool,
    #[serde(default, rename = "secretDescription")]
    secret_description: bool,
    icon: i16,
    defeat: bool,
    npc: i32,
    comparison: i8,
    value: i32,
}

impl Definition {
    fn validate(&self) -> FFResult<()> {
        if self.key.len() != 32
            || !self.key.bytes().all(|c| c.is_ascii_hexdigit())
            || self.title.trim().is_empty()
            || self.title.chars().count() > 64
            || self.title.chars().any(char::is_control)
            || self.description.chars().count() > 256
            || self.description.contains('\0')
            || !(1..=9999).contains(&self.value)
            || !(-1..=1).contains(&self.comparison)
            || self.comparison == -1 && self.value == 1
        {
            return Err(invalid("Invalid achievement"));
        }
        let team = if self.defeat {
            CombatantTeam::Mob
        } else {
            CombatantTeam::Friendly
        };
        if self.npc <= 0 || tdata_get().get_npc_stats(self.npc)?.team != team {
            return Err(invalid("NPC does not match achievement condition"));
        }
        if self.icon != 0 {
            tdata_get().get_nano_stats(self.icon)?;
        }
        Ok(())
    }

    fn satisfied(&self, count: i32) -> bool {
        // Evaluate only after a real interaction, including a 'less than' rule.
        count > 0
            && match self.comparison {
                -1 => count < self.value,
                1 => count > self.value,
                _ => count == self.value,
            }
    }

    fn counter<'a>(&'a self, changes: &'a Changes) -> &'a str {
        changes.achievement_counters.get(&self.key).unwrap_or(&self.key)
    }

    fn unlocked(&self, count: i32) -> bool {
        // An edited rule may have matched an earlier event in the saved sequence 1..=count.
        let event = match self.comparison {
            -1 => count.min(1),
            0 => count.min(self.value),
            _ => count,
        };
        self.satisfied(event)
    }

    fn visible(&self, player: &Player, changes: &Changes) -> bool {
        !self.secret || player.perms <= CN_ACCOUNT_LEVEL__DEVELOPER as i16
            || self.unlocked(player.achievements.read(self.counter(changes)).0)
    }

    fn send(&self, player: &Player, client: &FFClient, key: &str, notify: bool) -> FFResult<()> {
        let (count, unlocked_at) = player.achievements.read(key);
        let unlocked = self.unlocked(count);
        let hide = !unlocked && player.perms > CN_ACCOUNT_LEVEL__DEVELOPER as i16;
        if self.secret && hide {
            return Ok(());
        }
        let mut item = json!(self);
        if self.secret_description && hide {
            item["description"] = json!("");
        }
        client.send_payload(encode(P_FE2CL_ACHIEVEMENT, &json!({
            "achievement": item, "count": count, "unlocked": unlocked, "notify": notify && unlocked,
            "unlockedAt": if unlocked { unlocked_at } else { 0 }
        }))?);
        Ok(())
    }
}

// Existing saves contain a bare integer, including for previously earned trophies.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum Counter {
    Count(i32),
    Earned { count: i32, at: u32 },
}

#[derive(Default, Debug, Clone)]
pub(crate) struct Progress(BTreeMap<String, Counter>);

impl Progress {
    fn read(&self, key: &str) -> (i32, u32) {
        match self.0.get(key) {
            Some(Counter::Earned { count, at }) => (*count, *at),
            Some(Counter::Count(count)) => (*count, 0),
            None => (0, 0),
        }
    }

    pub(crate) fn saved(&self) -> String {
        serde_json::to_string(&self.0).expect("integer achievement counters")
    }

    pub(crate) fn restore(&mut self, data: String) -> FFResult<()> {
        self.0 = serde_json::from_str(&data).map_err(|_| invalid("Invalid saved achievements"))?;
        Ok(())
    }
}

pub(crate) fn sync(state: &ShardServerState, pc: i32, client: &FFClient) -> FFResult<()> {
    let player = state.get_player(pc)?;
    let changes = &state.entity_map.editor.changes;
    for item in changes.achievements.values() {
        item.send(player, client, item.counter(changes), false)?;
    }
    Ok(())
}

pub(super) fn edit(
    state: &mut ShardServerState,
    pc: i32,
    req: Request,
    client: &FFClient,
) -> FFResult<()> {
    let item = req
        .achievement
        .ok_or_else(|| invalid("Missing achievement"))?;
    let changes = &state.entity_map.editor.changes;
    let saved = changes.achievements.get(&item.key);
    let deleting = req.action == "deleteAchievement";
    if let Some(saved) = saved {
        if req.action != "updateAchievement" && *saved != item {
            return Err(invalid("An achievement with this ID already exists or has changed"));
        }
        if req.action == "resetAchievement" {
            let key = item.counter(changes).to_owned();
            state.get_player_mut(pc)?.achievements.0.remove(&key);
            return item.send(state.get_player(pc)?, client, &key, false);
        }
        if !deleting && *saved == item {
            return item.send(state.get_player(pc)?, client, item.counter(changes), false);
        }
    } else if req.action != "achievement" {
        return Err(invalid("Unknown achievement"));
    }

    let mut next = changes.clone();
    if deleting {
        next.achievements.remove(&item.key);
    } else {
        item.validate()?;
        next.achievements.insert(item.key.clone(), item.clone());
    }
    if deleting || saved.is_some_and(|old| old.npc != item.npc || old.defeat != item.defeat) {
        next.achievement_counters.insert(item.key.clone(), uuid::Uuid::new_v4().simple().to_string());
    }
    let mut recipients = Vec::new();
    for id in state.entity_map.get_player_ids() {
        let player = state.get_player(id)?;
        let visible = !deleting && item.visible(player, &next);
        if visible || saved.is_some_and(|old| old.visible(player, changes)) {
            recipients.push((id, visible));
        }
    }
    state.entity_map.editor.save(next)?;
    for (id, visible) in recipients {
        let player = state.get_player(id)?;
        if let Some(peer) = player.get_client() {
            if visible {
                item.send(player, &peer, item.counter(&state.entity_map.editor.changes), false)?;
            } else {
                peer.send_payload(encode(P_FE2CL_ACHIEVEMENT, &json!({
                    "achievement": {"key": item.key}, "deleted": true
                }))?);
            }
        }
    }
    Ok(())
}

pub(crate) fn record(state: &mut ShardServerState, pc: i32, npc: i32, defeat: bool) {
    // Match before borrowing the player mutably. Unrelated encounters need no allocation or packet.
    let items: Vec<_> = state
        .entity_map
        .editor
        .changes
        .achievements
        .values()
        .filter(|item| item.npc == npc && item.defeat == defeat)
        .cloned()
        .collect();
    if items.is_empty() {
        return;
    }
    for item in items {
        let key = item.counter(&state.entity_map.editor.changes).to_owned();
        let Ok(player) = state.get_player_mut(pc) else { return };
        let (count, _) = player.achievements.read(&key);
        if item.unlocked(count) {
            continue;
        }
        let count = count.saturating_add(1);
        let value = if item.satisfied(count) {
            Counter::Earned { count, at: crate::util::get_timestamp_sec(std::time::SystemTime::now()) }
        } else {
            Counter::Count(count)
        };
        player.achievements.0.insert(key.clone(), value);
        if let Some(client) = player.get_client() {
            crate::error::log_if_failed(item.send(player, &client, &key, true));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_progress_keeps_counts_without_inventing_dates() {
        let mut progress = Progress::default();
        progress.restore(r#"{"previous":3,"dated":{"count":5,"at":1798886000}}"#.into()).unwrap();
        assert_eq!(progress.read("previous"), (3, 0));
        assert_eq!(progress.read("dated"), (5, 1798886000));
        let mut loaded = Progress::default();
        loaded.restore(progress.saved()).unwrap();
        assert_eq!(loaded.read("previous"), (3, 0));
        assert_eq!(loaded.read("dated"), (5, 1798886000));
    }

    #[test]
    fn comparisons_only_run_after_matching_events() {
        let mut item = Definition {
            key: String::new(),
            title: String::new(),
            description: String::new(),
            secret: false,
            secret_description: false,
            icon: 0,
            defeat: true,
            npc: 253,
            comparison: -1,
            value: 2,
        };
        assert!(!item.satisfied(0));
        assert!(item.satisfied(1));
        assert!(!item.satisfied(2));
        item.comparison = 0;
        assert!(item.satisfied(2));
        assert!(!item.satisfied(1));
        assert!(!item.satisfied(3));
        assert!(item.unlocked(3), "lowering a threshold must not make it unreachable");
        item.comparison = 1;
        assert!(!item.satisfied(2));
        assert!(item.satisfied(3));
    }
}
