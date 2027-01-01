use super::*;
use crate::{
    chunk::{EntityMap, CHUNK_SIZE},
    net::{ClientMessage, ClientMetadata},
    tabledata::tdata_init,
};
use std::collections::HashMap;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

fn place_player(
    state: &mut ShardServerState,
    id: i32,
    pos: Position,
) -> (FFClient, UnboundedReceiver<ClientMessage>) {
    let (tx, rx) = unbounded_channel();
    let client = FFClient::new(
        tx,
        ClientMetadata::new(
            ([127, 0, 0, 1], 39000 + id as u16).into(),
            Some(ClientType::GameClient {
                account_id: id.into(),
                serial_key: id.into(),
                pc_id: Some(id),
            }),
        ),
    );
    let mut player = Player::new(id.into(), 0);
    player.set_player_id(id);
    player.set_client(client.clone());
    player.set_position(pos);
    player.set_rotation(90);
    let chunk = player.get_chunk_coords();
    let eid = state.entity_map.track(Box::new(player), TickMode::Always);
    state.entity_map.update(eid, Some(chunk), true);
    (client, rx)
}

fn packets(rx: &mut UnboundedReceiver<ClientMessage>) -> Vec<Packet> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|msg| match msg {
            ClientMessage::SendPacket(p) => Some(p),
            _ => None,
        })
        .collect()
}

#[test]
fn peer_pose_reaches_nearby_and_late_observers_and_rejects_bad_values() {
    tdata_init().unwrap();
    let mut state = ShardServerState::default();
    let pos = Position::new(200_000, 200_000, -5056);
    let (owner, mut rx) = place_player(&mut state, 1, pos);
    let (_, mut peer) = place_player(&mut state, 2, pos);
    packets(&mut rx);
    packets(&mut peer);
    let pose = PlayerPose { nano_percent: 67, flags: 3, pitch: -18, yaw: 79 };
    let send = |state: &mut ShardServerState, data| {
        player_pose(Packet::new(P_CL2FE_PLAYER_POSE, &data).unwrap(), &owner, state)
    };
    send(&mut state, pose).unwrap();
    let verify = |list: Vec<Packet>| {
        let frame = list.iter().find(|f| f.id() == P_FE2CL_PLAYER_POSE).unwrap();
        assert_eq!(&frame.read_bytes()[4..], &[1, 0, 0, 0, 67, 3, 238, 79]);
    };
    verify(packets(&mut peer));
    send(&mut state, pose).unwrap();
    for bad in [PlayerPose { nano_percent: 49, ..pose }, PlayerPose { pitch: 31, ..pose },
        PlayerPose { flags: 0, ..pose }, PlayerPose { yaw: -85, ..pose }] {
        assert!(send(&mut state, bad).is_err());
    }
    assert!(packets(&mut peer).is_empty());
    let (_, mut late) = place_player(&mut state, 3, pos);
    verify(packets(&mut late));
}

