//! Mob idle roaming and the return-home reset, against OpenFusion
//! `MobAI::roamingStep`, `retreatStep` and `onRoamStart`.
//!
//! NPC 59 is a level-2 mob (ai type 2, idle range 1000, sight 400, combat
//! range 4000, walk 300, run 500). NPC 3174 (Epmetaltriangle) has an idle
//! range but a walk speed of zero, so it must stay put, as must Lord Fuse
//! (2466, idle range 0). Skill 110 is the ReturnHomeHeal a mob casts on
//! itself once it is back at its spawn point.

use super::*;
use crate::{
    chunk::{ChunkCoords, InstanceID},
    entity::{Combatant, EntityID, Player},
    enums::{CharType, SkillType},
    net::{
        packet::{Packet, PacketID, PacketReader},
        ClientMessage, ClientMetadata, ClientType, FFClient,
    },
    path::{Path, PathPoint},
    scripting::{scripting_get, scripting_init},
    state::ShardServerState,
    tabledata::tdata_init,
    Position,
};

type Rx = tokio::sync::mpsc::UnboundedReceiver<ClientMessage>;

const PC_ID: i32 = 1;
const ROAMING_MOB: i32 = 59;
const IMMOBILE_MOB: i32 = 3174;
const BASE: Position = Position {
    x: 200_000,
    y: 200_000,
    z: 0,
};

fn client(port: u16, pc_id: i32) -> (FFClient, Rx) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let client = FFClient::new(
        tx,
        ClientMetadata::new(
            format!("127.0.0.1:{}", port).parse().unwrap(),
            Some(ClientType::GameClient {
                account_id: pc_id as i64,
                serial_key: pc_id as i64,
                pc_id: Some(pc_id),
            }),
        ),
    );
    (client, rx)
}

fn add_player(state: &mut ShardServerState, pc_id: i32, pos: Position, broadcast: bool) -> Rx {
    let (client, rx) = client(39300 + pc_id as u16, pc_id);
    let mut player = Player::new(pc_id as i64, 0);
    player.set_player_id(pc_id);
    player.set_client(client);
    player.set_level(36).unwrap();
    player.set_position(pos);
    let chunk = ChunkCoords::from_pos_inst(pos, InstanceID::default());
    let id = state.entity_map.track(Box::new(player), TickMode::Always);
    state.entity_map.update(id, Some(chunk), broadcast);
    rx
}

/// A mob at `BASE` running the script `make_for_npc` picks for it, watched
/// by a player standing `pc_offset` away.
fn fixture(npc_id: i32, npc_type: i32, pc_offset: i32) -> (ShardServerState, Rx) {
    tdata_init().unwrap();
    let _ = scripting_init();
    scripting_get().lock().remove_npc(npc_id);

    let mut state = ShardServerState::default();
    let rx = add_player(
        &mut state,
        PC_ID,
        Position {
            x: BASE.x + pc_offset,
            ..BASE
        },
        false,
    );

    let mut npc = NPC::new(npc_id, npc_type, BASE, 0, InstanceID::default()).unwrap();
    let (ai, tick_mode) = make_for_npc(&npc, false);
    npc.ai = ai;
    let chunk = npc.get_chunk_coords();
    let id = state.entity_map.track(Box::new(npc), tick_mode);
    state.entity_map.update(id, Some(chunk), false);
    (state, rx)
}

fn drain(rx: &mut Rx) -> Vec<Packet> {
    let mut out = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        if let ClientMessage::SendPacket(p) = msg {
            out.push(p);
        }
    }
    out
}

fn only(pkts: &[Packet], id: PacketID) -> Vec<&Packet> {
    pkts.iter().filter(|p| p.id() == id).collect()
}

fn tick(state: &mut ShardServerState, npc_id: i32) {
    NPC::tick(state, npc_id);
}

#[test]
fn authored_npc_route_survives_idle_ai_and_reaches_both_watchers() {
    tdata_init().unwrap();
    let _ = scripting_init();
    let npc_id = 2_000_000_902;
    scripting_get().lock().remove_npc(npc_id);
    let mut state = ShardServerState::default();
    let mut first = add_player(
        &mut state,
        1,
        Position {
            x: BASE.x + 3000,
            ..BASE
        },
        false,
    );
    let mut second = add_player(
        &mut state,
        2,
        Position {
            x: BASE.x - 3000,
            ..BASE
        },
        false,
    );
    let mut path = Path::new(
        vec![
            PathPoint {
                pos: BASE,
                speed: 400,
                stop_ticks: 0,
            },
            PathPoint {
                pos: Position {
                    x: BASE.x + 100,
                    ..BASE
                },
                speed: 400,
                stop_ticks: 1,
            },
        ],
        true,
    );
    path.start();
    let mut npc = NPC::new(npc_id, 3285, BASE, 0, InstanceID::default()).unwrap();
    npc.authored_path = Some(path.clone());
    npc.path = Some(path);
    let (ai, tick_mode) = make_for_npc(&npc, false);
    assert_eq!(ai.as_deref(), Some("mob"));
    assert!(matches!(tick_mode, TickMode::Always));
    npc.ai = ai;
    let chunk = npc.get_chunk_coords();
    state.entity_map.track(Box::new(npc), tick_mode);
    state
        .entity_map
        .update(EntityID::NPC(npc_id), Some(chunk), false);

    tick(&mut state, npc_id); // duplicated starting waypoint
    tick(&mut state, npc_id);
    assert_eq!(state.get_npc(npc_id).unwrap().get_position().x, BASE.x + 50);
    for receiver in [&mut first, &mut second] {
        let packets = drain(receiver);
        let moves = only(&packets, P_FE2CL_NPC_MOVE);
        assert!(!moves.is_empty());
        for packet in moves {
            let movement = PacketReader::new(packet).get_struct::<sP_FE2CL_NPC_MOVE>().unwrap();
            assert_eq!(movement.iMoveStyle, 0, "authored routes walk even above walk speed");
            assert_eq!(movement.iSpeed, 400, "keep authored path timing");
        }
    }

    tick(&mut state, npc_id); // arrive and pause
    for _ in 0..8 {
        tick(&mut state, npc_id);
        assert_eq!(
            state.get_npc(npc_id).unwrap().get_position().x,
            BASE.x + 100
        );
    }
    tick(&mut state, npc_id); // return leg of the cycle
    assert_eq!(state.get_npc(npc_id).unwrap().get_position().x, BASE.x + 50);
}

