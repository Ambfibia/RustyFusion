//! Real table rows through the production packet handler, without a database.
use super::combat::nano_skill_use;
use crate::{
    chunk::TickMode,
    entity::{Combatant, Entity, EntityID, Player, NPC},
    net::{
        packet::{Packet, PacketBuilder, PacketID::*, PacketReader, *},
        ClientMap, ClientMessage, ClientMetadata, ClientType, FFClient,
    },
    state::ShardServerState,
    tabledata::tdata_init,
};
use std::collections::HashMap;

type Rx = tokio::sync::mpsc::UnboundedReceiver<ClientMessage>;
fn connected_player(id: i32) -> (Player, FFClient, Rx) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let client = FFClient::new(
        tx,
        ClientMetadata::new(
            "127.0.0.1:39010".parse().unwrap(),
            Some(ClientType::GameClient {
                account_id: id.into(),
                serial_key: 1,
                pc_id: Some(id),
            }),
        ),
    );
    let mut player = Player::new(id.into(), 0);
    player.set_player_id(id);
    player.set_client(client.clone());
    (player, client, rx)
}

fn fixture(nano: i16, skill: i16) -> (ShardServerState, HashMap<usize, FFClient>, Rx) {
    tdata_init().unwrap();
    let (mut player, client, rx) = connected_player(1);
    player.unlock_nano(nano).unwrap();
    player.tune_nano(nano, Some(skill)).unwrap();
    player.change_nano(0, Some(nano)).unwrap();
    player.activate_nano(0).unwrap();
    let mut state = ShardServerState::default();
    state.entity_map = crate::chunk::EntityMap::default();
    for id in 10..13 {
        let npc = NPC::new(id, 59, player.get_position(), 0, player.instance_id).unwrap();
        state.entity_map.track(Box::new(npc), TickMode::Always);
    }
    state.entity_map.track(Box::new(player), TickMode::Always);
    (state, HashMap::from([(1, client)]), rx)
}
fn request(ids: &[i32]) -> Packet {
    let mut b = PacketBuilder::new(P_CL2FE_REQ_NANO_SKILL_USE).with(&sP_CL2FE_REQ_NANO_SKILL_USE {
        iBulletID: -1,
        iArg1: ids.first().copied().unwrap_or(0),
        iArg2: 0,
        iArg3: 0,
        iTargetCnt: ids.len() as i32,
    });
    for id in ids {
        b.push(&Target { id: *id });
    }
    b.build().unwrap()
}
#[repr(C)]
#[derive(Debug, Copy, Clone)]
struct Target {
    id: i32,
}
impl FFPacket for Target {}
fn stamina(state: &ShardServerState) -> i16 {
    state
        .get_player(1)
        .unwrap()
        .get_active_nano()
        .unwrap()
        .get_stamina()
}
fn hp(state: &ShardServerState, id: i32) -> i32 {
    state.get_npc(id).unwrap().get_hp()
}

fn skill_frames(rx: &mut Rx) -> Vec<Packet> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|message| match message {
            ClientMessage::SendPacket(packet)
                if matches!(packet.id(), P_FE2CL_NANO_SKILL_USE | P_FE2CL_NANO_SKILL_USE_SUCC) =>
            {
                Some(packet)
            }
            _ => None,
        })
        .collect()
}

#[test]
fn local_skill_plays_once_for_owner_and_once_for_observer() {
    let (mut state, clients, mut owner) = fixture(7, 19);
    let (peer, _, mut observer) = connected_player(2);
    let chunk = peer.get_chunk_coords();
    state.entity_map.track(Box::new(peer), TickMode::Always);
    for id in [1, 2] {
        state.entity_map.update(EntityID::Player(id), Some(chunk), false);
    }
    nano_skill_use(request(&[10]), &ClientMap::new(1, &clients), &mut state).unwrap();
    let owned = skill_frames(&mut owner);
    let observed = skill_frames(&mut observer);
    assert_eq!((owned.len(), observed.len()), (1, 1));
    assert_eq!(owned[0].id(), P_FE2CL_NANO_SKILL_USE_SUCC);
    assert_eq!(observed[0].id(), P_FE2CL_NANO_SKILL_USE);
    // Both 0104 headers have one alignment byte between iBulletID (i8)
    // and iSkillID (i16). Compare all wire fields and the full damage trailer.
    let owner = &owned[0].read_bytes()[4..];
    let observer = &observed[0].read_bytes()[4..];
    assert_eq!(owner.len(), 36 + 20);
    assert_eq!(&owner[..5], &observer[..5]);
    assert_eq!(&owner[6..], &observer[6..]);
}

