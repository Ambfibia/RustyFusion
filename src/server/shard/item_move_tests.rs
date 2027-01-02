use std::collections::HashMap;

use crate::{
    chunk::{ChunkCoords, InstanceID, TickMode},
    defines::*,
    entity::{Entity, Player},
    enums::{ItemLocation, ItemType, PlayerGuide},
    item::Item,
    net::{
        packet::{Packet, PacketID::*, *},
        ClientMap, ClientMessage, ClientMetadata, ClientType, FFClient,
    },
    state::ShardServerState,
    tabledata::tdata_init,
};

use super::item::{bank_open, item_combination, item_move};

type Rx = tokio::sync::mpsc::UnboundedReceiver<ClientMessage>;

fn client(pc_id: i32) -> (FFClient, Rx) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let client = FFClient::new(
        tx,
        ClientMetadata::new(
            format!("127.0.0.1:{}", 39100 + pc_id).parse().unwrap(),
            Some(ClientType::GameClient {
                account_id: pc_id as i64,
                serial_key: pc_id as i64,
                pc_id: Some(pc_id),
            }),
        ),
    );
    (client, rx)
}

/// Owner (PC 1) and an observer (PC 2) standing in the same chunk.
fn fixture() -> (ShardServerState, HashMap<usize, FFClient>, Rx, Rx) {
    tdata_init().unwrap();
    let mut state = ShardServerState::default();
    let mut clients = HashMap::new();
    let mut rxs = Vec::new();
    for pc_id in [1, 2] {
        let (c, rx) = client(pc_id);
        let mut player = Player::new(pc_id as i64, 0);
        player.set_player_id(pc_id);
        player.set_client(c.clone());
        let chunk = ChunkCoords::from_pos_inst(player.get_position(), InstanceID::default());
        let id = state.entity_map.track(Box::new(player), TickMode::Always);
        state.entity_map.update(id, Some(chunk), false);
        clients.insert(pc_id as usize, c);
        rxs.push(rx);
    }
    let observer = rxs.pop().unwrap();
    let owner = rxs.pop().unwrap();
    (state, clients, owner, observer)
}

fn shirt(id: i16) -> Item {
    Item::new(ItemType::UpperBody, id)
}

fn stack(qty: u16) -> Item {
    // General item 1 stacks to 20 in the shipped xdt.
    let mut item = Item::new(ItemType::General, 1);
    item.quantity = qty;
    item
}

fn put(state: &mut ShardServerState, loc: ItemLocation, slot: usize, item: Option<Item>) {
    state
        .get_player_mut(1)
        .unwrap()
        .set_item(loc, slot, item)
        .unwrap();
}

fn get(state: &ShardServerState, loc: ItemLocation, slot: usize) -> Option<Item> {
    *state.get_player(1).unwrap().get_item(loc, slot).unwrap()
}

fn mv(
    state: &mut ShardServerState,
    clients: &HashMap<usize, FFClient>,
    from: (i32, i32),
    to: (i32, i32),
) -> bool {
    let pkt = Packet::new(
        P_CL2FE_REQ_ITEM_MOVE,
        &sP_CL2FE_REQ_ITEM_MOVE {
            eFrom: from.0,
            iFromSlotNum: from.1,
            eTo: to.0,
            iToSlotNum: to.1,
        },
    )
    .unwrap();
    item_move(pkt, &ClientMap::new(1, clients), state).is_ok()
}

fn drain(rx: &mut Rx) -> Vec<Packet> {
    let mut out = Vec::new();
    while let Ok(ClientMessage::SendPacket(p)) = rx.try_recv() {
        out.push(p);
    }
    out
}

fn equip_changes(pkts: &[Packet]) -> Vec<(i32, i32, Option<Item>)> {
    pkts.iter()
        .filter(|p| p.id() == P_FE2CL_PC_EQUIP_CHANGE)
        .map(|p| {
            let e = p.get::<sP_FE2CL_PC_EQUIP_CHANGE>().unwrap();
            let item: Option<Item> = Option::<Item>::try_from_proto(e.EquipSlotItem).unwrap();
            ({ e.iPC_ID }, { e.iEquipSlotNum }, item)
        })
        .collect()
}

/// Applies the owner's reply stream the way FFOneClient does: ITEM_MOVE_SUCC
/// post-state, then own-PC EQUIP_CHANGE post-state.
fn client_view(
    mut equip: [Option<Item>; 9],
    mut inven: [Option<Item>; 50],
    pkts: &[Packet],
) -> ([Option<Item>; 9], [Option<Item>; 50]) {
    for p in pkts {
        let mut write = |loc: i32, slot: i32, item: sItemBase| {
            let item = Option::<Item>::try_from_proto(item).unwrap();
            match loc {
                0 => equip[slot as usize] = item,
                1 => inven[slot as usize] = item,
                _ => {}
            }
        };
        if p.id() == P_FE2CL_PC_ITEM_MOVE_SUCC {
            let s = p.get::<sP_FE2CL_PC_ITEM_MOVE_SUCC>().unwrap();
            write(s.eFrom, s.iFromSlotNum, s.FromSlotItem);
            write(s.eTo, s.iToSlotNum, s.ToSlotItem);
        } else if p.id() == P_FE2CL_PC_EQUIP_CHANGE {
            let e = p.get::<sP_FE2CL_PC_EQUIP_CHANGE>().unwrap();
            if e.iPC_ID == 1 {
                write(0, e.iEquipSlotNum, e.EquipSlotItem);
            }
        }
    }
    (equip, inven)
}

fn server_view(state: &ShardServerState) -> ([Option<Item>; 9], [Option<Item>; 50]) {
    let p = state.get_player(1).unwrap();
    let mut inven = [None; 50];
    for (i, slot) in inven.iter_mut().enumerate() {
        *slot = *p.get_item(ItemLocation::Inven, i).unwrap();
    }
    (*p.get_equipped(), inven)
}

const EQ: i32 = ItemLocation::Equip as i32;
const INV: i32 = ItemLocation::Inven as i32;
const UB: i32 = EQUIP_SLOT_UPPERBODY as i32;

#[test]
fn single_item_equips_on_first_move_and_client_matches_server() {
    let (mut state, clients, mut owner, mut observer) = fixture();
    put(&mut state, ItemLocation::Equip, UB as usize, None);
    put(&mut state, ItemLocation::Inven, 3, Some(shirt(2)));
    let before = server_view(&state);

    assert!(mv(&mut state, &clients, (INV, 3), (EQ, UB)));
    assert_eq!(
        get(&state, ItemLocation::Equip, UB as usize),
        Some(shirt(2))
    );
    assert_eq!(get(&state, ItemLocation::Inven, 3), None);

    let pkts = drain(&mut owner);
    assert_eq!(client_view(before.0, before.1, &pkts), server_view(&state));
    assert_eq!(equip_changes(&pkts), vec![(1, UB, Some(shirt(2)))]);
    assert_eq!(
        equip_changes(&drain(&mut observer)),
        vec![(1, UB, Some(shirt(2)))]
    );
}

