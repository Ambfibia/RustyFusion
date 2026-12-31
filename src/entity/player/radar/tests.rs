use super::*;
use crate::{
    chunk::TickMode,
    entity::Group,
    net::{ClientMessage, ClientMetadata},
    tabledata::tdata_init,
};

type Receiver = tokio::sync::mpsc::UnboundedReceiver<ClientMessage>;
const ORIGIN: Position = Position {
    x: 204_700,
    y: 200_000,
    z: -100,
};

fn add_player(state: &mut ShardServerState, id: i32) -> Receiver {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut pc = Player::new(id.into(), 0);
    pc.set_player_id(id);
    pc.set_client(FFClient::new(
        tx,
        ClientMetadata::new("127.0.0.1:0".parse().unwrap(), None),
    ));
    pc.set_position(ORIGIN);
    let chunk = pc.get_chunk_coords();
    let eid = state.entity_map.track(Box::new(pc), TickMode::Always);
    state.entity_map.update(eid, Some(chunk), false);
    rx
}

fn add_mob(state: &mut ShardServerState, id: i32, pos: Position, instance: InstanceID) {
    let npc = NPC::new(id, 249, pos, 0, instance).unwrap();
    let chunk = npc.get_chunk_coords();
    let eid = state.entity_map.track(Box::new(npc), TickMode::WhenLoaded);
    state.entity_map.update(eid, Some(chunk), false);
}

fn enable(state: &mut ShardServerState) {
    let buff = BuffInstance::new(BuffType::Nano, 1, None, None, None);
    state
        .get_player_mut(1)
        .unwrap()
        .apply_buff(BuffID::MiniMapEnemy, buff, None);
}

fn fixture(count: i32) -> (ShardServerState, Receiver) {
    tdata_init().unwrap();
    let mut state = ShardServerState {
        entity_map: EntityMap::default(),
        ..ShardServerState::default()
    };
    let rx = add_player(&mut state, 1);
    enable(&mut state);
    for id in 1..=count {
        add_mob(&mut state, id, ORIGIN, InstanceID::default());
    }
    (state, rx)
}

fn markers(rx: &mut Receiver) -> Vec<[i32; 4]> {
    let mut result = Vec::new();
    while let Ok(message) = rx.try_recv() {
        if let ClientMessage::SendPacket(packet) = message {
            if packet.id() != P_FE2CL_RADAR_TARGET {
                continue;
            }
            assert_eq!(packet.read_bytes().len(), 20);
            assert_eq!(&packet.read_bytes()[..4], &0x31000153u32.to_le_bytes());
            result.push(std::array::from_fn(|i| {
                let offset = 4 + 4 * i;
                i32::from_le_bytes(packet.read_bytes()[offset..offset + 4].try_into().unwrap())
            }));
        }
    }
    result
}

#[test]
fn exact_radius_population_visibility_and_private_updates() {
    let (mut state, mut rx) = fixture(10);
    let mut observer = add_player(&mut state, 2);
    let now = Instant::now();
    let instance = InstanceID::default();
    let edge = Position {
        x: ORIGIN.x + 10_000,
        ..ORIGIN
    };
    add_mob(
        &mut state,
        11,
        Position {
            z: ORIGIN.z + 1,
            ..edge
        },
        instance,
    );
    add_mob(
        &mut state,
        12,
        ORIGIN,
        InstanceID {
            channel_num: 2,
            ..instance
        },
    );
    add_mob(&mut state, 13, ORIGIN, instance);
    state.get_npc_mut(13).unwrap().hidden = true;
    add_mob(&mut state, 14, ORIGIN, instance);
    state.get_npc_mut(14).unwrap().take_damage(i32::MAX, None);
    add_mob(&mut state, 15, ORIGIN, instance);
    state.get_npc_mut(15).unwrap().team = CombatantTeam::Friendly;
    Player::tick_radar(&mut state, 1, now);
    assert!(markers(&mut rx).is_empty());

    // At exactly 10,000 units this NPC is in the second cell beyond the player.
    state.get_npc_mut(11).unwrap().set_position(edge);
    Player::tick_radar(&mut state, 1, now);
    let [id, x, y, z] = markers(&mut rx)[0];
    assert!((1..=11).contains(&id));
    assert_eq!(
        Position::new(x, y, z),
        state.get_npc(id).unwrap().get_position()
    );
    assert!(markers(&mut observer).is_empty());
    Player::tick_radar(&mut state, 1, now);
    assert!(markers(&mut rx).is_empty());
    let moved = Position::new(x - 1, y, z);
    state.get_npc_mut(id).unwrap().set_position(moved);
    Player::tick_radar(&mut state, 1, now);
    assert_eq!(markers(&mut rx), [[id, moved.x, moved.y, moved.z]]);

    state.get_npc_mut(11).unwrap().hidden = true;
    Player::tick_radar(&mut state, 1, now);
    assert_eq!(markers(&mut rx), [[0; 4]]);
    state.get_npc_mut(11).unwrap().hidden = false;
    Player::tick_radar(&mut state, 1, now);
    assert_eq!(markers(&mut rx).len(), 1);
    state
        .get_player_mut(1)
        .unwrap()
        .remove_buff(BuffID::MiniMapEnemy, None);
    Player::tick_radar(&mut state, 1, now);
    assert_eq!(markers(&mut rx), [[0; 4]]);
}

