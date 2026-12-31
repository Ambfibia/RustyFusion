use super::*;
use crate::{
    chunk::{EntityMap, CHUNK_SIZE},
    entity::NPC,
};
use rand::seq::IteratorRandom;

const RADIUS: u32 = 10_000;
const MIN_MOBS: usize = 11;
const RETARGET_DELAY: Duration = Duration::from_secs(7);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Radar {
    #[default]
    Idle,
    Tracking(i32, Position),
    Waiting {
        previous: i32,
        death: Instant,
        claimed: bool,
    },
}

impl Radar {
    fn marker(self) -> sP_FE2CL_RADAR_TARGET {
        match self {
            Self::Tracking(id, pos) => sP_FE2CL_RADAR_TARGET {
                iNPC_ID: id,
                iX: pos.x,
                iY: pos.y,
                iZ: pos.z,
            },
            _ => Default::default(),
        }
    }
}

impl Player {
    fn update_radar(&mut self, next: Radar) {
        let old = std::mem::replace(&mut self.radar, next);
        if old.marker() != next.marker() {
            if let Some(client) = self.get_client() {
                client.send_packet(P_FE2CL_RADAR_TARGET, &next.marker());
            }
        }
    }

    pub(super) fn clear_radar_target(&mut self) {
        // Dismissing a Nano must not skip the delay for a dead target.
        if matches!(self.radar, Radar::Tracking(..)) {
            self.update_radar(Radar::Idle);
        }
    }

    fn in_radar_range(&self, npc: &NPC) -> bool {
        let p = npc.get_position();
        let dx = p.x.abs_diff(self.position.x);
        let dy = p.y.abs_diff(self.position.y);
        let dz = p.z.abs_diff(self.position.z);
        npc.instance_id == self.instance_id
            && dx.max(dy).max(dz) <= RADIUS
            && dx * dx + dy * dy + dz * dz <= RADIUS * RADIUS
            && npc.ordinary_visible(self)
    }

    fn radar_mob(&self, npc: &NPC) -> bool {
        npc.team == CombatantTeam::Mob
            && !npc.is_dead()
            && !npc.invulnerable
            && self.in_radar_range(npc)
            && npc.as_combatant().is_some()
    }

    fn scan_radar(&self, map: &EntityMap, now: Instant) -> Radar {
        let Some(center) = map.get_entity_chunk(self.get_id()) else {
            return Radar::Idle;
        };
        let mobs = map
            .npcs_in_cells(center, (RADIUS as usize).div_ceil(CHUNK_SIZE))
            .filter(|npc| self.radar_mob(npc));
        let previous = match self.radar {
            Radar::Tracking(id, _) => {
                if let Some(npc) = map.get_entity::<NPC>(EntityID::NPC(id)) {
                    if let Some(death) = npc.died_at {
                        return Radar::Waiting {
                            previous: id,
                            death,
                            claimed: false,
                        };
                    }
                    if map.get_entity_chunk(npc.get_id()).is_some() && self.radar_mob(npc) {
                        // Keep a valid target without rerolling or consulting loot tables every tick.
                        return if mobs.take(MIN_MOBS).count() == MIN_MOBS {
                            Radar::Tracking(id, npc.get_position())
                        } else {
                            Radar::Idle
                        };
                    }
                }
                None
            }
            Radar::Waiting {
                previous, death, ..
            } => {
                if now < death + RETARGET_DELAY {
                    return self.radar;
                }
                Some(previous)
            }
            Radar::Idle => None,
        };
        let mut count = 0;
        let tables = tdata_get();
        let chosen = mobs
            .inspect(|_| count += 1)
            .filter(|npc| previous != Some(npc.id) && tables.can_roll_radar(npc.ty))
            .choose(&mut rand::thread_rng());
        if count >= MIN_MOBS {
            if let Some(target) = chosen {
                return Radar::Tracking(target.id, target.get_position());
            }
        }
        // Keep excluding the previous spawn if the population recovers after the delay.
        if previous.is_some() {
            self.radar
        } else {
            Radar::Idle
        }
    }

    pub(super) fn tick_radar(state: &mut ShardServerState, pc_id: i32, now: Instant) {
        let player = state.get_player(pc_id).unwrap();
        if !player.has_buff(BuffID::MiniMapEnemy, None) {
            if matches!(player.radar, Radar::Tracking(..)) {
                state.get_player_mut(pc_id).unwrap().clear_radar_target();
            }
            return;
        }
        let next = player.scan_radar(&state.entity_map, now);
        if next != player.radar {
            state.get_player_mut(pc_id).unwrap().update_radar(next);
        }
    }

    pub(crate) fn claim_radar_reward(
        state: &mut ShardServerState,
        pc_id: i32,
        npc_id: i32,
    ) -> bool {
        let Ok(player) = state.get_player(pc_id) else {
            return false;
        };
        let Ok(npc) = state.get_npc(npc_id) else {
            return false;
        };
        let Some(death) = npc.died_at else {
            return false;
        };
        // Player and NPC ticks can run in either order. Match the exact death even
        // when the player's tick has already cleared the marker before the AI pays.
        let marked = match player.radar {
            Radar::Tracking(id, _) => id == npc_id,
            Radar::Waiting {
                previous,
                death: at,
                claimed,
            } => !claimed && previous == npc_id && at == death,
            Radar::Idle => false,
        };
        if !marked
            || player.is_dead()
            || !player.has_buff(BuffID::MiniMapEnemy, None)
            || !player.in_radar_range(npc)
        {
            return false;
        }
        state
            .get_player_mut(pc_id)
            .unwrap()
            .update_radar(Radar::Waiting {
                previous: npc_id,
                death,
                claimed: true,
            });
        true
    }
}

#[cfg(test)]
mod tests;