#[test]
fn every_placed_bundled_npc_route_advances_without_a_watcher() {
    tdata_init().unwrap();
    let _ = scripting_init();
    let mut state = ShardServerState::default();
    for ty in [454, 461, 3285, 3286, 3287, 3288] {
        let npc_id = state
            .entity_map
            .get_all_ids()
            .filter_map(|id| match id {
                EntityID::NPC(npc_id) => Some(npc_id),
                _ => None,
            })
            .find(|&id| state.get_npc(id).is_ok_and(|npc| npc.ty == ty))
            .unwrap_or_else(|| panic!("missing route NPC type {ty}"));
        assert!(state
            .entity_map
            .get_tickable_ids()
            .any(|id| id == EntityID::NPC(npc_id)));
        let before = state.get_npc(npc_id).unwrap().get_position();
        for _ in 0..3 {
            tick(&mut state, npc_id);
        }
        assert_ne!(
            state.get_npc(npc_id).unwrap().get_position(),
            before,
            "type {ty}"
        );
    }
}

#[test]
fn orchid_bay_pickup_and_chowder_follow_their_placed_routes() {
    tdata_init().unwrap();
    let _ = scripting_init();
    let mut state = ShardServerState::default();
    // The local actor IDs depend on spawn order. Use the placement IDs from paths.json.
    let placed = |authored_id, ty| {
        state.entity_map.get_tickable_ids().find_map(|id| match id {
            EntityID::NPC(id) if state.get_npc(id).is_ok_and(|npc|
                npc.authored_id == Some(authored_id) && npc.ty == ty) => Some(id),
            _ => None,
        }).expect("placed NPC must have an active route")
    };
    let pickup = placed(140, 2923);
    let chowder = placed(41028, 3148);
    let mut by_slope = add_player(&mut state, 2, Position::new(219346, 121200, -5407), false);
    let mut downhill = false;
    let mut uphill = false;
    for _ in 0..80 * crate::defines::SHARD_TICKS_PER_SECOND {
        let previous = state.get_npc(pickup).unwrap().get_position();
        tick(&mut state, pickup);
        let pos = state.get_npc(pickup).unwrap().get_position();
        let packets = drain(&mut by_slope);
        if pos.y <= 122500 {
            let moves = only(&packets, P_FE2CL_NPC_MOVE);
            assert_eq!(moves.len(), 1, "the viewer must receive each step on the slope");
            let movement = moves[0].get::<sP_FE2CL_NPC_MOVE>().unwrap();
            assert_eq!({ movement.iNPC_ID }, pickup);
            assert_eq!(Position::new(movement.iToX, movement.iToY, movement.iToZ), pos);
            assert!((movement.iToZ - previous.z).abs() < 100);
        }
        // map_04_02 stays at -50.6 m until the last 19 m of the road.
        if pos.y >= 122400 {
            assert!((pos.z + 5060).abs() < 30, "pickup left the road at {pos:?}");
            uphill |= downhill;
        } else if pos.y < 120600 {
            assert!(pos.z < -5450, "pickup missed the slope at {pos:?}");
            downhill = true;
        }
    }
    assert!(uphill, "pickup must return to the flat road");

    let npc = state.get_npc(chowder).unwrap();
    let origin = npc.spawn_position;
    let first_stop = npc.path.as_ref().unwrap().get_target_pos();
    let mut watcher = add_player(&mut state, PC_ID, origin, false);
    let mut away = false;
    let mut back = false;
    for _ in 0..15 * crate::defines::SHARD_TICKS_PER_SECOND {
        tick(&mut state, chowder);
        let pos = state.get_npc(chowder).unwrap().get_position();
        assert!(pos.distance_to(&origin) < crate::defines::RANGE_INTERACT);
        away |= pos.distance_to(&origin) > 200;
        back |= away && pos == first_stop;
    }
    assert!(back, "Chowder must walk out and return to his quest location");
    let packets = drain(&mut watcher);
    let moves = only(&packets, P_FE2CL_NPC_MOVE);
    assert!(!moves.is_empty());
    for packet in moves {
        let movement = PacketReader::new(packet).get_struct::<sP_FE2CL_NPC_MOVE>().unwrap();
        assert_eq!({ movement.iNPC_ID }, chowder);
        assert_eq!({ movement.iMoveStyle }, 0, "Chowder must use Walk");
    }
}

#[test]
fn bug019_bundled_civilians_walk_at_table_speed_after_watcher_reentry() {
    tdata_init().unwrap();
    let _ = scripting_init();
    for (ty, expected_speed) in [(2895, 200), (2596, 100), (2918, 800)] {
        let mut state = ShardServerState::default();
        let npc_id = state.entity_map.get_all_ids().find_map(|id| match id {
            EntityID::NPC(id) if state.get_npc(id).is_ok_and(|npc|
                npc.ty == ty && npc.authored_path.is_some()) => Some(id),
            _ => None,
        }).expect("the reported civilian must own a bundled route");
        assert!(state.entity_map.get_tickable_ids().any(|id| id == EntityID::NPC(npc_id)));
        let origin = state.get_npc(npc_id).unwrap().get_position();
        let authored_speed = state.get_npc(npc_id).unwrap().authored_path.as_ref()
            .unwrap().get_points()[0].speed;
        assert!(authored_speed > expected_speed, "fixture must reproduce the old excess speed");
        let mut rx = add_player(&mut state, 1, origin, false);
        for reentry in [false, true] {
            if reentry {
                let pc = state.get_player_mut(1).unwrap();
                pc.set_position(BASE);
                let chunk = pc.get_chunk_coords();
                state.entity_map.update(EntityID::Player(1), Some(chunk), true);
                drain(&mut rx);
                for _ in 0..8 { tick(&mut state, npc_id); }
                let current = state.get_npc(npc_id).unwrap().get_position();
                let pc = state.get_player_mut(1).unwrap();
                pc.set_position(current);
                let chunk = pc.get_chunk_coords();
                state.entity_map.update(EntityID::Player(1), Some(chunk), true);
                let packets = drain(&mut rx);
                assert!(!only(&packets, P_FE2CL_NPC_ENTER).is_empty());
            }
            let before = state.get_npc(npc_id).unwrap().get_position();
            for _ in 0..8 {
                let old = state.get_npc(npc_id).unwrap().get_position();
                tick(&mut state, npc_id);
                let new = state.get_npc(npc_id).unwrap().get_position();
                assert!(old.distance_to(&new) <= (expected_speed / 8 + 2) as u32,
                    "type {ty} moved faster than its walk velocity");
            }
            assert_ne!(state.get_npc(npc_id).unwrap().get_position(), before);
            let packets = drain(&mut rx);
            let moves = only(&packets, P_FE2CL_NPC_MOVE);
            assert!(!moves.is_empty(), "type {ty} stopped broadcasting after reentry={reentry}");
            for packet in moves {
                let movement = PacketReader::new(packet).get_struct::<sP_FE2CL_NPC_MOVE>().unwrap();
                assert_eq!({movement.iSpeed}, expected_speed, "type {ty}");
                assert_eq!({movement.iMoveStyle}, 0, "type {ty} must select Walk");
            }
        }
        assert_eq!(state.get_npc(npc_id).unwrap().authored_path.as_ref()
            .unwrap().get_points()[0].speed, authored_speed, "keep the authored route intact");
    }
}

