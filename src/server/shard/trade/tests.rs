use super::*;
use crate::{
    chunk::{ChunkCoords, InstanceID, TickMode},
    entity::Player,
    item::Item,
    net::{ClientMessage, ClientMetadata, ClientType, FFClient},
    tabledata::{tdata_get, tdata_init},
    Position,
};
use std::collections::HashMap;
type Rx = tokio::sync::mpsc::UnboundedReceiver<ClientMessage>;
fn fixture() -> (ShardServerState, HashMap<usize, FFClient>, Rx, Rx) {
    tdata_init().unwrap();
    let mut state = ShardServerState::default();
    let mut clients = HashMap::new();
    let mut receivers = Vec::new();
    let pos = Position {
        x: 200_000,
        y: 200_000,
        z: 0,
    };
    for id in [1, 2] {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let client = FFClient::new(
            tx,
            ClientMetadata::new(
                format!("127.0.0.1:{}", 39390 + id).parse().unwrap(),
                Some(ClientType::GameClient {
                    account_id: id as i64,
                    serial_key: id as i64,
                    pc_id: Some(id),
                }),
            ),
        );
        let mut player = Player::new(id as i64, 0);
        player.set_player_id(id);
        player.set_position(pos);
        player.set_client(client.clone());
        player.set_taros(1000);
        let entity = Box::new(player);
        let eid = entity.get_id();
        state.entity_map.track(entity, TickMode::Always);
        state.entity_map.update(
            eid,
            Some(ChunkCoords::from_pos_inst(pos, InstanceID::default())),
            false,
        );
        clients.insert(id as usize, client);
        receivers.push(rx);
    }
    (state, clients, receivers.remove(0), receivers.remove(0))
}
fn drain(rx: &mut Rx) -> Vec<Packet> {
    std::iter::from_fn(|| match rx.try_recv().ok()? {
        ClientMessage::SendPacket(p) => Some(p),
        _ => None,
    })
    .collect()
}
fn offer(
    state: &mut ShardServerState,
    clients: &HashMap<usize, FFClient>,
    to: i32,
) -> FFResult<()> {
    trade_offer(
        Packet::new(
            P_CL2FE_REQ_PC_TRADE_OFFER,
            &sP_CL2FE_REQ_PC_TRADE_OFFER {
                iID_Request: 1,
                iID_From: 1,
                iID_To: to,
            },
        )
        .unwrap(),
        &ClientMap::new(1, clients),
        state,
    )
}
fn accept(state: &mut ShardServerState, clients: &HashMap<usize, FFClient>) -> FFResult<()> {
    trade_offer_accept(
        Packet::new(
            P_CL2FE_REQ_PC_TRADE_OFFER_ACCEPT,
            &sP_CL2FE_REQ_PC_TRADE_OFFER_ACCEPT {
                iID_Request: 2,
                iID_From: 1,
                iID_To: 2,
            },
        )
        .unwrap(),
        &ClientMap::new(2, clients),
        state,
    )
}
#[test]
fn self_offer_and_replayed_accept_cannot_corrupt_trade() {
    let (mut state, clients, mut a, mut b) = fixture();
    assert!(offer(&mut state, &clients, 1).is_err());
    assert!(state.ongoing_trades.is_empty());
    drain(&mut a);
    offer(&mut state, &clients, 2).unwrap();
    assert_eq!(drain(&mut b)[0].id(), P_FE2CL_REP_PC_TRADE_OFFER);
    accept(&mut state, &clients).unwrap();
    assert_eq!(drain(&mut a)[0].id(), P_FE2CL_REP_PC_TRADE_OFFER_SUCC);
    assert_eq!(drain(&mut b)[0].id(), P_FE2CL_REP_PC_TRADE_OFFER_SUCC);
    let id = state.get_player(1).unwrap().trade_id;
    assert!(accept(&mut state, &clients).is_err());
    assert_eq!(state.get_player(1).unwrap().trade_id, id);
    assert_eq!(state.get_player(2).unwrap().trade_id, id);
    assert_eq!(state.ongoing_trades.len(), 1);
}
#[test]
fn decline_cancel_and_late_accept_leave_inventory_intact() {
    let (mut state, clients, mut a, mut b) = fixture();
    offer(&mut state, &clients, 2).unwrap();
    drain(&mut b);
    trade_offer_refusal(
        Packet::new(
            P_CL2FE_REQ_PC_TRADE_OFFER_REFUSAL,
            &sP_CL2FE_REQ_PC_TRADE_OFFER_REFUSAL {
                iID_Request: 2,
                iID_From: 1,
                iID_To: 2,
            },
        )
        .unwrap(),
        &ClientMap::new(2, &clients),
        &mut state,
    )
    .unwrap();
    assert_eq!(drain(&mut a)[0].id(), P_FE2CL_REP_PC_TRADE_OFFER_REFUSAL);
    assert!(accept(&mut state, &clients).is_err());
    drain(&mut b);
    offer(&mut state, &clients, 2).unwrap();
    drain(&mut b);
    trade_offer_cancel(
        Packet::new(
            P_CL2FE_REQ_PC_TRADE_OFFER_CANCEL,
            &sP_CL2FE_REQ_PC_TRADE_OFFER_CANCEL {
                iID_Request: 1,
                iID_From: 1,
                iID_To: 2,
            },
        )
        .unwrap(),
        &ClientMap::new(1, &clients),
        &mut state,
    )
    .unwrap();
    assert_eq!(drain(&mut a)[0].id(), P_FE2CL_REP_PC_TRADE_OFFER_CANCEL);
    assert_eq!(drain(&mut b)[0].id(), P_FE2CL_REP_PC_TRADE_OFFER_CANCEL);
    assert!(accept(&mut state, &clients).is_err());
    assert!(state.ongoing_trades.is_empty());
    assert_eq!(state.get_player(1).unwrap().get_taros(), 1000);
}
fn item() -> Item {
    let id = (1..=i16::MAX)
        .find(|id| {
            tdata_get()
                .get_item_stats(*id, ItemType::General)
                .is_ok_and(|s| s.tradeable)
        })
        .unwrap();
    let mut item = Item::new(ItemType::General, id);
    item.quantity = 5;
    item
}
#[test]
fn excessive_and_forged_registration_are_rejected_without_partial_offer() {
    let (mut state, clients, mut a, mut b) = fixture();
    let item = item();
    state
        .get_player_mut(1)
        .unwrap()
        .set_item(ItemLocation::Inven, 0, Some(item))
        .unwrap();
    offer(&mut state, &clients, 2).unwrap();
    accept(&mut state, &clients).unwrap();
    drain(&mut a);
    drain(&mut b);
    for quantity in [6, 65536, i32::MAX] {
        let req = sP_CL2FE_REQ_PC_TRADE_ITEM_REGISTER {
            iID_Request: 1,
            iID_From: 1,
            iID_To: 2,
            Item: sItemTrade {
                iType: item.ty as i16,
                iID: item.id,
                iOpt: quantity,
                iInvenNum: 0,
                iSlotNum: 0,
            },
        };
        assert!(trade_item_register(
            Packet::new(P_CL2FE_REQ_PC_TRADE_ITEM_REGISTER, &req).unwrap(),
            &ClientMap::new(1, &clients),
            &mut state
        )
        .is_err());
        assert_eq!(
            drain(&mut a)[0].id(),
            P_FE2CL_REP_PC_TRADE_ITEM_REGISTER_FAIL
        );
        assert!(drain(&mut b).is_empty());
        assert_eq!(
            *state
                .get_player(1)
                .unwrap()
                .get_item(ItemLocation::Inven, 0)
                .unwrap(),
            Some(item)
        );
    }
    let id = state.get_player(1).unwrap().trade_id.unwrap();
    let trade = state.ongoing_trades.get_mut(&id).unwrap();
    assert_eq!(trade.add_item_checked(1, 0, 0, 5, 5).unwrap(), 5);
    assert!(trade.add_item_checked(1, 1, 0, 1, 5).is_err());
    assert_eq!(trade.remove_item(1, 0).unwrap(), (0, 0));
}
#[test]
fn accepted_cancel_and_missing_context_are_safe() {
    let (mut state, clients, mut a, mut b) = fixture();
    offer(&mut state, &clients, 2).unwrap();
    accept(&mut state, &clients).unwrap();
    drain(&mut a);
    drain(&mut b);
    let request = Packet::new(
        P_CL2FE_REQ_PC_TRADE_CONFIRM_CANCEL,
        &sP_CL2FE_REQ_PC_TRADE_CONFIRM_CANCEL {
            iID_Request: 1,
            iID_From: 1,
            iID_To: 2,
        },
    )
    .unwrap();
    trade_confirm_cancel(request.clone(), &ClientMap::new(1, &clients), &mut state).unwrap();
    assert_eq!(drain(&mut b)[0].id(), P_FE2CL_REP_PC_TRADE_CONFIRM_CANCEL);
    assert!(state.ongoing_trades.is_empty());
    assert!(state.get_player(1).unwrap().trade_id.is_none());
    assert!(state.get_player(2).unwrap().trade_id.is_none());
    assert!(trade_confirm_cancel(request, &ClientMap::new(1, &clients), &mut state).is_err());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn repeated_completed_trades_survive_later_ticks_and_database_reload() {
    use crate::database::{open_test_sqlite, DbImpl};
    let (mut state, clients, mut a, mut b) = fixture();
    std::fs::create_dir_all("target/exchange-tests").unwrap();
    let path = format!("target/exchange-tests/repeated-{}.db", Uuid::new_v4());
    let db = open_test_sqlite(&path).await;
    let mut accounts = Vec::new();
    let traded = item();
    state.get_player_mut(1).unwrap().set_item(ItemLocation::Inven, 0, Some(traded)).unwrap();
    for (id, name) in [(1, "From"), (2, "To")] {
        let account = db.create_account(&format!("repeat_{id}"), "isolated-test-hash").await.unwrap();
        let player = state.get_player_mut(id).unwrap();
        player.first_name = "Trade".to_owned(); player.last_name = name.to_owned();
        db.init_player(account.id, player).await.unwrap();
        accounts.push(account.id);
    }
    let started = std::time::SystemTime::now();
    let shard = std::sync::Arc::new(tokio::sync::Mutex::new(state));
    for round in 0..16 {
        let mut state = shard.lock().await;
        offer(&mut state, &clients, 2).unwrap();
        accept(&mut state, &clients).unwrap();
        let sender = if round % 2 == 0 { 1 } else { 2 };
        let request = sP_CL2FE_REQ_PC_TRADE_ITEM_REGISTER {
            iID_Request: sender, iID_From: 1, iID_To: 2,
            Item: sItemTrade { iType: traded.ty as i16, iID: traded.id,
                iOpt: traded.quantity as i32, iInvenNum: 0, iSlotNum: 4 },
        };
        trade_item_register(Packet::new(P_CL2FE_REQ_PC_TRADE_ITEM_REGISTER, &request).unwrap(),
            &ClientMap::new(sender as usize, &clients), &mut state).unwrap();
        trade_cash_register(Packet::new(P_CL2FE_REQ_PC_TRADE_CASH_REGISTER,
            &sP_CL2FE_REQ_PC_TRADE_CASH_REGISTER { iID_Request: sender, iID_From: 1, iID_To: 2, iCandy: 25 }).unwrap(),
            &ClientMap::new(sender as usize, &clients), &mut state).unwrap();
        drain(&mut a); drain(&mut b);
        drop(state);
        // Alternate final confirmer; resolve must preserve caller/item orientation.
        trade_confirm_with_db(&ClientMap::new(sender as usize, &clients), &shard, &db).await.unwrap();
        trade_confirm_with_db(&ClientMap::new((3 - sender) as usize, &clients), &shard, &db).await.unwrap();
        assert_eq!(drain(&mut a).last().unwrap().id(), P_FE2CL_REP_PC_TRADE_CONFIRM_SUCC);
        assert_eq!(drain(&mut b).last().unwrap().id(), P_FE2CL_REP_PC_TRADE_CONFIRM_SUCC);
        let mut state = shard.lock().await;
        assert!(state.ongoing_trades.is_empty());
        for id in [1, 2] {
            assert!(state.get_player(id).unwrap().trade_id.is_none());
            Player::tick(&mut state, id, &(started + std::time::Duration::from_secs((round + 1) * 30)));
            let player = state.get_player(id).unwrap();
            assert!(player.get_client().is_some());
            let owns_item = id != sender;
            assert_eq!(*player.get_item(ItemLocation::Inven, 0).unwrap(), owns_item.then_some(traded));
            let expected_wallet = if round % 2 == 1 { 1000 } else if id == 1 { 975 } else { 1025 };
            assert_eq!(player.get_taros(), expected_wallet);
            let loaded = db.load_player(accounts[(id - 1) as usize], id as i64).await.unwrap().unwrap();
            assert_eq!(loaded.get_taros(), expected_wallet);
            assert_eq!(*loaded.get_item(ItemLocation::Inven, 0).unwrap(), owns_item.then_some(traded));
        }
        drain(&mut a); drain(&mut b);
        drop(state);
        assert!(trade_confirm_with_db(&ClientMap::new(sender as usize, &clients), &shard, &db).await.is_err());
    }
    let mut exchange = {
        let mut state = shard.lock().await;
        let exchange = Exchange::new(&shard, &[state.get_player(1).unwrap()]);
        state.get_player_mut(1).unwrap().set_taros(999);
        exchange
    };
    exchange.after[0].set_taros(777);
    assert!(exchange.commit(&db).await.is_err());
    assert_eq!(shard.lock().await.get_player(1).unwrap().get_taros(), 999);
    assert_eq!(db.load_player(accounts[0], 1).await.unwrap().unwrap().get_taros(), 1000);

    drop(db);
    // The SQLite worker closes the last file handle asynchronously on Windows.
    for attempt in 0..50 {
        match std::fs::remove_file(&path) {
            Ok(()) => break,
            Err(e) if attempt < 49 && e.raw_os_error() == Some(32) => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(e) => panic!("Failed to remove {path}: {e}"),
        }
    }
}