#[test]
fn group_recall_moves_members_and_sends_their_trailer_only_to_the_group() {
    use crate::entity::Group;
    let (mut state, clients, mut owner) = fixture(49, 255);
    let gid = uuid::Uuid::new_v4();
    let mut group = Group::new(EntityID::Player(1));
    let caster = state.get_player_mut(1).unwrap();
    let mut point = caster.get_position();
    point.x += 500;
    caster.group_id = Some(gid);
    caster.register_recall_point(45, point);
    let (mut member, _, mut ally_rx) = connected_player(2);
    member.group_id = Some(gid);
    let mut far = point;
    far.x += 100_000;
    member.set_position(far);
    let (mut away, _, mut away_rx) = connected_player(3);
    away.group_id = Some(gid);
    away.instance_id.channel_num += 1;
    away.set_position(far);
    let (mut bystander, _, mut nearby_rx) = connected_player(4);
    bystander.set_position(point);
    for id in [2, 3] {
        group.add_member(EntityID::Player(id)).unwrap();
    }
    for player in [member, away, bystander] {
        let chunk = player.get_chunk_coords();
        let id = state.entity_map.track(Box::new(player), TickMode::Always);
        state.entity_map.update(id, Some(chunk), false);
    }
    state.groups.insert(gid, group);
    nano_skill_use(request(&[]), &ClientMap::new(1, &clients), &mut state).unwrap();
    assert_eq!(stamina(&state), 70);
    assert_eq!(state.get_player(1).unwrap().get_position(), point);
    assert_eq!(state.get_player(2).unwrap().get_position(), point);
    assert_eq!(state.get_player(3).unwrap().get_position(), far);
    assert!(skill_frames(&mut nearby_rx).is_empty());
    assert!(skill_frames(&mut away_rx).is_empty());
    let owned = skill_frames(&mut owner);
    let received = skill_frames(&mut ally_rx);
    assert_eq!((owned.len(), received.len()), (1, 1));
    assert_eq!(received[0].id(), P_FE2CL_NANO_SKILL_USE);
    let mut r = PacketReader::new(&received[0]);
    let header = *r.get_struct::<sP_FE2CL_NANO_SKILL_USE>().unwrap();
    assert_eq!(({ header.iSkillID }, { header.iTargetCnt }), (255, 1));
    let destination = *r.get_struct::<sSkillResult_Move>().unwrap();
    assert_eq!({ destination.iID }, 2);
    assert_eq!(
        ({ destination.iMoveX }, { destination.iMoveY }, { destination.iMoveZ }),
        (point.x, point.y, point.z)
    );
}

#[test]
fn personal_heal_resolves_self_and_local_heal_checks_membership_and_radius() {
    for targets in [vec![], vec![1], vec![2]] {
        let (mut state, clients, _) = fixture(3, 7);
        state.get_player_mut(1).unwrap().set_hp(20);
        let (mut ally, _, _) = connected_player(2);
        ally.set_hp(20);
        state.entity_map.track(Box::new(ally), TickMode::Always);
        nano_skill_use(request(&targets), &ClientMap::new(1, &clients), &mut state).unwrap();
        assert_eq!(state.get_player(1).unwrap().get_hp(), 380);
        assert_eq!(state.get_player(2).unwrap().get_hp(), 20);
        assert_eq!(stamina(&state), 130);
    }
    let (mut state, clients, _) = fixture(4, 12);
    let clients = ClientMap::new(1, &clients);
    state.get_player_mut(1).unwrap().set_hp(20);
    for (id, offset) in [(2, 800), (3, 801), (4, 100)] {
        let (mut ally, _, _) = connected_player(id);
        ally.set_hp(20);
        let mut pos = ally.get_position();
        pos.x += offset;
        ally.set_position(pos);
        if id == 4 {
            ally.instance_id.channel_num += 1;
        }
        state.entity_map.track(Box::new(ally), TickMode::Always);
    }
    assert!(nano_skill_use(request(&[1, 2, 2]), &clients, &mut state).is_err());
    assert!(nano_skill_use(request(&[2]), &clients, &mut state).is_err());
    assert_eq!(stamina(&state), 150);
    nano_skill_use(request(&[1, 2, 3, 4]), &clients, &mut state).unwrap();
    for (id, expected) in [(1, 260), (2, 260), (3, 20), (4, 20)] {
        assert_eq!(state.get_player(id).unwrap().get_hp(), expected);
    }
    assert_eq!(stamina(&state), 122);
}

#[test]
fn nano_damage_and_heal_use_openfusion_double_scaling_before_truncation() {
    let (mut state, clients, _) = fixture(7, 19);
    let player = state.get_player(1).unwrap();
    let mob = NPC::new(13, 2120, player.get_position(), 0, player.instance_id).unwrap();
    assert_eq!(mob.get_hp(), 4075);
    state.entity_map.track(Box::new(mob), TickMode::Always);
    nano_skill_use(request(&[13]), &ClientMap::new(1, &clients), &mut state).unwrap();
    assert_eq!(hp(&state, 13), 4075 - 815);

    let (mut state, clients, _) = fixture(3, 7);
    let player = state.get_player_mut(1).unwrap();
    player.set_level(3).unwrap();
    player.set_hp(50);
    // OpenFusion computes 360 * (1150 / 1000.0) just below 414.
    nano_skill_use(request(&[1]), &ClientMap::new(1, &clients), &mut state).unwrap();
    assert_eq!(state.get_player(1).unwrap().get_hp(), 50 + 413);
}