#[test]
fn bug019_speed_cap_keeps_slow_legs_and_combat_paths() {
    tdata_init().unwrap();
    let mut state = ShardServerState::default();
    let npc_id = 2_000_000_919;
    let mut rx = add_player(&mut state, 1, BASE, false);
    let npc = NPC::new(npc_id, 2895, BASE, 0, InstanceID::default()).unwrap();
    let chunk = npc.get_chunk_coords();
    state.entity_map.track(Box::new(npc), TickMode::Always);
    state.entity_map.update(EntityID::NPC(npc_id), Some(chunk), false);
    for (authored, targeted, retreating, path_speed, expected_speed, expected_style) in [
        (true, false, false, 80, 80, 0),
        (true, false, false, 300, 200, 0),
        (false, false, false, 300, 300, 1),
        (true, true, false, 300, 300, 1),
        (true, false, true, 300, 300, 1),
    ] {
        let mut path = Path::new_single(Position { x: BASE.x + 10_000, ..BASE }, path_speed);
        path.start();
        let npc = state.get_npc_mut(npc_id).unwrap();
        npc.authored_path = authored.then(|| path.clone());
        npc.target_id = targeted.then_some(EntityID::Player(1));
        npc.retreating = retreating;
        NPC::tick_movement_along_path(npc_id, &mut path, &mut state);
        let packets = drain(&mut rx);
        let moves = only(&packets, P_FE2CL_NPC_MOVE);
        assert_eq!(moves.len(), 1);
        let movement = PacketReader::new(moves[0]).get_struct::<sP_FE2CL_NPC_MOVE>().unwrap();
        assert_eq!({movement.iSpeed}, expected_speed);
        assert_eq!({movement.iMoveStyle}, expected_style);
    }
}

fn move_npc(state: &mut ShardServerState, npc_id: i32, pos: Position) {
    let npc = state.get_npc_mut(npc_id).unwrap();
    npc.set_position(pos);
    let chunk = npc.get_chunk_coords();
    state
        .entity_map
        .update(EntityID::NPC(npc_id), Some(chunk), false);
}

/// Every return-home heal the mob broadcast, as (header, result).
fn return_home_heals(
    pkts: &[Packet],
    npc_id: i32,
) -> Vec<(sP_FE2CL_NPC_SKILL_HIT, sSkillResult_Heal_HP)> {
    only(pkts, P_FE2CL_NPC_SKILL_HIT)
        .into_iter()
        .filter_map(|p| {
            let mut reader = PacketReader::new(p);
            let head = *reader.get_struct::<sP_FE2CL_NPC_SKILL_HIT>().unwrap();
            if head.iNPC_ID != npc_id || head.iSkillID != RETURN_HOME_HEAL_SKILL {
                return None;
            }
            let result = *reader.get_struct::<sSkillResult_Heal_HP>().unwrap();
            Some((head, result))
        })
        .collect()
}

#[test]
fn healing_a_mob_stops_at_max_hp() {
    tdata_init().unwrap();
    let mut npc = NPC::new(1, ROAMING_MOB, BASE, 0, InstanceID::default()).unwrap();
    let max_hp = npc.get_max_hp();
    npc.take_damage(100, None);
    assert_eq!(npc.heal(30), 30);
    assert_eq!(npc.get_hp(), max_hp - 70);
    assert_eq!(npc.heal(max_hp * 5), 70);
    assert_eq!(npc.get_hp(), max_hp);
    assert_eq!(npc.heal(10), 0);
    assert_eq!(npc.get_hp(), max_hp);
}

#[test]
fn ordinary_mobs_and_fusions_get_the_roaming_mob_script() {
    tdata_init().unwrap();
    // 59 is an ordinary mob, 1 is Fusion Eduardo
    for ty in [ROAMING_MOB, 1] {
        let npc = NPC::new(1, ty, BASE, 0, InstanceID::default()).unwrap();
        let stats = tdata_get().get_npc_stats(ty).unwrap();
        assert_eq!(stats.ai_type, 2);
        assert!(stats.idle_range > 0 && stats.walk_speed > 0);
        let (ai, tick_mode) = make_for_npc(&npc, false);
        assert_eq!(ai.as_deref(), Some("mob"), "type {ty}");
        assert!(matches!(tick_mode, TickMode::WhenLoaded));
    }
}

