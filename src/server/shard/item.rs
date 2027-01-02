use std::{cmp::min, time::SystemTime};

use rand::random;

use crate::{
    defines::*,
    entity::{Combatant, Entity, EntityID, Player, TravelService},
    enums::*,
    error::*,
    helpers,
    item::{vehicle_rental_duration, Item, VendorData},
    net::{
        packet::{PacketID::*, *},
        ClientMap, FFClient,
    },
    skills,
    state::ShardServerState,
    tabledata::tdata_get,
    util,
};

pub fn item_move(pkt: Packet, clients: &ClientMap, state: &mut ShardServerState) -> FFResult<()> {
    let client = clients.get_sender();
    let pkt: &sP_CL2FE_REQ_ITEM_MOVE = pkt.get()?;

    let pc_id = client.get_player_id()?;
    let player = state.get_player_mut(pc_id)?;

    let location_from = movable_location(pkt.eFrom)?;
    let location_to = movable_location(pkt.eTo)?;
    // make sure the client can't reach past the end of the bank
    validate_bank_slot(location_from, pkt.iFromSlotNum)?;
    validate_bank_slot(location_to, pkt.iToSlotNum)?;
    let slot_from = slot_index(pkt.iFromSlotNum)?;
    let slot_to = slot_index(pkt.iToSlotNum)?;
    if player.trade_id.is_some() {
        return Err(FFError::build(
            Severity::Warning,
            format!("Player {} tried to move an item while trading", pc_id),
        ));
    }

    // Work on copies and validate the whole outcome before touching the live
    // slots, so a rejected move can never leave either slot cleared.
    let mut item_from = *player.get_item(location_from, slot_from)?;
    let mut item_to = *player.get_item(location_to, slot_to)?;
    let mut moved = (location_from, slot_from) != (location_to, slot_to);
    if moved {
        let original = (item_from, item_to);
        Item::transfer_items(&mut item_from, &mut item_to)?;
        if can_place_item(player, location_from, slot_from, &item_from)?
            && can_place_item(player, location_to, slot_to, &item_to)?
        {
            player.set_item(location_from, slot_from, item_from)?;
            player.set_item(location_to, slot_to, item_to)?;
        } else {
            // 0104 has no ITEM_MOVE_FAIL. Acknowledge the original pair so the
            // client can clear the pending move without broadcasting an equip.
            (item_from, item_to) = original;
            moved = false;
        }
    }

    // Each (location, slot, item) triple is that slot's post-move content.
    let resp = sP_FE2CL_PC_ITEM_MOVE_SUCC {
        eFrom: pkt.eFrom,
        iFromSlotNum: pkt.iFromSlotNum,
        FromSlotItem: item_from.into_proto(),
        eTo: pkt.eTo,
        iToSlotNum: pkt.iToSlotNum,
        ToSlotItem: item_to.into_proto(),
    };

    client.send_packet(P_FE2CL_PC_ITEM_MOVE_SUCC, &resp);

    if !moved {
        return Ok(());
    }

    // EQUIP_CHANGE carries what the equip slot holds now (OpenFusion sends
    // the item that landed in the slot, never the one that left it).
    let entity_id = player.get_id();
    let mut equip_changes = Vec::with_capacity(2);
    if location_from == ItemLocation::Equip {
        equip_changes.push((pkt.iFromSlotNum, item_from));
    }
    if location_to == ItemLocation::Equip {
        equip_changes.push((pkt.iToSlotNum, item_to));
    }
    for (slot_num, item) in equip_changes {
        state.entity_map.for_each_around(entity_id, |c| {
            let pkt = sP_FE2CL_PC_EQUIP_CHANGE {
                iPC_ID: pc_id,
                iEquipSlotNum: slot_num,
                EquipSlotItem: item.into_proto(),
            };

            c.send_packet(P_FE2CL_PC_EQUIP_CHANGE, &pkt);
        });
    }

    // dismount vehicle
    let player = state.get_player_mut(pc_id).unwrap();
    if ((location_from == ItemLocation::Equip && slot_from == EQUIP_SLOT_VEHICLE as usize)
        || (location_to == ItemLocation::Equip && slot_to == EQUIP_SLOT_VEHICLE as usize))
        && player.dismount_vehicle()
    {
        helpers::broadcast_state(pc_id, player.get_state_bit_flag(), state);
        let pkt = sP_FE2CL_PC_VEHICLE_OFF_SUCC::default();
        clients
            .get_sender()
            .send_packet(P_FE2CL_PC_VEHICLE_OFF_SUCC, &pkt);
    }

    Ok(())
}

/// Item moves only address slot-indexed storage; quest items have no slots.
fn movable_location(raw: i32) -> FFResult<ItemLocation> {
    match raw.try_into()? {
        ItemLocation::QInven => Err(FFError::build(
            Severity::Warning,
            "Quest inventory items can't be moved by slot".to_owned(),
        )),
        location => Ok(location),
    }
}

fn slot_index(slot_num: i32) -> FFResult<usize> {
    usize::try_from(slot_num)
        .map_err(|_| FFError::build(Severity::Warning, format!("Bad slot number: {slot_num}")))
}

/// Mirrors OpenFusion's itemMoveHandler: slots 0-6 take their own item type,
/// the secondary hand slot takes weapons and the vehicle slot takes vehicles.
fn can_place_item(
    player: &Player,
    location: ItemLocation,
    slot_num: usize,
    item: &Option<Item>,
) -> FFResult<bool> {
    let Some(item) = item else {
        return Ok(true);
    };
    if location != ItemLocation::Equip {
        return Ok(true);
    }
    let fits = match slot_num as u32 {
        EQUIP_SLOT_HAND_EX => item.ty == ItemType::Hand,
        EQUIP_SLOT_VEHICLE => item.ty == ItemType::Vehicle,
        slot => item.ty as u32 == slot && slot <= EQUIP_SLOT_END,
    };
    if !fits {
        return Err(FFError::build(
            Severity::Warning,
            format!("Item {:?} can't be equipped in slot {}", item, slot_num),
        ));
    }
    item.can_equip_combined(player)
}