#[test]
fn cone_and_self_area_use_cast_reach_and_area_radius_respectively() {
    for (nano, skill, limit) in [(11, 33, 1710), (9, 27, 910)] {
        let (mut state, clients, _) = fixture(nano, skill);
        let clients = ClientMap::new(1, &clients);
        let mut edge = state.get_player(1).unwrap().get_position();
        edge.x += limit;
        // A self-area power uses the mob's center. The cone instead measures
        // from the player's midpoint to the nearest point on the mob.
        edge.z -= if skill == 27 { 110 } else { 140 };
        state.get_npc_mut(11).unwrap().set_position(edge);
        assert!(nano_skill_use(request(&[10, 11]), &clients, &mut state).is_err());
        assert_eq!((stamina(&state), hp(&state, 10)), (150, 350));
        assert!(state.get_npc(10).unwrap().get_target().is_none());
        edge.x -= 1;
        state.get_npc_mut(11).unwrap().set_position(edge);
        nano_skill_use(request(&[10, 11]), &clients, &mut state).unwrap();
        for id in [10, 11] {
            assert_eq!(state.get_npc(id).unwrap().get_target(), Some(EntityID::Player(1)));
        }
    }
}

#[test]
fn transport_blocks_nano_activation_and_cast_without_consuming_stamina() {
    use crate::path::Path;
    for skyway in [false, true] {
        let (mut state, clients, _) = fixture(7, 19);
        let client_map = ClientMap::new(1, &clients);
        let player = state.get_player_mut(1).unwrap();
        if skyway {
            player.start_skyway_ride(Path::new_single(player.get_position(), 100), 0, false);
        } else {
            player.vehicle_speed = Some(1000);
        }
        let activate = Packet::new(
            P_CL2FE_REQ_NANO_ACTIVE,
            &sP_CL2FE_REQ_NANO_ACTIVE { iNanoSlotNum: 0, ..Default::default() },
        ).unwrap();
        assert!(super::nano::nano_active(activate, &client_map, &mut state).is_err());
        assert!(nano_skill_use(request(&[10]), &client_map, &mut state).is_err());
        assert_eq!(stamina(&state), 150);
        assert_eq!(hp(&state, 10), 350);
    }
}

#[test]
fn single_and_area_return_authoritative_hp_and_one_cost() {
    for (nano, skill, ids, cost, damage) in [
        (7, 19, vec![10], 26, 200),
        (6, 21, vec![10, 11, 12], 39, 130),
    ] {
        let (mut state, clients, mut rx) = fixture(nano, skill);
        nano_skill_use(request(&ids), &ClientMap::new(1, &clients), &mut state).unwrap();
        assert_eq!(stamina(&state), 150 - cost);
        for id in &ids {
            assert_eq!(hp(&state, *id), 350 - damage);
        }
        let packet = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|m| match m {
                ClientMessage::SendPacket(p) if p.id() == P_FE2CL_NANO_SKILL_USE_SUCC => Some(p),
                _ => None,
            })
            .unwrap();
        let mut r = PacketReader::new(&packet);
        let p = *r.get_struct::<sP_FE2CL_NANO_SKILL_USE_SUCC>().unwrap();
        assert_eq!({ p.iTargetCnt }, ids.len() as i32);
        assert_eq!({ p.iNanoStamina }, 150 - cost);
        for id in ids {
            let result = *r.get_struct::<sSkillResult_Damage>().unwrap();
            assert_eq!(
                ({ result.iID }, { result.iHP }, { result.iDamage }),
                (id, hp(&state, id), damage)
            );
        }
    }
}

#[test]
fn missing_dead_far_and_duplicate_targets_do_not_spend_or_damage() {
    for case in [
        "missing",
        "dead",
        "far",
        "duplicate",
        "empty",
        "friendly",
        "instance",
        "area",
        "too_many",
    ] {
        let (mut state, clients, mut rx) = fixture(6, 21);
        let ids = match case {
            "missing" => vec![99999],
            "dead" => {
                state
                    .get_combatant_mut(EntityID::NPC(10))
                    .unwrap()
                    .take_damage(350, None);
                vec![10]
            }
            "far" => {
                let target = state.get_combatant_mut(EntityID::NPC(10)).unwrap();
                let mut pos = target.get_position();
                pos.x += 100_000;
                target.set_position(pos);
                vec![10]
            }
            "duplicate" => vec![10, 10],
            "friendly" => {
                state.get_npc_mut(10).unwrap().ty = 637;
                vec![10]
            }
            "instance" => {
                state.get_npc_mut(10).unwrap().instance_id.channel_num = 2;
                vec![10]
            }
            "area" => {
                let target = state.get_npc_mut(11).unwrap();
                let mut pos = target.get_position();
                pos.x += 1_000;
                target.set_position(pos);
                vec![10, 11]
            }
            "too_many" => vec![10, 11, 12, 99999],
            _ => vec![],
        };
        let before = hp(&state, 10);
        let _ = nano_skill_use(request(&ids), &ClientMap::new(1, &clients), &mut state);
        assert_eq!(
            stamina(&state),
            150,
            "{case}: rejected requests must not consume stamina"
        );
        assert_eq!(hp(&state, 10), before, "{case}");
        assert!(!std::iter::from_fn(|| rx.try_recv().ok()).any(|m| matches!(m, ClientMessage::SendPacket(p) if p.id() == P_FE2CL_NANO_SKILL_USE_SUCC)), "{case}: no empty success");
    }
}

#[test]
fn repeated_cast_cannot_damage_or_charge_twice() {
    let (mut state, clients, _) = fixture(6, 21);
    let clients = ClientMap::new(1, &clients);
    nano_skill_use(request(&[10]), &clients, &mut state).unwrap();
    let _ = nano_skill_use(request(&[10]), &clients, &mut state);
    assert_eq!(stamina(&state), 111);
    assert_eq!(hp(&state, 10), 220);
}