#[test]
fn routed_civilian_is_not_a_mob_target() {
    let mob_id = 2_000_000_940;
    let civilian_id = 2_000_000_941;
    let (mut state, _rx) = fixture(mob_id, ROAMING_MOB, 3000);
    let civilian_pos = Position {
        x: BASE.x + 100,
        ..BASE
    };
    let mut civilian = NPC::new(civilian_id, 3000, civilian_pos, 0, InstanceID::default()).unwrap();
    assert_eq!(tdata_get().get_npc_stats(3000).unwrap().ai_type, 0);
    civilian.path = Some(Path::new_single(
        Position {
            x: BASE.x + 200,
            ..BASE
        },
        300,
    ));
    let (ai, tick_mode) = make_for_npc(&civilian, false);
    assert!(
        ai.is_none(),
        "a route must not assign combat AI to a civilian"
    );
    assert!(matches!(tick_mode, TickMode::Always));
    assert!(civilian.as_combatant().is_none());
    civilian.ai = ai;
    let chunk = civilian.get_chunk_coords();
    state.entity_map.track(Box::new(civilian), tick_mode);
    state
        .entity_map
        .update(EntityID::NPC(civilian_id), Some(chunk), false);

    for _ in 0..5 {
        tick(&mut state, mob_id);
    }
    assert_eq!(state.get_npc(mob_id).unwrap().target_id, None);
    assert_eq!(
        state.get_npc(civilian_id).unwrap().get_hp(),
        state.get_npc(civilian_id).unwrap().get_max_hp()
    );

    let player_pos = Position {
        x: BASE.x + 150,
        ..BASE
    };
    state
        .get_player_mut(PC_ID)
        .unwrap()
        .set_position(player_pos);
    let chunk = ChunkCoords::from_pos_inst(player_pos, InstanceID::default());
    state
        .entity_map
        .update(EntityID::Player(PC_ID), Some(chunk), false);
    for _ in 0..5 {
        tick(&mut state, mob_id);
    }
    assert_eq!(
        state.get_npc(mob_id).unwrap().target_id,
        Some(EntityID::Player(PC_ID))
    );
}

#[test]
fn combat_ally_and_ai_less_patrol_mob_remain_combatants() {
    tdata_init().unwrap();
    let ally = NPC::new(1, 1013, BASE, 0, InstanceID::default()).unwrap();
    assert!(ally.as_combatant().is_some());

    let mut patrol_mob = NPC::new(2, 2568, BASE, 0, InstanceID::default()).unwrap();
    assert_eq!(tdata_get().get_npc_stats(2568).unwrap().ai_type, 0);
    patrol_mob.path = Some(Path::new_single(BASE, 300));
    assert!(patrol_mob.as_combatant().is_some());
}

fn start_delivery(state: &mut ShardServerState, escort_id: i32) {
    let pos = Position { x: BASE.x + 50, ..BASE };
    let escort = NPC::new(escort_id, 2567, pos, 0, InstanceID::default()).unwrap();
    let chunk = escort.get_chunk_coords();
    let key = state.entity_map.track(Box::new(escort), TickMode::Never);
    state.entity_map.update(key, Some(chunk), false);
    let mut task: crate::mission::Task = tdata_get().get_task_definition(5209).unwrap().into();
    task.escort_npc_id = Some(escort_id);
    let player = state.get_player_mut(PC_ID).unwrap();
    assert!(player.mission_journal.start_editor_task(task, 36).unwrap());
    crate::escort::start(state, escort_id, PC_ID, 5209);
}

#[test]
fn mob_attacks_visible_escort_and_drops_the_released_civilian() {
    let mob_id = 2_000_000_951;
    let escort_id = mob_id + 1;
    // Keep the owner outside the mob's sight range.
    let (mut state, mut rx) = fixture(mob_id, ROAMING_MOB, 600);
    start_delivery(&mut state, escort_id);
    let owner = state.get_player_mut(PC_ID).unwrap();
    owner.user_view = true;
    owner.npc_visibility.insert(mob_id, false);
    tick(&mut state, mob_id);
    assert_eq!(state.get_npc(mob_id).unwrap().target_id, None);

    state.get_player_mut(PC_ID).unwrap().npc_visibility.remove(&mob_id);
    for _ in 0..5 {
        tick(&mut state, mob_id);
    }
    let escort = state.get_npc(escort_id).unwrap();
    assert_eq!(state.get_npc(mob_id).unwrap().target_id, Some(EntityID::NPC(escort_id)));
    assert_eq!(escort.last_attacked_by, Some(EntityID::NPC(mob_id)));
    let packets = drain(&mut rx);
    let mut reader = PacketReader::new(only(&packets, P_FE2CL_NPC_ATTACK_CHARs)[0]);
    let header = reader.get_struct::<sP_FE2CL_NPC_ATTACK_CHARs>().unwrap();
    assert_eq!({ header.iNPC_ID }, mob_id);
    let hit = reader.get_struct::<sAttackResult>().unwrap();
    assert_eq!({ hit.eCT }, CharType::NPC as i32);
    assert_eq!({ hit.iID }, escort_id);
    assert_eq!({ hit.iHP }, escort.get_hp());
    assert!(hit.iDamage > 0);

    crate::escort::release(&mut state, escort_id, true);
    for _ in 0..32 {
        tick(&mut state, mob_id);
    }
    assert_ne!(state.get_npc(mob_id).unwrap().target_id, Some(EntityID::NPC(escort_id)));
    assert!(only(&drain(&mut rx), P_FE2CL_NPC_ATTACK_CHARs).is_empty());
}

#[test]
fn escort_finisher_credits_owner_even_if_released_before_mob_death_tick() {
    let mob_id = 2_000_000_953;
    let escort_id = mob_id + 1;
    let (mut state, mut rx) = fixture(mob_id, 344, 200);
    start_delivery(&mut state, escort_id);
    let attack = |state: &mut ShardServerState| {
        skills::do_basic_attack(
            EntityID::NPC(escort_id),
            &[EntityID::NPC(mob_id)],
            false,
            skills::AttackContext::default(),
            state,
        ).unwrap();
    };
    attack(&mut state);
    let mob = state.get_npc_mut(mob_id).unwrap();
    assert_eq!(mob.target_id, Some(EntityID::NPC(escort_id)));
    // Unarmed level 36 gives 80 / 3 power against 650 defense, floor 12.
    assert!((9..=14).contains(&(mob.get_max_hp() - mob.get_hp())));
    mob.take_damage(mob.get_hp() - 1, None);
    attack(&mut state);
    assert!(state.get_npc(mob_id).unwrap().is_dead());
    crate::escort::release(&mut state, escort_id, false);
    assert!(state.get_player(PC_ID).unwrap().group_id.is_none());
    tick(&mut state, mob_id);
    let tasks = state.get_player(PC_ID).unwrap().mission_journal.get_current_tasks();
    assert_eq!(tasks[0].remaining_enemy_defeats[&344], 0);
    assert_eq!(only(&drain(&mut rx), P_FE2CL_REP_PC_KILL_QUEST_NPCs_SUCC).len(), 1);
}