#[test]
fn unequip_and_swap_report_final_slot_contents() {
    let (mut state, clients, mut owner, mut observer) = fixture();
    put(&mut state, ItemLocation::Equip, UB as usize, Some(shirt(2)));
    put(&mut state, ItemLocation::Inven, 0, Some(shirt(3)));

    // swap equipped shirt with inventory shirt, initiated from the equip side
    let before = server_view(&state);
    assert!(mv(&mut state, &clients, (EQ, UB), (INV, 0)));
    assert_eq!(
        get(&state, ItemLocation::Equip, UB as usize),
        Some(shirt(3))
    );
    assert_eq!(get(&state, ItemLocation::Inven, 0), Some(shirt(2)));
    let pkts = drain(&mut owner);
    assert_eq!(client_view(before.0, before.1, &pkts), server_view(&state));
    assert_eq!(equip_changes(&pkts), vec![(1, UB, Some(shirt(3)))]);
    assert_eq!(
        equip_changes(&drain(&mut observer)),
        vec![(1, UB, Some(shirt(3)))]
    );

    // plain unequip into an empty inventory slot
    let before = server_view(&state);
    assert!(mv(&mut state, &clients, (EQ, UB), (INV, 7)));
    assert_eq!(get(&state, ItemLocation::Equip, UB as usize), None);
    assert_eq!(get(&state, ItemLocation::Inven, 7), Some(shirt(3)));
    let pkts = drain(&mut owner);
    assert_eq!(client_view(before.0, before.1, &pkts), server_view(&state));
    assert_eq!(equip_changes(&pkts), vec![(1, UB, None)]);
}

#[test]
fn invalid_target_index_does_not_lose_source_item() {
    let (mut state, clients, mut owner, _observer) = fixture();
    put(&mut state, ItemLocation::Inven, 3, Some(shirt(2)));
    let before = server_view(&state);
    for to in [
        (EQ, 9),
        (EQ, -1),
        (INV, 50),
        (INV, -1),
        (3, SIZEOF_BANK_SLOT as i32),
    ] {
        assert!(!mv(&mut state, &clients, (INV, 3), to), "{to:?}");
        assert_eq!(server_view(&state), before, "{to:?}");
    }
    // bad source index / unknown or quest locations are rejected without panicking
    for from in [(INV, -1), (INV, 50), (2, 0), (4, 0), (-1, 0)] {
        assert!(!mv(&mut state, &clients, from, (EQ, UB)), "{from:?}");
        assert_eq!(server_view(&state), before, "{from:?}");
    }
    assert!(drain(&mut owner).is_empty());
}

#[test]
fn wrong_slot_type_is_rejected_both_directions() {
    let (mut state, clients, _owner, _observer) = fixture();
    put(&mut state, ItemLocation::Inven, 0, Some(shirt(2)));
    put(&mut state, ItemLocation::Inven, 1, Some(stack(5)));
    put(
        &mut state,
        ItemLocation::Inven,
        2,
        Some(Item::new(ItemType::Vehicle, 1)),
    );
    put(
        &mut state,
        ItemLocation::Equip,
        EQUIP_SLOT_HAND as usize,
        Some(Item::new(ItemType::Hand, 1)),
    );
    let before = server_view(&state);

    assert!(!mv(
        &mut state,
        &clients,
        (INV, 0),
        (EQ, EQUIP_SLOT_FOOT as i32)
    ));
    assert!(!mv(&mut state, &clients, (INV, 1), (EQ, UB)));
    assert!(!mv(&mut state, &clients, (INV, 2), (EQ, UB)));
    assert!(!mv(
        &mut state,
        &clients,
        (INV, 0),
        (EQ, EQUIP_SLOT_VEHICLE as i32)
    ));
    // swap initiated from the equip side would push a shirt into the hand slot
    assert!(!mv(
        &mut state,
        &clients,
        (EQ, EQUIP_SLOT_HAND as i32),
        (INV, 0)
    ));
    // equip -> equip across different slot types
    assert!(!mv(
        &mut state,
        &clients,
        (EQ, EQUIP_SLOT_HAND as i32),
        (EQ, UB)
    ));
    assert_eq!(server_view(&state), before);

    // vehicle and weapon slots accept their own types
    assert!(mv(
        &mut state,
        &clients,
        (INV, 2),
        (EQ, EQUIP_SLOT_VEHICLE as i32)
    ));
    put(
        &mut state,
        ItemLocation::Inven,
        4,
        Some(Item::new(ItemType::Hand, 2)),
    );
    assert!(mv(
        &mut state,
        &clients,
        (INV, 4),
        (EQ, EQUIP_SLOT_HAND as i32)
    ));
    assert_eq!(
        get(&state, ItemLocation::Equip, EQUIP_SLOT_HAND as usize),
        Some(Item::new(ItemType::Hand, 2))
    );
    assert_eq!(
        get(&state, ItemLocation::Inven, 4),
        Some(Item::new(ItemType::Hand, 1))
    );
}

#[test]
fn same_slot_and_repeated_requests_neither_lose_nor_duplicate() {
    let (mut state, clients, mut owner, _observer) = fixture();
    put(&mut state, ItemLocation::Inven, 3, Some(shirt(2)));
    put(&mut state, ItemLocation::Inven, 5, Some(stack(7)));
    let before = server_view(&state);
    assert!(mv(&mut state, &clients, (INV, 3), (INV, 3)));
    assert!(mv(&mut state, &clients, (INV, 5), (INV, 5)));
    assert_eq!(server_view(&state), before);
    let pkts = drain(&mut owner);
    assert_eq!(client_view(before.0, before.1, &pkts), before);

    assert!(mv(&mut state, &clients, (INV, 3), (EQ, UB)));
    let after = server_view(&state);
    // the client resending the same request moves an empty slot: no change
    assert!(mv(&mut state, &clients, (INV, 3), (EQ, UB)));
    assert_eq!(server_view(&state), after);
    let pkts = drain(&mut owner);
    assert_eq!(client_view(before.0, before.1, &pkts), after);
}

#[test]
fn crocpot_level_one_shirt_equips_and_unequips_without_losing_appearance() {
    let (mut state, clients, mut owner, mut observer) = fixture();
    state.get_player_mut(1).unwrap().set_level(1).unwrap();
    let combined = shirt(67).combine_stats(&shirt(67));
    put(&mut state, ItemLocation::Equip, UB as usize, None);
    put(&mut state, ItemLocation::Inven, 43, Some(combined));
    for (from, to, equipped) in [
        ((INV, 43), (EQ, UB), Some(combined)),
        ((EQ, UB), (INV, 43), None),
    ] {
        let before = server_view(&state);
        assert!(mv(&mut state, &clients, from, to));
        let packets = drain(&mut owner);
        let expected_changes = vec![(1, UB, equipped)];
        assert_eq!(client_view(before.0, before.1, &packets), server_view(&state));
        assert_eq!(equip_changes(&packets), expected_changes);
        assert_eq!(equip_changes(&drain(&mut observer)), expected_changes);
        assert_eq!(get(&state, ItemLocation::Equip, UB as usize), equipped);
        let inventory = get(&state, ItemLocation::Inven, 43);
        assert_eq!(inventory, equipped.is_none().then_some(combined));
        let wire: sItemBase = equipped.or(inventory).into_proto();
        assert_eq!((wire.iID, wire.iOpt), (67, 67 << 16));
    }
}