#[test]
fn switching_nanos_preserves_cooldown_and_expiry_allows_reuse() {
    let (mut state, clients, _) = fixture(6, 21);
    let clients = ClientMap::new(1, &clients);
    nano_skill_use(request(&[10]), &clients, &mut state).unwrap();
    let player = state.get_player_mut(1).unwrap();
    player.unlock_nano(7).unwrap();
    player.tune_nano(7, Some(19)).unwrap();
    player.change_nano(1, Some(7)).unwrap();
    player.activate_nano(1).unwrap();
    nano_skill_use(request(&[11]), &clients, &mut state).unwrap();
    let player = state.get_player_mut(1).unwrap();
    player.activate_nano(0).unwrap();
    assert!(nano_skill_use(request(&[10]), &clients, &mut state).is_err());
    assert_eq!(stamina(&state), 111);
    state
        .get_player_mut(1)
        .unwrap()
        .get_active_nano_mut()
        .unwrap()
        .start_skill_cooldown(std::time::Duration::ZERO);
    nano_skill_use(request(&[10]), &clients, &mut state).unwrap();
    assert_eq!((stamina(&state), hp(&state, 10)), (72, 90));
}

#[test]
fn last_partial_charge_casts_once_and_reports_authoritative_deactivation() {
    for remaining in [0, 1, 25, 26, 27] {
        let (mut state, clients, mut rx) = fixture(7, 19);
        let clients = ClientMap::new(1, &clients);
        state
            .get_player_mut(1)
            .unwrap()
            .get_active_nano_mut()
            .unwrap()
            .set_stamina(remaining);
        let result = nano_skill_use(request(&[10]), &clients, &mut state);
        if remaining == 0 {
            assert!(result.is_err());
            assert_eq!((stamina(&state), hp(&state, 10)), (0, 350));
            continue;
        }
        result.unwrap();
        assert_eq!(hp(&state, 10), 150);
        let player = state.get_player(1).unwrap();
        let after = (remaining - 26).max(0);
        assert_eq!(player.get_active_nano().is_none(), after == 0);
        assert_eq!(player.get_nano(7).unwrap().get_stamina(), after);
        let packet = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|m| match m {
                ClientMessage::SendPacket(p) if p.id() == P_FE2CL_NANO_SKILL_USE_SUCC => Some(p),
                _ => None,
            })
            .unwrap();
        let ack = *PacketReader::new(&packet)
            .get_struct::<sP_FE2CL_NANO_SKILL_USE_SUCC>()
            .unwrap();
        assert_eq!(
            ({ ack.iNanoStamina }, ack.bNanoDeactive != 0),
            (after, after == 0)
        );
        assert!(nano_skill_use(request(&[11]), &clients, &mut state).is_err());
        assert_eq!(hp(&state, 11), 350);
    }
}

#[test]
fn malformed_tail_is_rejected_before_any_mutation() {
    let (mut state, clients, _) = fixture(7, 19);
    let clients = ClientMap::new(1, &clients);
    for count in [-1, 1, 10000] {
        let packet = Packet::new(
            P_CL2FE_REQ_NANO_SKILL_USE,
            &sP_CL2FE_REQ_NANO_SKILL_USE {
                iBulletID: -1,
                iArg1: 10,
                iArg2: 0,
                iArg3: 0,
                iTargetCnt: count,
            },
        )
        .unwrap();
        assert!(nano_skill_use(packet, &clients, &mut state).is_err());
        assert_eq!((stamina(&state), hp(&state, 10)), (150, 350));
    }
}

#[test]
fn target_body_extent_and_area_boundary_match_native_selection() {
    // Mob 59 is radius 60, height 220: native targeting uses extent 110.
    // Skill 21 reaches 1600 + extent, splash reaches 300 + extent.
    let (mut state, clients, _) = fixture(6, 21);
    let clients = ClientMap::new(1, &clients);
    let origin = state.get_player(1).unwrap().get_position();
    let mut focus = origin;
    focus.x += 1709;
    state.get_npc_mut(10).unwrap().set_position(focus);
    let mut edge = focus;
    edge.x += 410;
    state.get_npc_mut(11).unwrap().set_position(edge);
    assert!(nano_skill_use(request(&[10, 11]), &clients, &mut state).is_err());
    assert_eq!((stamina(&state), hp(&state, 10)), (150, 350));
    edge.x -= 1;
    state.get_npc_mut(11).unwrap().set_position(edge);
    nano_skill_use(request(&[10, 11]), &clients, &mut state).unwrap();
    assert_eq!(
        (stamina(&state), hp(&state, 10), hp(&state, 11)),
        (111, 220, 220)
    );
}

#[test]
fn every_published_nano_tune_activates_or_casts_with_its_own_skill() {
    for boosted in [false, true] {
        check_published_nano_tunes(boosted);
    }
}