#[test]
fn overworld_edge_keeps_last_position_and_corrects_only_the_sender() {
    use crate::chunk::MAP_SIZE;

    tdata_init().unwrap();
    let mut state = ShardServerState::default();
    state.entity_map = EntityMap::default();
    let start = Position::new(627890, 12, -8323);
    let (owner, mut rx) = place_player(&mut state, 1, start);
    let (peer, mut peer_rx) = place_player(&mut state, 2, start);
    let connections = HashMap::from([(1, owner), (2, peer)]);
    let sender = ClientMap::new(1, &connections);
    packets(&mut rx);
    packets(&mut peer_rx);
    let original = state.entity_map.get_entity_chunk(EntityID::Player(1));
    for (x, y) in [
        (627890, -1606),
        (-1, 0),
        (MAP_SIZE, 1),
        (1, MAP_SIZE),
        (i32::MIN, i32::MAX),
    ] {
        let movement = sP_CL2FE_REQ_PC_MOVE {
            iX: x, iY: y, iZ: -8323, iAngle: 45,
            ..Default::default()
        };
        pc_move(
            Packet::new(P_CL2FE_REQ_PC_MOVE, &movement).unwrap(),
            &sender,
            &mut state,
            SystemTime::now(),
        ).unwrap();
        let replies = packets(&mut rx);
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].id(), P_FE2CL_REP_PC_GOTO_SUCC);
        let correction = replies[0].get::<sP_FE2CL_REP_PC_GOTO_SUCC>().unwrap();
        assert_eq!(Position::new(correction.iX, correction.iY, correction.iZ), start);
        let player = state.get_player(1).unwrap();
        assert_eq!((player.get_position(), player.get_rotation()), (start, 90));
        assert_eq!(state.entity_map.get_entity_chunk(EntityID::Player(1)), original);
        assert!(packets(&mut peer_rx).is_empty());
    }
    let stop = sP_CL2FE_REQ_PC_STOP { iX: start.x, iY: 0, iZ: -8500, iCliTime: 1 };
    pc_stop(
        Packet::new(P_CL2FE_REQ_PC_STOP, &stop).unwrap(),
        &sender,
        &mut state,
        SystemTime::now(),
    ).unwrap();
    assert_eq!(state.get_player(1).unwrap().get_position(), Position::new(start.x, 0, -8500));
    assert!(packets(&mut rx).is_empty());
    assert_eq!(packets(&mut peer_rx)[0].id(), P_FE2CL_PC_STOP);
}

#[test]
fn mounting_recalls_the_active_nano_only_after_vehicle_validation() {
    use crate::item::Item;

    let buff = tdata_init().unwrap().get_skill(4).unwrap().get_buff_id().unwrap();
    let mut state = ShardServerState::default();
    state.entity_map = EntityMap::default();
    let pos = Position::new(32 * CHUNK_SIZE as i32, 32 * CHUNK_SIZE as i32, 0);
    let (owner, mut rx) = place_player(&mut state, 1, pos);
    let (peer, mut peer_rx) = place_player(&mut state, 2, pos);
    let connections = HashMap::from([(1, owner), (2, peer)]);
    let sender = ClientMap::new(1, &connections);
    let player = state.get_player_mut(1).unwrap();
    player.unlock_nano(42).unwrap();
    player.tune_nano(42, Some(4)).unwrap();
    player.change_nano(0, Some(42)).unwrap();
    assert!(player.activate_nano(0).unwrap());
    packets(&mut rx);
    packets(&mut peer_rx);

    assert!(pc_vehicle_on(&sender, &mut state).is_err());
    let player = state.get_player_mut(1).unwrap();
    assert_eq!(player.get_active_nano_slot(), Some(0));
    assert!(player.has_buff(buff, Some(BuffType::Nano)));
    assert_eq!(packets(&mut rx)[0].id(), P_FE2CL_PC_VEHICLE_ON_FAIL);
    assert!(packets(&mut peer_rx).is_empty());

    player
        .set_item(
            ItemLocation::Equip,
            EQUIP_SLOT_VEHICLE as usize,
            Some(Item::new(ItemType::Vehicle, ID_KND_HOVERBOARD)),
        )
        .unwrap();
    pc_vehicle_on(&sender, &mut state).unwrap();
    let player = state.get_player(1).unwrap();
    assert!(player.vehicle_speed.is_some());
    assert_eq!(player.vehicle_ready_at, None);
    assert_eq!(player.get_active_nano_slot(), None);
    assert_eq!(player.get_equipped_nano_id(0), Some(42));
    assert!(!player.has_buff(buff, Some(BuffType::Nano)));
    let owner = packets(&mut rx);
    assert_eq!(owner[0].id(), P_FE2CL_REP_NANO_ACTIVE_SUCC);
    let ack = owner[0].get::<sP_FE2CL_REP_NANO_ACTIVE_SUCC>().unwrap();
    assert_eq!({ ack.iActiveNanoSlotNum }, NANO_SLOT_NONE);
    assert_eq!(owner.last().unwrap().id(), P_FE2CL_PC_VEHICLE_ON_SUCC);
    let observed = packets(&mut peer_rx);
    assert_eq!(
        observed.iter().map(Packet::id).collect::<Vec<_>>(),
        [P_FE2CL_NANO_ACTIVE, P_FE2CL_PC_STATE_CHANGE]
    );
    let recall = observed[0].get::<sP_FE2CL_NANO_ACTIVE>().unwrap();
    assert_eq!({ recall.Nano.iID }, 0);
    assert_eq!({ recall.iConditionBitFlag }, player.get_condition_bit_flag());

    // Dismounting is immediate. A rejected remount must neither reset the
    // deadline nor recall a new companion or publish a state change.
    let started = Instant::now();
    pc_vehicle_off(&sender, &mut state).unwrap();
    let ready = state.get_player(1).unwrap().vehicle_ready_at.unwrap();
    assert!(ready >= started + Duration::from_secs(5));
    assert!(ready <= Instant::now() + Duration::from_secs(5));
    pc_vehicle_off(&sender, &mut state).unwrap();
    assert_eq!(state.get_player(1).unwrap().vehicle_ready_at, Some(ready));
    assert!(state.get_player_mut(1).unwrap().activate_nano(0).unwrap());
    packets(&mut rx);
    packets(&mut peer_rx);
    assert!(pc_vehicle_on(&sender, &mut state).is_err());
    let player = state.get_player_mut(1).unwrap();
    assert_eq!(player.vehicle_ready_at, Some(ready));
    assert_eq!(player.vehicle_speed, None);
    assert_eq!(player.get_active_nano_slot(), Some(0));
    assert_eq!(packets(&mut rx)[0].id(), P_FE2CL_PC_VEHICLE_ON_FAIL);
    assert!(packets(&mut peer_rx).is_empty());
    player.vehicle_ready_at = Some(Instant::now());
    pc_vehicle_on(&sender, &mut state).unwrap();
    assert!(state.get_player(1).unwrap().vehicle_speed.is_some());
    assert_eq!(state.get_player(1).unwrap().vehicle_ready_at, None);
}