#[test]
fn crocpot_equipping_uses_style_gender_and_guide_but_stat_level() {
    let (mut state, clients, mut owner, mut observer) = fixture();
    let player = state.get_player_mut(1).unwrap();
    player.style = Some(Default::default()); // male
    player.set_level(1).unwrap();
    player.restore_guide(PlayerGuide::Computress, 0).unwrap();
    for restricted in [
        shirt(107).combine_stats(&shirt(67)), // girls' style
        shirt(45).combine_stats(&shirt(67)),  // Edd's style
        shirt(67).combine_stats(&shirt(68)),  // level 24 stats
    ] {
        put(&mut state, ItemLocation::Equip, UB as usize, Some(shirt(67)));
        put(&mut state, ItemLocation::Inven, 43, Some(restricted));
        let before = server_view(&state);
        for (from, to) in [((INV, 43), (EQ, UB)), ((EQ, UB), (INV, 43))] {
            assert!(mv(&mut state, &clients, from, to));
            let packets = drain(&mut owner);
            assert_eq!(packets.len(), 1);
            assert_eq!(packets[0].id(), P_FE2CL_PC_ITEM_MOVE_SUCC);
            assert_eq!(client_view(before.0, before.1, &packets), before);
            assert_eq!(server_view(&state), before);
            assert!(drain(&mut observer).is_empty());
        }
    }

    state.get_player_mut(1).unwrap().restore_guide(PlayerGuide::Edd, 1).unwrap();
    for allowed in [
        shirt(45).combine_stats(&shirt(67)),  // correct guide
        shirt(68).combine_stats(&shirt(67)),  // starter stats on a level 24 style
        shirt(67).combine_stats(&shirt(107)), // girls' stats on a unisex style
    ] {
        put(&mut state, ItemLocation::Inven, 43, Some(allowed));
        assert!(mv(&mut state, &clients, (INV, 43), (EQ, UB)));
        assert_eq!(get(&state, ItemLocation::Equip, UB as usize), Some(allowed));
    }
}

#[test]
fn crocpot_equipment_swaps_intact_with_same_id_in_both_directions() {
    let (mut state, clients, mut owner, _observer) = fixture();
    let combined = shirt(67).combine_stats(&shirt(68));
    let ordinary = shirt(68);
    let other = shirt(69).combine_stats(&ordinary);

    for (from, to) in [(combined, ordinary), (ordinary, combined), (combined, other)] {
        put(&mut state, ItemLocation::Inven, 40, Some(from));
        put(&mut state, ItemLocation::Inven, 41, Some(to));
        let before = server_view(&state);
        assert!(mv(&mut state, &clients, (INV, 40), (INV, 41)));
        assert_eq!(get(&state, ItemLocation::Inven, 40), Some(to));
        assert_eq!(get(&state, ItemLocation::Inven, 41), Some(from));
        assert_eq!(
            client_view(before.0, before.1, &drain(&mut owner)),
            server_view(&state)
        );
    }
}

fn crocpot_request(style: i32, stats: i32) -> Packet {
    Packet::new(
        P_CL2FE_REQ_PC_ITEM_COMBINATION,
        &sP_CL2FE_REQ_PC_ITEM_COMBINATION {
            iCostumeItemSlot: style,
            iStatItemSlot: stats,
            iCashItemSlot1: 0,
            iCashItemSlot2: 0,
        },
    )
    .unwrap()
}

#[test]
fn crocpot_declines_preserve_inventory_and_wallet_and_echo_both_slots() {
    let (mut state, clients, mut owner, _observer) = fixture();
    let weapon = |id| Item::new(ItemType::Hand, id);
    for (style, stats, wallet) in [
        (shirt(67), shirt(68), 2462), // one Taro short
        (shirt(67), weapon(1), 50000),
        (weapon(1), weapon(38), 50000), // thrown vs melee
        (shirt(67), shirt(45), 50000), // mentor donor
        (shirt(67), shirt(45).combine_stats(&shirt(68)), 50000),
        (shirt(67), shirt(561), 50000), // unsupported rarity gap
        (stack(3), stack(4), 50000),
    ] {
        let player = state.get_player_mut(1).unwrap();
        player.set_taros(wallet);
        put(&mut state, ItemLocation::Inven, 40, Some(style));
        put(&mut state, ItemLocation::Inven, 41, Some(stats));
        let before = server_view(&state);
        assert!(item_combination(crocpot_request(40, 41), &clients[&1], &mut state).is_err());
        assert_eq!(server_view(&state), before);
        assert_eq!(state.get_player(1).unwrap().get_taros(), wallet);
        let packets = drain(&mut owner);
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].id(), P_FE2CL_REP_PC_ITEM_COMBINATION_FAIL);
        let fail = packets[0].get::<sP_FE2CL_REP_PC_ITEM_COMBINATION_FAIL>().unwrap();
        assert_eq!((fail.iCostumeItemSlot, fail.iStatItemSlot), (40, 41));
    }
}

#[test]
fn crocpot_recombination_charges_the_appearance_and_reports_the_real_result() {
    let (mut state, clients, mut owner, _observer) = fixture();
    let style = shirt(67).combine_stats(&shirt(68));
    let stats = shirt(69);
    state.get_player_mut(1).unwrap().set_taros(948);
    put(&mut state, ItemLocation::Inven, 40, Some(style));
    put(&mut state, ItemLocation::Inven, 41, Some(stats));
    item_combination(crocpot_request(40, 41), &clients[&1], &mut state).unwrap();
    let packets = drain(&mut owner);
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].id(), P_FE2CL_REP_PC_ITEM_COMBINATION_SUCC);
    let reply = packets[0].get::<sP_FE2CL_REP_PC_ITEM_COMBINATION_SUCC>().unwrap();
    assert_eq!((reply.iNewItemSlot, reply.iStatItemSlot, reply.iCandy), (40, 41, 0));
    assert_eq!(state.get_player(1).unwrap().get_taros(), 0);
    let (expected, donor) = match reply.iSuccessFlag {
        1 => (shirt(67).combine_stats(&stats), None),
        0 => (style, Some(stats)),
        _ => panic!("invalid combination result"),
    };
    assert_eq!(get(&state, ItemLocation::Inven, 40), Some(expected));
    assert_eq!(get(&state, ItemLocation::Inven, 41), donor);
    assert_eq!(Option::<Item>::try_from_proto(reply.sNewItem).unwrap(), Some(expected));
}

#[test]
fn stacking_preserves_total_quantity() {
    let (mut state, clients, mut owner, _observer) = fixture();
    put(&mut state, ItemLocation::Inven, 0, Some(stack(15)));
    put(&mut state, ItemLocation::Inven, 1, Some(stack(12)));
    let before = server_view(&state);
    assert!(mv(&mut state, &clients, (INV, 0), (INV, 1)));
    assert_eq!(get(&state, ItemLocation::Inven, 1), Some(stack(20)));
    assert_eq!(get(&state, ItemLocation::Inven, 0), Some(stack(7)));
    assert_eq!(
        client_view(before.0, before.1, &drain(&mut owner)),
        server_view(&state)
    );
}

#[test]
fn trading_player_cannot_move_and_keeps_items() {
    let (mut state, clients, mut owner, _observer) = fixture();
    put(&mut state, ItemLocation::Inven, 3, Some(shirt(2)));
    put(&mut state, ItemLocation::Equip, UB as usize, Some(shirt(3)));
    state.get_player_mut(1).unwrap().trade_id = Some(uuid::Uuid::new_v4());
    let before = server_view(&state);
    assert!(!mv(&mut state, &clients, (INV, 3), (EQ, UB)));
    assert!(!mv(&mut state, &clients, (INV, 9), (EQ, UB)));
    assert_eq!(server_view(&state), before);
    assert!(drain(&mut owner).is_empty());
}

