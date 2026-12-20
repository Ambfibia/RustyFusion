use uuid::Uuid;

use crate::{
    database::{db_get, Database, DbImpl, Exchange},
    defines::*,
    entity::{Entity, EntityID},
    enums::*,
    error::*,
    net::{
        packet::{PacketID::*, *},
        ClientMap,
    },
    state::ShardServerState,
    trade::TradeContext,
};

pub fn trade_offer(pkt: Packet, clients: &ClientMap, state: &mut ShardServerState) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_TRADE_OFFER = pkt.get()?;
    (|| {
        let client = clients.get_sender();
        let pc_id = client.get_player_id()?;
        if pkt.iID_From != pc_id || pkt.iID_To == pc_id {
            return Err(FFError::build(
                Severity::Warning,
                "Invalid trade participants".to_owned(),
            ));
        }
        state.entity_map.validate_proximity(
            &[EntityID::Player(pc_id), EntityID::Player(pkt.iID_To)],
            RANGE_INTERACT,
        )?;

        let player = state.get_player_mut(pc_id)?;
        if player.trade_id.is_some() {
            return Err(FFError::build(
                Severity::Warning,
                format!("From player {} already trading", player.get_player_id()),
            ));
        }

        let other_pc_id = pkt.iID_To;
        let other_player = state.get_player(other_pc_id)?;
        if other_player.trade_id.is_some() {
            return Err(FFError::build(
                Severity::Warning,
                format!("To player {} already trading", other_player.get_player_id()),
            ));
        }

        let other_client = other_player.get_client().ok_or_else(|| {
            FFError::build(Severity::Warning, "Trade peer disconnected".to_owned())
        })?;
        let resp = sP_FE2CL_REP_PC_TRADE_OFFER {
            iID_Request: pc_id,
            iID_From: pc_id,
            iID_To: other_pc_id,
        };

        other_client.send_packet(P_FE2CL_REP_PC_TRADE_OFFER, &resp);

        // to avoid other clients making offers on our behalf
        let player = state.get_player_mut(pc_id)?;
        player.trade_offered_to = Some(other_pc_id);
        Ok(())
    })()
    .catch_fail(|| {
        let client = clients.get_sender();
        let resp = sP_FE2CL_REP_PC_TRADE_OFFER_REFUSAL {
            iID_Request: pkt.iID_Request,
            iID_From: pkt.iID_From,
            iID_To: pkt.iID_To,
        };
        client.send_packet(P_FE2CL_REP_PC_TRADE_OFFER_REFUSAL, &resp);
    })
}

pub fn trade_offer_accept(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_TRADE_OFFER_ACCEPT = pkt.get()?;

    (|| {
        let trade_id = Uuid::new_v4();

        let pc_id = clients.get_sender().get_player_id()?;
        let pc_id_other = pkt.iID_From;

        if pc_id_other == pc_id || pkt.iID_To != pc_id {
            return Err(FFError::build(
                Severity::Warning,
                "Invalid trade acceptance".to_owned(),
            ));
        }
        state.entity_map.validate_proximity(
            &[EntityID::Player(pc_id), EntityID::Player(pc_id_other)],
            RANGE_INTERACT,
        )?;
        let player_to = state.get_player(pc_id)?;
        if player_to.trade_id.is_some() || state.get_player(pc_id_other)?.trade_id.is_some() {
            return Err(FFError::build(
                Severity::Warning,
                "Player already trading".to_owned(),
            ));
        }
        let accepting_client = player_to.get_client().ok_or_else(|| {
            FFError::build(Severity::Warning, "Trade recipient disconnected".to_owned())
        })?;
        let other_client = state.get_player(pc_id_other)?.get_client().ok_or_else(|| {
            FFError::build(Severity::Warning, "Trade sender disconnected".to_owned())
        })?;
        let player_from = state.get_player_mut(pc_id_other)?;
        if player_from.trade_offered_to != Some(pc_id) {
            return Err(FFError::build(
                Severity::Info,
                format!("Trade offer from {} to {} expired", pkt.iID_From, pc_id),
            ));
        } else {
            player_from.trade_offered_to = None;
        }
        player_from.trade_id = Some(trade_id);

        let resp = sP_FE2CL_REP_PC_TRADE_OFFER_SUCC {
            iID_Request: pc_id,
            iID_From: pc_id_other,
            iID_To: pc_id,
        };

        other_client.send_packet(P_FE2CL_REP_PC_TRADE_OFFER_SUCC, &resp);
        accepting_client.send_packet(P_FE2CL_REP_PC_TRADE_OFFER_SUCC, &resp);

        let player_to = state.get_player_mut(pc_id)?;
        player_to.trade_id = Some(trade_id);

        state
            .ongoing_trades
            .insert(trade_id, TradeContext::new(pc_id_other, pc_id));

        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_TRADE_OFFER_ABORT {
            iID_Request: pkt.iID_Request,
            iID_From: pkt.iID_From,
            iID_To: pkt.iID_To,
            iErrorCode: unused!(),
        };

        clients
            .get_sender()
            .send_packet(P_FE2CL_REP_PC_TRADE_OFFER_ABORT, &resp);
    })
}