#[test]
fn stationary_vehicle_turn_reaches_nearby_player_and_survives_stop() {
    use crate::item::Item;

    tdata_init().unwrap();
    let mut state = ShardServerState::default();
    state.entity_map = EntityMap::default();
    let pos = Position::new(200_000, 200_000, -5056);
    let (owner, mut rx) = place_player(&mut state, 1, pos);
    let (peer, mut peer_rx) = place_player(&mut state, 2, pos);
    let connections = HashMap::from([(1, owner), (2, peer)]);
    let sender = ClientMap::new(1, &connections);
    state.get_player_mut(1).unwrap()
        .set_item(
            ItemLocation::Equip,
            EQUIP_SLOT_VEHICLE as usize,
            Some(Item::new(ItemType::Vehicle, ID_KND_HOVERBOARD)),
        )
        .unwrap();
    pc_vehicle_on(&sender, &mut state).unwrap();
    packets(&mut rx);
    packets(&mut peer_rx);

    // Both steering inputs and the final neutral MOVE carry heading without travel.
    for (angle, keys) in [(105, 3), (-45, 7), (-50, 0)] {
        let turn = sP_CL2FE_REQ_PC_MOVE {
            iX: pos.x, iY: pos.y, iZ: pos.z, iAngle: angle, cKeyValue: keys,
            ..Default::default()
        };
        pc_move(
            Packet::new(P_CL2FE_REQ_PC_MOVE, &turn).unwrap(),
            &sender, &mut state, SystemTime::now(),
        ).unwrap();
        let observed = packets(&mut peer_rx);
        assert_eq!(observed.iter().map(Packet::id).collect::<Vec<_>>(), [P_FE2CL_PC_MOVE]);
        let movement = observed[0].get::<sP_FE2CL_PC_MOVE>().unwrap();
        assert_eq!((movement.iID, movement.iAngle, movement.cKeyValue), (1, angle, keys));
        assert_eq!(Position::new(movement.iX, movement.iY, movement.iZ), pos);
        assert_eq!((movement.fVX, movement.fVY, movement.fVZ, movement.iSpeed), (0., 0., 0., 0));
        let rider = state.get_player(1).unwrap();
        assert_eq!((rider.get_position(), rider.get_rotation()), (pos, angle.rem_euclid(360)));
        assert!(rider.vehicle_moved_at.is_none());
    }

    let stop = sP_CL2FE_REQ_PC_STOP { iX: pos.x, iY: pos.y, iZ: pos.z, iCliTime: 1 };
    pc_stop(
        Packet::new(P_CL2FE_REQ_PC_STOP, &stop).unwrap(),
        &sender, &mut state, SystemTime::now(),
    ).unwrap();
    let observed = packets(&mut peer_rx);
    assert_eq!(observed.iter().map(Packet::id).collect::<Vec<_>>(), [P_FE2CL_PC_STOP]);
    let stopped = observed[0].get::<sP_FE2CL_PC_STOP>().unwrap();
    assert_eq!((stopped.iID, stopped.iX, stopped.iY, stopped.iZ), (1, pos.x, pos.y, pos.z));
    let rider = state.get_player(1).unwrap();
    assert_eq!((rider.get_position(), rider.get_rotation()), (pos, 310));
    assert!(rider.vehicle_speed.is_some());
    assert!(packets(&mut rx).is_empty());
}