#[test]
fn finders_private_sites_manual_interest_and_cooldown() {
    use super::egg::{finders_floor, shiny_pickup};
    use crate::{
        chunk::MAP_SQUARE_SIZE, entity::{Combatant, Egg, EggPrize}, enums::BuffID, Position,
    };
    use std::time::{Duration, Instant};

    let (mut state, clients, mut owner, mut observer) = fixture();
    let origin = Position::new(672305, 111371, -5305);
    for id in [1, 2] {
        let pc = state.get_player_mut(id).unwrap();
        pc.set_position(origin);
        let (eid, chunk) = (pc.get_id(), pc.get_chunk_coords());
        state.entity_map.update(eid, Some(chunk), false);
    }
    let manual = state.entity_map.gen_next_egg_id();
    let mut egg = Egg::new(manual, WHITE_COCO_EGG, origin, InstanceID::default(), false);
    egg.prize = Some(EggPrize::Taros(450));
    let chunk = egg.get_chunk_coords();
    let eid = state.entity_map.track(Box::new(egg), TickMode::Always);
    state.entity_map.update(eid, Some(chunk), true);
    let pick = |state: &mut ShardServerState, sender, id| {
        let req = Packet::new(P_CL2FE_REQ_SHINY_PICKUP,
            &sP_CL2FE_REQ_SHINY_PICKUP { iShinyID: id }).unwrap();
        shiny_pickup(req, &ClientMap::new(sender, &clients), state)
    };
    let pc = state.get_player_mut(1).unwrap();
    pc.unlock_nano(14).unwrap().tune(Some(40));
    pc.change_nano(0, Some(14)).unwrap();
    let enable = |state: &mut ShardServerState| assert!(state.get_player_mut(1).unwrap().activate_nano(0).unwrap());
    let floor = |state: &mut ShardServerState, sender, id, z| {
        let req = Packet::new(P_CL2FE_FINDERS_FLOOR, &FindersFloor { id, z }).unwrap();
        assert_eq!(req.read_bytes().len(), 12);
        finders_floor(req, &ClientMap::new(sender, &clients), state).unwrap();
    };
    let read = |packets: &[Packet], kind| {
        let pkt = packets.iter().find(|p| p.id() == kind).unwrap();
        assert_eq!(pkt.read_bytes().len(), 28);
        pkt.get::<sP_FE2CL_SHINY_NEW>().unwrap().ShinyAppearanceData
    };
    assert!(drain(&mut owner).is_empty() && drain(&mut observer).is_empty());
    assert!(pick(&mut state, 1, manual).is_err());
    assert!(state.get_egg(manual).unwrap().is_live());
    let now = Instant::now();
    enable(&mut state);
    Player::tick_finders(&mut state, 1, now);
    let packets = drain(&mut owner);
    assert_eq!({read(&packets, P_FE2CL_SHINY_ENTER).iShiny_ID}, manual);
    let blocked = read(&packets, P_FE2CL_FINDERS_SITE);
    assert!(pick(&mut state, 1, blocked.iShiny_ID).is_err());
    // The old hidden green egg uses the same condition flag but requires
    // a different detector. Knowing the interest ID cannot bypass that.
    let secret = state.entity_map.gen_next_egg_id();
    let egg = Egg::new(secret, 139, origin, InstanceID::default(), false);
    let chunk = egg.get_chunk_coords();
    let eid = state.entity_map.track(Box::new(egg), TickMode::Always);
    state.entity_map.update(eid, Some(chunk), false);
    assert!(pick(&mut state, 1, secret).is_err());
    assert!(state.get_egg(secret).unwrap().is_live());
    floor(&mut state, 1, blocked.iShiny_ID, i32::MIN);
    Player::tick_finders(&mut state, 1, now);
    let offer = read(&drain(&mut owner), P_FE2CL_FINDERS_SITE);
    let id = offer.iShiny_ID;
    assert_ne!(id, {blocked.iShiny_ID});
    assert_eq!(offer.iX / MAP_SQUARE_SIZE, origin.x / MAP_SQUARE_SIZE);
    assert_eq!(offer.iY / MAP_SQUARE_SIZE, origin.y / MAP_SQUARE_SIZE);
    assert_eq!({offer.iShinyType}, WHITE_COCO_EGG);
    assert!(drain(&mut observer).is_empty());
    floor(&mut state, 2, id, offer.iZ);
    assert!(drain(&mut observer).is_empty());
    floor(&mut state, 1, id, offer.iZ - 1);
    let placed = read(&drain(&mut owner), P_FE2CL_SHINY_NEW);
    assert_eq!({placed.iZ}, offer.iZ - 1);
    assert!(state.get_egg(id).is_err());
    let position = Position::new(placed.iX, placed.iY, placed.iZ);
    for pc in [1, 2] {
        state.get_player_mut(pc).unwrap().set_position(position);
    }
    assert!(pick(&mut state, 2, id).is_err());
    pick(&mut state, 1, id).unwrap();
    assert!(pick(&mut state, 1, id).is_err());
    let packets = drain(&mut owner);
    for kind in [P_FE2CL_SHINY_EXIT, P_FE2CL_REP_SHINY_PICKUP_SUCC, P_FE2CL_REP_REWARD_ITEM] {
        assert_eq!(packets.iter().filter(|p| p.id() == kind).count(), 1);
    }
    state.get_player_mut(1).unwrap().remove_buff(BuffID::MiniMapTreasure, None);
    Player::tick_finders(&mut state, 1, now + Duration::from_secs(8));
    assert!(drain(&mut owner).iter().any(|p| p.id() == P_FE2CL_SHINY_EXIT));
    enable(&mut state);
    Player::tick_finders(&mut state, 1, now + Duration::from_secs(19));
    assert!(drain(&mut owner).iter().all(|p| p.id() != P_FE2CL_FINDERS_SITE));
    Player::tick_finders(&mut state, 1, now + Duration::from_secs(21));
    read(&drain(&mut owner), P_FE2CL_FINDERS_SITE);
    let pc = state.get_player_mut(1).unwrap();
    pc.set_position(origin);
    let before = pc.get_taros();
    pick(&mut state, 1, manual).unwrap();
    assert_eq!(state.get_player(1).unwrap().get_taros(), before + 450);
    assert!(!state.get_egg(manual).unwrap().is_live());
    let pc = state.get_player_mut(1).unwrap();
    pc.unlock_nano(9).unwrap().tune(Some(26));
    pc.change_nano(1, Some(9)).unwrap();
    assert!(pc.activate_nano(1).unwrap());
    pick(&mut state, 1, secret).unwrap();
    assert!(!state.get_egg(secret).unwrap().is_live());
}