fn check_published_nano_tunes(boosted: bool) {
    use crate::{
        entity::Group,
        enums::{BuffID, BuffType, SkillType, TargetType},
        tabledata::tdata_get,
    };
    tdata_init().unwrap();
    let data = tdata_get();
    let (mut checked, mut passive) = (0, 0);
    for id in 1..data.get_nano_book_size() as i16 {
        let Ok(stats) = data.get_nano_stats(id) else {
            continue;
        };
        for (tune, skill_id) in stats.tunes.into_iter().zip(stats.skills) {
            let case = format!("Nano {id}, tune {tune}, skill {skill_id}, boosted={boosted}");
            let skill = data.get_skill(skill_id).unwrap();
            assert_eq!(
                data.get_nano_tuning(tune).unwrap().skill_id,
                skill_id,
                "{case}"
            );
            let (mut state, clients, mut rx) = fixture(id, skill_id);
            let player = state.get_player_mut(1).unwrap();
            if boosted {
                player.deactivate_nano();
                player.apply_buff(
                    BuffID::StimPakSlot1,
                    crate::skills::BuffInstance::new(BuffType::CashItem, 1, None, None, None),
                    None,
                );
                player.activate_nano(0).unwrap();
            }
            assert_eq!(player.get_nano_boost(), boosted, "{case}");
            let level = player.get_nano_skill_level();
            assert_eq!(level, if boosted { 3 } else { 0 }, "{case}");
            assert_eq!(
                player.get_active_nano().unwrap().selected_skill,
                Some(skill_id),
                "{case}"
            );
            checked += 1;
            if skill.passive {
                passive += 1;
                if matches!(skill.skill_type, SkillType::Shapeshift | SkillType::WildOdds) {
                    let roll = player.unstable_update().expect(&case);
                    let effective = player.active_nano_skill().expect(&case);
                    let cost = if effective.passive { effective.costs[level] / 5 } else { 0 };
                    assert_eq!(roll.skill, i32::from(player.active_nano_skill_id().unwrap()));
                    if let Some(buff) = effective.get_buff_id().filter(|_| effective.passive) {
                        assert!(player.has_buff(buff, Some(BuffType::Nano)), "{case}");
                    }
                    Player::tick(&mut state, 1, &std::time::SystemTime::now());
                    assert_eq!(stamina(&state), 150 - (1 + cost), "{case}");
                    let player = state.get_player_mut(1).unwrap();
                    player.deactivate_nano();
                    assert!(player.unstable_update().is_none(), "{case}");
                    if let Some(buff) = effective.get_buff_id().filter(|_| effective.passive) {
                        assert!(!player.has_buff(buff, Some(BuffType::Nano)), "{case}");
                    }
                    continue;
                }
                let buff = skill.get_buff_id().expect(&case);
                assert!(player.has_buff(buff, Some(BuffType::Nano)), "{case}");
                if buff == BuffID::UpStealth {
                    assert!(player.in_aggro_range(100, 300), "{case}");
                    assert!(!player.in_aggro_range(101, 300), "{case}");
                }
                Player::tick(&mut state, 1, &std::time::SystemTime::now());
                let value = std::iter::from_fn(|| rx.try_recv().ok())
                    .find_map(|message| {
                        let ClientMessage::SendPacket(packet) = message else { return None; };
                        if packet.id() != P_FE2CL_PC_BUFF_UPDATE {
                            return None;
                        }
                        let p = *packet.get::<sP_FE2CL_PC_BUFF_UPDATE>().unwrap();
                        (p.eCSTB == buff as i32 && p.eTBT == BuffType::Nano as i32)
                            .then_some(p.TimeBuff.iValue)
                    })
                    .expect(&case);
                assert_eq!(value, skill.values_a[level], "{case}");
                let player = state.get_player_mut(1).unwrap();
                assert_eq!(
                    player.get_active_nano().unwrap().get_stamina(),
                    150 - (1 + skill.costs[level] / 5),
                    "{case}"
                );
                player.deactivate_nano();
                assert!(!player.has_buff(buff, Some(BuffType::Nano)), "{case}");
                assert!(player.in_aggro_range(300, 300), "{case}");
                continue;
            }
            let pos = player.get_position();
            player.register_recall_point(1, pos);
            player.set_hp(50);
            if skill.skill_type == SkillType::PhoenixGroup {
                let group_id = uuid::Uuid::new_v4();
                let mut group = Group::new(EntityID::Player(1));
                group.add_member(EntityID::Player(2)).unwrap();
                player.group_id = Some(group_id);
                let mut ally = Player::new(2, 0);
                ally.set_player_id(2);
                ally.group_id = Some(group_id);
                ally.set_hp(0);
                state.entity_map.track(Box::new(ally), TickMode::Always);
                state.groups.insert(group_id, group);
            }
            let targets: &[i32] = match skill.target_type {
                _ if matches!(skill.skill_type, SkillType::Recall | SkillType::RecallGroup) => &[],
                TargetType::HostileNPCs => &[10],
                TargetType::FriendlyPCs => &[1],
                TargetType::CasterPC => &[],
            };
            nano_skill_use(request(targets), &ClientMap::new(1, &clients), &mut state)
                .expect(&case);
            assert_eq!(stamina(&state), 150 - skill.costs[level], "{case}");
            let caster = state.get_player(1).unwrap();
            let mob = state.get_npc(10).unwrap();
            let power = skill.values_a[level];
            match skill.skill_type {
                SkillType::Damage => assert_eq!(mob.get_hp(), 350 - power, "{case}"),
                SkillType::HealHP => assert_eq!(caster.get_hp(), 50 + power, "{case}"),
                SkillType::BloodSucking => {
                    assert_eq!(caster.get_hp(), 50 + power, "{case}");
                    assert_eq!(mob.get_hp(), (350 - 2 * power).max(0), "{case}");
                }
                SkillType::Stun | SkillType::Snare | SkillType::Sleep | SkillType::BoundingBall => {
                    assert!(mob.has_buff(skill.get_buff_id().unwrap(), None), "{case}");
                    assert_eq!(mob.get_hp(), 350, "{case}");
                    assert_eq!(mob.get_target(), Some(EntityID::Player(1)), "{case}");
                }
                SkillType::Recall | SkillType::RecallGroup | SkillType::RetroRocketSelf
                | SkillType::Dash | SkillType::PhoenixGroup => {}
                unexpected => panic!("Unverified active power {unexpected:?}: {case}"),
            }
            if skill.skill_type == SkillType::PhoenixGroup {
                assert!(
                    state
                        .get_player(2)
                        .unwrap()
                        .has_buff(BuffID::Phoenix, Some(BuffType::GroupNano)),
                    "{case}"
                );
            }
            if !matches!(
                skill.skill_type,
                SkillType::Recall
                    | SkillType::RecallGroup
                    | SkillType::RetroRocketSelf
                    | SkillType::Dash
            ) {
                let reply = std::iter::from_fn(|| rx.try_recv().ok())
                    .find_map(|message| match message {
                        ClientMessage::SendPacket(p) if p.id() == P_FE2CL_NANO_SKILL_USE_SUCC => {
                            Some(p)
                        }
                        _ => None,
                    })
                    .expect(&case);
                let mut reader = PacketReader::new(&reply);
                let result = *reader.get_struct::<sP_FE2CL_NANO_SKILL_USE_SUCC>().unwrap();
                assert_eq!({ result.iNanoID }, id, "{case}");
                assert_eq!({ result.eST }, skill.skill_type as i32, "{case}");
                assert_eq!({ result.iNanoStamina }, stamina(&state), "{case}");
                assert_eq!({ result.iSkillID }, skill_id, "{case}");
                assert_eq!({ result.iTargetCnt }, 1, "{case}");
                if matches!(skill.skill_type, SkillType::Stun | SkillType::Snare | SkillType::Sleep) {
                    let status = *reader.get_struct::<sSkillResult_Damage_N_Debuff>().unwrap();
                    assert_eq!({ status.iDamage }, skill.durations[level].unwrap().as_secs() as i32, "{case}");
                    assert_eq!({ status.iConditionBitFlag }, mob.get_condition_bit_flag(), "{case}");
                }
            }
        }
    }
    assert_eq!(checked, 207);
    assert_eq!(passive, 91);
}