#[test]
fn mob_sight_is_reduced_only_during_actual_vehicle_travel() {
    use crate::item::Item;

    tdata_init().unwrap();
    let mut state = ShardServerState::default();
    state.entity_map = EntityMap::default();
    let start = Position::new(200_000, 200_000, 0);
    let (owner, _rx) = place_player(&mut state, 1, start);
    let connections = HashMap::from([(1, owner)]);
    let sender = ClientMap::new(1, &connections);
    state.get_player_mut(1).unwrap()
        .set_item(
            ItemLocation::Equip,
            EQUIP_SLOT_VEHICLE as usize,
            Some(Item::new(ItemType::Vehicle, ID_KND_HOVERBOARD)),
        )
        .unwrap();
    let drive = |state: &mut ShardServerState, x: i32| {
        let movement = sP_CL2FE_REQ_PC_MOVE {
            iX: x, iY: start.y, iSpeed: 1000, cKeyValue: 0,
            ..Default::default()
        };
        pc_move(
            Packet::new(P_CL2FE_REQ_PC_MOVE, &movement).unwrap(),
            &sender, state, SystemTime::now(),
        ).unwrap();
    };
    let visible = |state: &ShardServerState, distance| {
        state.get_player(1).unwrap().in_aggro_range(distance, 400)
    };

    drive(&mut state, start.x + 10);
    assert!(visible(&state, 400), "on foot");
    pc_vehicle_on(&sender, &mut state).unwrap();
    assert!(visible(&state, 400), "mounted but stationary");
    drive(&mut state, -1);
    assert!(visible(&state, 400), "rejected movement");
    drive(&mut state, start.x + 110);
    assert!(visible(&state, 133));
    assert!(!visible(&state, 134), "coasting without input");
    drive(&mut state, start.x + 110);
    assert!(visible(&state, 400), "no displacement despite reported speed");

    let jump = sP_CL2FE_REQ_PC_JUMP {
        iX: start.x + 110, iY: start.y + 100, iZ: 30,
        ..Default::default()
    };
    pc_jump(
        Packet::new(P_CL2FE_REQ_PC_JUMP, &jump).unwrap(),
        &sender, &mut state, SystemTime::now(),
    ).unwrap();
    assert!(!visible(&state, 134), "jump while riding");
    let stop = sP_CL2FE_REQ_PC_STOP {
        iX: start.x + 110, iY: start.y + 105, ..Default::default()
    };
    pc_stop(
        Packet::new(P_CL2FE_REQ_PC_STOP, &stop).unwrap(),
        &sender, &mut state, SystemTime::now(),
    ).unwrap();
    assert!(visible(&state, 400), "STOP with a final position correction");
    assert!(!visible(&state, 401));

    drive(&mut state, start.x + 210);
    state.get_player_mut(1).unwrap().vehicle_moved_at = Some(Instant::now() - Duration::from_secs(1));
    assert!(visible(&state, 400), "movement stream stalled");
    drive(&mut state, start.x + 310);
    assert!(!visible(&state, 134));
    pc_vehicle_off(&sender, &mut state).unwrap();
    assert!(visible(&state, 400), "dismounted");
    state.get_player_mut(1).unwrap().vehicle_ready_at = None;
    pc_vehicle_on(&sender, &mut state).unwrap();
    assert!(visible(&state, 400), "remount cannot inherit previous motion");
}