#[test]
fn golden_pickup_and_coco_purchase_open_in_the_inventory_slot() {
    use super::{
        egg::shiny_pickup,
        item::{item_chest_open, vendor_battery_buy, vendor_item_buy, vendor_start, vendor_table_update},
    };
    use crate::entity::{Egg, NPC};

    let (mut state, clients, mut owner, _observer) = fixture();
    let player = state.get_player_mut(1).unwrap();
    player.set_level(36).unwrap();
    let pos = player.get_position();
    let instance = player.instance_id;
    let chunk = player.get_chunk_coords();
    let open = |state: &mut ShardServerState, slot: usize, chest_id| {
        let chest = get(state, ItemLocation::Inven, slot);
        assert_eq!(chest, Some(Item::new(ItemType::Chest, chest_id)));
        let pkt = Packet::new(
            P_CL2FE_REQ_ITEM_CHEST_OPEN,
            &sP_CL2FE_REQ_ITEM_CHEST_OPEN {
                eIL: INV,
                iSlotNum: slot as i32,
                ChestItem: chest.into_proto(),
            },
        )
        .unwrap();
        item_chest_open(pkt, &clients[&1], state).unwrap();
        get(state, ItemLocation::Inven, slot).unwrap()
    };
    for level in 1..=36 {
        let id = state.entity_map.gen_next_egg_id();
        let egg = Egg::new(id, 16 + level, pos, instance, false);
        let eid = state.entity_map.track(Box::new(egg), TickMode::Never);
        state.entity_map.update(eid, Some(chunk), false);
        let slot = state
            .get_player(1)
            .unwrap()
            .find_free_slot(ItemLocation::Inven)
            .unwrap();
        let pickup = || {
            Packet::new(
                P_CL2FE_REQ_SHINY_PICKUP,
                &sP_CL2FE_REQ_SHINY_PICKUP { iShinyID: id },
            )
            .unwrap()
        };
        let sender = ClientMap::new(1, &clients);
        shiny_pickup(pickup(), &sender, &mut state).unwrap();
        assert!(!state.get_egg(id).unwrap().is_live());
        assert!(shiny_pickup(pickup(), &sender, &mut state).is_err());
        let reward = open(&mut state, slot, 180 + level as i16);
        assert!(
            (reward.ty as i16) < 7
                || (reward.ty == ItemType::General && !(119..=121).contains(&reward.id))
        );
        put(&mut state, ItemLocation::Inven, slot, None);
    }

    let mut battery_purchases = [false; 2];
    for vendor in [
        656, 687, 790, 981, 1025, 1766, 1767, 1905, 2476, 2577, 2582, 2656, 2657, 2658, 2659,
        2660, 2662, 2679, 2681, 2683, 2688, 2693, 2813, 2818, 2824, 3213, 3214, 3215, 3216,
        3217, 3218, 3311, 3394, 3411, 3412, 3429, 3475,
    ] {
        let id = state.entity_map.gen_next_npc_id();
        let npc = NPC::new(id, vendor, pos, 0, instance).unwrap();
        state.entity_map.track(Box::new(npc), TickMode::Always);
        drain(&mut owner);
        let start = Packet::new(
            P_CL2FE_REQ_PC_VENDOR_START,
            &sP_CL2FE_REQ_PC_VENDOR_START {
                iNPC_ID: id,
                iVendorID: vendor,
            },
        )
        .unwrap();
        vendor_start(start, &clients[&1], &mut state).unwrap();
        let update = Packet::new(
            P_CL2FE_REQ_PC_VENDOR_TABLE_UPDATE,
            &sP_CL2FE_REQ_PC_VENDOR_TABLE_UPDATE {
                iNPC_ID: id,
                iVendorID: vendor,
            },
        )
        .unwrap();
        vendor_table_update(update, &clients[&1], &state).unwrap();
        let replies = drain(&mut owner);
        assert_eq!(replies[0].id(), P_FE2CL_REP_PC_VENDOR_START_SUCC);
        assert_eq!(replies[1].id(), P_FE2CL_REP_PC_VENDOR_TABLE_UPDATE_SUCC);
        let rows = replies[1]
            .get::<sP_FE2CL_REP_PC_VENDOR_TABLE_UPDATE_SUCC>()
            .unwrap()
            .item;
        let mut bought = 0;
        for (index, row) in rows.iter().enumerate().filter(|(_, row)| row.item.iID > 0) {
            let price = row.fBuyCost as u32;
            let mut pack = row.item;
            if pack.iType == ItemType::General as i16 && matches!(pack.iID, 3 | 4) {
                // The battery request has no destination slot. Two packs add 200
                // charges to the selected counter and leave the inventory intact.
                assert_eq!(price, 100);
                pack.iOpt = 2;
                let player = state.get_player_mut(1).unwrap();
                player.set_taros(2 * price + 37);
                player.set_weapon_boosts(31);
                player.set_nano_potions(47);
                put(&mut state, ItemLocation::Inven, 40, Some(stack(3)));
                let before = server_view(&state);
                drain(&mut owner);
                let req = Packet::new(
                    P_CL2FE_REQ_PC_VENDOR_BATTERY_BUY,
                    &sP_CL2FE_REQ_PC_VENDOR_BATTERY_BUY {
                        iNPC_ID: id,
                        iVendorID: vendor,
                        iListID: 0,
                        Item: pack,
                    },
                )
                .unwrap();
                vendor_battery_buy(req, &clients[&1], &mut state).unwrap();
                let player = state.get_player(1).unwrap();
                let (weapon, nano) = if pack.iID == 3 { (231, 47) } else { (31, 247) };
                assert_eq!(player.get_weapon_boosts(), weapon);
                assert_eq!(player.get_nano_potions(), nano);
                assert_eq!(player.get_taros(), 37);
                assert_eq!(server_view(&state), before);
                let replies = drain(&mut owner);
                assert_eq!(replies.len(), 1);
                assert_eq!(replies[0].id(), P_FE2CL_REP_PC_VENDOR_BATTERY_BUY_SUCC);
                let receipt = replies[0].get::<sP_FE2CL_REP_PC_VENDOR_BATTERY_BUY_SUCC>().unwrap();
                assert_eq!({ receipt.iCandy }, 37);
                assert_eq!({ receipt.iBatteryW }, weapon as i32);
                assert_eq!({ receipt.iBatteryN }, nano as i32);
                put(&mut state, ItemLocation::Inven, 40, None);
                battery_purchases[(pack.iID - 3) as usize] = true;
                bought += 1;
                continue;
            }
            state.get_player_mut(1).unwrap().set_taros(price);
            let req = Packet::new(
                P_CL2FE_REQ_PC_VENDOR_ITEM_BUY,
                &sP_CL2FE_REQ_PC_VENDOR_ITEM_BUY {
                    iNPC_ID: id,
                    iVendorID: vendor,
                    iListID: index as i8,
                    Item: row.item,
                    iInvenSlotNum: 40,
                },
            )
            .unwrap();
            vendor_item_buy(
                req,
                &clients[&1],
                &mut state,
                crate::util::get_systime_from_sec(1_700_000_000),
            )
            .unwrap();
            let item = get(&state, ItemLocation::Inven, 40).unwrap();
            assert_eq!((item.ty as i16, item.id), (row.item.iType, row.item.iID));
            assert_eq!(state.get_player(1).unwrap().get_taros(), 0);
            if (3213..=3217).contains(&vendor) {
                open(&mut state, 40, item.id);
                let reward = open(&mut state, 40, item.id + 4);
                assert!((reward.ty as i16) < 7);
            } else if vendor == 3218 && item.ty == ItemType::Chest {
                assert_eq!(price, 2_000);
                let reward = open(&mut state, 40, 1193);
                assert!((reward.ty as i16) < 7 || reward == Item::new(ItemType::General, 6));
            }
            put(&mut state, ItemLocation::Inven, 40, None);
            bought += 1;
        }
        assert!(bought > 0);
    }
    assert_eq!(battery_purchases, [true, true]);
}