#[test]
fn idle_mob_roams_inside_its_idle_box() {
    let npc_id = 2_000_000_901;
    // the watcher is well outside sight range, so the mob stays idle
    let (mut state, mut rx) = fixture(npc_id, ROAMING_MOB, 3000);
    let half_box = tdata_get().get_npc_stats(ROAMING_MOB).unwrap().idle_range as i32 / 2;

    let mut moves = 0;
    let mut left_spawn = false;
    // two minutes of shard time
    for _ in 0..(120 * crate::defines::SHARD_TICKS_PER_SECOND) {
        tick(&mut state, npc_id);
        let npc = state.get_npc(npc_id).unwrap();
        let pos = npc.get_position();
        assert!(npc.target_id.is_none(), "an idle mob must not aggro");
        assert!(
            (pos.x - BASE.x).abs() <= half_box && (pos.y - BASE.y).abs() <= half_box,
            "roamed out of the idle box: {:?}",
            pos
        );
        assert_eq!(pos.z, BASE.z, "roaming never changes height");
        left_spawn |= pos != BASE;
        for packet in only(&drain(&mut rx), P_FE2CL_NPC_MOVE) {
            let movement = PacketReader::new(packet).get_struct::<sP_FE2CL_NPC_MOVE>().unwrap();
            assert_eq!(movement.iMoveStyle, 0, "peaceful roaming must send Walk");
            assert_eq!(movement.iSpeed, 300, "distance must not select combat running");
            moves += 1;
        }
    }
    assert!(left_spawn, "the mob never walked away from its spawn point");
    assert!(moves > 0, "the watching client never saw the mob walk");
}

#[test]
fn mobs_that_cannot_walk_do_not_roam() {
    for (npc_id, ty) in [
        (2_000_000_902, IMMOBILE_MOB),
        (2_000_000_903, NPC_TYPE_FUSE_STAGE_1),
    ] {
        let (mut state, mut rx) = fixture(npc_id, ty, 3000);
        for _ in 0..(60 * crate::defines::SHARD_TICKS_PER_SECOND) {
            tick(&mut state, npc_id);
        }
        let npc = state.get_npc(npc_id).unwrap();
        assert_eq!(npc.get_position(), BASE, "type {ty} wandered off");
        assert!(npc.path.is_none(), "type {ty} is stuck mid-walk");
        assert!(
            only(&drain(&mut rx), P_FE2CL_NPC_MOVE).is_empty(),
            "type {ty} broadcast movement"
        );
    }
}

/// Pulls the mob (at half HP) past its combat range with the player right
/// next to it, and ticks until it is home and reset. Returns every packet
/// the watching player saw.
fn retreat(state: &mut ShardServerState, rx: &mut Rx, npc_id: i32) -> Vec<Packet> {
    retreat_with(state, rx, npc_id, &[])
}

/// `retreat`, ticking `others` alongside the mob.
fn retreat_with(
    state: &mut ShardServerState,
    rx: &mut Rx,
    npc_id: i32,
    others: &[i32],
) -> Vec<Packet> {
    let far = Position {
        x: BASE.x + 4500,
        ..BASE
    };
    move_npc(state, npc_id, far);
    {
        let npc = state.get_npc_mut(npc_id).unwrap();
        npc.target_id = Some(EntityID::Player(PC_ID));
        let half = npc.get_max_hp() / 2;
        npc.take_damage(half, Some(EntityID::Player(PC_ID)));
        assert!(npc.get_hp() < npc.get_max_hp());
    }
    drain(rx);

    let mut pkts = Vec::new();
    let mut retreated = false;
    for _ in 0..(20 * crate::defines::SHARD_TICKS_PER_SECOND) {
        tick(state, npc_id);
        for other in others {
            tick(state, *other);
        }
        pkts.extend(drain(rx));
        let npc = state.get_npc(npc_id).unwrap();
        retreated |= npc.retreating;
        if retreated && !npc.retreating {
            break;
        }
    }
    assert!(retreated, "the mob never retreated");
    pkts
}

#[test]
fn return_home_resyncs_hp_for_watching_and_new_clients() {
    let npc_id = 2_000_000_904;
    let (mut state, mut rx) = fixture(npc_id, ROAMING_MOB, 4500);
    let max_hp = state.get_npc(npc_id).unwrap().get_max_hp();

    let pkts = retreat(&mut state, &mut rx, npc_id);

    let npc = state.get_npc(npc_id).unwrap();
    assert_eq!(npc.get_hp(), max_hp, "the server did not heal the mob");
    assert!(!npc.retreating);
    assert!(npc.target_id.is_none());

    // a client that watched the whole fight is told the new HP
    let heals = return_home_heals(&pkts, npc_id);
    assert_eq!(heals.len(), 1, "expected exactly one return-home heal");
    let (head, result) = heals[0];
    assert_eq!({ head.eST }, SkillType::ReturnHomeHeal as i32);
    assert_eq!({ head.iTargetCnt }, 1);
    assert_eq!({ result.eCT }, CharType::Mob as i32);
    assert_eq!({ result.iID }, npc_id);
    assert_eq!({ result.iHP }, max_hp);

    // the retreat is plain movement, never a respawn
    assert!(only(&pkts, P_FE2CL_NPC_NEW).is_empty());
    assert!(only(&pkts, P_FE2CL_NPC_ENTER).len() <= 1);

    // and one that walks up afterwards gets the same HP in the spawn packet
    let mut late_rx = add_player(&mut state, 2, BASE, true);
    let enters = drain(&mut late_rx);
    let enter = only(&enters, P_FE2CL_NPC_ENTER)
        .into_iter()
        .map(|p| {
            *PacketReader::new(p)
                .get_struct::<sP_FE2CL_NPC_ENTER>()
                .unwrap()
        })
        .find(|e| e.NPCAppearanceData.iNPC_ID == npc_id)
        .expect("the new client was not shown the mob");
    assert_eq!({ enter.NPCAppearanceData.iHP }, max_hp);
}