#[test]
fn slider_keeps_a_rider_in_view_across_the_whole_circuit() {
    use crate::entity::Slider;

    let path = tdata_init().unwrap().get_slider_path();
    let start = path.get_points()[0].pos;
    let mut state = ShardServerState::default();
    state.entity_map = EntityMap::default();
    let slider = Slider::new(1, start, 0, Some(path), Default::default());
    let chunk = slider.get_chunk_coords();
    let id = state.entity_map.track(Box::new(slider), TickMode::Always);
    state.entity_map.update(id, Some(chunk), true);
    let (client, mut rx) = place_player(&mut state, 1, start);
    let connections = HashMap::from([(1, client)]);
    let sender = ClientMap::new(1, &connections);
    assert_eq!(packets(&mut rx)[0].id(), P_FE2CL_TRANSPORTATION_ENTER);

    let mut previous = start;
    let mut moved = false;
    for _ in 0..20_000 {
        Slider::tick(&mut state, 1);
        let current = state.get_slider(1).unwrap().get_position();
        let movement = sP_CL2FE_REQ_PC_MOVETRANSPORTATION {
            iT_ID: 1,
            iX: previous.x,
            iY: previous.y,
            iZ: previous.z + 100,
            iLcZ: 100,
            ..Default::default()
        };
        pc_movetransportation(
            Packet::new(P_CL2FE_REQ_PC_MOVETRANSPORTATION, &movement).unwrap(),
            &sender,
            &mut state,
            SystemTime::now(),
        )
        .unwrap();
        // Even one tick behind the bus, a rider must never receive EXIT/ENTER.
        let frames = packets(&mut rx);
        assert_eq!(frames.len(), 1, "Slider at {current:?}");
        assert_eq!(frames[0].id(), P_FE2CL_TRANSPORTATION_MOVE);
        if moved && current == start {
            return;
        }
        moved |= current != start;
        previous = current;
    }
    panic!("Slider did not return to the first station");
}