#[test]
fn skyfall_uses_a_checked_landing_with_150_metres_of_clearance() {
    let (mut state, clients, _) = fixture(69, 288);
    let sender = ClientMap::new(1, &clients);
    for map in [0, 75] {
        let player = state.get_player_mut(1).unwrap();
        let instance = crate::chunk::InstanceID {
            channel_num: 1, map_num: map, instance_num: (map != 0).then_some(100),
        };
        player.set_instance_id(instance);
        let nano = player.get_active_nano_mut().unwrap();
        nano.set_stamina(150);
        nano.start_skill_cooldown(std::time::Duration::ZERO);
        nano_skill_use(request(&[]), &sender, &mut state).unwrap();
        let player = state.get_player(1).unwrap();
        assert_eq!(player.instance_id, instance);
        let mut floor = player.get_position();
        floor.z -= 15_000;
        assert!(crate::tabledata::tdata_get().landing_samples(map).contains(&floor));
        assert_eq!(stamina(&state), 70);
        assert!(nano_skill_use(request(&[]), &sender, &mut state).is_err());
        assert_eq!(stamina(&state), 70);
    }
}

#[test]
fn unstable_nano_owner_and_peer_receive_distinct_wire_identities() {
    use std::time::{Duration, Instant};
    use crate::tabledata::tdata_get;

    fn packets(rx: &mut Rx) -> Vec<Packet> {
        std::iter::from_fn(|| rx.try_recv().ok()).filter_map(|msg| match msg {
            ClientMessage::SendPacket(p) => Some(p),
            _ => None,
        }).collect()
    }

    for power in [289, 290] {
        let (mut state, clients, mut owner) = fixture(69, power);
        state.get_player_mut(1).unwrap().deactivate_nano();
        let (peer, _, mut observer) = connected_player(2);
        let chunk = peer.get_chunk_coords();
        state.entity_map.track(Box::new(peer), TickMode::Always);
        for id in [1, 2] {
            state.entity_map.update(EntityID::Player(id), Some(chunk), false);
        }
        packets(&mut owner);
        packets(&mut observer);
        let sender = ClientMap::new(1, &clients);
        let req = Packet::new(P_CL2FE_REQ_NANO_ACTIVE, &sP_CL2FE_REQ_NANO_ACTIVE {
            iNanoSlotNum: 0, ..Default::default()
        }).unwrap();
        super::nano::nano_active(req, &sender, &mut state).unwrap();
        let now = Instant::now();
        let frames = packets(&mut owner);
        assert_eq!(frames[0].id(), P_FE2CL_REP_NANO_ACTIVE_SUCC);
        assert_eq!(frames[1].id(), P_FE2CL_UNSTABLE_NANO);
        let roll = *frames[1].get::<UnstableNanoUpdate>().unwrap();
        let payload = [roll.form, roll.skill, roll.style, roll.player_hp, roll.player_damage,
            roll.enemy_hp, roll.enemy_damage].into_iter().flat_map(i32::to_le_bytes).collect::<Vec<_>>();
        assert_eq!(&frames[1].read_bytes()[4..], payload);
        let player = state.get_player(1).unwrap();
        assert_eq!(roll.style, Combatant::get_style(player).unwrap() as i32);
        let owned = player.nano_data.as_full_book(70)[69];
        assert_eq!((owned.iID, owned.iSkillID), (69, power));
        assert_eq!(player.nano_data.as_carried()[0].iSkillID, power);
        let seen = packets(&mut observer);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].id(), P_FE2CL_NANO_ACTIVE);
        let visible = seen[0].get::<sP_FE2CL_NANO_ACTIVE>().unwrap().Nano;
        assert_eq!((visible.iID, visible.iSkillID), (roll.form as i16, roll.skill as i16));
        assert_eq!(visible.iStamina >> 8, roll.style as i16 + 1);
        let stats = [roll.player_hp, roll.player_damage, roll.enemy_hp, roll.enemy_damage];
        if power == 289 {
            assert!((1..=68).contains(&roll.form));
            let source = tdata_get().get_nano_stats(visible.iID).unwrap();
            assert!(source.skills.contains(&{visible.iSkillID}));
            assert_eq!(stats, [100; 4]);
        } else {
            assert_eq!((roll.form, roll.skill), (69, 290));
            assert!(stats.iter().all(|percent| (10..=200).contains(percent)));
        }
        Player::tick_unstable(&mut state, 1, now + Duration::from_secs(9));
        assert!(packets(&mut owner).is_empty());
        Player::tick_unstable(&mut state, 1, now + Duration::from_secs(10));
        let changed = packets(&mut owner);
        assert_eq!(changed[0].id(), P_FE2CL_UNSTABLE_NANO);
        assert_eq!(packets(&mut observer).len(), usize::from(power == 289));
        let player = state.get_player_mut(1).unwrap();
        player.change_nano(0, None).unwrap();
        assert!(player.unstable_update().is_none());
        Player::tick_unstable(&mut state, 1, now + Duration::from_secs(20));
        assert!(packets(&mut owner).is_empty());
    }
}