/// Rejects bank slots that don't exist.
fn validate_bank_slot(location: ItemLocation, slot_num: i32) -> FFResult<()> {
    if location != ItemLocation::Bank {
        return Ok(());
    }
    if slot_num < 0 || slot_num as u32 >= SIZEOF_BANK_SLOT {
        return Err(FFError::build(
            Severity::Warning,
            format!(
                "Bank slot {} is out of range (max {})",
                slot_num, SIZEOF_BANK_SLOT
            ),
        ));
    }
    Ok(())
}

pub fn item_delete(pkt: Packet, client: &FFClient, state: &mut ShardServerState) -> FFResult<()> {
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_PC_ITEM_DELETE = pkt.get()?;
    let player = state.get_player_mut(pc_id)?;
    let location = pkt.eIL.try_into()?;
    if location != ItemLocation::Inven {
        return Err(FFError::build(
            Severity::Warning,
            format!(
                "Tried to delete item from invalid inventory: {:?}",
                location
            ),
        ));
    }

    player.set_item(location, pkt.iSlotNum as usize, None)?;

    let resp = sP_FE2CL_REP_PC_ITEM_DELETE_SUCC {
        eIL: pkt.eIL,
        iSlotNum: pkt.iSlotNum,
    };
    client.send_packet(P_FE2CL_REP_PC_ITEM_DELETE_SUCC, &resp);
    Ok(())
}