#[test]
fn crossing_visibility_delivers_idle_peer_and_first_jump_in_order() {
    tdata_init().unwrap();
    let mut state = ShardServerState::default();
    state.entity_map = EntityMap::default();
    let width = CHUNK_SIZE as i32;
    let range = config_get().shard.visibility_range.get() as i32;
    let idle = Position::new(32 * width + 100, 32 * width, -7400);
    let boundary = (32 + range + 1) * width;
    let outside = Position::new(boundary + 10, idle.y, idle.z);
    let (stationary, mut observer_rx) = place_player(&mut state, 1, idle);
    let (moving, mut mover_rx) = place_player(&mut state, 2, outside);
    let connections = HashMap::from([(1, stationary), (2, moving)]);
    let sender = ClientMap::new(2, &connections);
    assert!(packets(&mut observer_rx).is_empty());
    assert!(packets(&mut mover_rx).is_empty());

    let jump = sP_CL2FE_REQ_PC_JUMP {
        iCliTime: (1100_u64 << 32) | 1073741824,
        iX: boundary - 10,
        iY: idle.y,
        iZ: idle.z + 75,
        iVX: -500,
        iVY: 0,
        iVZ: 930,
        iAngle: -90,
        cKeyValue: 1,
        iSpeed: 1100,
    };
    pc_jump(
        Packet::new(P_CL2FE_REQ_PC_JUMP, &jump).unwrap(),
        &sender,
        &mut state,
        SystemTime::now(),
    )
    .unwrap();
    let incoming = packets(&mut mover_rx);
    assert_eq!(
        incoming.iter().map(Packet::id).collect::<Vec<_>>(),
        [P_FE2CL_PC_NEW]
    );
    let appearance = incoming[0]
        .get::<sP_FE2CL_PC_NEW>()
        .unwrap()
        .PCAppearanceData;
    assert_eq!(
        (appearance.iID, appearance.iX, appearance.iY, appearance.iZ),
        (1, idle.x, idle.y, idle.z)
    );
    assert_eq!(
        (appearance.iAngle, appearance.iLv, appearance.iHP),
        (90, 1, state.get_player(1).unwrap().get_hp())
    );

    let observed = packets(&mut observer_rx);
    assert_eq!(
        observed.iter().map(Packet::id).collect::<Vec<_>>(),
        [P_FE2CL_PC_NEW, P_FE2CL_PC_JUMP]
    );
    let arrival = observed[0]
        .get::<sP_FE2CL_PC_NEW>()
        .unwrap()
        .PCAppearanceData;
    assert_eq!(
        (arrival.iID, arrival.iX, arrival.iY, arrival.iZ),
        (2, jump.iX, jump.iY, jump.iZ)
    );
    let motion = observed[1].get::<sP_FE2CL_PC_JUMP>().unwrap();
    assert_eq!(
        (motion.iID, motion.iX, motion.iY, motion.iZ),
        (2, jump.iX, jump.iY, jump.iZ)
    );
    assert_eq!(
        (motion.iVX, motion.iVY, motion.iVZ, motion.iAngle),
        (-500, 0, 930, -90)
    );
    assert_eq!(
        (motion.iCliTime, motion.cKeyValue, motion.iSpeed),
        (jump.iCliTime, 1, 1100)
    );

    let walk = sP_CL2FE_REQ_PC_MOVE {
        iX: boundary - 50,
        iY: idle.y,
        iZ: idle.z,
        fVX: -4.0,
        iAngle: -90,
        cKeyValue: 1,
        iSpeed: 400,
        ..Default::default()
    };
    pc_move(
        Packet::new(P_CL2FE_REQ_PC_MOVE, &walk).unwrap(),
        &sender,
        &mut state,
        SystemTime::now(),
    )
    .unwrap();
    assert!(packets(&mut mover_rx).is_empty());
    let observed = packets(&mut observer_rx);
    assert_eq!(
        observed.iter().map(Packet::id).collect::<Vec<_>>(),
        [P_FE2CL_PC_MOVE]
    );
    let motion = observed[0].get::<sP_FE2CL_PC_MOVE>().unwrap();
    assert_eq!(
        (motion.iID, motion.iX, motion.iZ, motion.fVX),
        (2, walk.iX, idle.z, -4.0)
    );

    let stop = |x| {
        Packet::new(
            P_CL2FE_REQ_PC_STOP,
            &sP_CL2FE_REQ_PC_STOP {
                iX: x,
                iY: idle.y,
                iZ: idle.z,
                iCliTime: 0,
            },
        )
        .unwrap()
    };
    pc_stop(stop(outside.x), &sender, &mut state, SystemTime::now()).unwrap();
    let observed = packets(&mut observer_rx);
    assert_eq!(
        observed.iter().map(Packet::id).collect::<Vec<_>>(),
        [P_FE2CL_PC_EXIT]
    );
    assert_eq!(observed[0].get::<sP_FE2CL_PC_EXIT>().unwrap().iID, 2);
    assert!(packets(&mut mover_rx)
        .iter()
        .any(|p| p.id() == P_FE2CL_PC_EXIT));

    pc_stop(stop(idle.x + 10), &sender, &mut state, SystemTime::now()).unwrap();
    let observed = packets(&mut observer_rx);
    assert_eq!(
        observed.iter().map(Packet::id).collect::<Vec<_>>(),
        [P_FE2CL_PC_NEW, P_FE2CL_PC_STOP]
    );
    assert!(packets(&mut mover_rx)
        .iter()
        .any(|p| p.id() == P_FE2CL_PC_NEW));
}
