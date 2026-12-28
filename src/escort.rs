//! Mission-owned escorts. Defence missions continue to use authored routes.
use std::{collections::VecDeque, time::{Duration, Instant}};

use crate::{
    ai::make_for_npc,
    chunk::{InstanceID, TickMode},
    defines::{PLAYER_RUN_SPEED, SHARD_TICKS_PER_SECOND},
    entity::{Combatant, Entity, EntityID, NPC, Player},
    enums::{BuffID, CombatantTeam, TaskType},
    error::{log_if_failed, FFError, FFResult, Severity},
    helpers,
    mission::TaskDefinition,
    path::Path,
    skills::{do_basic_attack, AttackContext},
    state::ShardServerState,
    tabledata::tdata_get,
    util,
    Position,
};

const FOLLOW_DISTANCE: u32 = 200;
const DEATH_TICKS: usize = SHARD_TICKS_PER_SECOND * 5 / 2;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Pickup {
    pub approach_task: i32,
    position: Position,
    rotation: i32,
}

/// A second leg must use the original rendezvous, not the last combat position.
pub(crate) fn pickup(player: &Player, npc: &NPC, task: &TaskDefinition) -> FFResult<Option<Pickup>> {
    for previous in player.mission_journal.get_task_iter() {
        let def = previous.get_task_def();
        if !previous.completed || def.mission_id != task.mission_id || def.succ_task_id != Some(task.task_id) {
            continue;
        }
        if def.escort_follows_player && def.obj_escort_npc_type == Some(npc.ty) {
            if previous.escort_npc_id != Some(npc.id) {
                return Err(FFError::build(Severity::Warning, "Escort changed during delivery".into()));
            }
            return Ok(previous.escort_pickup);
        }
        // Only replay arrival triggers with no inventory or reward side effects.
        // The Nano ID repeats on every leg and is granted on the final leg only.
        if def.task_type == TaskType::GotoLocation && def.prereq_npc_type.is_none()
            && def.obj_escort_npc_type.is_none() && def.succ_reward.is_none()
            && def.given_qitems.is_empty() && def.succ_qitems.is_empty()
            && def.inventory.start.is_empty() && def.inventory.before_finish.is_empty()
            && def.inventory.after_finish.is_empty()
        {
            return Ok(Some(Pickup {
                approach_task: def.task_id,
                position: npc.get_position(),
                rotation: npc.get_rotation(),
            }));
        }
    }
    Ok(None)
}

#[derive(Debug, Clone)]
pub struct Escort {
    pub player_id: i32,
    pub task_id: i32,
    first_task_id: i32,
    origin: Position,
    rotation: i32,
    dead_ticks: usize,
    previous_path: Option<Path>,
    previous_ai: Option<String>,
    pub(crate) follows: bool,
    joined_group: bool,
    was_interactable: bool,
    was_invulnerable: bool,
    trail: VecDeque<Position>,
    last_player: Position,
    travel_angle: Option<f32>,
    pub(crate) fights: bool,
    next_attack: Instant,
}

pub fn start(state: &mut ShardServerState, npc_id: i32, player_id: i32, task_id: i32) {
    let player = state.get_player(player_id).unwrap();
    let player_pos = player.get_position();
    let pickup = player.mission_journal.get_task_iter()
        .find(|t| t.get_task_id() == task_id).and_then(|t| t.escort_pickup);
    let task = tdata_get().get_task_definition(task_id).unwrap();
    let follows = task.escort_follows_player;
    // Keep an existing invitation intact. The journal owns only the membership
    // that it created, and an occupied companion slot must not cancel the quest.
    let joined_group = state.get_npc(npc_id).unwrap().group_id.is_none()
        && log_if_failed(helpers::add_group_npc(state, player_id, npc_id)).is_some();
    let npc = state.get_npc_mut(npc_id).unwrap();
    npc.mission_escort = Some(Escort {
        player_id,
        task_id,
        first_task_id: pickup.and_then(|p| tdata_get().get_task_definition(p.approach_task).ok()?.succ_task_id).unwrap_or(task_id),
        origin: pickup.map_or(npc.get_position(), |p| p.position),
        rotation: pickup.map_or(npc.get_rotation(), |p| p.rotation),
        dead_ticks: 0,
        previous_path: if follows { npc.path.take() } else { None },
        previous_ai: if follows { npc.ai.take() } else { None },
        follows,
        joined_group,
        was_interactable: npc.interactable,
        was_invulnerable: npc.invulnerable,
        trail: VecDeque::from([player_pos]),
        last_player: player_pos,
        travel_angle: None,
        fights: follows || task.escort_fights,
        next_attack: Instant::now(),
    });
    npc.interactable = false;
    if follows {
        npc.invulnerable = false;
    } else if let Some(path) = &mut npc.path {
        path.start();
    } else if npc.loose_follow.is_none() {
        npc.loose_follow = Some(EntityID::Player(player_id));
    }
    publish_interaction(state, npc_id);
    state.entity_map.set_tick(EntityID::NPC(npc_id), TickMode::Always).unwrap();
}