#[test]
fn self_area_powers_reach_all_four_targets_and_charge_once() {
    for (nano, skill, buff) in [
        (9, 27, crate::enums::BuffID::DnMoveSpeed),
        (11, 32, crate::enums::BuffID::Sleep),
    ] {
        let (mut state, clients, _) = fixture(nano, skill);
        let player = state.get_player(1).unwrap();
        let extra = NPC::new(13, 59, player.get_position(), 0, player.instance_id).unwrap();
        state.entity_map.track(Box::new(extra), TickMode::Always);
        let clients = ClientMap::new(1, &clients);
        let targets = [10, 11, 12, 13];
        assert!(nano_skill_use(request(&[10, 11, 12, 13, 14]), &clients, &mut state).is_err());
        assert_eq!(stamina(&state), 150);
        nano_skill_use(request(&targets), &clients, &mut state).unwrap();
        for target in targets {
            assert!(state.get_npc(target).unwrap().has_buff(buff, None));
        }
        assert_eq!(
            stamina(&state),
            150 - crate::tabledata::tdata_get()
                .get_skill(skill)
                .unwrap()
                .costs[0]
        );
    }

    let (mut state, clients, _) = fixture(4, 12);
    state.get_player_mut(1).unwrap().set_hp(20);
    for id in 2..=4 {
        let mut ally = Player::new(id as i64, 0);
        ally.set_player_id(id);
        ally.set_hp(20);
        state.entity_map.track(Box::new(ally), TickMode::Always);
    }
    nano_skill_use(
        request(&[1, 2, 3, 4]),
        &ClientMap::new(1, &clients),
        &mut state,
    )
    .unwrap();
    for id in 1..=4 {
        assert!(state.get_player(id).unwrap().get_hp() > 20);
    }
    assert_eq!(stamina(&state), 150 - 28);
}

#[test]
fn exhausted_movement_and_recall_powers_send_carried_state_without_empty_skill_trailers() {
    for (id, skill, targets) in [
        (2, 5, vec![1]),
        (12, 36, vec![1]),
        (9, 25, vec![]),
        (49, 255, vec![]),
    ] {
        let (mut state, clients, mut rx) = fixture(id, skill);
        let player = state.get_player_mut(1).unwrap();
        player.register_recall_point(1, player.get_position());
        player.get_active_nano_mut().unwrap().set_stamina(1);
        nano_skill_use(request(&targets), &ClientMap::new(1, &clients), &mut state).unwrap();
        assert!(state.get_player(1).unwrap().get_active_nano().is_none());
        let mut tick_seen = false;
        while let Ok(ClientMessage::SendPacket(packet)) = rx.try_recv() {
            assert_ne!(packet.id(), P_FE2CL_NANO_SKILL_USE_SUCC);
            if packet.id() != P_FE2CL_REP_PC_TICK {
                continue;
            }
            let tick = *PacketReader::new(&packet)
                .get_struct::<sP_FE2CL_REP_PC_TICK>()
                .unwrap();
            let active = tick.aNano[0];
            assert_eq!(({ active.iID }, { active.iStamina }), (id, 0));
            tick_seen = true;
        }
        assert!(tick_seen, "skill {skill}");
    }
}