#[test]
fn party_credit_is_personal_and_cooldown_starts_on_the_fatal_hit() {
    for player_first in [true, false] {
        let (mut state, mut rx) = fixture(12);
        let mut killer = add_player(&mut state, 2);
        let group_id = Uuid::new_v4();
        let mut group = Group::new(EntityID::Player(1));
        group.add_member(EntityID::Player(2)).unwrap();
        state.groups.insert(group_id, group);
        for id in [1, 2] {
            state.get_player_mut(id).unwrap().group_id = Some(group_id);
        }
        Player::tick_radar(&mut state, 1, Instant::now());
        let id = markers(&mut rx)[0][0];
        let mob = state.get_npc_mut(id).unwrap();
        mob.take_damage(i32::MAX, Some(EntityID::Player(2)));
        let death = mob.died_at.unwrap();
        if player_first {
            Player::tick_radar(&mut state, 1, death);
        }
        helpers::on_mob_defeated(id, EntityID::Player(2), &mut state, &mut rand::thread_rng())
            .unwrap();
        assert_eq!(markers(&mut rx), [[0; 4]]);
        assert!(markers(&mut killer).is_empty());
        assert!(!Player::claim_radar_reward(&mut state, 1, id));
        let pc = state.get_player(1).unwrap();
        match (pc.get_taros(), pc.get_fusion_matter()) {
            (310, 16) | (31, 80) => {}
            (31, 16) => assert_eq!(
                pc.find_items(ItemLocation::Inven, |i| i.ty == ItemType::Chest)
                    .len(),
                1
            ),
            other => panic!("missing Radar bonus: {other:?}"),
        }
        let other = state.get_player(2).unwrap();
        assert_eq!((other.get_taros(), other.get_fusion_matter()), (31, 16));
        state
            .get_player_mut(1)
            .unwrap()
            .remove_buff(BuffID::MiniMapEnemy, None);
        Player::tick_radar(&mut state, 1, death);
        enable(&mut state);
        state.get_npc_mut(id).unwrap().reset();
        Player::tick_radar(&mut state, 1, death + Duration::from_millis(6999));
        assert!(markers(&mut rx).is_empty());
        Player::tick_radar(&mut state, 1, death + Duration::from_secs(7));
        let next = markers(&mut rx)[0][0];
        assert!(next > 0 && next != id);
    }
}

#[test]
fn someone_elses_kill_waits_for_both_the_timer_and_enough_mobs() {
    let (mut state, mut rx) = fixture(11);
    let _other = add_player(&mut state, 2);
    Player::tick_radar(&mut state, 1, Instant::now());
    let id = markers(&mut rx)[0][0];
    let mob = state.get_npc_mut(id).unwrap();
    mob.take_damage(i32::MAX, Some(EntityID::Player(2)));
    let death = mob.died_at.unwrap();
    helpers::on_mob_defeated(id, EntityID::Player(2), &mut state, &mut rand::thread_rng()).unwrap();
    Player::tick_radar(&mut state, 1, death);
    assert_eq!(markers(&mut rx), [[0; 4]]);
    assert_eq!(state.get_player(1).unwrap().get_taros(), 0);
    Player::tick_radar(&mut state, 1, death + RETARGET_DELAY);
    assert!(markers(&mut rx).is_empty());
    add_mob(&mut state, 12, ORIGIN, InstanceID::default());
    Player::tick_radar(&mut state, 1, death + RETARGET_DELAY);
    assert_eq!(markers(&mut rx).len(), 1);
}
