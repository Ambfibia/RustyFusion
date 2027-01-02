use super::*;
use crate::{entity::Player, enums::CombatantTeam};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Definition {
    key: String,
    title: String,
    description: String,
    secret: bool,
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

    fn send(&self, player: &Player, client: &FFClient, notify: bool) -> FFResult<()> {
        let count = player
            .achievements
            .0
            .get(&self.key)
            .copied()
            .unwrap_or_default();
        let unlocked = self.satisfied(count);
        if self.secret && !unlocked && player.perms > CN_ACCOUNT_LEVEL__DEVELOPER as i16 {
            return Ok(());
        }
        client.send_payload(encode(P_FE2CL_ACHIEVEMENT, &json!({
            "achievement": self, "count": count, "unlocked": unlocked, "notify": notify && unlocked
        }))?);
        Ok(())
    }
}

#[derive(Default, Debug, Clone)]
pub(crate) struct Progress(BTreeMap<String, i32>);

impl Progress {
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
    for item in state.entity_map.editor.changes.achievements.values() {
        item.send(player, client, false)?;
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
    let editor = &state.entity_map.editor;
    if let Some(saved) = editor.changes.achievements.get(&item.key) {
        if *saved != item {
            return Err(invalid("An achievement with this ID already exists"));
        }
        if req.action == "resetAchievement" {
            state.get_player_mut(pc)?.achievements.0.remove(&item.key);
        }
        return item.send(state.get_player(pc)?, client, false);
    }
    if req.action == "resetAchievement" {
        return Err(invalid("Unknown achievement"));
    }
    item.validate()?;
    let mut next = editor.changes.clone();
    next.achievements.insert(item.key.clone(), item.clone());
    state.entity_map.editor.save(next)?;
    for id in state.entity_map.get_player_ids() {
        let player = state.get_player(id)?;
        if let Some(peer) = player.get_client() {
            item.send(player, &peer, false)?;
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
    let Ok(player) = state.get_player_mut(pc) else {
        return;
    };
    for item in items {
        let count = player.achievements.0.entry(item.key.clone()).or_default();
        if item.satisfied(*count) {
            continue;
        }
        *count = count.saturating_add(1);
        if let Some(client) = player.get_client() {
            crate::error::log_if_failed(item.send(player, &client, true));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn comparisons_only_run_after_matching_events() {
        let mut item = Definition {
            key: String::new(),
            title: String::new(),
            description: String::new(),
            secret: false,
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
        item.comparison = 1;
        assert!(!item.satisfied(2));
        assert!(item.satisfied(3));
    }
}