#[test]
fn holosuit_vendors_allow_buyback_without_offering_unlisted_stock() {
    use super::item::{
        vendor_item_buy, vendor_item_restore_buy, vendor_item_sell, vendor_start, vendor_table_update,
    };
    use crate::entity::NPC;

    let (mut state, clients, mut owner, _) = fixture();
    let player = state.get_player_mut(1).unwrap();
    player.set_taros(5000);
    let pos = player.get_position();
    let instance = player.instance_id;
    let client = &clients[&1];
    let table = |npc, vendor| {
        Packet::new(
            P_CL2FE_REQ_PC_VENDOR_TABLE_UPDATE,
            &sP_CL2FE_REQ_PC_VENDOR_TABLE_UPDATE { iNPC_ID: npc, iVendorID: vendor },
        )
        .unwrap()
    };
    for vendor in 3277..=3281 {
        let id = state.entity_map.gen_next_npc_id();
        let npc = NPC::new(id, vendor, pos, 0, instance).unwrap();
        state.entity_map.track(Box::new(npc), TickMode::Always);
        drain(&mut owner);
        let start = Packet::new(
            P_CL2FE_REQ_PC_VENDOR_START,
            &sP_CL2FE_REQ_PC_VENDOR_START { iNPC_ID: id, iVendorID: vendor },
        )
        .unwrap();
        vendor_start(start, client, &mut state).unwrap();
        vendor_table_update(table(id, vendor), client, &state).unwrap();
        let replies = drain(&mut owner);
        assert_eq!(replies[0].id(), P_FE2CL_REP_PC_VENDOR_START_SUCC);
        assert_eq!(replies[1].id(), P_FE2CL_REP_PC_VENDOR_TABLE_UPDATE_SUCC);
        let rows = replies[1].get::<sP_FE2CL_REP_PC_VENDOR_TABLE_UPDATE_SUCC>().unwrap().item;
        assert_eq!(rows.len(), 50);
        assert!(rows.iter().all(|row| row.item.iID == 0 && row.iVendorID == 0));
        assert!(vendor_table_update(table(id, 651), client, &state).is_err());

        let weapon = Some(Item::new(ItemType::Hand, 366));
        let buy = Packet::new(
            P_CL2FE_REQ_PC_VENDOR_ITEM_BUY,
            &sP_CL2FE_REQ_PC_VENDOR_ITEM_BUY {
                iNPC_ID: id, iVendorID: vendor, iListID: 0, Item: weapon.into_proto(), iInvenSlotNum: 3,
            },
        )
        .unwrap();
        assert!(vendor_item_buy(buy, client, &mut state, std::time::SystemTime::now()).is_err());
        assert_eq!(get(&state, ItemLocation::Inven, 3), None);
        assert_eq!(state.get_player(1).unwrap().get_taros(), 5000);

        put(&mut state, ItemLocation::Inven, 3, weapon);
        let sell = Packet::new(
            P_CL2FE_REQ_PC_VENDOR_ITEM_SELL,
            &sP_CL2FE_REQ_PC_VENDOR_ITEM_SELL { iInvenSlotNum: 3, iItemCnt: 1 },
        )
        .unwrap();
        vendor_item_sell(sell, client, &mut state).unwrap();
        assert_eq!(get(&state, ItemLocation::Inven, 3), None);
        assert!(state.get_player(1).unwrap().get_taros() > 5000);
        let restore = Packet::new(
            P_CL2FE_REQ_PC_VENDOR_ITEM_RESTORE_BUY,
            &sP_CL2FE_REQ_PC_VENDOR_ITEM_RESTORE_BUY {
                iNPC_ID: id, iVendorID: vendor, iListID: 0, Item: weapon.into_proto(), iInvenSlotNum: 3,
            },
        )
        .unwrap();
        vendor_item_restore_buy(restore, client, &mut state).unwrap();
        assert_eq!(get(&state, ItemLocation::Inven, 3), weapon);
        assert_eq!(state.get_player(1).unwrap().get_taros(), 5000);
        put(&mut state, ItemLocation::Inven, 3, None);
    }
    // A regular NPC with no catalog remains ineligible for the empty shop response.
    let id = state.entity_map.gen_next_npc_id();
    let npc = NPC::new(id, 640, pos, 0, instance).unwrap();
    state.entity_map.track(Box::new(npc), TickMode::Always);
    assert!(vendor_table_update(table(id, 640), client, &state).is_err());
}

#[test]
fn vehicle_vendor_quotes_duration_and_charges_only_for_a_valid_rental() {
    use super::item::vendor_item_buy;
    use crate::{config::config_get, entity::NPC, tabledata::tdata_get, util};

    let (mut state, clients, mut owner, _observer) = fixture();
    let player = state.get_player_mut(1).unwrap();
    player.set_level(6).unwrap();
    let pos = player.get_position();
    let instance = player.instance_id;
    let npc_id = state.entity_map.gen_next_npc_id();
    let npc = NPC::new(npc_id, 665, pos, 0, instance).unwrap(); // Plumber Karl
    state.entity_map.track(Box::new(npc), TickMode::Always);
    let player = state.get_player(1).unwrap();
    let rows = tdata_get()
        .get_vendor_data(665)
        .unwrap()
        .as_arr_for(Some(player))
        .unwrap();
    let (index, offer) = rows
        .iter()
        .enumerate()
        .find(|(_, row)| row.item.iID == 1)
        .unwrap();
    let seconds = (config_get().shard.vehicle_duration.get() * 60) as i32;
    assert_eq!(
        (offer.item.iType, offer.fBuyCost, offer.item.iTimeLimit),
        (10, 2250.0, seconds)
    );
    let cards = tdata_get()
        .get_vendor_data(2587)
        .unwrap()
        .as_arr_for(Some(player))
        .unwrap();
    assert!(cards.iter().all(|row| row.item.iTimeLimit == 0));

    let request = |quantity| {
        let mut item = offer.item;
        item.iOpt = quantity;
        item.iTimeLimit = 1; // The client cannot select an expiry.
        Packet::new(
            P_CL2FE_REQ_PC_VENDOR_ITEM_BUY,
            &sP_CL2FE_REQ_PC_VENDOR_ITEM_BUY {
                iNPC_ID: npc_id,
                iVendorID: 665,
                iListID: index as i8,
                Item: item,
                iInvenSlotNum: 40,
            },
        )
        .unwrap()
    };
    let now = util::get_systime_from_sec(1_700_000_000);
    drain(&mut owner);
    for (wallet, quantity) in [(2249, 1), (5000, 2)] {
        state.get_player_mut(1).unwrap().set_taros(wallet);
        assert!(vendor_item_buy(request(quantity), &clients[&1], &mut state, now).is_err());
        assert_eq!(
            drain(&mut owner)[0].id(),
            P_FE2CL_REP_PC_VENDOR_ITEM_BUY_FAIL
        );
        assert_eq!(state.get_player(1).unwrap().get_taros(), wallet);
        assert_eq!(get(&state, ItemLocation::Inven, 40), None);
    }

    vendor_item_buy(request(1), &clients[&1], &mut state, now).unwrap();
    let packets = drain(&mut owner);
    assert_eq!(packets[0].id(), P_FE2CL_REP_PC_VENDOR_ITEM_BUY_SUCC);
    let reply = packets[0]
        .get::<sP_FE2CL_REP_PC_VENDOR_ITEM_BUY_SUCC>()
        .unwrap();
    let expiry = 1_700_000_000 + seconds;
    assert_eq!(
        (reply.iCandy, reply.iInvenSlotNum, reply.Item.iTimeLimit),
        (2750, 40, expiry)
    );
    assert_eq!(state.get_player(1).unwrap().get_taros(), 2750);
    let bought = get(&state, ItemLocation::Inven, 40).unwrap();
    assert_eq!(
        (bought.ty, bought.id, bought.quantity),
        (ItemType::Vehicle, 1, 1)
    );
    assert_eq!(
        bought.get_expiry_time(),
        Some(util::get_systime_from_sec(expiry as u64))
    );
}