pub fn item_combination(
    pkt: Packet,
    client: &FFClient,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_ITEM_COMBINATION = pkt.get()?;
    (|| {
        let player = state.get_player_mut(client.get_player_id()?)?;
        let style_slot = slot_index(pkt.iCostumeItemSlot)?;
        let stats_slot = slot_index(pkt.iStatItemSlot)?;
        if style_slot == stats_slot
            || pkt.iCashItemSlot1 != 0
            || pkt.iCashItemSlot2 != 0
            || player.trade_id.is_some()
        {
            return Err(FFError::build(
                Severity::Warning,
                "Invalid Croc Pot slots or active trade".to_owned(),
            ));
        }

        let ingredient = |slot| {
            player.get_item(ItemLocation::Inven, slot)?.ok_or_else(|| {
                FFError::build(Severity::Warning, format!("Croc Pot slot {slot} is empty"))
            })
        };
        let style = ingredient(style_slot)?;
        let stats = ingredient(stats_slot)?;
        let (cost, chance) = style.crocpot_recipe(&stats, player.style.unwrap_or_default().gender)?;
        let balance = player.get_taros().checked_sub(cost).ok_or_else(|| {
            FFError::build(
                Severity::Warning,
                format!("Not enough taros to perform combination ({} < {cost})", player.get_taros()),
            )
        })?;

        // Only a successful roll changes either slot. An accepted attempt always costs Taros.
        let succeeded = random::<f32>() < chance;
        let result = if succeeded {
            let combined = style.combine_stats(&stats);
            player.set_item(ItemLocation::Inven, style_slot, Some(combined))?;
            player.set_item(ItemLocation::Inven, stats_slot, None)?;
            combined
        } else {
            style
        };
        let taros_left = player.set_taros(balance);

        let resp = sP_FE2CL_REP_PC_ITEM_COMBINATION_SUCC {
            iNewItemSlot: pkt.iCostumeItemSlot,
            sNewItem: Some(result).into_proto(),
            iStatItemSlot: pkt.iStatItemSlot,
            iCashItemSlot1: pkt.iCashItemSlot1,
            iCashItemSlot2: pkt.iCashItemSlot2,
            iCandy: taros_left as i32,
            iSuccessFlag: if succeeded { 1 } else { 0 },
        };

        client.send_packet(P_FE2CL_REP_PC_ITEM_COMBINATION_SUCC, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_ITEM_COMBINATION_FAIL {
            iErrorCode: unused!(),
            iCostumeItemSlot: pkt.iCostumeItemSlot,
            iStatItemSlot: pkt.iStatItemSlot,
            iCashItemSlot1: pkt.iCashItemSlot1,
            iCashItemSlot2: pkt.iCashItemSlot2,
        };

        client.send_packet(P_FE2CL_REP_PC_ITEM_COMBINATION_FAIL, &resp);
    })
}

pub fn item_chest_open(
    pkt: Packet,
    client: &FFClient,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_ITEM_CHEST_OPEN = pkt.get()?;
    (|| {
        let player = state.get_player_mut(client.get_player_id()?)?;
        let location: ItemLocation = pkt.eIL.try_into()?;
        if location != ItemLocation::Inven {
            return Err(FFError::build(
                Severity::Warning,
                format!("C.R.A.T.E. not in main inventory: {:?}", location),
            ));
        }

        let chest = player
            .get_item(location, pkt.iSlotNum as usize)?
            .ok_or(FFError::build(
                Severity::Warning,
                format!("C.R.A.T.E. in empty slot: {}", pkt.iSlotNum),
            ))?;

        if chest.ty != ItemType::Chest {
            return Err(FFError::build(
                Severity::Warning,
                format!("Item is not a C.R.A.T.E.: {:?}", chest),
            ));
        }

        let capsule = tdata_get().nano_capsule(chest.id);
        let reward_item = if capsule.is_some() {
            None
        } else if let Some(items) = tdata_get().economy_loot(
            crate::tabledata_contracts::economy::LootCategory::Mission, chest.id as i32, player)? {
            Some(items.into_iter().next().ok_or_else(||
                FFError::build(Severity::Warning, "No eligible crate reward".into()))?)
        } else {
            Some(tdata_get().get_item_from_crate(chest.id, player.get_style().iGender as i32)
                .unwrap_or_else(|e| {
                    log_error(e);
                    util::get_random_gumball()
                }))
        };

        let reward_pkt = PacketBuilder::new(P_FE2CL_REP_REWARD_ITEM)
            .with(&sP_FE2CL_REP_REWARD_ITEM {
                m_iCandy: player.get_taros() as i32,
                m_iFusionMatter: player.get_fusion_matter() as i32,
                m_iBatteryN: player.get_nano_potions() as i32,
                m_iBatteryW: player.get_weapon_boosts() as i32,
                iItemCnt: 1,
                iFatigue: 100,
                iFatigue_Level: 1,
                iNPC_TypeID: unused!(),
                iTaskID: unused!(),
            })
            .with(&sItemReward {
                sItem: reward_item.into_proto(),
                eIL: location as i32,
                iSlotNum: pkt.iSlotNum,
            })
            .build()?;

        // The authenticated inventory slot and packet are validated before changing either reward.
        let new_nano = match capsule {
            Some(id) if player.get_nano(id).is_none() => Some(player.unlock_nano(id)?.clone()),
            _ => None,
        };
        player.set_item(location, pkt.iSlotNum as usize, reward_item)?;
        client.send_payload(reward_pkt);

        let resp = sP_FE2CL_REP_ITEM_CHEST_OPEN_SUCC {
            iSlotNum: pkt.iSlotNum,
        };

        client.send_packet(P_FE2CL_REP_ITEM_CHEST_OPEN_SUCC, &resp);
        if let Some(nano) = new_nano {
            let grant = sP_FE2CL_REP_PC_NANO_CREATE_SUCC {
                iPC_FusionMatter: player.get_fusion_matter() as i32,
                iQuestItemSlotNum: -1,
                QuestItem: None.into_proto(),
                Nano: Some(&nano).into_proto(),
                iPC_Level: player.get_level(),
            };
            client.send_packet(P_FE2CL_REP_PC_NANO_CREATE_SUCC, &grant);
        } else if capsule.is_some() {
            let already_owned = sP_FE2CL_REP_PC_NANO_CREATE_FAIL {
                iPC_ID: client.get_player_id()?,
                iErrorCode: 2,
            };
            client.send_packet(P_FE2CL_REP_PC_NANO_CREATE_FAIL, &already_owned);
        }
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_ITEM_CHEST_OPEN_FAIL {
            iSlotNum: pkt.iSlotNum,
            iErrorCode: unused!(),
        };
        client.send_packet(P_FE2CL_REP_ITEM_CHEST_OPEN_FAIL, &resp);
    })
}

pub fn vendor_start(pkt: Packet, client: &FFClient, state: &mut ShardServerState) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_VENDOR_START = pkt.get()?;
    (|| {
        validate_vendor(client, state, pkt.iNPC_ID, pkt.iVendorID)?;
        let resp = sP_FE2CL_REP_PC_VENDOR_START_SUCC {
            iNPC_ID: pkt.iNPC_ID,
            iVendorID: pkt.iVendorID,
        };

        client.send_packet(P_FE2CL_REP_PC_VENDOR_START_SUCC, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_VENDOR_START_FAIL {
            iErrorCode: unused!(),
        };

        client.send_packet(P_FE2CL_REP_PC_VENDOR_START_FAIL, &resp);
    })
}

pub fn vendor_table_update(pkt: Packet, client: &FFClient, state: &ShardServerState) -> FFResult<()> {
    (|| {
        let pkt: &sP_CL2FE_REQ_PC_VENDOR_TABLE_UPDATE = pkt.get()?;
        validate_vendor(client, state, pkt.iNPC_ID, pkt.iVendorID)?;

        let tables = tdata_get();
        let item = match tables.get_vendor_data(pkt.iVendorID) {
            Ok(stock) => stock.as_arr_for(Some(state.get_player(client.get_player_id()?)?))?,
            // XDT marks some shopkeepers (including Holosuits) as vendors without
            // listing products. They still accept sales and buybacks.
            Err(_) if tables.get_npc_stats(pkt.iVendorID)?.service_category == 2 => {
                VendorData::new(pkt.iVendorID).as_arr()?
            }
            Err(error) => return Err(error),
        };
        let resp = sP_FE2CL_REP_PC_VENDOR_TABLE_UPDATE_SUCC { item };

        client.send_packet(P_FE2CL_REP_PC_VENDOR_TABLE_UPDATE_SUCC, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_VENDOR_TABLE_UPDATE_FAIL {
            iErrorCode: unused!(),
        };

        client.send_packet(P_FE2CL_REP_PC_VENDOR_TABLE_UPDATE_FAIL, &resp);
    })
}

pub fn vendor_item_buy(
    pkt: Packet,
    client: &FFClient,
    state: &mut ShardServerState,
    time: SystemTime,
) -> FFResult<()> {
    (|| {
        let pkt: &sP_CL2FE_REQ_PC_VENDOR_ITEM_BUY = pkt.get()?;

        validate_vendor(client, state, pkt.iNPC_ID, pkt.iVendorID)?;

        // sanitize the item
        let mut requested = pkt.Item;
        requested.iTimeLimit = 0;
        let item: Option<Item> = requested.try_into_proto()?;
        let mut item = item.ok_or(FFError::build(
            Severity::Warning,
            "Tried to buy nothing".to_string(),
        ))?;
        if is_battery_pack(item.ty, item.id) {
            return Err(FFError::build(Severity::Warning, "Battery packs require a battery purchase".into()));
        }
        let stats = item.get_stats()?;
        validate_vendor_quantity(item.quantity as i32, stats.max_stack_size.max(1))?;
        if pkt.Item.iOpt & !0xffff != 0 {
            return Err(FFError::build(Severity::Warning, "Vendor purchase cannot forge an appearance".into()));
        }
        validate_vendor_destination(state.get_player(client.get_player_id()?)?, pkt.iInvenSlotNum)?;
        if item.ty == ItemType::Vehicle {
            let expires = time
                .checked_add(vehicle_rental_duration()?)
                .filter(|end| end.duration_since(SystemTime::UNIX_EPOCH)
                    .is_ok_and(|d| d.as_secs() <= i32::MAX as u64))
                .ok_or_else(|| FFError::build(Severity::Warning, "Vehicle expiry exceeds 0104 limits".into()))?;
            item.set_expiry_time(expires);
        }

        let vendor_data = tdata_get().get_vendor_data(pkt.iVendorID)?;
        if !vendor_data.has_item(item.id, item.ty) {
            return Err(FFError::build(
                Severity::Warning,
                format!(
                    "Vendor {} doesn't sell item ({}, {:?})",
                    pkt.iVendorID, item.id, item.ty
                ),
            ));
        }

        let stats = item.get_stats()?;
        let player = state.get_player_mut(client.get_player_id()?)?;
        let price=vendor_data.price_for(item.id,item.ty,player)?.checked_mul(item.quantity as u32)
            .ok_or_else(||FFError::build(Severity::Warning,"Vendor purchase price overflow".into()))?;
        if !guide_shop_purchase_allowed(
            pkt.iVendorID,
            stats.mentor,
            stats.required_level,
            player.get_guide(),
            player.get_level(),
        ) {
            return Err(FFError::build(
                Severity::Warning,
                format!("Guide item ({}, {:?}) is unavailable to this player", item.id, item.ty),
            ));
        }
        if player.get_taros() < price {
            Err(FFError::build(
                Severity::Warning,
                format!(
                    "Not enough taros to buy item ({} < {})",
                    player.get_taros(),
                    price
                ),
            ))
        } else {
            player.set_item(ItemLocation::Inven, pkt.iInvenSlotNum as usize, Some(item))?;
            player.set_taros(player.get_taros() - price);

            let resp = sP_FE2CL_REP_PC_VENDOR_ITEM_BUY_SUCC {
                iCandy: player.get_taros() as i32,
                iInvenSlotNum: pkt.iInvenSlotNum,
                Item: Some(item).into_proto(),
            };

            client.send_packet(P_FE2CL_REP_PC_VENDOR_ITEM_BUY_SUCC, &resp);
            Ok(())
        }
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_VENDOR_ITEM_BUY_FAIL {
            iErrorCode: unused!(),
        };
        client.send_packet(P_FE2CL_REP_PC_VENDOR_ITEM_BUY_FAIL, &resp);
    })
}

pub fn vendor_item_sell(
    pkt: Packet,
    client: &FFClient,
    state: &mut ShardServerState,
) -> FFResult<()> {
    (|| {
        let pkt: &sP_CL2FE_REQ_PC_VENDOR_ITEM_SELL = pkt.get()?;
        let pc_id = client.get_player_id()?;
        let player = state.get_player_mut(pc_id)?;

        let item = player
            .get_item(ItemLocation::Inven, pkt.iInvenSlotNum as usize)?
            .ok_or(FFError::build(
                Severity::Warning,
                format!("Tried to sell what's in empty slot {}", pkt.iInvenSlotNum),
            ))?;
        let stats = item.get_stats()?;

        if !stats.sellable {
            return Err(FFError::build(
                Severity::Warning,
                format!("Item not sellable: {:?}", item),
            ));
        }

        validate_vendor_quantity(pkt.iItemCnt, item.quantity)?;
        let raw: sItemBase = Some(item).into_proto();
        if raw.iOpt & !0xffff != 0 {
            return Err(FFError::build(Severity::Warning, "Combined items cannot be sold".into()));
        }
        let quantity = pkt.iItemCnt as u16;
        let sell_price = stats.sell_price.checked_mul(quantity as u32)
            .ok_or_else(|| FFError::build(Severity::Warning, "Vendor sale price overflow".into()))?;
        let balance = player.get_taros().checked_add(sell_price)
            .ok_or_else(|| FFError::build(Severity::Warning, "Vendor sale balance overflow".into()))?;

        let mut remaining_item =
            player.set_item(ItemLocation::Inven, pkt.iInvenSlotNum as usize, None)?;
        let item = Item::split_items(&mut remaining_item, quantity);
        player
            .set_item(
                ItemLocation::Inven,
                pkt.iInvenSlotNum as usize,
                remaining_item,
            )
            .unwrap();

        let new_taros = player.set_taros(balance);
        let buyback_list = state.buyback_lists.entry(pc_id).or_default();
        buyback_list.push(item.unwrap());
        if buyback_list.len() > SIZEOF_RESTORE_SLOT as usize { buyback_list.remove(0); }

        let resp = sP_FE2CL_REP_PC_VENDOR_ITEM_SELL_SUCC {
            iCandy: new_taros as i32,
            iInvenSlotNum: pkt.iInvenSlotNum,
            Item: item.into_proto(),
            ItemStay: remaining_item.into_proto(),
        };

        client.send_packet(P_FE2CL_REP_PC_VENDOR_ITEM_SELL_SUCC, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_VENDOR_ITEM_SELL_FAIL {
            iErrorCode: unused!(),
        };

        client.send_packet(P_FE2CL_REP_PC_VENDOR_ITEM_SELL_FAIL, &resp);
    })
}

pub fn vendor_item_restore_buy(
    pkt: Packet,
    client: &FFClient,
    state: &mut ShardServerState,
) -> FFResult<()> {
    (|| {
        let pc_id = client.get_player_id()?;
        let pkt: &sP_CL2FE_REQ_PC_VENDOR_ITEM_RESTORE_BUY = pkt.get()?;
        validate_vendor(client, state, pkt.iNPC_ID, pkt.iVendorID)?;

        let item: Option<Item> = pkt.Item.try_into_proto()?;
        let item: Item = item.ok_or(FFError::build(
            Severity::Warning,
            format!("Bad item for buyback {:?}", pkt.Item),
        ))?;
        validate_vendor_destination(state.get_player(pc_id)?, pkt.iInvenSlotNum)?;
        let cost = item.get_stats()?.sell_price.checked_mul(item.quantity as u32)
            .ok_or_else(|| FFError::build(Severity::Warning, "Vendor restore price overflow".into()))?;
        if state.get_player(pc_id)?.get_taros() < cost {
            return Err(FFError::build(Severity::Warning, "Not enough taros for buyback".into()));
        }
        let buyback_list = state.buyback_lists.get_mut(&pc_id).ok_or(FFError::build(
            Severity::Warning,
            format!("Player {} has not sold any items", pc_id),
        ))?;

        let mut found_idx = None;
        for (i, list_item) in buyback_list.iter().enumerate() {
            if *list_item == item {
                found_idx = Some(i);
                break;
            }
        }
        let found_idx = found_idx.ok_or(FFError::build(
            Severity::Warning,
            format!(
                "Player tried to buyback an item they didn't sell: {:?}",
                item
            ),
        ))?;

        let item = buyback_list.remove(found_idx);
        let player = state.get_player_mut(pc_id)?;

        if player.get_taros() < cost {
            Err(FFError::build(
                Severity::Warning,
                format!(
                    "Not enough taros to buyback item ({} < {})",
                    player.get_taros(),
                    cost
                ),
            ))
        } else {
            player.set_item(ItemLocation::Inven, pkt.iInvenSlotNum as usize, Some(item))?;
            let new_taros = player.set_taros(player.get_taros() - cost);

            let resp = sP_FE2CL_REP_PC_VENDOR_ITEM_RESTORE_BUY_SUCC {
                iCandy: new_taros as i32,
                iInvenSlotNum: pkt.iInvenSlotNum,
                Item: Some(item).into_proto(),
            };

            client.send_packet(P_FE2CL_REP_PC_VENDOR_ITEM_RESTORE_BUY_SUCC, &resp);
            Ok(())
        }
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_VENDOR_ITEM_RESTORE_BUY_FAIL {
            iErrorCode: unused!(),
        };

        client.send_packet(P_FE2CL_REP_PC_VENDOR_ITEM_RESTORE_BUY_FAIL, &resp);
    })
}

const BATTERY_TYPE_BOOST: i16 = 3;
const BATTERY_TYPE_POTION: i16 = 4;

fn is_battery_pack(ty: ItemType, id: i16) -> bool {
    ty == ItemType::General && matches!(id, BATTERY_TYPE_BOOST | BATTERY_TYPE_POTION)
}

pub fn vendor_battery_buy(
    pkt: Packet,
    client: &FFClient,
    state: &mut ShardServerState,
) -> FFResult<()> {
    (|| {
        let pkt: &sP_CL2FE_REQ_PC_VENDOR_BATTERY_BUY = pkt.get()?;
        validate_vendor(client, state, pkt.iNPC_ID, pkt.iVendorID)?;

        let battery_type = pkt.Item.iID;
        if pkt.Item.iType != ItemType::General as i16
            || !is_battery_pack(ItemType::General, battery_type)
            || !tdata_get().get_vendor_data(pkt.iVendorID)?.has_item(battery_type, ItemType::General)
        {
            return Err(FFError::build(Severity::Warning, "Battery unavailable at this vendor".into()));
        }
        let mut quantity = u32::try_from(pkt.Item.iOpt).ok().filter(|n| (1..=100).contains(n))
            .and_then(|n| n.checked_mul(100))
            .ok_or_else(|| FFError::build(Severity::Warning, "Invalid battery quantity".into()))?;

        let player = state.get_player_mut(client.get_player_id()?)?;
        match battery_type {
            BATTERY_TYPE_BOOST => {
                quantity = min(player.get_weapon_boosts().saturating_add(quantity), PC_BATTERY_MAX)
                    - player.get_weapon_boosts();
            }
            BATTERY_TYPE_POTION => {
                quantity = min(player.get_nano_potions().saturating_add(quantity), PC_BATTERY_MAX)
                    - player.get_nano_potions();
            }
            other => {
                return Err(FFError::build(
                    Severity::Warning,
                    format!("Bad battery type: {}", other),
                ));
            }
        }

        let cost = quantity;
        if player.get_taros() < cost {
            return Err(FFError::build(
                Severity::Warning,
                format!(
                    "Not enough taros to buyback item ({} < {})",
                    player.get_taros(),
                    cost
                ),
            ));
        }

        match battery_type {
            BATTERY_TYPE_BOOST => {
                player.set_weapon_boosts(player.get_weapon_boosts() + quantity);
            }
            BATTERY_TYPE_POTION => {
                player.set_nano_potions(player.get_nano_potions() + quantity);
            }
            other => {
                return Err(FFError::build(
                    Severity::Warning,
                    format!("Bad battery type: {}", other),
                ));
            }
        }
        let taros_new = player.set_taros(player.get_taros() - cost);

        let resp = sP_FE2CL_REP_PC_VENDOR_BATTERY_BUY_SUCC {
            iCandy: taros_new as i32,
            iBatteryW: player.get_weapon_boosts() as i32,
            iBatteryN: player.get_nano_potions() as i32,
        };

        client.send_packet(P_FE2CL_REP_PC_VENDOR_BATTERY_BUY_SUCC, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_VENDOR_BATTERY_BUY_FAIL {
            iErrorCode: unused!(),
        };
        client.send_packet(P_FE2CL_REP_PC_VENDOR_BATTERY_BUY_FAIL, &resp);
    })
}

pub fn streetstall_cancel(client: &FFClient) -> FFResult<()> {
    // streetstalls are scrapped, but the client still sends this packet
    // if the UI is brought up with /Store and then closed. it gets
    // softlocked if we don't respond
    let resp = sP_FE2CL_PC_STREETSTALL_REP_CANCEL_SUCC {
        iPCCharState: unused!(),
    };
    client.send_packet(P_FE2CL_PC_STREETSTALL_REP_CANCEL_SUCC, &resp);
    Ok(())
}

fn guide_shop_purchase_allowed(
    vendor_id: i32,
    item_mentor: Option<i16>,
    required_level: i16,
    player_guide: PlayerGuide,
    player_level: i16,
) -> bool {
    !(643..=650).contains(&vendor_id)
        || (item_mentor == Some(player_guide as i16) && player_level >= required_level)
}

#[cfg(test)]
mod guide_shop_tests {
    use super::*;

    #[test]
    fn paired_guide_shops_accept_only_their_guide_and_required_level() {
        for vendor in [643, 644] {
            assert!(guide_shop_purchase_allowed(vendor, Some(1), 6, PlayerGuide::Edd, 6));
            assert!(!guide_shop_purchase_allowed(vendor, Some(1), 6, PlayerGuide::Ben, 20));
            assert!(!guide_shop_purchase_allowed(vendor, Some(1), 6, PlayerGuide::Edd, 5));
            assert!(!guide_shop_purchase_allowed(vendor, None, 1, PlayerGuide::Edd, 20));
        }
        assert!(guide_shop_purchase_allowed(651, None, 1, PlayerGuide::Edd, 1));
    }
}

fn validate_vendor(
    client: &FFClient,
    state: &ShardServerState,
    npc_id: i32,
    vendor_id: i32,
) -> FFResult<()> {
    let pc_id = client.get_player_id()?;
    let npc = state.get_npc(npc_id)?;
    let player = state.get_player(pc_id)?;
    if player.trade_id.is_some() || !npc.interactable || !npc.visible_to(player) {
        return Err(FFError::build(Severity::Warning, "Vendor is unavailable".into()));
    }
    if npc.ty != vendor_id {
        return Err(FFError::build(
            Severity::Warning,
            format!("Vendor {} has type {} instead of {}", npc_id, npc.ty, vendor_id),
        ));
    }
    state
        .entity_map
        .validate_proximity(
            &[EntityID::Player(pc_id), EntityID::NPC(npc_id)],
            RANGE_INTERACT,
        )
        .map_err(|e| {
            e.with_parent(FFError::build(
                Severity::Warning,
                format!("Vendor {} not close enough", npc_id),
            ))
        })
}

fn validate_vendor_quantity(quantity: i32, available: u16) -> FFResult<()> {
    if quantity <= 0 || quantity > i32::from(available) {
        return Err(FFError::build(Severity::Warning, "Invalid vendor item quantity".into()));
    }
    Ok(())
}
fn validate_vendor_destination(player: &crate::entity::Player, slot: i32) -> FFResult<()> {
    if player.trade_id.is_some() || slot < 0 || player.get_item(ItemLocation::Inven, slot as usize)?.is_some() {
        return Err(FFError::build(Severity::Warning, "Vendor destination must be an empty inventory slot".into()));
    }
    Ok(())
}

//
// Usable general items.
//

/// Uses accepted subtype3 gumballs or subtype4 linked healing/timed buffs.
/// Unsupported bank capacity/revive-token/Nanocom contracts remain rejected
/// before consumption; a raw default LinkSkill1 is not a consumable contract.
pub fn item_use(pkt: Packet, clients: &ClientMap, state: &mut ShardServerState) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_ITEM_USE = pkt.get()?;
    let slot_num = pkt.iSlotNum;
    let nano_slot = pkt.iNanoSlot;
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;

    (|| {
        let location: ItemLocation = pkt.eIL.try_into()?;
        if location != ItemLocation::Inven {
            return Err(FFError::build(
                Severity::Warning,
                format!(
                    "Items can only be used from the inventory (got {:?})",
                    location
                ),
            ));
        }
        if slot_num < 0 || slot_num >= SIZEOF_INVEN_SLOT as i32 {
            return Err(FFError::build(
                Severity::Warning,
                format!("Bad inventory slot {}", slot_num),
            ));
        }
        let slot_num = slot_num as usize;

        let player = state.get_player(pc_id)?;
        let item = player
            .get_item(ItemLocation::Inven, slot_num)?
            .ok_or_else(|| {
                FFError::build(
                    Severity::Warning,
                    format!("No item in slot {} to use", slot_num),
                )
            })?;
        if item.ty != ItemType::General {
            return Err(FFError::build(
                Severity::Warning,
                format!("Item {:?} isn't usable", item),
            ));
        }

        if player.is_dead() || player.trade_id.is_some() {
            return Err(FFError::build(Severity::Warning, "Item use is unavailable".into()));
        }
        if let Some(service) = TravelService::for_voucher(item.id) {
            if nano_slot != 0 {
                return Err(FFError::build(Severity::Warning, "Unexpected voucher target".into()));
            }
            return state.get_player_mut(pc_id)?.activate_voucher(client, slot_num, service);
        }
        match item.get_stats()?.general_kind {
            Some(3) => use_gumball(pc_id, slot_num, nano_slot, item.id, clients, state),
            Some(4) => use_linked_general_item(pc_id, slot_num, item.id, clients, state),
            _ => Err(FFError::build(
                Severity::Warning,
                format!("General item {} is not usable", item.id),
            )),
        }
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_ITEM_USE_FAIL {
            iErrorCode: unused!(),
        };
        client.send_packet(P_FE2CL_REP_PC_ITEM_USE_FAIL, &resp);
    })
}

/// Ordinary item-linked skills were never dispatched by the Nano path. This
/// continuation uses the accepted item's exact skill identity and source values.
fn use_linked_general_item(pc_id: i32, slot_num: usize, item_id: i16, clients: &ClientMap,
    state: &mut ShardServerState) -> FFResult<()> {
    let stats = tdata_get().get_item_stats(item_id, ItemType::General)?;
    let skill_id = stats.linked_skill.ok_or_else(|| FFError::build(Severity::Warning, "Item has no linked skill".into()))?;
    let skill = tdata_get().get_skill(skill_id)?;
    let buff_id = skill.get_buff_id();
    if skill.skill_type == SkillType::ExtraBank || skill.passive || (buff_id.is_none() && skill.skill_type != SkillType::HealHP) {
        return Err(FFError::build(Severity::Warning, "Linked item effect has no accepted usable contract".into()));
    }
    let player = state.get_player_mut(pc_id)?;
    if !player.item_skill_is_ready(skill_id) { return Err(FFError::build(Severity::Warning, "Item skill cooldown is active".into())); }
    // Validate the buff construction before removing an inventory item.
    let buff = buff_id.map(|_| skill.make_buff_instance_forced(BuffType::CashItem, 0)).transpose()?;
    Item::split_items(player.get_item_mut(ItemLocation::Inven, slot_num)?, 1)
        .ok_or_else(|| FFError::build(Severity::Warning, "Cannot consume item".into()))?;
    let remaining = *player.get_item(ItemLocation::Inven, slot_num)?;
    player.start_item_skill_cooldown(skill_id, skill.cooldown);
    let mut result = if let (Some(id), Some(buff)) = (buff_id, buff) {
        player.apply_buff(id, buff, Some(EntityID::Player(pc_id)));
        skills::SkillResult::Buff(sSkillResult_Buff { eCT: CharType::Player as i32, iID: pc_id,
            bProtected: 0, iConditionBitFlag: player.get_condition_bit_flag() })
    } else {
        let healed = player.heal(player.get_max_hp() * skill.values_a[0] / 1000);
        skills::SkillResult::HealHP(sSkillResult_Heal_HP { eCT: CharType::Player as i32,
            iID: pc_id, iHealHP: healed, iHP: player.get_hp() })
    };
    let mut response = PacketBuilder::new(P_FE2CL_REP_PC_ITEM_USE_SUCC).with(&sP_FE2CL_REP_PC_ITEM_USE_SUCC {
        iPC_ID: pc_id, eIL: ItemLocation::Inven as i32, iSlotNum: slot_num as i32,
        RemainItem: remaining.into_proto(), iSkillID: skill_id, eST: skill.skill_type as i32, iTargetCnt: 1 });
    let mut broadcast = PacketBuilder::new(P_FE2CL_PC_ITEM_USE).with(&sP_FE2CL_PC_ITEM_USE {
        iPC_ID: pc_id, iSkillID: skill_id, eST: skill.skill_type as i32, iTargetCnt: 1 });
    match &mut result {
        skills::SkillResult::Buff(value) => { response.push(value); broadcast.push(value); }
        skills::SkillResult::HealHP(value) => { response.push(value); broadcast.push(value); }
        _ => unreachable!("Validated linked item result"),
    }
    clients.get_sender().send_payload(response.build()?);
    let broadcast = broadcast.build()?;
    state.entity_map.for_each_around(EntityID::Player(pc_id), |client| { if client.get_player_id().ok() != Some(pc_id) { client.send_payload(broadcast.clone()); } });
    Ok(())
}

/// Eats a gumball, boosting the nano in `nano_slot` for the skill table's
/// duration. The gumball's flavor has to match the nano's style.
fn use_gumball(
    pc_id: i32,
    slot_num: usize,
    nano_slot: i16,
    gumball_id: i16,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    if !(0..SIZEOF_NANO_CARRY_SLOT as i16).contains(&nano_slot) {
        return Err(FFError::build(
            Severity::Warning,
            format!("Bad nano slot {}", nano_slot),
        ));
    }

    let stats = tdata_get().get_item_stats(gumball_id, ItemType::General)?;
    let skill_id = stats.linked_skill.ok_or_else(|| FFError::build(Severity::Warning, "Gumball has no linked skill".into()))?;
    let skill = tdata_get().get_skill(skill_id)?;
    if skill.skill_type != SkillType::NanoStimPak { return Err(FFError::build(Severity::Warning, "Invalid gumball linked skill".into())); }
    let required_style = match stats.stimpack_attribute {
        Some(1) => Some(CombatStyle::Adaptium), Some(2) => Some(CombatStyle::Blastons), Some(3) => Some(CombatStyle::Cosmix), Some(4) => None,
        _ => return Err(FFError::build(Severity::Warning, "Unknown gumball flavor".into())),
    };

    let player = state.get_player(pc_id)?;
    let nano_id = player
        .get_equipped_nano_id(nano_slot as usize)
        .ok_or_else(|| {
            FFError::build(
                Severity::Warning,
                format!("No nano equipped in slot {}", nano_slot),
            )
        })?;
    let nano_style = if player.get_active_nano_slot() == Some(nano_slot as usize) {
        Combatant::get_style(player)
    } else {
        player.get_nano(nano_id).and_then(|nano| nano.style().ok())
    }.ok_or_else(|| FFError::build(Severity::Warning, "Missing equipped Nano".into()))?;
    if required_style.is_some_and(|style| nano_style != style) {
        return Err(FFError::build(
            Severity::Warning,
            format!(
                "Gumball {} ({:?}) doesn't match nano {} ({:?})",
                gumball_id, required_style, nano_id, nano_style
            ),
        ));
    }

    if !player.item_skill_is_ready(skill_id) { return Err(FFError::build(Severity::Warning, "Item skill cooldown is active".into())); }
    let buff_id = match nano_slot {
        0 => BuffID::StimPakSlot1,
        1 => BuffID::StimPakSlot2,
        _ => BuffID::StimPakSlot3,
    };

    // consume one gumball
    let player = state.get_player_mut(pc_id)?;
    let slot = player.get_item_mut(ItemLocation::Inven, slot_num)?;
    Item::split_items(slot, 1).ok_or_else(|| {
        FFError::build(
            Severity::Warning,
            format!("Couldn't consume the gumball in slot {}", slot_num),
        )
    })?;
    let remaining = *player.get_item(ItemLocation::Inven, slot_num)?;
    player.start_item_skill_cooldown(skill_id, skill.cooldown);

    let player_eid = player.get_id();
    skills::apply_skill_buff(
        player,
        skill,
        0,
        BuffType::CashItem,
        Some(buff_id),
        Some(player_eid),
    )?;

    let resp = PacketBuilder::new(P_FE2CL_REP_PC_ITEM_USE_SUCC)
        .with(&sP_FE2CL_REP_PC_ITEM_USE_SUCC {
            iPC_ID: pc_id,
            eIL: ItemLocation::Inven as i32,
            iSlotNum: slot_num as i32,
            RemainItem: remaining.into_proto(),
            iSkillID: skill_id,
            eST: skill.skill_type as i32,
            iTargetCnt: 1,
        })
        .with(&sSkillResult_Buff {
            eCT: player.get_char_type() as i32,
            iID: pc_id,
            bProtected: unused!(),
            iConditionBitFlag: player.get_condition_bit_flag(),
        })
        .build()?;
    clients.get_sender().send_payload(resp);

    // Native count1 requires the typed16-byte trailer on the broadcast too.
    let bcast = PacketBuilder::new(P_FE2CL_PC_ITEM_USE).with(&sP_FE2CL_PC_ITEM_USE {
        iPC_ID: pc_id, iSkillID: skill_id, eST: skill.skill_type as i32, iTargetCnt: 1,
    }).with(&sSkillResult_Buff { eCT: CharType::Player as i32, iID: pc_id,
        bProtected: 0, iConditionBitFlag: player.get_condition_bit_flag() }).build()?;
    state.entity_map.for_each_around(player_eid, |c| { c.send_payload(bcast.clone()); });

    Ok(())
}

//
// Banking.
//

/// Error code the client shows when a bank is locked behind a membership card.
const ERROR_CODE_BANK_NO_MEMBERSHIP: i32 = 2;

/// Extra banks use fixed storage identities, independent of the card's shop slot.
fn membership_bank(npc_type: i32) -> Option<(usize, i16)> {
    match npc_type {
        TYPE_GOLD_BANKER => Some((1, ID_GOLD_MEMBERSHIP_CARD)),
        TYPE_EMERALD_BANKER => Some((2, ID_EMERALD_MEMBERSHIP_CARD)),
        TYPE_RUBY_BANKER => Some((3, ID_RUBY_MEMBERSHIP_CARD)),
        TYPE_SAPPHIRE_BANKER => Some((4, ID_SAPPHIRE_MEMBERSHIP_CARD)),
        _ => None,
    }
}

pub fn bank_open(pkt: Packet, clients: &ClientMap, state: &mut ShardServerState) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_PC_BANK_OPEN = pkt.get()?;
    // which banker was talked to decides which bank opens
    let npc_id = pkt.iNPC_ID;

    (|| {
        // work out which bank was asked for
        let bank_num = if npc_id == 0 {
            0
        } else {
            state.entity_map.validate_proximity(&[EntityID::Player(pc_id), EntityID::NPC(npc_id)], RANGE_INTERACT)?;
            let npc = state.get_npc(npc_id)?;
            if !npc.interactable || !npc.visible_to(state.get_player(pc_id)?) {
                return Err(FFError::build(Severity::Warning, "Banker is unavailable".into()));
            }
            match membership_bank(npc.ty) {
                Some((bank_num, card_id)) => {
                    let player = state.get_player(pc_id)?;
                    if !player.has_item_anywhere(ItemType::General, card_id) {
                        // a locked membership bank gets its own error code so
                        // the client explains why
                        let resp = sP_FE2CL_REP_PC_BANK_OPEN_FAIL {
                            iErrorCode: ERROR_CODE_BANK_NO_MEMBERSHIP,
                        };
                        client.send_packet(P_FE2CL_REP_PC_BANK_OPEN_FAIL, &resp);
                        return Ok(());
                    }
                    bank_num
                }
                // The ordinary Morbucks tellers and a single location marker
                // share bank 0. Other mission markers are not bank services.
                None if npc.ty == 686 || tdata_get().get_npc_stats(npc.ty)?.service_category == 12 => 0,
                None => return Err(FFError::build(
                    Severity::Warning,
                    format!("NPC {} does not offer banking", npc.ty),
                )),
            }
        };

        let player = state.get_player_mut(pc_id)?;
        player.set_active_bank(bank_num)?;

        let mut resp = sP_FE2CL_REP_PC_BANK_OPEN_SUCC {
            iExtraBank: bank_num as i32,
            ..Default::default()
        };
        for (slot_num, item) in resp.aBank.iter_mut().enumerate() {
            *item = (*player.get_bank_slot(bank_num, slot_num)?).into_proto();
        }
        client.send_packet(P_FE2CL_REP_PC_BANK_OPEN_SUCC, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_BANK_OPEN_FAIL {
            iErrorCode: unused!(),
        };
        client.send_packet(P_FE2CL_REP_PC_BANK_OPEN_FAIL, &resp);
    })
}

pub fn bank_close(pkt: Packet, clients: &ClientMap, state: &mut ShardServerState) -> FFResult<()> {
    let _pkt: &sP_CL2FE_REQ_PC_BANK_CLOSE = pkt.get()?;
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;

    // fall back to the main bank so a later item move can't land in a
    // membership bank the player no longer has open
    state.get_player_mut(pc_id)?.set_active_bank(0)?;

    let resp = sP_FE2CL_REP_PC_BANK_CLOSE_SUCC { iPC_ID: pc_id };
    client.send_packet(P_FE2CL_REP_PC_BANK_CLOSE_SUCC, &resp);
    Ok(())
}

#[cfg(test)]
mod vendor_contract_tests {
    use super::*;
    #[test]
    fn battery_packs_do_not_include_weapons_or_other_general_items() {
        for id in [3, 4] {
            assert!(is_battery_pack(ItemType::General, id));
            assert!(!is_battery_pack(ItemType::Hand, id));
        }
        assert!(!is_battery_pack(ItemType::General, 119));
    }
    #[test]
    fn invalid_sale_counts_never_reach_the_split_or_currency_mutation() {
        for count in [-1, 0, 2, 65536] { assert!(validate_vendor_quantity(count, 1).is_err()); }
        assert!(validate_vendor_quantity(1, 1).is_ok());
        assert!(validate_vendor_quantity(25, 25).is_ok());
    }
    #[test]
    fn vendor_destination_must_be_empty_and_in_range() {
        crate::tabledata::tdata_init().unwrap();
        let mut player = crate::entity::Player::new(1, 0);
        assert!(validate_vendor_destination(&player, 49).is_ok());
        assert!(validate_vendor_destination(&player, -1).is_err());
        assert!(validate_vendor_destination(&player, 50).is_err());
        player.set_item(ItemLocation::Inven, 0, Some(Item::new(ItemType::UpperBody, 67))).unwrap();
        assert!(validate_vendor_destination(&player, 0).is_err());
        assert_eq!(player.get_item(ItemLocation::Inven, 0).unwrap().unwrap().id, 67);
    }
}

#[cfg(test)]
#[path = "item_buff_tests.rs"]
mod buff_item_tests;