#[test]
fn every_effect_egg_acknowledges_pickup_and_applies_its_own_timed_or_direct_result() {
    use crate::{
        entity::Egg,
        enums::{BuffID, BuffType},
        tabledata::tdata_get,
    };
    use std::time::SystemTime;

    let (mut checked, mut powers) = (0, 0);
    tdata_init().unwrap();
    let data = tdata_get();
    for ty in 1..=140 {
        let Ok(stats) = data.get_egg_stats(ty) else {
            continue;
        };
        checked += 1;
        let Some(skill_id) = stats.effect_id else {
            continue;
        };
        powers += 1;
        let skill = data.get_skill(skill_id as i16).unwrap();
        let (mut state, clients, mut rx) = fixture(7, 19);
        let player = state.get_player_mut(1).unwrap();
        let max_hp = player.get_max_hp();
        let start_hp = if skill.get_buff_id() == Some(BuffID::Heal) {
            max_hp / 2
        } else {
            max_hp
        };
        player.set_hp(start_hp);
        player.in_combat = true;
        let chunk = player.get_chunk_coords();
        let egg = Egg::new(400, ty, player.get_position(), player.instance_id, false);
        state
            .entity_map
            .update(EntityID::Player(1), Some(chunk), false);
        let eid = state.entity_map.track(Box::new(egg), TickMode::Never);
        state.entity_map.update(eid, Some(chunk), false);
        let request = Packet::new(
            P_CL2FE_REQ_SHINY_PICKUP,
            &sP_CL2FE_REQ_SHINY_PICKUP { iShinyID: 400 },
        )
        .unwrap();
        super::egg::shiny_pickup(request, &ClientMap::new(1, &clients), &mut state).unwrap();
        assert!(!state.get_egg(400).unwrap().is_live());
        state.tick_entities(SystemTime::now());
        let player = state.get_player(1).unwrap();
        let buff = skill.get_buff_id();
        if let Some(id) = buff {
            assert!(player.has_buff(id, Some(BuffType::Shiny)), "egg {ty}");
            assert_ne!(player.get_condition_bit_flag() & (1 << (id as i32 - 1)), 0);
        }
        let change = max_hp * skill.values_a[0] / 1000;
        let expected = match buff {
            Some(BuffID::Heal) => start_hp + change,
            None => start_hp - change,
            _ => start_hp,
        };
        assert_eq!(player.get_hp(), expected, "egg {ty}");
        let (mut ack, mut hit, mut update, mut heal) = (false, false, false, false);
        while let Ok(ClientMessage::SendPacket(packet)) = rx.try_recv() {
            let mut r = PacketReader::new(&packet);
            match packet.id() {
                P_FE2CL_REP_SHINY_PICKUP_SUCC => {
                    let p = *r.get_struct::<sP_FE2CL_REP_SHINY_PICKUP_SUCC>().unwrap();
                    assert_eq!(
                        ({ p.iSkillID }, { p.eCSTB }),
                        (skill_id as i16, buff.map_or(0, |id| id as i32))
                    );
                    ack = true;
                }
                P_FE2CL_NPC_SKILL_HIT => {
                    let p = *r.get_struct::<sP_FE2CL_NPC_SKILL_HIT>().unwrap();
                    assert_eq!(
                        ({ p.iSkillID }, { p.eST }),
                        (skill_id as i16, skill.skill_type as i32)
                    );
                    assert_eq!(
                        packet.read_bytes().len(),
                        4 + 28 + if buff.is_some() { 16 } else { 20 }
                    );
                    hit = true;
                }
                P_FE2CL_PC_BUFF_UPDATE => {
                    let p = *r.get_struct::<sP_FE2CL_PC_BUFF_UPDATE>().unwrap();
                    assert_eq!(
                        ({ p.eCSTB }, { p.eTBT }),
                        (buff.unwrap() as i32, BuffType::Shiny as i32)
                    );
                    let timer = p.TimeBuff;
                    assert_eq!({ timer.iValue }, skill.values_a[0]);
                    assert_eq!(
                        { timer.iTimeDuration },
                        stats.effect_duration.as_millis() as u64
                    );
                    update = true;
                }
                P_FE2CL_CHAR_TIME_BUFF_TIME_TICK => {
                    let header = *r.get_struct::<sP_FE2CL_CHAR_TIME_BUFF_TIME_TICK>().unwrap();
                    let result = *r.get_struct::<sSkillResult_Heal_HP>().unwrap();
                    assert_eq!({ header.iTB_ID }, BuffID::Heal as i16);
                    assert_eq!(({ result.iHealHP }, { result.iHP }), (change, expected));
                    heal = true;
                }
                _ => {}
            }
        }
        assert!(ack && hit, "egg {ty}");
        assert_eq!(update, buff.is_some(), "egg {ty}");
        assert_eq!(heal, buff == Some(BuffID::Heal), "egg {ty}");
    }
    assert_eq!((checked, powers), (47, 9));
}