#[test]
fn bankers_open_their_own_vault_and_honor_stored_membership_cards() {
    use crate::{entity::NPC, tabledata::tdata_get};

    let (mut state, clients, mut owner, _observer) = fixture();
    let player = state.get_player(1).unwrap();
    let pos = player.get_position();
    let instance = player.instance_id;
    let vendor = tdata_get().get_vendor_data(2587).unwrap();
    let request = |npc_id| {
        Packet::new(
            P_CL2FE_REQ_PC_BANK_OPEN,
            &sP_CL2FE_REQ_PC_BANK_OPEN { iPC_ID: 1, iNPC_ID: npc_id },
        )
        .unwrap()
    };
    let client_map = ClientMap::new(1, &clients);
    for (ty, bank, card) in [
        (2586, 1, 5), (2507, 2, 29), (3124, 3, 30), (3129, 4, 32),
        (1906, 0, 0), (2477, 0, 0), (2554, 0, 0), (2573, 0, 0), (686, 0, 0),
    ] {
        let id = state.entity_map.gen_next_npc_id();
        let npc = NPC::new(id, ty, pos, 0, instance).unwrap();
        state.entity_map.track(Box::new(npc), TickMode::Always);
        if card != 0 {
            assert!(vendor.has_item(card, ItemType::General));
            bank_open(request(id), &client_map, &mut state).unwrap();
            let denied = drain(&mut owner);
            assert_eq!(denied.len(), 1);
            assert_eq!(denied[0].id(), P_FE2CL_REP_PC_BANK_OPEN_FAIL);
            let failure = denied[0].get::<sP_FE2CL_REP_PC_BANK_OPEN_FAIL>().unwrap();
            assert_eq!({ failure.iErrorCode }, 2);
            state.get_player_mut(1).unwrap()
                .set_bank_slot(bank, 199, Some(Item::new(ItemType::General, card))).unwrap();
        }
        bank_open(request(id), &client_map, &mut state).unwrap();
        let opened = drain(&mut owner);
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].id(), P_FE2CL_REP_PC_BANK_OPEN_SUCC);
        let reply = opened[0].get::<sP_FE2CL_REP_PC_BANK_OPEN_SUCC>().unwrap();
        assert_eq!({ reply.iExtraBank }, bank as i32);
        assert_eq!({ reply.aBank[199].iID }, card);
    }

    // The accountant sells memberships but is not an ordinary banker.
    for ty in [2587, 641, 642] {
        let id = state.entity_map.gen_next_npc_id();
        let npc = NPC::new(id, ty, pos, 0, instance).unwrap();
        state.entity_map.track(Box::new(npc), TickMode::Always);
        assert!(bank_open(request(id), &client_map, &mut state).is_err());
        assert_eq!(drain(&mut owner)[0].id(), P_FE2CL_REP_PC_BANK_OPEN_FAIL);
    }
}

#[tokio::test]
async fn nano_converter_validates_ownership_price_target_style_and_stack_before_use() {
    use super::handle_packet;
    use crate::{entity::{Combatant, NPC}, enums::CombatStyle, tabledata::tdata_get};
    use std::sync::Arc;
    use tokio::sync::Mutex;

    let (mut state, clients, mut owner, mut observer) = fixture();
    let player = state.get_player_mut(1).unwrap();
    player.set_taros(600000);
    player.unlock_nano(1).unwrap().tune(Some(1));
    player.change_nano(0, Some(1)).unwrap();
    let position = player.get_position();
    let instance = player.instance_id;
    let npc_id = state.entity_map.gen_next_npc_id();
    let npc = NPC::new(npc_id, 1982, position, 0, instance).unwrap();
    state.entity_map.track(Box::new(npc), TickMode::Always);
    let offer = tdata_get().get_vendor_data(1982).unwrap().as_arr().unwrap()[22];
    assert_eq!((offer.item.iType, offer.item.iID, offer.fBuyCost), (7, 184, 200000.0));
    assert_eq!(tdata_get().get_item_stats(184, ItemType::General).unwrap().max_stack_size, 3);
    let state = Arc::new(Mutex::new(state));
    let send = |pkt| handle_packet(pkt, 1, &clients, state.clone());
    let mut item = offer.item;
    item.iOpt = 3;
    drain(&mut owner);
    send(Packet::new(P_CL2FE_REQ_PC_VENDOR_ITEM_BUY, &sP_CL2FE_REQ_PC_VENDOR_ITEM_BUY {
        iNPC_ID: npc_id, iVendorID: 1982, iListID: 22, Item: item, iInvenSlotNum: 48,
    }).unwrap()).await.unwrap();
    assert_eq!(drain(&mut owner)[0].id(), P_FE2CL_REP_PC_VENDOR_ITEM_BUY_SUCC);
    assert_eq!(state.lock().await.get_player(1).unwrap().get_taros(), 0);
    let words = |values: &[i32]| values.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>();
    let request = |values: &[i32]| Packet::from_payload(P_CL2FE_REQ_NANO_CONVERT, &words(values)).unwrap();
    assert_eq!(P_CL2FE_REQ_NANO_CONVERT as u32, 0x130000b2);
    assert!(send(request(&[48, 1, 0])).await.is_err());
    assert_eq!(drain(&mut owner)[0].read_bytes(), words(&[0x31000157, 1]));
    state.lock().await.get_player_mut(1).unwrap().activate_nano(0).unwrap();
    for bad in [&[48, 1][..], &[48, 1, 0, 1], &[-1, 1, 0], &[47, 1, 0],
        &[48, 2, 0], &[48, 65537, 0], &[48, 1, 1], &[48, 1, 3], &[48, 1, -1]] {
        assert!(send(request(bad)).await.is_err());
        assert_eq!(drain(&mut owner)[0].read_bytes(), words(&[0x31000157, 1]));
    }
    drain(&mut observer);
    for (count, style) in [(2, CombatStyle::Adaptium), (1, CombatStyle::Cosmix), (0, CombatStyle::Blastons)] {
        send(request(&[48, 1, style as i32])).await.unwrap();
        let stack = if count == 0 { 0 } else { 7 | (184 << 16) };
        assert_eq!(drain(&mut owner)[0].read_bytes(), words(&[0x31000156, 48, stack, count, 0, 1, style as i32]));
        let state = state.lock().await;
        let player = state.get_player(1).unwrap();
        assert_eq!(Combatant::get_style(player), Some(style));
        assert_eq!(player.get_active_nano().unwrap().selected_skill, Some(1));
        let packed = ((style as i16 + 1) << 8) | 150;
        assert_eq!({ player.nano_data.as_bank()[1].iStamina }, packed);
        assert_eq!({ player.get_appearance_data().Nano.iStamina }, packed);
        let updates = drain(&mut observer);
        assert_eq!(updates[0].id(), P_FE2CL_NANO_ACTIVE);
        assert_eq!({ updates[0].get::<sP_FE2CL_NANO_ACTIVE>().unwrap().Nano.iStamina }, packed);
    }
    assert!(send(request(&[48, 1, 0])).await.is_err());
}