#[test]
fn mob_fights_again_after_returning_home() {
    let npc_id = 2_000_000_905;
    let (mut state, mut rx) = fixture(npc_id, ROAMING_MOB, 4500);
    retreat(&mut state, &mut rx, npc_id);

    // the player walks right up to it again
    {
        let pc = state.get_player_mut(PC_ID).unwrap();
        pc.set_position(BASE);
    }
    let chunk = ChunkCoords::from_pos_inst(BASE, InstanceID::default());
    state
        .entity_map
        .update(EntityID::Player(PC_ID), Some(chunk), false);
    drain(&mut rx);

    let mut attacks = 0;
    for _ in 0..(5 * crate::defines::SHARD_TICKS_PER_SECOND) {
        tick(&mut state, npc_id);
        let pkts = drain(&mut rx);
        attacks += only(&pkts, P_FE2CL_NPC_ATTACK_PCs).len();
        assert!(only(&pkts, P_FE2CL_NPC_ENTER).is_empty());
    }
    let npc = state.get_npc(npc_id).unwrap();
    assert_eq!(npc.target_id, Some(EntityID::Player(PC_ID)));
    assert!(!npc.retreating);
    assert!(attacks > 0, "the mob never attacked again");
}

#[test]
fn patrol_mob_can_be_hit_again_far_from_its_original_spawn() {
    let npc_id = 2_000_000_920;
    let (mut state, mut rx) = fixture(npc_id, ROAMING_MOB, 4500);
    retreat(&mut state, &mut rx, npc_id);
    // An authored patrol or roaming pack has since moved beyond the original
    // spawn's combat range. A new fight must be anchored at this position.
    let encounter = Position {
        x: BASE.x + 9000,
        ..BASE
    };
    move_npc(&mut state, npc_id, encounter);
    state.get_player_mut(PC_ID).unwrap().set_position(encounter);
    let chunk = ChunkCoords::from_pos_inst(encounter, InstanceID::default());
    state
        .entity_map
        .update(EntityID::Player(PC_ID), Some(chunk), false);
    drain(&mut rx);
    for _ in 0..3 {
        assert_eq!(
            state
                .get_npc_mut(npc_id)
                .unwrap()
                .take_damage(1, Some(EntityID::Player(PC_ID))),
            1
        );
        for _ in 0..crate::defines::SHARD_TICKS_PER_SECOND {
            tick(&mut state, npc_id);
            assert!(
                !state.get_npc(npc_id).unwrap().retreating,
                "new hit triggered another reset"
            );
        }
    }
    assert!(return_home_heals(&drain(&mut rx), npc_id).is_empty());
    // Leaving this encounter's leash still resets it, then a later encounter
    // captures a fresh anchor rather than retaining either previous origin.
    let outside = Position {
        x: encounter.x + 4500,
        ..encounter
    };
    state.get_player_mut(PC_ID).unwrap().set_position(outside);
    let chunk = ChunkCoords::from_pos_inst(outside, InstanceID::default());
    state
        .entity_map
        .update(EntityID::Player(PC_ID), Some(chunk), false);
    for _ in 0..(5 * crate::defines::SHARD_TICKS_PER_SECOND) {
        tick(&mut state, npc_id);
    }
    let heals = return_home_heals(&drain(&mut rx), npc_id);
    assert_eq!(heals.len(), 1);
    let home = Position {
        x: heals[0].0.iValue1,
        y: heals[0].0.iValue2,
        z: heals[0].0.iValue3,
    };
    assert!(home.distance_to(&encounter) < 1000);
    let npc = state.get_npc(npc_id).unwrap();
    assert!(npc.combat_origin.is_none());
    assert!(!npc.retreating);
}

#[test]
fn accepted_trio_and_boss_pack_spawn_all_members_for_a_watcher() {
    tdata_init().unwrap();
    for (group, ty, pos, follower_ty, count) in [
        (
            0,
            174,
            Position {
                x: 536307,
                y: 457315,
                z: -4435,
            },
            174,
            3,
        ),
        (
            27,
            521,
            Position {
                x: 497662,
                y: 513961,
                z: -5096,
            },
            133,
            5,
        ),
    ] {
        let mut state = ShardServerState::default();
        let mut rx = add_player(&mut state, PC_ID, pos, false);
        let npcs = tdata_get().make_group_npcs(&mut state.entity_map, 1, group);
        assert_eq!(npcs.len(), count);
        let leader = npcs.iter().find(|npc| npc.tight_follow.is_none()).unwrap();
        let leader_id = leader.id;
        assert_eq!(leader.ty, ty);
        assert_eq!(leader.get_position(), pos);
        for mut npc in npcs {
            if let Some((id, offset)) = npc.tight_follow {
                assert_eq!(id, EntityID::NPC(leader_id));
                assert_eq!(npc.ty, follower_ty);
                assert_eq!(npc.get_position(), pos + offset);
            }
            let (ai, tick_mode) = make_for_npc(&npc, false);
            assert_eq!(
                ai.as_deref(),
                Some(if npc.id == leader_id {
                    "mob"
                } else {
                    "mob_pack_member"
                })
            );
            npc.ai = ai;
            let chunk = npc.get_chunk_coords();
            let id = state.entity_map.track(Box::new(npc), tick_mode);
            state.entity_map.update(id, Some(chunk), true);
        }
        assert_eq!(only(&drain(&mut rx), P_FE2CL_NPC_ENTER).len(), count);
    }
}

/// Adds a pack member behind `leader_id`, the way tabledata spawns groups.
fn add_follower(state: &mut ShardServerState, leader_id: i32, follower_id: i32) -> Position {
    scripting_get().lock().remove_npc(follower_id);
    let offset = Position { x: 150, y: 0, z: 0 };
    let mut follower = NPC::new(
        follower_id,
        ROAMING_MOB,
        BASE + offset,
        0,
        InstanceID::default(),
    )
    .unwrap();
    follower.tight_follow = Some((EntityID::NPC(leader_id), offset));
    let (ai, tick_mode) = make_for_npc(&follower, false);
    assert_eq!(ai.as_deref(), Some("mob_pack_member"));
    follower.ai = ai;
    let chunk = follower.get_chunk_coords();
    let id = state.entity_map.track(Box::new(follower), tick_mode);
    state.entity_map.update(id, Some(chunk), false);
    offset
}