fn publish_interaction(state: &mut ShardServerState, npc_id: i32) {
    let observers = state.entity_map.get_around_entity(EntityID::NPC(npc_id));
    let npc = state.get_npc(npc_id).unwrap();
    for observer in observers {
        let EntityID::Player(id) = observer else { continue; };
        let Ok(player) = state.get_player(id) else { continue; };
        if !npc.visible_to(player) { continue; }
        if let Some(client) = player.get_client() {
            npc.send_settings(&client, !npc.ordinary_visible(player));
        }
    }
}

pub fn release(state: &mut ShardServerState, npc_id: i32, restore_origin: bool) {
    let npc = state.get_npc_mut(npc_id).unwrap();
    let Some(escort) = npc.mission_escort.take() else {
        return;
    };
    npc.interactable = escort.was_interactable;
    if escort.joined_group {
        if let Some(id) = npc.group_id.take() {
            log_if_failed(helpers::remove_group_member(EntityID::NPC(npc_id), id, state));
        }
    }
    if !escort.follows {
        let npc = state.get_npc_mut(npc_id).unwrap();
        if npc.loose_follow == Some(EntityID::Player(escort.player_id)) {
            npc.loose_follow = None;
        }
        publish_interaction(state, npc_id);
        return;
    }

    // MOVE carries neither HP nor the spawn facing. Even observers in the
    // same chunk need a fresh ENTER after a death or a cancelled delivery.
    let eid = EntityID::NPC(npc_id);
    if restore_origin {
        state.entity_map.update(eid, None, true);
    }
    let npc = state.get_npc_mut(npc_id).unwrap();
    npc.invulnerable = escort.was_invulnerable;
    if restore_origin {
        npc.reset();
        npc.set_position(escort.origin);
        npc.set_rotation(escort.rotation);
    } else {
        npc.last_attacked_by = None;
        npc.target_id = None;
        npc.combat_origin = None;
    }
    npc.path = escort.previous_path;
    npc.ai = escort.previous_ai;
    let chunk = npc.get_chunk_coords();
    let (_, tick_mode) = make_for_npc(npc, false);
    state.entity_map.set_tick(eid, tick_mode).unwrap();
    if restore_origin {
        state.entity_map.update(eid, Some(chunk), true);
    } else {
        publish_interaction(state, npc_id);
    }
}

impl Escort {
    fn record(&mut self, pos: Position, stopped: bool) -> bool {
        let distance = self.last_player.distance_to(&pos);
        if distance > 5000 || self.trail.len() >= 512 {
            return false;
        }
        if distance >= 20 || (stopped && distance != 0) {
            // Walking back over our own trail cancels the detour. Keep other
            // corners, including height changes on ramps, in traversal order.
            if let Some(index) = self.trail.iter().rposition(|point| point.distance_to(&pos) < 15) {
                self.trail.truncate(index);
            }
            self.trail.push_back(pos);
            if self.last_player.x != pos.x || self.last_player.y != pos.y {
                self.travel_angle = Some(self.last_player.angle_to(&pos));
            }
            self.last_player = pos;
        }
        true
    }