#[tokio::test]
async fn nano_summoner_purchase_and_use_apply_one_atomic_preset_away_from_a_station() {
    use super::handle_packet;
    use crate::{
        entity::{Combatant, NPC},
        enums::BuffType,
        tabledata::tdata_get,
    };
    use std::sync::Arc;
    use tokio::sync::Mutex;

    let (mut state, clients, mut owner, mut observer) = fixture();
    let player = state.get_player_mut(1).unwrap();
    player.set_taros(12000);
    for (id, skill) in [(42, 4), (1, 1)] {
        player.unlock_nano(id).unwrap();
        player.tune_nano(id, Some(skill)).unwrap();
    }
    player.change_nano(0, Some(42)).unwrap();
    player.activate_nano(0).unwrap();
    let buff = tdata_get().get_skill(4).unwrap().get_buff_id().unwrap();
    let pos = player.get_position();
    let instance = player.instance_id;
    let npc_id = state.entity_map.gen_next_npc_id();
    let npc = NPC::new(npc_id, 1982, pos, 0, instance).unwrap();
    state.entity_map.track(Box::new(npc), TickMode::Always);
    let offer = tdata_get().get_vendor_data(1982).unwrap().as_arr().unwrap()[21];
    assert_eq!(
        (offer.item.iType, offer.item.iID, offer.fBuyCost),
        (7, 183, 1000.0)
    );
    assert_eq!(
        tdata_get()
            .get_item_stats(183, ItemType::General)
            .unwrap()
            .max_stack_size,
        10
    );
    let state = Arc::new(Mutex::new(state));
    let send = |pkt| handle_packet(pkt, 1, &clients, state.clone());
    let buy = |quantity| {
        let mut item = offer.item;
        item.iOpt = quantity;
        Packet::new(
            P_CL2FE_REQ_PC_VENDOR_ITEM_BUY,
            &sP_CL2FE_REQ_PC_VENDOR_ITEM_BUY {
                iNPC_ID: npc_id,
                iVendorID: 1982,
                iListID: 21,
                Item: item,
                iInvenSlotNum: 49,
            },
        )
        .unwrap()
    };
    drain(&mut owner);
    drain(&mut observer);
    assert!(send(buy(11)).await.is_err());
    assert_eq!(
        drain(&mut owner)[0].id(),
        P_FE2CL_REP_PC_VENDOR_ITEM_BUY_FAIL
    );
    send(buy(2)).await.unwrap();
    assert_eq!(
        drain(&mut owner)[0].id(),
        P_FE2CL_REP_PC_VENDOR_ITEM_BUY_SUCC
    );
    assert_eq!(state.lock().await.get_player(1).unwrap().get_taros(), 10000);
    // Independent wire vectors include ID, inventory slot, sItemBase, three IDs and active slot.
    let words = |values: &[i32]| {
        values
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect::<Vec<_>>()
    };
    let preset = |ids: [i32; 3]| {
        Packet::from_payload(
            P_CL2FE_REQ_NANO_PRESET,
            &words(&[49, ids[0], ids[1], ids[2]]),
        )
        .unwrap()
    };
    assert_eq!(P_CL2FE_REQ_NANO_PRESET as u32, 0x130000b1);
    send(preset([42, 1, 0])).await.unwrap();
    assert_eq!(
        drain(&mut owner)[0].read_bytes(),
        words(&[0x31000154, 49, 7 | (183 << 16), 1, 0, 42, 1, 0, 0,])
    );
    assert!(state
        .lock()
        .await
        .get_player(1)
        .unwrap()
        .has_buff(buff, Some(BuffType::Nano)));
    assert!(drain(&mut observer).is_empty());
    assert!(send(preset([42, 1, 0])).await.is_err());
    assert_eq!(drain(&mut owner)[0].read_bytes(), words(&[0x31000155, 1]));
    send(preset([1, 42, 0])).await.unwrap();
    assert_eq!(
        drain(&mut owner)[0].read_bytes(),
        words(&[0x31000154, 49, 0, 0, 0, 1, 42, 0, -1,])
    );
    assert_eq!(drain(&mut observer)[0].id(), P_FE2CL_NANO_ACTIVE);
    let state = state.lock().await;
    assert_eq!(get(&state, ItemLocation::Inven, 49), None);
    let player = state.get_player(1).unwrap();
    assert!(!player.has_buff(buff, Some(BuffType::Nano)));
    assert_eq!(player.nano_data.as_slots(), [1, 42, 0]);
    assert_eq!(player.get_active_nano_slot(), None);
}

#[test]
fn nano_summoner_invalid_requests_leave_equipment_and_inventory_intact() {
    use super::nano::nano_preset;
    let (mut state, clients, mut owner, mut observer) = fixture();
    let player = state.get_player_mut(1).unwrap();
    player.unlock_nano(1).unwrap().tune(Some(1));
    player.unlock_nano(2).unwrap();
    let summoner = Some(Item::new(ItemType::General, ID_NANO_SUMMONER));
    put(&mut state, ItemLocation::Inven, 3, summoner);
    put(&mut state, ItemLocation::Inven, 4, Some(stack(3)));
    let mut invalid_stack = summoner.unwrap();
    invalid_stack.quantity = 11;
    put(&mut state, ItemLocation::Inven, 6, Some(invalid_stack));
    drain(&mut owner);
    drain(&mut observer);
    let request = |slot, nanos| {
        Packet::new(
            P_CL2FE_REQ_NANO_PRESET,
            &NanoPresetRequest {
                inventory_slot: slot,
                nanos,
            },
        )
        .unwrap()
    };
    for packet in [
        request(3, [0, 1, 1]),
        request(3, [1, 0, 2]),
        request(3, [1, 3, 0]),
        request(3, [65537, 0, 0]),
        request(3, [1, -1, 0]),
        request(4, [1, 0, 0]),
        request(5, [1, 0, 0]),
        request(6, [1, 0, 0]),
        request(-1, [1, 0, 0]),
        request(50, [1, 0, 0]),
        Packet::from_payload(P_CL2FE_REQ_NANO_PRESET, &[0; 15]).unwrap(),
        Packet::from_payload(P_CL2FE_REQ_NANO_PRESET, &[0; 17]).unwrap(),
    ] {
        assert!(nano_preset(packet, &clients[&1], &mut state).is_err());
        assert_eq!(drain(&mut owner)[0].id(), P_FE2CL_REP_NANO_PRESET_FAIL);
    }
    let player = state.get_player_mut(1).unwrap();
    player.trade_id = Some(uuid::Uuid::new_v4());
    assert!(nano_preset(request(3, [1, 0, 0]), &clients[&1], &mut state).is_err());
    let player = state.get_player_mut(1).unwrap();
    player.trade_id = None;
    player.set_hp(0);
    assert!(nano_preset(request(3, [1, 0, 0]), &clients[&1], &mut state).is_err());
    assert!(drain(&mut observer).is_empty());
    assert_eq!(get(&state, ItemLocation::Inven, 3), summoner);
    assert_eq!(get(&state, ItemLocation::Inven, 4), Some(stack(3)));
    assert_eq!(state.get_player(1).unwrap().nano_data.as_slots(), [0; 3]);
}

#[test]
fn bank_moves_and_expiry_are_preserved() {
    let (mut state, clients, _owner, _observer) = fixture();
    let mut timed = shirt(2);
    timed.set_expiry_time(
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(2_000_000_000),
    );
    put(&mut state, ItemLocation::Inven, 0, Some(timed));
    assert!(mv(&mut state, &clients, (INV, 0), (3, 4)));
    assert_eq!(get(&state, ItemLocation::Bank, 4), Some(timed));
    assert!(mv(&mut state, &clients, (3, 4), (EQ, UB)));
    assert_eq!(get(&state, ItemLocation::Equip, UB as usize), Some(timed));
    assert_eq!(get(&state, ItemLocation::Bank, 4), None);
}