#[test]
fn pack_followers_walk_with_their_roaming_leader() {
    let leader_id = 2_000_000_908;
    let follower_id = 2_000_000_909;
    let (mut state, mut rx) = fixture(leader_id, ROAMING_MOB, 3000);
    let offset = add_follower(&mut state, leader_id, follower_id);

    let mut follower_moves = 0;
    for _ in 0..(120 * crate::defines::SHARD_TICKS_PER_SECOND) {
        tick(&mut state, leader_id);
        tick(&mut state, follower_id);
        follower_moves += only(&drain(&mut rx), P_FE2CL_NPC_MOVE)
            .into_iter()
            .filter(|p| {
                let movement = PacketReader::new(p).get_struct::<sP_FE2CL_NPC_MOVE>().unwrap();
                if movement.iNPC_ID != follower_id { return false; }
                assert_eq!(movement.iMoveStyle, 0, "peaceful pack followers must walk");
                assert!(movement.iSpeed <= 300);
                true
            })
            .count();
    }
    assert!(
        follower_moves > 0,
        "the follower never walked with its leader"
    );
    // and it keeps its place in the formation
    let leader = state.get_npc(leader_id).unwrap().get_position();
    let follower = state.get_npc(follower_id).unwrap().get_position();
    assert!(follower.distance_to(&(leader + offset)) <= 200,
        "follower {follower:?} lost formation behind leader {leader:?}");
}

#[test]
fn pack_followers_keep_formation_during_a_continuous_walk_in_either_tick_order() {
    for (leader_id, follower_id, leader_first) in [
        (2_000_001_020, 2_000_001_021, true),
        (2_000_001_022, 2_000_001_023, false),
    ] {
        let (mut state, mut rx) = fixture(leader_id, ROAMING_MOB, 3000);
        let offset = add_follower(&mut state, leader_id, follower_id);
        let destination = Position { y: BASE.y + 2000, ..BASE };
        let mut path = Path::new_single(destination, 300);
        path.start();
        let leader = state.get_npc_mut(leader_id).unwrap();
        leader.ai = None; // An uninterrupted authored walk makes lag deterministic.
        leader.path = Some(path);

        for step in 0..(5 * crate::defines::SHARD_TICKS_PER_SECOND) {
            for id in if leader_first { [leader_id, follower_id] } else { [follower_id, leader_id] } {
                tick(&mut state, id);
            }
            let leader = state.get_npc(leader_id).unwrap().get_position();
            let follower = state.get_npc(follower_id).unwrap().get_position();
            assert!(follower.distance_to(&(leader + offset)) <= 200,
                "lost formation at tick {step}, leader_first={leader_first}: leader={leader:?}, follower={follower:?}");
        }
        let packets = drain(&mut rx);
        let follower_moves: Vec<_> = only(&packets, P_FE2CL_NPC_MOVE).into_iter()
            .filter_map(|packet| {
                let movement = *PacketReader::new(packet).get_struct::<sP_FE2CL_NPC_MOVE>().unwrap();
                (movement.iNPC_ID == follower_id).then_some(movement)
            }).collect();
        assert!(!follower_moves.is_empty());
        for movement in follower_moves {
            assert_eq!({ movement.iSpeed }, 300, "keep pace with the walking leader");
            assert_eq!({ movement.iMoveStyle }, 0);
        }

        // Once the leader stops, the follower reaches the exact formation slot;
        // move_towards would stop one collision radius short of it.
        let leader = state.get_npc(leader_id).unwrap().get_position();
        state.get_npc_mut(leader_id).unwrap().path = None;
        for _ in 0..(3 * crate::defines::SHARD_TICKS_PER_SECOND) {
            tick(&mut state, follower_id);
        }
        let follower = state.get_npc(follower_id).unwrap().get_position();
        assert_eq!(follower, leader + offset);
    }
}

#[test]
fn pack_followers_resync_hp_when_the_leader_gets_home() {
    let leader_id = 2_000_000_906;
    let follower_id = 2_000_000_907;
    let (mut state, mut rx) = fixture(leader_id, ROAMING_MOB, 4500);
    let offset = add_follower(&mut state, leader_id, follower_id);

    // the follower got hurt and dragged along behind the leader, but its own
    // target is gone, so only the leader's retreat can bring it home
    let far = Position {
        x: BASE.x + 4500,
        ..BASE
    };
    move_npc(&mut state, follower_id, far + offset);
    {
        let follower = state.get_npc_mut(follower_id).unwrap();
        let half = follower.get_max_hp() / 2;
        follower.take_damage(half, Some(EntityID::Player(PC_ID)));
        follower.target_id = None;
    }

    let mut pkts = retreat_with(&mut state, &mut rx, leader_id, &[follower_id]);
    // the follower notices the leader is home on its next tick
    tick(&mut state, follower_id);
    pkts.extend(drain(&mut rx));

    let follower = state.get_npc(follower_id).unwrap();
    let max_hp = follower.get_max_hp();
    assert_eq!(follower.get_hp(), max_hp);
    assert!(!follower.retreating);
    assert!(follower.target_id.is_none());
    let heals = return_home_heals(&pkts, follower_id);
    assert_eq!(
        heals.len(),
        1,
        "expected one return-home heal for the follower"
    );
    assert_eq!({ heals[0].1.iHP }, max_hp);
}