pub fn trade_offer_refusal(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pkt: &sP_CL2FE_REQ_PC_TRADE_OFFER_REFUSAL = pkt.get()?;

    let pc_id = client.get_player_id()?;
    let pc_id_other = pkt.iID_From;

    let player_from = state.get_player_mut(pc_id_other)?;
    if player_from.trade_offered_to != Some(pc_id) {
        return Err(FFError::build(
            Severity::Info,
            format!("Trade offer from {} to {} expired", pkt.iID_From, pc_id),
        ));
    } else {
        player_from.trade_offered_to = None;
    }

    let resp = sP_FE2CL_REP_PC_TRADE_OFFER_REFUSAL {
        iID_Request: pc_id,
        iID_From: pc_id_other,
        iID_To: pc_id,
    };

    let other_client = state
        .get_player(resp.iID_From)?
        .get_client()
        .ok_or_else(|| FFError::build(Severity::Warning, "Trade peer disconnected".to_owned()))?;

    other_client.send_packet(P_FE2CL_REP_PC_TRADE_OFFER_REFUSAL, &resp);
    Ok(())
}

pub fn trade_offer_cancel(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pkt: &sP_CL2FE_REQ_PC_TRADE_OFFER_CANCEL = pkt.get()?;
    let pc_id = client.get_player_id()?;
    let player = state.get_player_mut(pc_id)?;
    if pkt.iID_From != pc_id || player.trade_offered_to != Some(pkt.iID_To) {
        return Err(FFError::build(
            Severity::Warning,
            "Trade offer expired".to_owned(),
        ));
    }
    player.trade_offered_to = None;
    let resp = sP_FE2CL_REP_PC_TRADE_OFFER_CANCEL {
        iID_Request: pc_id,
        iID_From: pc_id,
        iID_To: pkt.iID_To,
    };
    client.send_packet(P_FE2CL_REP_PC_TRADE_OFFER_CANCEL, &resp);
    if let Ok(peer) = state.get_player(pkt.iID_To) {
        if let Some(peer) = peer.get_client() {
            peer.send_packet(P_FE2CL_REP_PC_TRADE_OFFER_CANCEL, &resp);
        }
    }
    Ok(())
}