    fn advance(&mut self, pos: Position, leader: Position, facing: i32, step: u32) -> Position {
        // A U-turn or a stationary pickup can put the player on the NPC's
        // side of the trail. Step out locally without replaying the detour.
        let gap = pos.distance_to(&leader);
        if gap + 2 < FOLLOW_DISTANCE && pos.z.abs_diff(leader.z) < 100 {
            self.restart_trail(leader);
            let forward = self.travel_angle.unwrap_or_else(|| util::rotation_to_angle(facing) as f32);
            let radial = leader.angle_to(&pos);
            let relative = (radial - forward + 180.0).rem_euclid(360.0) - 180.0;
            let angle = if pos.x == leader.x && pos.y == leader.y {
                forward + 135.0
            } else if self.travel_angle.is_some() && relative.abs() < 90.0 {
                // Move perpendicular to a head-on approach. A diagonal towards
                // the trailing slot would cross the player during the turn.
                return pos.get_offset_by_polar_coords(step, forward + 90.0 * relative.signum());
            } else {
                radial
            };
            let mut slot = leader.get_offset_by_polar_coords(FOLLOW_DISTANCE + 2, angle);
            slot.z = pos.z;
            return pos.interpolate(&slot, step as f32).0;
        }

        // Keep two metres of trail, not just two metres on the final leg.
        // Consume short, straight samples within the same movement budget.
        let mut previous = pos;
        let mut length = 0;
        for point in &self.trail {
            length += previous.distance_to(point);
            previous = *point;
            if length >= FOLLOW_DISTANCE + step { break; }
        }
        let mut budget = length.saturating_sub(FOLLOW_DISTANCE).min(step);
        let mut current = pos;
        while let Some(&next) = self.trail.front() {
            let distance = current.distance_to(&next);
            if distance < 2 {
                self.trail.pop_front();
                continue;
            }
            if budget == 0 { break; }
            let destination = if distance > budget {
                current.interpolate(&next, budget as f32).0
            } else {
                next
            };
            // Publish a turn instead of cutting through the inside of a corner.
            if pos.distance_to(&destination) + 2 < pos.distance_to(&current) + distance.min(budget) {
                break;
            }
            // The trail folds back inside the player's footprint. Stop on
            // this side of the turn instead of walking through the player.
            if destination.distance_to(&leader) < FOLLOW_DISTANCE && gap >= FOLLOW_DISTANCE {
                self.restart_trail(leader);
                return pos.interpolate(&destination, (gap - FOLLOW_DISTANCE).min(step) as f32).0;
            }
            current = destination;
            if distance > budget { break; }
            budget -= distance;
            self.trail.pop_front();
        }
        current
    }

    fn restart_trail(&mut self, leader: Position) {
        self.trail.clear();
        self.trail.push_back(leader);
        self.last_player = leader;
    }
}

/// Record the journal's live escorts even if the social NPC slot is occupied.
pub fn record_movement(state: &mut ShardServerState, player_id: i32, pos: Position, stopped: bool) {
    let Ok(player) = state.get_player(player_id) else { return; };
    let ids: Vec<_> = player.mission_journal.get_task_iter()
        .filter(|task| !task.completed && !task.failed)
        .filter_map(|task| task.escort_npc_id).collect();
    for npc_id in ids {
        let Ok(npc) = state.get_npc_mut(npc_id) else { continue; };
        if npc.is_dead() { continue; }
        let Some(escort) = npc.mission_escort.as_mut() else { continue; };
        if escort.follows && escort.player_id == player_id && !escort.record(pos, stopped) {
            release(state, npc_id, true);
        }
    }
}

/// Returns true while this tick belongs to an escort (also on release).
pub fn tick(state: &mut ShardServerState, npc_id: i32) -> bool {
    let npc = state.get_npc(npc_id).unwrap();
    let Some(escort) = npc.mission_escort.as_ref() else { return false; };
    if escort.follows && npc.is_dead() {
        // The player tick publishes failure immediately. Keep the corpse for
        // the non-looping death clip even if the journal already moved on.
        let npc = state.get_npc_mut(npc_id).unwrap();
        let escort = npc.mission_escort.as_mut().unwrap();
        escort.dead_ticks += 1;
        if escort.dead_ticks >= DEATH_TICKS {
            let (instance, first, task_id) = (npc.instance_id, escort.first_task_id, escort.task_id);
            release(state, npc_id, true);
            restore_objectives(state, instance, first, task_id);
        }
        return true;
    }
    let player = state.get_player(escort.player_id).ok();
    let active = player.is_some_and(|player| {
        player.instance_id == npc.instance_id
            && player.mission_journal.get_task_iter()
                .any(|task| task.get_task_id() == escort.task_id && !task.failed && !task.completed)
    });
    if !active || npc.is_dead() {
        release(state, npc_id, true);
        return true;
    }
    if !escort.follows { return false; }

    let player = player.unwrap();
    let player_pos = player.get_position();
    let facing = player.get_rotation();
    let pos = npc.get_position();
    let slowed = npc.has_buff(BuffID::DnMoveSpeed, None);
    let disabled = [BuffID::Stun, BuffID::Sleep, BuffID::KnockDown].into_iter()
        .any(|buff| npc.has_buff(buff, None));
    let now = Instant::now();
    let ready = !disabled && now >= escort.next_attack && pos.distance_to(&player_pos) <= 500;
    // At equal running speeds a missed step at each turn adds permanent lag.
    let pace = player.get_speed(true).max(PLAYER_RUN_SPEED);
    let speed = if pos.distance_to(&player_pos) > 1000 { pace + pace / 4 } else { pace };
    let escort = state.get_npc_mut(npc_id).unwrap().mission_escort.as_mut().unwrap();
    if !escort.record(player_pos, false) {
        release(state, npc_id, true);
        return true;
    }
    if disabled { return true; }
    if ready && attack_threat(state, npc_id, now) {
        return true;
    }

    // Consume only the distance the movement system can actually travel.
    // tick_movement_along_path applies the slow to the published speed.
    let factor = if slowed { 2 } else { 1 };
    let step = speed as u32 / factor / SHARD_TICKS_PER_SECOND as u32;
    let escort = state.get_npc_mut(npc_id).unwrap().mission_escort.as_mut().unwrap();
    let next = escort.advance(pos, player_pos, facing, step);
    let travel = pos.distance_to(&next);
    if travel > 0 {
        let speed = (travel + 1) * factor * SHARD_TICKS_PER_SECOND as u32;
        let mut path = Path::new_single(next, speed as i32);
        path.start();
        NPC::tick_movement_along_path(npc_id, &mut path, state);
    }
    true
}