#[test]
fn mob_acquires_a_stopped_rider_and_keeps_chasing_after_they_move() {
    use std::time::Instant;

    let id = 2_000_000_963;
    let (mut state, _rx) = fixture(id, ROAMING_MOB, 250);
    // Waiting for other tests to release Lua must not consume the 500 ms movement window.
    let mut scripting = scripting_get().lock();
    let player = state.get_player_mut(PC_ID).unwrap();
    player.vehicle_speed = Some(1000);
    player.vehicle_moved_at = Some(Instant::now());
    scripting.tick_npc(id, &mut state);
    assert_eq!(state.get_npc(id).unwrap().target_id, None);

    state.get_player_mut(PC_ID).unwrap().vehicle_moved_at = None;
    for _ in 0..3 {
        scripting.tick_npc(id, &mut state);
        if state.get_npc(id).unwrap().target_id.is_some() {
            break;
        }
    }
    let target = Some(EntityID::Player(PC_ID));
    assert_eq!(state.get_npc(id).unwrap().target_id, target);
    state.get_player_mut(PC_ID).unwrap().vehicle_moved_at = Some(Instant::now());
    scripting.tick_npc(id, &mut state);
    assert_eq!(state.get_npc(id).unwrap().target_id, target);
}

#[test]
fn mob_invisibility_breaks_aggro_and_prevents_attacks_until_disabled() {
    let id = 2_000_000_961;
    let (mut state, mut rx) = fixture(id, ROAMING_MOB, 50);
    let target = EntityID::Player(PC_ID);
    state.get_npc_mut(id).unwrap().acquire_target(target);
    let player = state.get_player_mut(PC_ID).unwrap();
    player.invisible = true;
    let hp = player.get_hp();
    assert!(!player.in_aggro_range(0, 400));
    assert_eq!(player.take_damage(10, Some(EntityID::NPC(id))), 0);
    skills::do_basic_attack(
        EntityID::NPC(id),
        &[target],
        false,
        Default::default(),
        &mut state,
    )
    .unwrap();
    for _ in 0..12 {
        tick(&mut state, id);
    }
    assert_eq!(state.get_npc(id).unwrap().target_id, None);
    assert_eq!(state.get_player(PC_ID).unwrap().get_hp(), hp);
    assert!(only(&drain(&mut rx), P_FE2CL_NPC_ATTACK_PCs).is_empty());
    // The idle mob may roam farther than its sight radius while the player is hidden.
    let position = state.get_npc(id).unwrap().get_position();
    let player = state.get_player_mut(PC_ID).unwrap();
    assert_eq!(player.take_damage(1, None), 1, "environmental damage remains enabled");
    player.set_position(position);
    player.invisible = false;
    for _ in 0..12 {
        tick(&mut state, id);
    }
    assert_eq!(state.get_npc(id).unwrap().target_id, Some(target));
    assert!(state.get_player(PC_ID).unwrap().get_hp() < hp - 1);
}

#[test]
fn mob_invisibility_cancels_windup_and_excludes_bystanders_from_eruption() {
    let id = 2_000_000_962;
    let (mut state, mut rx) = fixture(id, 7, 50);
    let _other = add_player(&mut state, 2, BASE, false);
    state.get_npc_mut(id).unwrap().acquire_target(EntityID::Player(PC_ID));
    let hp = state.get_player(PC_ID).unwrap().get_hp();
    let other_hp = state.get_player(2).unwrap().get_hp();
    crate::corruption::FORCED_ROLL.with(|r| r.set(Some(0)));
    assert!(crate::eruption::try_begin(id, &mut state).unwrap());
    state.get_player_mut(PC_ID).unwrap().invisible = true;
    assert!(!crate::eruption::finish(id, &mut state).unwrap());
    assert!(!crate::eruption::try_begin(id, &mut state).unwrap());
    state.get_npc_mut(id).unwrap().acquire_target(EntityID::Player(2));
    assert!(crate::eruption::try_begin(id, &mut state).unwrap());
    assert!(crate::eruption::finish(id, &mut state).unwrap());
    crate::corruption::FORCED_ROLL.with(|r| r.set(None));
    assert_eq!(state.get_player(PC_ID).unwrap().get_hp(), hp);
    assert!(state.get_player(2).unwrap().get_hp() < other_hp);
    let packets = drain(&mut rx);
    assert_eq!(only(&packets, P_FE2CL_NPC_SKILL_CANCEL).len(), 1);
    let hits = only(&packets, P_FE2CL_NPC_SKILL_HIT);
    assert_eq!(hits.len(), 1);
    let header = hits[0].get::<sP_FE2CL_NPC_SKILL_HIT>().unwrap();
    assert_eq!({ header.iTargetCnt }, 1);
}

#[test]
fn each_active_mob_skill_sends_one_result_with_the_expected_wire_size() {
    // One published NPC per distinct ActiveSkill1. Sizes exclude the packet ID and header.
    for (npc_type, skill_id, trailer) in [
        (2470, 110, 16),
        (2468, 111, 20),
        (3377, 112, 32),
        (3415, 114, 32),
        (3176, 116, 32),
        (3373, 117, 40),
        (3390, 140, 36),
        (3376, 170, 16),
    ] {
        let id = 83_000 + npc_type;
        let (mut state, mut rx) = fixture(id, npc_type, 100);
        state.get_npc_mut(id).unwrap().target_id = Some(EntityID::Player(PC_ID));
        drain(&mut rx);
        crate::corruption::FORCED_ROLL.with(|r| r.set(Some(0)));
        state.get_player_mut(PC_ID).unwrap().invisible = true;
        try_active_skill(id, &mut state).unwrap();
        assert!(drain(&mut rx).is_empty(), "hidden target, skill {skill_id}");
        state.get_player_mut(PC_ID).unwrap().invisible = false;
        let cast = try_active_skill(id, &mut state);
        crate::corruption::FORCED_ROLL.with(|r| r.set(None));
        assert!(cast.unwrap(), "NPC {npc_type}, skill {skill_id}");
        let packets = drain(&mut rx);
        let hits = only(&packets, P_FE2CL_NPC_SKILL_HIT);
        assert_eq!(hits.len(), 1, "skill {skill_id}");
        let head = *hits[0].get::<sP_FE2CL_NPC_SKILL_HIT>().unwrap();
        assert_eq!({ head.iNPC_ID }, id);
        assert_eq!({ head.iSkillID }, skill_id);
        assert_eq!(
            { head.eST },
            tdata_get().get_skill(skill_id).unwrap().skill_type as i32
        );
        assert_eq!({ head.iTargetCnt }, 1, "skill {skill_id}");
        assert_eq!(
            hits[0].read_bytes().len(),
            4 + 28 + trailer,
            "skill {skill_id}"
        );
    }
}