pub fn trade_cash_register(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_TRADE_CASH_REGISTER = pkt.get()?;

    (|| {
        let client = clients.get_sender();
        let pc_id = client.get_player_id()?;
        let player = state.get_player(pc_id)?;
        let trade_id = player.trade_id.ok_or(FFError::build(
            Severity::Warning,
            format!("Player {} is not trading", player.get_player_id()),
        ))?;

        let req_taros = pkt.iCandy as u32;
        if player.get_taros() < req_taros {
            return Err(FFError::build(
                Severity::Warning,
                format!(
                    "Player doesn't have enough taros ({} < {})",
                    player.get_taros(),
                    req_taros
                ),
            ));
        }

        let trade = state
            .ongoing_trades
            .get_mut(&trade_id)
            .ok_or_else(|| FFError::build(Severity::Warning, "Trade expired".to_owned()))?;
        trade.set_taros(pc_id, req_taros)?;

        let resp = sP_FE2CL_REP_PC_TRADE_CASH_REGISTER_SUCC {
            iID_Request: pc_id,
            iID_From: trade.get_id_from(),
            iID_To: trade.get_id_to(),
            iCandy: req_taros as i32,
        };
        let other_id = trade.get_other_id(pc_id)?;
        let other_client = state.get_player(other_id)?.get_client().ok_or_else(|| {
            FFError::build(Severity::Warning, "Trade peer disconnected".to_owned())
        })?;
        other_client.send_packet(P_FE2CL_REP_PC_TRADE_CASH_REGISTER_SUCC, &resp);
        client.send_packet(P_FE2CL_REP_PC_TRADE_CASH_REGISTER_SUCC, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let client = clients.get_sender();
        let resp = sP_FE2CL_REP_PC_TRADE_CASH_REGISTER_FAIL {
            iID_Request: pkt.iID_Request,
            iID_From: pkt.iID_From,
            iID_To: pkt.iID_To,
            iErrorCode: unused!(),
        };

        client.send_packet(P_FE2CL_REP_PC_TRADE_CASH_REGISTER_FAIL, &resp);
    })
}

pub fn trade_item_register(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_TRADE_ITEM_REGISTER = pkt.get()?;

    (|| {
        let client = clients.get_sender();
        let pc_id = client.get_player_id()?;
        let player = state.get_player(pc_id)?;
        let trade_id = player.trade_id.ok_or(FFError::build(
            Severity::Warning,
            format!("Player {} is not trading", player.get_player_id()),
        ))?;

        // client sends an iOpt of 0 for unstackables
        let quantity = if pkt.Item.iOpt > 0 {
            u16::try_from(pkt.Item.iOpt).map_err(|_| {
                FFError::build(Severity::Warning, "Invalid trade quantity".to_owned())
            })?
        } else {
            1
        };

        let inven_slot_num = pkt.Item.iInvenNum as usize;
        let item = player
            .get_item(ItemLocation::Inven, inven_slot_num)?
            .ok_or(FFError::build(
                Severity::Warning,
                format!(
                    "Player {} tried to trade nothing (slot {})",
                    pc_id, inven_slot_num
                ),
            ))?;

        if !item.get_stats()?.tradeable {
            return Err(FFError::build(
                Severity::Warning,
                format!("Item not tradeable: {:?}", item),
            ));
        }
        if pkt.Item.iID != item.id || pkt.Item.iType != item.ty as i16 {
            return Err(FFError::build(
                Severity::Warning,
                "Trade item identity mismatch".to_owned(),
            ));
        }

        let trade = state
            .ongoing_trades
            .get_mut(&trade_id)
            .ok_or_else(|| FFError::build(Severity::Warning, "Trade expired".to_owned()))?;
        let trade_slot_num = pkt.Item.iSlotNum as usize;
        let quantity_left = item.quantity
            - trade.add_inventory_item(pc_id, trade_slot_num, inven_slot_num, quantity, item)?;

        let resp = sP_FE2CL_REP_PC_TRADE_ITEM_REGISTER_SUCC {
            iID_Request: pc_id,
            iID_From: trade.get_id_from(),
            iID_To: trade.get_id_to(),
            TradeItem: pkt.Item,
            InvenItem: sItemTrade {
                iOpt: quantity_left as i32,
                ..pkt.Item
            },
        };

        let other_id = trade.get_other_id(pc_id)?;
        let other_client = state.get_player(other_id)?.get_client().ok_or_else(|| {
            FFError::build(Severity::Warning, "Trade peer disconnected".to_owned())
        })?;
        other_client.send_packet(P_FE2CL_REP_PC_TRADE_ITEM_REGISTER_SUCC, &resp);
        client.send_packet(P_FE2CL_REP_PC_TRADE_ITEM_REGISTER_SUCC, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let client = clients.get_sender();
        let resp = sP_FE2CL_REP_PC_TRADE_ITEM_REGISTER_FAIL {
            iID_Request: pkt.iID_Request,
            iID_From: pkt.iID_From,
            iID_To: pkt.iID_To,
            iErrorCode: unused!(),
        };

        client.send_packet(P_FE2CL_REP_PC_TRADE_ITEM_REGISTER_FAIL, &resp);
    })
}

pub fn trade_item_unregister(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_TRADE_ITEM_UNREGISTER = pkt.get()?;

    (|| {
        let client = clients.get_sender();
        let pc_id = client.get_player_id()?;
        let player = state.get_player(pc_id)?;
        let trade_id = player.trade_id.ok_or(FFError::build(
            Severity::Warning,
            format!("Player {} is not trading", player.get_player_id()),
        ))?;

        let trade = state
            .ongoing_trades
            .get_mut(&trade_id)
            .ok_or_else(|| FFError::build(Severity::Warning, "Trade expired".to_owned()))?;
        let from_id = trade.get_id_from();
        let to_id = trade.get_id_to();
        let other_pc_id = trade.get_other_id(pc_id)?;

        let trade_slot_num = pkt.Item.iSlotNum as usize;
        let (quantity_left, inven_slot_num) = trade.remove_item(pc_id, trade_slot_num)?;
        let item = state
            .get_player(pc_id)?
            .get_item(ItemLocation::Inven, inven_slot_num)?
            .ok_or_else(|| {
                FFError::build(Severity::Warning, "Trade item disappeared".to_owned())
            })?;

        let quantity = item.quantity.checked_sub(quantity_left).ok_or_else(|| {
            FFError::build(Severity::Warning, "Trade quantity changed".to_owned())
        })?;

        let resp = sP_FE2CL_REP_PC_TRADE_ITEM_UNREGISTER_SUCC {
            iID_Request: pc_id,
            iID_From: from_id,
            iID_To: to_id,
            TradeItem: pkt.Item,
            InvenItem: sItemTrade {
                iOpt: quantity as i32,
                iInvenNum: inven_slot_num as i32,
                /* IMPORTANT: the client sends us type 8 here so we MUST override it.
                 * This took me an entire day to diagnose. */
                iType: item.ty as i16,
                ..pkt.Item
            },
        };

        let other_client = state.get_player(other_pc_id)?.get_client().ok_or_else(|| {
            FFError::build(Severity::Warning, "Trade peer disconnected".to_owned())
        })?;
        other_client.send_packet(P_FE2CL_REP_PC_TRADE_ITEM_UNREGISTER_SUCC, &resp);
        client.send_packet(P_FE2CL_REP_PC_TRADE_ITEM_UNREGISTER_SUCC, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let client = clients.get_sender();
        let resp = sP_FE2CL_REP_PC_TRADE_ITEM_UNREGISTER_FAIL {
            iID_Request: pkt.iID_Request,
            iID_From: pkt.iID_From,
            iID_To: pkt.iID_To,
            iErrorCode: unused!(),
        };

        client.send_packet(P_FE2CL_REP_PC_TRADE_ITEM_UNREGISTER_FAIL, &resp);
    })
}

pub fn trade_confirm_cancel(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let client = clients.get_sender();
    let _pkt: &sP_CL2FE_REQ_PC_TRADE_CONFIRM_CANCEL = pkt.get()?;

    let pc_id = client.get_player_id()?;
    let player = state.get_player_mut(pc_id)?;
    let trade_id = player.trade_id.ok_or(FFError::build(
        Severity::Warning,
        format!("Player {} is not trading", player.get_player_id()),
    ))?;

    player.trade_id = None;

    let trade = state
        .ongoing_trades
        .remove(&trade_id)
        .ok_or_else(|| FFError::build(Severity::Warning, "Trade expired".to_owned()))?;

    let other_pc_id = trade.get_other_id(pc_id)?;
    let other_player = state.get_player_mut(other_pc_id)?;
    other_player.trade_id = None;

    let resp = sP_FE2CL_REP_PC_TRADE_CONFIRM_CANCEL {
        iID_Request: pc_id,
        iID_From: trade.get_id_from(),
        iID_To: trade.get_id_to(),
    };

    let other_client = other_player
        .get_client()
        .ok_or_else(|| FFError::build(Severity::Warning, "Trade peer disconnected".to_owned()))?;
    other_client.send_packet(P_FE2CL_REP_PC_TRADE_CONFIRM_CANCEL, &resp);
    Ok(())
}

pub async fn trade_confirm(clients: &ClientMap<'_>, state: &std::sync::Arc<tokio::sync::Mutex<ShardServerState>>) -> FFResult<()> {
    trade_confirm_with_db(clients, state, db_get()).await
}

async fn trade_confirm_with_db<D: DbImpl>(
    clients: &ClientMap<'_>, shard: &std::sync::Arc<tokio::sync::Mutex<ShardServerState>>, db: &Database<D>,
) -> FFResult<()> {
    let mut state = shard.lock().await;
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let player = state.get_player(pc_id)?;
    let trade_id = player.trade_id.ok_or(FFError::build(
        Severity::Warning,
        format!("Player {} is not trading", player.get_player_id()),
    ))?;

    let trade = state
        .ongoing_trades
        .get_mut(&trade_id)
        .ok_or_else(|| FFError::build(Severity::Warning, "Trade expired".to_owned()))?;
    let pc_id_other = trade.get_other_id(pc_id)?;
    let both_ready = trade.lock_in(pc_id)?;

    let resp = sP_FE2CL_REP_PC_TRADE_CONFIRM {
        iID_Request: pc_id,
        iID_From: trade.get_id_from(),
        iID_To: trade.get_id_to(),
    };

    client.send_packet(P_FE2CL_REP_PC_TRADE_CONFIRM, &resp);
    let client_other = state
        .get_player(pc_id_other)?
        .get_client()
        .ok_or_else(|| FFError::build(Severity::Warning, "Trade peer disconnected".to_owned()))?;
    client_other.send_packet(P_FE2CL_REP_PC_TRADE_CONFIRM, &resp);

    if !both_ready {
        return Ok(());
    }

    // Retain the trade IDs on the live players until commit. Removing the
    // context consumes both confirmations, so a replay cannot start a second save.
    let mut exchange = Exchange::new(shard, &[state.get_player(pc_id)?, state.get_player(pc_id_other)?]);
    let [player, player_other] = exchange.after.as_mut_slice() else { unreachable!() };
    player.trade_id = None;
    player_other.trade_id = None;

    let trade = state
        .ongoing_trades
        .remove(&trade_id)
        .ok_or_else(|| FFError::build(Severity::Warning, "Trade expired".to_owned()))?;
    let id_from = trade.get_id_from();
    let id_to = trade.get_id_to();
    drop(state);
    let result = trade.resolve((player, player_other));
    let player_taros = player.get_taros();
    let player_other_taros = player_other.get_taros();
    let saved = match result {
        Ok(items) => exchange.commit(db).await.map(|()| items),
        Err(error) => Err(error),
    };
    if let Ok((items, items_other)) = saved {
        let resp = sP_FE2CL_REP_PC_TRADE_CONFIRM_SUCC {
            iID_Request: pc_id,
            iID_From: id_from,
            iID_To: id_to,
            iCandy: player_other_taros as i32,
            Item: items_other,
            ItemStay: items,
        };

        client_other.send_packet(P_FE2CL_REP_PC_TRADE_CONFIRM_SUCC, &resp);

        let resp = sP_FE2CL_REP_PC_TRADE_CONFIRM_SUCC {
            iCandy: player_taros as i32,
            Item: items,
            ItemStay: items_other,
            ..resp
        };

        client.send_packet(P_FE2CL_REP_PC_TRADE_CONFIRM_SUCC, &resp);
        Ok(())
    } else {
        let mut state = shard.lock().await;
        for id in [pc_id, pc_id_other] {
            if let Ok(p) = state.get_player_mut(id) {
                if p.trade_id == Some(trade_id) { p.trade_id = None; }
            }
        }
        let resp = sP_FE2CL_REP_PC_TRADE_CONFIRM_ABORT {
            iID_Request: resp.iID_Request,
            iID_From: resp.iID_From,
            iID_To: resp.iID_To,
        };

        client_other.send_packet(P_FE2CL_REP_PC_TRADE_CONFIRM_ABORT, &resp);
        client.send_packet(P_FE2CL_REP_PC_TRADE_CONFIRM_ABORT, &resp);
        saved.map(|_| ())
    }
}

pub fn trade_emotes_chat(
    pkt: Packet,
    clients: &ClientMap,
    state: &ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_TRADE_EMOTES_CHAT = pkt.get()?;

    (|| {
        let pc_id = clients.get_sender().get_player_id()?;
        let player = state.get_player(pc_id)?;
        let trade_id = player.trade_id.ok_or(FFError::build(
            Severity::Warning,
            format!("Player {} is not trading", player.get_player_id()),
        ))?;
        let trade = state
            .ongoing_trades
            .get(&trade_id)
            .ok_or_else(|| FFError::build(Severity::Warning, "Trade expired".to_owned()))?;
        let id_from = trade.get_id_from();
        let id_to = trade.get_id_to();

        // TODO process chat

        let resp = sP_FE2CL_REP_PC_TRADE_EMOTES_CHAT {
            iID_Request: pc_id,
            iID_From: id_from,
            iID_To: id_to,
            szFreeChat: pkt.szFreeChat,
            iEmoteCode: pkt.iEmoteCode,
        };

        let client_one = state.get_player(id_from)?.get_client().ok_or_else(|| {
            FFError::build(Severity::Warning, "Trade peer disconnected".to_owned())
        })?;
        client_one.send_packet(P_FE2CL_REP_PC_TRADE_EMOTES_CHAT, &resp);
        let client_two = state.get_player(id_to)?.get_client().ok_or_else(|| {
            FFError::build(Severity::Warning, "Trade peer disconnected".to_owned())
        })?;
        client_two.send_packet(P_FE2CL_REP_PC_TRADE_EMOTES_CHAT, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_TRADE_EMOTES_CHAT_FAIL {
            iID_Request: pkt.iID_Request,
            iID_From: pkt.iID_From,
            iID_To: pkt.iID_To,
            szFreeChat: pkt.szFreeChat,
            iEmoteCode: pkt.iEmoteCode,
            iErrorCode: unused!(),
        };

        clients
            .get_sender()
            .send_packet(P_FE2CL_REP_PC_TRADE_EMOTES_CHAT_FAIL, &resp);
    })
}

#[cfg(test)]
mod tests;