fn attack_threat(state: &mut ShardServerState, npc_id: i32, now: Instant) -> bool {
    let id = EntityID::NPC(npc_id);
    let nearby = state.entity_map.get_around_entity(id);
    let npc = state.get_npc(npc_id).unwrap();
    let leader = state.get_player(npc.mission_escort.as_ref().unwrap().player_id).unwrap();
    let stats = tdata_get().get_npc_stats(npc.ty).unwrap();
    let threat = nearby.into_iter().filter_map(|other| {
        let EntityID::NPC(target_id) = other else { return None; };
        let target = state.get_npc(target_id).ok()?;
        let assisting = leader.target == Some(other);
        let defending = target.target_id == Some(id) || target.target_id == Some(leader.get_id());
        if (!assisting && !defending) || target.hidden || target.is_dead()
            || target.invulnerable || target.retreating || target.corruption.is_some()
            || target.instance_id != npc.instance_id || !target.ordinary_visible(leader)
            || target.get_team() != CombatantTeam::Mob || target.as_combatant().is_none()
            || target.get_position().distance_to(&leader.get_position()) > 1000
        {
            return None;
        }
        let distance = npc.get_position().distance_to(&target.get_position());
        (distance <= stats.attack_range + stats.radius)
            .then_some((!assisting, distance, target_id, target.get_position()))
    }).min_by_key(|&(priority, distance, id, _)| (priority, distance, id));

    let Some((_, _, target_id, position)) = threat else { return false; };
    let npc = state.get_npc_mut(npc_id).unwrap();
    npc.set_rotation(util::angle_to_rotation(npc.get_position().angle_to(&position) as i32));
    let mut delay = Duration::from_millis(100 * stats.delay_time.max(1));
    if npc.has_buff(BuffID::DnAttackSpeed, None) { delay *= 2; }
    npc.mission_escort.as_mut().unwrap().next_attack = now + delay;
    log_if_failed(do_basic_attack(id, &[EntityID::NPC(target_id)], false, AttackContext::default(), state)).is_some()
}

// Instanced escort objectives can have a months-long regen time and exactly
// as many spawns as required kills. Reset only dead objective mobs from the
// legs being replayed, never live mobs, the template, or another party's copy.
fn restore_objectives(state: &mut ShardServerState, instance: InstanceID, first: i32, failed: i32) {
    if instance.instance_num.is_none() { return; }
    let mut tasks = Vec::new();
    let mut types = Vec::new();
    let mut current = first;
    loop {
        if tasks.contains(&current) { return; }
        let Ok(def) = tdata_get().get_task_definition(current) else { return; };
        if !def.escort_follows_player { return; }
        tasks.push(current);
        types.extend(def.obj_enemies.keys().copied());
        if current == failed { break; }
        let Some(next) = def.succ_task_id else { return; };
        current = next;
    }
    if types.is_empty() { return; }
    let defeated = state.entity_map.find_npcs(|npc| npc.instance_id == instance
        && types.contains(&npc.ty) && npc.is_dead() && npc.get_team() == CombatantTeam::Mob
        && !npc.summoned && npc.private_owner.is_none() && !npc.hidden);
    for id in defeated {
        // Discard the suspended despawn/regen coroutine before respawning.
        crate::scripting::scripting_get().lock().remove_npc(id);
        state.entity_map.update(EntityID::NPC(id), None, true);
        let npc = state.get_npc_mut(id).unwrap();
        npc.path = None;
        npc.reset();
        npc.set_position(npc.spawn_position);
        let chunk = npc.get_chunk_coords();
        state.entity_map.update(EntityID::NPC(id), Some(chunk), true);
    }
}
