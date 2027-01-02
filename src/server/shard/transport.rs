use crate::{
    chunk::InstanceID,
    database::DbImpl,
    defines::*,
    entity::{Combatant, Entity, EntityID, Player, TimeTravel, TravelService},
    enums::*,
    error::*,
    helpers,
    item::Item,
    net::{
        packet::{PacketID::*, *},
        ClientMap, FFClient,
    },
    state::ShardServerState,
    tabledata::tdata_get,
    util,
};

pub fn regist_transportation_location(
    pkt: Packet,
    client: &FFClient,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_REGIST_TRANSPORTATION_LOCATION = pkt.get()?;
    (|| {
            let pc_id = client.get_player_id()?;
            let npc = state.get_npc(pkt.iNPC_ID)?;
            let npc_type = npc.ty;
            state
                .entity_map
                .validate_proximity(&[EntityID::Player(pc_id), npc.get_id()], RANGE_INTERACT)?;

            let player = state.get_player_mut(pc_id)?;
            let transport_type: TransportationType = pkt.eTT.try_into()?;
            match transport_type {
                TransportationType::Warp => {
                    let location_data = tdata_get().get_scamper_data(pkt.iLocationID)?;
                    if location_data.npc_type != npc_type {
                        return Err(FFError::build(
                            Severity::Warning,
                            format!(
                                "Player {} tried to register a S.C.A.M.P.E.R. location with the wrong NPC type",
                                player.get_player_id()
                            ),
                        ));
                    }
                    player.unlock_scamper_location(pkt.iLocationID)?;
                }
                TransportationType::Wyvern => {
                    let location_data = tdata_get().get_skyway_data(pkt.iLocationID)?;
                    if location_data.npc_type != npc_type {
                        return Err(FFError::build(
                            Severity::Warning,
                            format!(
                                "Player {} tried to register a Skyway location with the wrong NPC type",
                                player.get_player_id()
                            ),
                        ));
                    }
                    player.unlock_skyway_location(pkt.iLocationID)?;
                }
                other => {
                    return Err(FFError::build(
                        Severity::Warning,
                        format!("Can't register transportation type {:?}", other),
                    ));
                }
            }

            let resp = sP_FE2CL_REP_PC_REGIST_TRANSPORTATION_LOCATION_SUCC {
                eTT: pkt.eTT,
                iLocationID: pkt.iLocationID,
                iWarpLocationFlag: player.flags.scamper_flags.get_chunk(0).unwrap(),
                aWyvernLocationFlag: player.flags.skyway_flags.to_array().unwrap(),
            };

            client.send_packet(P_FE2CL_REP_PC_REGIST_TRANSPORTATION_LOCATION_SUCC, &resp);
            Ok(())
        })().catch_fail(
        || {
            let resp = sP_FE2CL_REP_PC_REGIST_TRANSPORTATION_LOCATION_FAIL {
                eTT: pkt.eTT,
                iLocationID: pkt.iLocationID,
                iErrorCode: unused!(),
            };

            client.send_packet(P_FE2CL_REP_PC_REGIST_TRANSPORTATION_LOCATION_FAIL, &resp);
        }
    )
}

// The signed 0104 trip ID reserves bit 30 for Turbo Time. Both item fields keep
// their original meaning and ordinary trips keep their original wire values.
const SKYWAY_TURBO: i32 = 1 << 30;

pub fn warp_use_transportation(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_WARP_USE_TRANSPORTATION = pkt.get()?;

    (|| {
        let client = clients.get_sender();
        let pc_id = client.get_player_id()?;

        let npc = state.get_npc(pkt.iNPC_ID)?;
        let npc_type = npc.ty;
        state
            .entity_map
            .validate_proximity(&[EntityID::Player(pc_id), npc.get_id()], RANGE_INTERACT)?;

        let player = state.get_player_mut(pc_id)?;
        if player.get_skyway_ride().is_some() {
            return Err(FFError::build(Severity::Warning, "Already riding the Skyway".into()));
        }
        let turbo = pkt.iTransporationID & SKYWAY_TURBO != 0;
        let trip_id = pkt.iTransporationID & !SKYWAY_TURBO;
        let trip = tdata_get().get_trip_data(trip_id)?;
        if turbo && (trip.transportation_type != TransportationType::Wyvern ||
            pkt.eIL != 4 || pkt.iSlotNum != 0) {
            return Err(FFError::build(Severity::Warning, "Invalid Turbo Time request".into()));
        }
        let service = TravelService::for_trip(trip)?;
        let standard_fare = trip.cost.checked_mul(if turbo { 2 } else { 1 })
            .ok_or_else(|| FFError::build(Severity::Warning, "Invalid transportation fare".into()))?;
        let fare = player.travel_vouchers.fare(service, standard_fare);
        let new_taros = player.get_taros().checked_sub(fare).ok_or_else(|| {
            FFError::build(Severity::Warning, format!("Player {pc_id} cannot afford the trip"))
        })?;
        match trip.transportation_type {
            TransportationType::Warp => {
                let src_data = tdata_get().get_scamper_data(trip.start_location)?;
                if !player
                    .is_scamper_location_unlocked(trip.start_location)
                    .unwrap()
                {
                    return Err(FFError::build(
                        Severity::Warning,
                        format!(
                            "Player {} tried to warp from an unregistered S.C.A.M.P.E.R. location",
                            player.get_player_id()
                        ),
                    ));
                }

                let dest_data = tdata_get().get_scamper_data(trip.end_location)?;
                if !player
                    .is_scamper_location_unlocked(trip.end_location)
                    .unwrap()
                {
                    return Err(FFError::build(
                        Severity::Warning,
                        format!(
                            "Player {} tried to warp to an unregistered S.C.A.M.P.E.R. location",
                            player.get_player_id()
                        ),
                    ));
                }

                if src_data.npc_type != npc_type {
                    return Err(FFError::build(
                        Severity::Warning,
                        format!(
                            "Player {} tried to warp with the wrong NPC type",
                            player.get_player_id()
                        ),
                    ));
                }

                player.set_taros(new_taros);
                player.set_position(dest_data.pos);
            }
            TransportationType::Wyvern => {
                let src_data = tdata_get().get_skyway_data(trip.start_location)?;
                if !player
                    .is_skyway_location_unlocked(trip.start_location)
                    .unwrap()
                {
                    return Err(FFError::build(
                        Severity::Warning,
                        format!(
                            "Player {} tried to warp from an unregistered Skyway location",
                            player.get_player_id()
                        ),
                    ));
                }

                if !player.is_skyway_location_unlocked(trip.end_location)? {
                    return Err(FFError::build(
                        Severity::Warning,
                        format!(
                            "Player {} tried to warp to an unregistered Skyway location",
                            player.get_player_id()
                        ),
                    ));
                }

                if src_data.npc_type != npc_type {
                    return Err(FFError::build(
                        Severity::Warning,
                        format!(
                            "Player {} tried to warp with the wrong NPC type",
                            player.get_player_id()
                        ),
                    ));
                }

                let path = tdata_get().get_skyway_path(trip.route_number)?;
                player.deactivate_nano();
                player.start_skyway_ride(path, fare, turbo);
                // we don't charge the player until the ride is done
            }
            other => {
                return Err(FFError::build(
                    Severity::Warning,
                    format!("Can't warp with transportation type {:?}", other),
                ));
            }
        }

        let new_pos = player.get_position();
        let resp = sP_FE2CL_REP_PC_WARP_USE_TRANSPORTATION_SUCC {
            eTT: trip.transportation_type as i32,
            iX: new_pos.x,
            iY: new_pos.y,
            iZ: new_pos.z,
            iCandy: new_taros as i32,
        };

        client.send_packet(P_FE2CL_REP_PC_WARP_USE_TRANSPORTATION_SUCC, &resp);

        if trip.transportation_type == TransportationType::Wyvern {
            helpers::broadcast_monkey(pc_id, RideType::Wyvern, state);
        } else {
            // S.C.A.M.P.E.R. relocates immediately, without LOADING_COMPLETE.
            // Refresh even overlapping observers so they receive the new pose.
            let chunk = player.get_chunk_coords();
            let id = player.get_id();
            state.entity_map.update(id, None, true);
            state.entity_map.update(id, Some(chunk), true);
            state.get_player_mut(pc_id)?.complete_trip(service);
        }

        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_WARP_USE_TRANSPORTATION_FAIL {
            iTransportationID: pkt.iTransporationID,
            iErrorCode: unused!(),
        };

        clients
            .get_sender()
            .send_packet(P_FE2CL_REP_PC_WARP_USE_TRANSPORTATION_FAIL, &resp);
    })
}

pub fn warp_use_npc(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_WARP_USE_NPC = pkt.get()?;

    (|| {
        let item_remaining = do_warp(
            clients,
            state,
            WarpSource::Npc(pkt.iNPC_ID),
            pkt.iWarpID,
            pkt.eIL1,
            pkt.iItemSlot1 as usize,
            pkt.eIL2,
            pkt.iItemSlot2 as usize,
        )?;

        let client = clients.get_sender();
        let player = state.get_player(client.get_player_id().unwrap()).unwrap();
        let pos = player.get_position();
        let taros_left = player.get_taros();
        let resp = sP_FE2CL_REP_PC_WARP_USE_NPC_SUCC {
            iX: pos.x,
            iY: pos.y,
            iZ: pos.z,
            eIL: pkt.eIL2,
            iItemSlotNum: pkt.iItemSlot2,
            Item: item_remaining.into_proto(),
            iCandy: taros_left as i32,
        };

        client.send_packet(P_FE2CL_REP_PC_WARP_USE_NPC_SUCC, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_WARP_USE_NPC_FAIL {
            iErrorCode: unused!(),
        };
        clients
            .get_sender()
            .send_packet(P_FE2CL_REP_PC_WARP_USE_NPC_FAIL, &resp);
    })
}

// The ordinary 0104 time-lab button sends zero in the route word.
const SKIP_FUTURE: i32 = 1 << 30;

enum WarpSource {
    Npc(i32),
    Direct,
    FutureSkip(i64),
}

pub async fn time_to_go_warp(
    pkt: Packet,
    clients: &ClientMap<'_>,
    state: &tokio::sync::Mutex<ShardServerState>,
    db: &impl DbImpl,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_TIME_TO_GO_WARP = pkt.get()?;
    let client = clients.get_sender();
    async {
        let pc_id = client.get_player_id()?;
        let source = if pkt.iWarpID == SKIP_FUTURE {
            let uid = state.lock().await.get_player(pc_id)?.get_uid();
            if !db.has_other_past_player(client.get_account_id()?, uid).await? {
                return Err(FFError::build(
                    Severity::Warning,
                    "Another character on this account must have reached the Past".into(),
                ));
            }
            WarpSource::FutureSkip(uid)
        } else {
            WarpSource::Direct
        };
        // Never hold the shard lock across the roster query. Recheck the live
        // sender and all travel conditions before changing any player state.
        let mut state = state.lock().await;
        let player = state.get_player(pc_id)?;
        if client.get_player_id()? != pc_id || player.is_future_done() {
            return Err(FFError::build(
                Severity::Warning,
                format!("Player {pc_id} cannot travel to the time lab"),
            ));
        }

        let item_remaining = do_warp(
            clients,
            &mut state,
            source,
            ID_TIME_MACHINE_WARP,
            pkt.eIL1,
            pkt.iItemSlot1 as usize,
            pkt.eIL2,
            pkt.iItemSlot2 as usize,
        )?;

        let player = state.get_player(pc_id)?;
        let pos = player.get_position();
        let taros_left = player.get_taros();
        let resp = sP_FE2CL_REP_PC_WARP_USE_NPC_SUCC {
            iX: pos.x,
            iY: pos.y,
            iZ: pos.z,
            eIL: pkt.eIL2,
            iItemSlotNum: pkt.iItemSlot2,
            Item: item_remaining.into_proto(),
            iCandy: taros_left as i32,
        };

        client.send_packet(P_FE2CL_REP_PC_WARP_USE_NPC_SUCC, &resp);
        Ok(())
    }
    .await
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_WARP_USE_NPC_FAIL {
            iErrorCode: unused!(),
        };

        client.send_packet(P_FE2CL_REP_PC_WARP_USE_NPC_FAIL, &resp);
    })
}

fn prepare_past_arrival(player: &Player) -> FFResult<Player> {
    if player.is_future_done() || player.get_mapnum() != tdata_get().get_warp_data(ID_TIME_MACHINE_WARP)?.map_num
        || player.get_hp() <= 0 || player.skyway_ride.is_some() || player.trade_id.is_some()
        || (!player.in_time_lab_shortcut() && player.get_level() < FUTURE_END_LEVEL)
        || (player.in_time_lab_shortcut() && player.get_guide() == PlayerGuide::Computress)
    {
        return Err(FFError::build(Severity::Warning, "Cannot leave the time lab for the Past".into()));
    }

    // Stage both the player and the notifications. A rejected warp must not
    // leave a level, a Nano or a completed mission behind.
    let mut next = player.clone();
    let mut updates = Vec::new();
    for task_id in next.mission_journal.get_current_task_ids() {
        remove_warp_task(&mut next, task_id, &mut updates)?;
    }
    if player.in_time_lab_shortcut() {
        grant_future_growth(&mut next, &mut updates)?;
    }
    next.set_future_done();
    next.time_travel = Some(TimeTravel::Arrival(updates));
    // Commit any mission earned with banked FM even if the player disconnects
    // before LOADING_COMPLETE. Only its notification waits for the new map.
    next.set_fusion_matter(next.get_fusion_matter());
    Ok(next)
}

fn grant_future_growth(next: &mut Player, updates: &mut Vec<Packet>) -> FFResult<()> {
    if next.get_level() < FUTURE_END_LEVEL {
        next.set_level(FUTURE_END_LEVEL)?;
        updates.push(Packet::new(P_FE2CL_REP_PC_CHANGE_LEVEL, &sP_FE2CL_REP_PC_CHANGE_LEVEL {
            iPC_ID: next.get_player_id(),
            iPC_Level: next.get_level(),
        })?);
    }
    let tables = tdata_get();
    for level in 1..FUTURE_END_LEVEL {
        // AvatarGrowth names the mission at its starting level and the
        // awarded Nano at the following level. Buttercup belongs to the tutorial.
        let start = tables.get_player_stats(level)?.nano_quest_task_id.ok_or_else(|| {
            FFError::build(Severity::Warning, format!("Missing growth mission at level {level}"))
        })?;
        let mission = tables.get_task_definition(start)?.mission_id;
        if !next.mission_journal.is_mission_completed(mission)? {
            next.mission_journal.set_mission_completed(mission)?;
            updates.push(Packet::new(P_FE2CL_REP_PC_MISSION_COMPLETE_SUCC,
                &sP_FE2CL_REP_PC_MISSION_COMPLETE_SUCC { iMissionNum: mission })?);
        }
        let nano_id = tables.get_player_stats(level + 1)?.nano_id;
        if next.get_nano(nano_id).is_none() {
            next.unlock_nano(nano_id)?;
            updates.push(Packet::new(P_FE2CL_REP_PC_NANO_CREATE_SUCC, &sP_FE2CL_REP_PC_NANO_CREATE_SUCC {
                iPC_FusionMatter: next.get_fusion_matter() as i32,
                iQuestItemSlotNum: -1,
                QuestItem: None.into_proto(),
                Nano: next.get_nano(nano_id).into_proto(),
                iPC_Level: next.get_level(),
            })?);
        }
    }
    Ok(())
}

fn remove_warp_task(player: &mut Player, task_id: i32, updates: &mut Vec<Packet>) -> FFResult<()> {
    let task = player.mission_journal.remove_task(task_id)?;
    player.native_stage.editor_missions.remove(&task.get_task_def().mission_id);
    for &item in &task.get_task_def().delete_qitems {
        if player.get_quest_item_count(item) == 0 {
            continue;
        }
        let slot = player.set_quest_item_count(item, 0)?;
        updates.push(Packet::new(P_FE2CL_REP_PC_ITEM_DELETE_SUCC,
            &sP_FE2CL_REP_PC_ITEM_DELETE_SUCC {
                eIL: ItemLocation::QInven as i32,
                iSlotNum: slot as i32,
            })?);
    }
    updates.push(Packet::new(P_FE2CL_REP_PC_TASK_STOP_SUCC,
        &sP_FE2CL_REP_PC_TASK_STOP_SUCC { iTaskNum: task_id })?);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn do_warp(
    clients: &ClientMap,
    state: &mut ShardServerState,
    source: WarpSource,
    warp_id: i32,
    req_item_location_ord: i32,
    req_item_slot: usize,
    req_item_consume_location_ord: i32,
    req_item_consume_slot: usize,
) -> FFResult<Option<Item>> {
    let warp_data = tdata_get().get_warp_data(warp_id)?;
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;

    let mut to_past = false;

    if let WarpSource::Npc(npc_id) = source {
        let npc = state.get_npc(npc_id)?;
        if npc.ty != warp_data.npc_type {
            return Err(FFError::build(
                Severity::Warning,
                format!("Player {} tried to warp with the wrong NPC type", pc_id),
            ));
        }
        to_past = npc.ty == TYPE_TIME_MACHINE;
        if to_past && (npc.instance_id != state.get_player(pc_id)?.instance_id
            || state.entity_map.get_entity_chunk(EntityID::Player(pc_id)).is_none())
        {
            return Err(FFError::build(Severity::Warning, "Time machine is not in the loaded lab".into()));
        }

        // proximity check.
        // for some reason, the time machine NPC's range is HUGE
        // but we don't need to check anyway since it's a special case
        if npc.ty != TYPE_TIME_MACHINE {
            state
                .entity_map
                .validate_proximity(&[EntityID::Player(pc_id), npc.get_id()], RANGE_INTERACT)?;
        }
    }

    let player = state.get_player(pc_id)?;
    let shortcut = matches!(source, WarpSource::FutureSkip(_));
    if let WarpSource::FutureSkip(uid) = source {
        if player.get_uid() != uid || warp_id != ID_TIME_MACHINE_WARP
            || state.entity_map.get_entity_chunk(player.get_id()).is_none()
            || !player.flags.tutorial_flag || player.is_future_done() || player.get_mapnum() != ID_OVERWORLD
            || player.get_hp() <= 0 || player.skyway_ride.is_some() || player.trade_id.is_some()
        {
            return Err(FFError::build(Severity::Warning, "Cannot skip the Future here".into()));
        }
    }
    // Route 28 normally carries the whole group. Eligibility belongs to one account.
    let group_warp = warp_data.is_group_warp && !shortcut && !to_past;

    if player.get_taros() < warp_data.cost {
        return Err(FFError::build(
            Severity::Warning,
            format!(
                "Player {} doesn't have enough taros to warp",
                player.get_player_id()
            ),
        ));
    }

    if !shortcut && player.get_level() < warp_data.min_level {
        return Err(FFError::build(
            Severity::Warning,
            format!(
                "Player {} isn't a high enough level to warp ({} < {})",
                player.get_player_id(),
                player.get_level(),
                warp_data.min_level
            ),
        ));
    }

    if let Some((_, task_id)) = warp_data.req_task {
        if !player.mission_journal.get_current_task_ids().contains(&task_id) {
            return Err(FFError::build(
                Severity::Warning,
                "Required warp quest stage is not active".into(),
            ));
        }
    }
    if let Some(mission_id) = warp_data.req_completed_mission {
        if !player.mission_journal.is_mission_completed(mission_id)? {
            return Err(FFError::build(
                Severity::Warning,
                "Required warp quest is not completed".into(),
            ));
        }
    }
    if let Some((item_type, item_id)) = warp_data.req_item {
        let count = if item_type == ItemType::Quest {
            player.get_quest_item_count(item_id)
        } else {
            let item = player
                .get_item(req_item_location_ord.try_into()?, req_item_slot)?
                .as_ref();
            if !item.is_some_and(|item| item.ty == item_type && item.id == item_id) {
                return Err(FFError::build(
                    Severity::Warning,
                    "Required warp item slot does not match".into(),
                ));
            }
            if warp_data.req_item_count == 0 {
                1
            } else {
                let slots = player.find_items(ItemLocation::Inven, |item| {
                    item.ty == item_type && item.id == item_id
                });
                let mut count = 0;
                for slot in slots {
                    if let Some(item) = player.get_item(ItemLocation::Inven, slot)? {
                        count += usize::from(item.quantity.max(1));
                    }
                }
                count
            }
        };
        if !warp_item_quantity_allowed(warp_data.req_item_count, count) {
            return Err(FFError::build(
                Severity::Warning,
                "Not enough required warp items".into(),
            ));
        }
    }

    // group proximity check
    let position = player.get_position();
    if group_warp {
        if let Some(group_id) = player.group_id {
            let group = state.groups.get(&group_id).unwrap();
            for member_id in group.get_member_ids() {
                if let EntityID::Player(member_pc_id) = *member_id {
                    if member_pc_id == pc_id {
                        continue;
                    }

                    let member = state.get_player(member_pc_id).unwrap();
                    if member.instance_id != player.instance_id || member.get_position().distance_to(&position) > RANGE_GROUP_WARP {
                        return Err(FFError::build(
                            Severity::Warning,
                            format!(
                                "Player {} tried to group warp with a group member too far away",
                                pc_id
                            ),
                        ));
                    }
                }
            }
        }
    }

    // good to warp
    let mut arrival = to_past.then(|| prepare_past_arrival(player)).transpose()?;
    let player = arrival.as_mut().unwrap_or(state.get_player_mut(pc_id)?);

    let mut item_consumed = None;
    if let Some((item_type, item_id)) = warp_data.req_item_consumed {
        let item = player.get_item_mut(
            req_item_consume_location_ord.try_into()?,
            req_item_consume_slot,
        )?;
        if !item
            .as_mut()
            .is_some_and(|item| item.ty == item_type && item.id == item_id)
        {
            return Err(FFError::build(
                Severity::Warning,
                format!(
                    "Player {} doesn't have the required consumed item ({:?}) to warp",
                    player.get_player_id(),
                    warp_data.req_item_consumed
                ),
            ));
        }
        Item::split_items(item, 1); // consume item
        item_consumed = *item;
    }
    player.set_taros(player.get_taros() - warp_data.cost);
    if let Some(next) = arrival {
        *state.get_player_mut(pc_id)? = next;
    }

    let mut pc_ids_to_warp = vec![pc_id];
    if group_warp {
        if let Some(group_id) = state.get_player(pc_id)?.group_id {
            let group = state.groups.get(&group_id).unwrap();
            for member_id in group.get_member_ids() {
                if let EntityID::Player(member_pc_id) = *member_id {
                    if member_pc_id == pc_id {
                        continue;
                    }
                    pc_ids_to_warp.push(member_pc_id);
                }
            }
        }
    }

    let instance_num = if warp_data.is_instance {
        Some(util::rand_range_inclusive(1, u32::MAX))
    } else {
        None
    };

    for warping_pc_id in pc_ids_to_warp {
        // A committed portal warp ends the run, including group passengers.
        // Do this after all warp validation, so a failed warp keeps the race.
        // The warp success is the authoritative client lifecycle edge; sending
        // a race-cancel reply here would be an uncorrelated transaction.
        state.ongoing_races.remove(&warping_pc_id);
        let player = state.get_player_mut(warping_pc_id)?;
        let client = player.get_client().unwrap();
        player.clear_recall_point();
        player.set_pre_warp();
        player.set_position(warp_data.pos);
        let instance_id = InstanceID {
            channel_num: player.instance_id.channel_num,
            map_num: warp_data.map_num,
            instance_num,
        };
        player.set_instance_id(instance_id);
        if shortcut {
            player.time_travel = Some(TimeTravel::Shortcut(instance_id));
        }

        // force vehicle dismount
        player.dismount_vehicle();

        // generic NPC warp packet for players that are warping along.
        // caller should reply with the correct packet for the initiator
        if warping_pc_id != pc_id {
            let resp = sP_FE2CL_REP_PC_WARP_USE_NPC_SUCC {
                iX: player.get_position().x,
                iY: player.get_position().y,
                iZ: player.get_position().z,
                eIL: ItemLocation::end(),
                iItemSlotNum: unused!(),
                Item: None.into_proto(),
                iCandy: player.get_taros() as i32,
            };
            client.send_packet(P_FE2CL_REP_PC_WARP_USE_NPC_SUCC, &resp);
        }

        helpers::broadcast_state(warping_pc_id, player.get_state_bit_flag(), state);

        // we remove the player from the chunk here and wait for PC_LOADING_COMPLETE to put them back.
        // it needs to be done this way or the client will miss the PC/NPC_ENTER packets.
        state.entity_map.update(EntityID::Player(warping_pc_id), None, true);
    }

    Ok(item_consumed)
}

// A zero authoring count preserves the legacy one-item presence requirement.
fn warp_item_quantity_allowed(required: u16, available: usize) -> bool {
    available >= usize::from(required.max(1))
}

#[cfg(test)]
mod warp_condition_tests {
    use super::*;
    use crate::{
        chunk::TickMode,
        entity::Player,
        net::{ClientMetadata, ClientType},
        server::shard::pc::pc_loading_complete,
        tabledata::tdata_init,
        Position,
    };
    use std::collections::HashMap;

    fn add_player(state: &mut ShardServerState, position: Position, level: i16)
        -> (HashMap<usize, FFClient>, tokio::sync::mpsc::UnboundedReceiver<crate::net::ClientMessage>)
    {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let client = FFClient::new(tx, ClientMetadata::new(
            "127.0.0.1:39019".parse().unwrap(),
            Some(ClientType::GameClient { account_id: 1, serial_key: 1, pc_id: Some(1) }),
        ));
        let mut player = Player::new(1, 0);
        player.set_player_id(1);
        player.set_client(client.clone());
        player.set_position(position);
        player.set_level(level).unwrap();
        let chunk = player.get_chunk_coords();
        state.entity_map.track(Box::new(player), TickMode::Always);
        let pc = EntityID::Player(1);
        state.entity_map.update(pc, Some(chunk), false);
        (HashMap::from([(1, client)]), rx)
    }

    #[test]
    fn future_skip_preserves_existing_tuning_and_only_completes_growth_missions() {
        let tables = tdata_init().unwrap();
        let mut player = Player::new(1, 1);
        player.set_player_id(1);
        assert!(prepare_past_arrival(&player).is_err());
        player.set_tutorial_done();
        player.set_level(2).unwrap();
        player.set_fusion_matter(57);
        let skill = tables.get_nano_stats(2).unwrap().skills[1];
        player.unlock_nano(2).unwrap().set_stamina(71);
        player.tune_nano(2, Some(skill)).unwrap();
        player.mission_journal.set_mission_completed(504).unwrap();
        for id in [546, 71] {
            assert!(player.mission_journal.start_task(tables.get_task_definition(id).unwrap().into(), 2).unwrap());
        }

        player.instance_id.map_num = 14;
        player.update_guide(PlayerGuide::Ben);
        assert!(prepare_past_arrival(&player).is_err());
        player.time_travel = Some(TimeTravel::Shortcut(player.instance_id));
        let next = prepare_past_arrival(&player).unwrap();
        assert_eq!(player.get_level(), 2);
        assert!(player.get_nano(3).is_none());
        assert_eq!(next.get_level(), 4);
        assert_eq!(next.get_fusion_matter(), 57);
        assert_eq!(next.get_nano(2).unwrap().selected_skill, Some(skill));
        assert_eq!(next.get_nano(2).unwrap().get_stamina(), 71);
        assert!((1..=4).all(|id| next.get_nano(id).is_some()));
        assert!(next.mission_journal.get_current_task_ids().is_empty());
        let side_mission = tables.get_task_definition(71).unwrap().mission_id;
        assert!(!next.mission_journal.is_mission_completed(side_mission).unwrap());
        for mission in [504, 512, 516] {
            assert!(next.mission_journal.is_mission_completed(mission).unwrap());
        }
        let Some(TimeTravel::Arrival(updates)) = &next.time_travel else { panic!() };
        assert_eq!(updates.iter().filter(|p| p.id() == P_FE2CL_REP_PC_NANO_CREATE_SUCC).count(), 2);
        assert!(next.is_future_done());
        assert!(prepare_past_arrival(&next).is_err());
        player.set_level(6).unwrap();
        assert_eq!(prepare_past_arrival(&player).unwrap().get_level(), 6);
    }

    #[test]
    fn future_skip_is_personal_and_cannot_repeat_during_loading() {
        use crate::entity::Group;
        tdata_init().unwrap();
        let mut state = ShardServerState::default();
        let pos = Position::new(632032, 187177, -5500);
        let (connections, _rx) = add_player(&mut state, pos, 1);
        let clients = ClientMap::new(1, &connections);
        let group = uuid::Uuid::new_v4();
        let mut members = Group::new(EntityID::Player(1));
        members.add_member(EntityID::Player(2)).unwrap();
        state.groups.insert(group, members);
        let mut peer = Player::new(2, 1);
        peer.set_player_id(2);
        peer.set_position(pos);
        peer.group_id = Some(group);
        state.entity_map.track(Box::new(peer), TickMode::Always);
        let player = state.get_player_mut(1).unwrap();
        player.set_tutorial_done();
        player.group_id = Some(group);
        let warp = |state: &mut ShardServerState, source| {
            do_warp(&clients, state, source, ID_TIME_MACHINE_WARP, 4, 0, 4, 0)
        };
        assert!(warp(&mut state, WarpSource::Direct).is_err());
        assert!(warp(&mut state, WarpSource::FutureSkip(2)).is_err());
        assert_eq!(state.get_player(1).unwrap().get_level(), 1);
        warp(&mut state, WarpSource::FutureSkip(1)).unwrap();
        assert_eq!(state.get_player(1).unwrap().get_mapnum(), 14);
        assert_eq!(state.get_player(1).unwrap().get_level(), 1);
        assert!(state.get_player(1).unwrap().get_nano(2).is_none());
        assert_eq!(state.get_player(2).unwrap().get_mapnum(), ID_OVERWORLD);
        assert_eq!(state.get_player(2).unwrap().get_level(), 1);
        assert!(warp(&mut state, WarpSource::FutureSkip(1)).is_err());
    }

    fn select_guide(clients: &ClientMap, state: &mut ShardServerState) -> FFResult<()> {
        let request = Packet::new(P_CL2FE_REQ_PC_CHANGE_MENTOR,
            &sP_CL2FE_REQ_PC_CHANGE_MENTOR { iMentor: 4, ..Default::default() })?;
        super::super::pc::pc_change_mentor(request, clients.get_sender(), state)
    }

    #[test]
    fn guide_change_requires_the_machine_not_a_guide_of_the_same_category() {
        tdata_init().unwrap();
        let mut state = ShardServerState::default();
        let position = |state: &ShardServerState, ty| {
            let ids = state.entity_map.find_npcs(|npc| npc.ty == ty && npc.instance_id == InstanceID::default());
            state.get_npc(ids[0]).unwrap().get_position()
        };
        let dexter = position(&state, 728);
        let changer = position(&state, TYPE_GUIDE_CHANGER);
        let (connections, _rx) = add_player(&mut state, dexter, 4);
        let clients = ClientMap::new(1, &connections);
        assert!(select_guide(&clients, &mut state).is_err());
        let player = state.get_player_mut(1).unwrap();
        assert_eq!(player.get_guide_count(), 0);
        player.set_position(changer);
        let chunk = player.get_chunk_coords();
        state.entity_map.update(EntityID::Player(1), Some(chunk), false);
        select_guide(&clients, &mut state).unwrap();
        assert!(select_guide(&clients, &mut state).is_err());
        assert_eq!(state.get_player(1).unwrap().get_guide_count(), 1);
    }

    #[test]
    fn future_skip_settles_once_after_the_machine_and_only_notifies_on_past_arrival() {
        use crate::net::ClientMessage;
        tdata_init().unwrap();
        let mut state = ShardServerState::default();
        let (connections, mut rx) = add_player(&mut state, Position::new(632032, 187177, -5500), 1);
        let clients = ClientMap::new(1, &connections);
        let load = |state: &mut ShardServerState| {
            let request = Packet::new(P_CL2FE_REQ_PC_LOADING_COMPLETE,
                &sP_CL2FE_REQ_PC_LOADING_COMPLETE { iPC_ID: 1 }).unwrap();
            pc_loading_complete(request, &clients, state).unwrap();
        };
        let mut rewards = || std::iter::from_fn(|| rx.try_recv().ok()).filter_map(|msg| match msg {
            ClientMessage::SendPacket(p) if matches!(p.id(), P_FE2CL_REP_PC_CHANGE_LEVEL |
                P_FE2CL_REP_PC_NANO_CREATE_SUCC | P_FE2CL_REP_PC_MISSION_COMPLETE_SUCC) => Some(p.id()),
            _ => None,
        }).collect::<Vec<_>>();
        state.get_player_mut(1).unwrap().set_tutorial_done();
        do_warp(&clients, &mut state, WarpSource::FutureSkip(1), ID_TIME_MACHINE_WARP, 4, 0, 4, 0).unwrap();
        assert!(select_guide(&clients, &mut state).is_err());
        load(&mut state);
        let player = state.get_player(1).unwrap();
        let instance = player.instance_id;
        assert_eq!(player.get_level(), 1);
        assert!(player.get_nano(2).is_none());
        assert!(!player.mission_journal.is_mission_completed(504).unwrap());
        let find = |ty| state.entity_map.find_npcs(|npc| npc.instance_id == instance && npc.ty == ty)[0];
        let exit = find(TYPE_TIME_MACHINE);
        let console = state.get_npc(find(TYPE_TIME_MACHINE_CONSOLE)).unwrap().get_position();
        assert!(warp_use_npc(portal(exit, 76, None), &clients, &mut state).is_err());
        state.get_player_mut(1).unwrap().set_position(console);
        select_guide(&clients, &mut state).unwrap();
        assert_eq!(state.get_player(1).unwrap().get_level(), 1);
        assert!(rewards().is_empty());
        warp_use_npc(portal(exit, 76, None), &clients, &mut state).unwrap();
        assert!(warp_use_npc(portal(exit, 76, None), &clients, &mut state).is_err());
        assert!(rewards().is_empty());
        load(&mut state);
        let player = state.get_player(1).unwrap();
        assert_eq!(player.get_mapnum(), ID_OVERWORLD);
        assert!(player.is_future_done());
        assert_eq!(player.get_level(), 4);
        assert!((1..=4).all(|id| player.get_nano(id).is_some()));
        let updates = rewards();
        assert_eq!(updates.first(), Some(&P_FE2CL_REP_PC_CHANGE_LEVEL));
        assert_eq!(updates.iter().filter(|&&id| id == P_FE2CL_REP_PC_NANO_CREATE_SUCC).count(), 3);
        load(&mut state);
        assert!(rewards().is_empty());
        assert!(do_warp(&clients, &mut state, WarpSource::FutureSkip(1), ID_TIME_MACHINE_WARP, 4, 0, 4, 0).is_err());
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn future_skip_sqlite_return_and_relogin_preserve_progress_only_in_the_past() {
        use crate::database::open_test_sqlite;
        use std::fs;

        tdata_init().unwrap();
        fs::create_dir_all("target/time-travel").unwrap();
        let path = format!("target/time-travel/{}.db", uuid::Uuid::new_v4());
        let db = open_test_sqlite(&path).await;
        let account = db.create_account("time_travel", "unused").await.unwrap();
        let mut state = ShardServerState::default();
        let spawn = Position::new(632032, 187177, -5500);
        let (connections, _rx) = add_player(&mut state, spawn, 1);
        let clients = ClientMap::new(1, &connections);
        assert_eq!(account.id, clients.get_sender().get_account_id().unwrap());
        let player = state.get_player_mut(1).unwrap();
        player.first_name = "Traveler".into();
        player.set_tutorial_done();
        db.init_player(account.id, player).await.unwrap();
        db.save_player(player).await.unwrap();
        let mut veteran = Player::new(2, 1);
        veteran.first_name = "Veteran".into();
        db.init_player(account.id, &veteran).await.unwrap();
        let mut shard = tokio::sync::Mutex::new(state);
        let skip = || Packet::new(P_CL2FE_REQ_PC_TIME_TO_GO_WARP, &sP_CL2FE_REQ_PC_TIME_TO_GO_WARP {
            iWarpID: SKIP_FUTURE, eIL1: 4, eIL2: 4, ..Default::default()
        }).unwrap();
        assert!(time_to_go_warp(skip(), &clients, &shard, &db).await.is_err());
        assert_eq!(shard.get_mut().get_player(1).unwrap().get_position(), spawn);
        veteran.set_future_done();
        db.save_player(&veteran).await.unwrap();

        // Exit normally, then disconnect after selecting a guide. Neither
        // path reaches the Past or carries a ticket into the next instance.
        for attempt in 0..3 {
            time_to_go_warp(skip(), &clients, &shard, &db).await.unwrap();
            let state = shard.get_mut();
            let load = Packet::new(P_CL2FE_REQ_PC_LOADING_COMPLETE,
                &sP_CL2FE_REQ_PC_LOADING_COMPLETE { iPC_ID: 1 }).unwrap();
            pc_loading_complete(load, &clients, state).unwrap();
            let instance = state.get_player(1).unwrap().instance_id;
            let machine = |ty| state.entity_map.find_npcs(|npc| npc.instance_id == instance && npc.ty == ty)[0];
            let return_gate = machine(1135);
            let exit = machine(TYPE_TIME_MACHINE);
            let approach = if attempt == 0 { return_gate } else { machine(TYPE_TIME_MACHINE_CONSOLE) };
            let pos = state.get_npc(approach).unwrap().get_position();
            state.get_player_mut(1).unwrap().set_position(pos);
            if attempt == 0 {
                travel(state, &clients, portal(return_gate, 29, None), ID_OVERWORLD);
                let player = state.get_player(1).unwrap();
                assert!(!player.in_time_lab_shortcut() && !player.is_future_done());
                assert_eq!(player.get_level(), 1);
                assert!(player.get_nano(2).is_none());
                continue;
            }
            if attempt == 1 {
                select_guide(&clients, state).unwrap();
            } else {
                // Disconnect during the transition, before LOADING_COMPLETE.
                state.get_player_mut(1).unwrap().set_fusion_matter(6400);
                warp_use_npc(portal(exit, 76, None), &clients, state).unwrap();
            }
            db.save_player(state.get_player(1).unwrap()).await.unwrap();
            let mut restored = db.load_player(account.id, 1).await.unwrap().unwrap();
            assert!(restored.time_travel.is_none());
            assert_eq!(restored.get_guide(), PlayerGuide::Ben);
            assert_eq!(restored.get_guide_count(), 1);
            assert_eq!(restored.is_future_done(), attempt == 2);
            assert_eq!(restored.get_level(), if attempt == 2 { 4 } else { 1 });
            assert_eq!(restored.get_nano(2).is_some(), attempt == 2);
            if attempt == 2 {
                assert_eq!(restored.get_fusion_matter(), 6400);
                assert_eq!(restored.mission_journal.get_current_task_ids(), [1135]);
            }
            let destination = tdata_get().get_warp_data(if attempt == 2 { 76 } else { 29 }).unwrap().pos;
            assert_eq!(restored.get_position(), destination);
            restored.set_player_id(1);
            restored.set_client(clients.get_sender().clone());
            let chunk = restored.get_chunk_coords();
            *state.get_player_mut(1).unwrap() = restored;
            state.entity_map.update(EntityID::Player(1), Some(chunk), false);
        }
        assert!(time_to_go_warp(skip(), &clients, &shard, &db).await.is_err());
        assert!(db.has_other_past_player(account.id, 2).await.unwrap());
        drop(db);
        // Windows can keep SQLite worker handles open briefly after dropping the pool.
        for attempt in 0..50 {
            match fs::remove_file(&path) {
                Ok(()) => break,
                Err(e) if attempt < 49 && e.raw_os_error() == Some(32) => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Err(e) => panic!("Failed to remove {path:?}: {e}"),
            }
        }
    }

    fn portal(npc: i32, warp: i32, payment: Option<usize>) -> Packet {
        Packet::new(P_CL2FE_REQ_PC_WARP_USE_NPC,
            &sP_CL2FE_REQ_PC_WARP_USE_NPC {
                iNPC_ID: npc, iWarpID: warp, eIL1: 4, iItemSlot1: 0,
                eIL2: if payment.is_some() { ItemLocation::Inven as i32 } else { 4 },
                iItemSlot2: payment.unwrap_or(0) as i32,
            }).unwrap()
    }

    fn travel(state: &mut ShardServerState, clients: &ClientMap, request: Packet, map: u32) {
        let pc = EntityID::Player(1);
        warp_use_npc(request, clients, state).unwrap();
        assert!(state.entity_map.get_entity_chunk(pc).is_none());
        let destination = state.get_player(1).unwrap().get_position();
        let late_stop = Packet::new(P_CL2FE_REQ_PC_STOP, &sP_CL2FE_REQ_PC_STOP::default()).unwrap();
        crate::server::shard::pc::pc_stop(late_stop, clients, state, std::time::SystemTime::now()).unwrap();
        assert!(state.entity_map.get_entity_chunk(pc).is_none());
        assert_eq!(state.get_player(1).unwrap().get_position(), destination);
        let loaded = Packet::new(P_CL2FE_REQ_PC_LOADING_COMPLETE,
            &sP_CL2FE_REQ_PC_LOADING_COMPLETE { iPC_ID: 1 }).unwrap();
        pc_loading_complete(loaded, clients, state).unwrap();
        assert!(state.entity_map.get_entity_chunk(pc).is_some());
        assert_eq!(state.get_player(1).unwrap().instance_id.map_num, map);
    }

    #[test]
    fn time_machine_offers_the_past_nano_once_with_banked_future_fm() {
        use crate::net::ClientMessage;

        tdata_init().unwrap();
        let mut state = ShardServerState::default();
        let (connections, mut rx) = add_player(&mut state, Position::new(632032, 187177, -5500), 4);
        let clients = ClientMap::new(1, &connections);
        let player = state.get_player_mut(1).unwrap();
        player.unlock_nano(4).unwrap();
        player.set_fusion_matter(6400);
        assert!(!player.mission_journal.has_nano_mission());

        do_warp(
            &clients,
            &mut state,
            WarpSource::Direct,
            ID_TIME_MACHINE_WARP,
            4,
            0,
            4,
            0,
        )
        .unwrap();
        let loaded = Packet::new(
            P_CL2FE_REQ_PC_LOADING_COMPLETE,
            &sP_CL2FE_REQ_PC_LOADING_COMPLETE { iPC_ID: 1 },
        )
        .unwrap();
        pc_loading_complete(loaded, &clients, &mut state).unwrap();
        let player = state.get_player(1).unwrap();
        assert_eq!(player.get_mapnum(), 14);
        assert!(!player.mission_journal.has_nano_mission());
        let machines = state
            .entity_map
            .find_npcs(|npc| npc.instance_id == player.instance_id && npc.ty == TYPE_TIME_MACHINE);
        assert_eq!(machines.len(), 1);
        travel(
            &mut state,
            &clients,
            portal(machines[0], 76, None),
            ID_OVERWORLD,
        );
        let player = state.get_player(1).unwrap();
        assert!(player.is_future_done());
        assert_eq!(player.get_fusion_matter(), 6400);
        assert_eq!(player.mission_journal.get_current_task_ids(), [1135]);
        let starts = std::iter::from_fn(|| rx.try_recv().ok()).filter(|msg| {
            matches!(msg,
            ClientMessage::SendPacket(p) if p.id() == P_FE2CL_REP_PC_TASK_START_SUCC
                && p.get::<sP_FE2CL_REP_PC_TASK_START_SUCC>().unwrap().iTaskNum == 1135)
        });
        assert_eq!(starts.count(), 1);
    }

    #[test]
    fn fosters_front_door_reaches_herriman_and_returns_to_wilson_way() {
        let tables = tdata_init().unwrap();
        let mut state = ShardServerState::default();
        let [outside, inside, herriman, quest_portal] = [1464, 690, 715, 2405].map(|ty| {
            let ids = state.entity_map.find_npcs(|npc| {
                npc.instance_id == InstanceID::default() && npc.ty == ty && npc.interactable && !npc.hidden
            });
            assert_eq!(ids.len(), 1, "Expected one overworld placement for NPC {ty}");
            ids[0]
        });
        let pc = EntityID::Player(1);
        let start = state.get_npc(outside).unwrap().get_position();
        let (connections, _rx) = add_player(&mut state, start, 1);
        let clients = ClientMap::new(1, &connections);
        let cross = |state: &mut ShardServerState, from, warp, map| {
            travel(state, &clients, portal(from, warp, None), map);
        };

        // Both sides belong to the overworld. Only the quest portal (198) leads to map 105.
        cross(&mut state, outside, 295, ID_OVERWORLD);
        assert_eq!(tables.get_task_definition(71).unwrap().obj_npc_type, Some(715));
        let position = state.get_npc(herriman).unwrap().get_position();
        // The server uses ToSer's NPC 715 spawn, independent of the client floor height.
        assert_eq!(position, Position::new(482400, 435900, -17900));
        assert!(state.entity_map.get_around_entity(pc).contains(&EntityID::NPC(herriman)));
        cross(&mut state, inside, 296, ID_OVERWORLD);
        state.entity_map.validate_proximity(&[pc, EntityID::NPC(outside)], RANGE_INTERACT).unwrap();

        let entrance = state.get_npc(quest_portal).unwrap().get_position();
        state.get_player_mut(1).unwrap().set_position(entrance);
        assert!(warp_use_npc(portal(quest_portal, 198, None), &clients, &mut state).is_err());
        assert_eq!(state.get_player(1).unwrap().get_position(), entrance);
        let task = tables.get_task_definition(1821).unwrap().into();
        state.get_player_mut(1).unwrap().mission_journal.start_task(task, 36).unwrap();
        cross(&mut state, quest_portal, 198, 105);
        let player = state.get_player(1).unwrap();
        let exit = state.entity_map.find_npcs(|npc| {
            npc.ty == 2439 && npc.instance_id == player.instance_id &&
                npc.get_position().distance_to(&player.get_position()) <= RANGE_INTERACT
        });
        assert_eq!(exit.len(), 1);
        cross(&mut state, exit[0], 232, ID_OVERWORLD);
        state.entity_map.validate_proximity(&[pc, EntityID::NPC(quest_portal)], RANGE_INTERACT).unwrap();
    }

    #[test]
    fn mega_echo_echo_coordinates_pay_for_one_entry_and_both_arenas_have_a_return() {
        use crate::server::shard::{item::item_chest_open, mission};

        fn nearest(state: &ShardServerState, ty: i32) -> i32 {
            let player = state.get_player(1).unwrap();
            state.entity_map.find_npcs(|npc| {
                npc.ty == ty && npc.instance_id == player.instance_id && npc.visible_to(player)
            }).into_iter().min_by_key(|id| {
                state.get_npc(*id).unwrap().get_position().distance_to(&player.get_position())
            }).unwrap_or_else(|| panic!("Missing NPC {ty} on map {}", player.get_mapnum()))
        }

        fn approach(state: &mut ShardServerState, npc: i32) {
            let position = state.get_npc(npc).unwrap().get_position();
            let player = state.get_player_mut(1).unwrap();
            player.set_position(position);
            let chunk = player.get_chunk_coords();
            state.entity_map.update(EntityID::Player(1), Some(chunk), false);
        }

        let tables = tdata_init().unwrap();
        let mut state = ShardServerState::default();
        let (connections, _rx) = add_player(&mut state, tables.get_warp_data(7).unwrap().pos, 30);
        let clients = ClientMap::new(1, &connections);
        let start = |state: &mut ShardServerState, task, npc| {
            let request = Packet::new(P_CL2FE_REQ_PC_TASK_START, &sP_CL2FE_REQ_PC_TASK_START {
                iTaskNum: task, iNPC_ID: npc, iEscortNPC_ID: 0,
            }).unwrap();
            mission::task_start(request, clients.get_sender(), state).unwrap();
        };
        let finish = |state: &mut ShardServerState, task, npc| {
            let request = Packet::new(P_CL2FE_REQ_PC_TASK_END, &sP_CL2FE_REQ_PC_TASK_END {
                iTaskNum: task, iNPC_ID: npc, iBox1Choice: 0, iBox2Choice: 0, iEscortNPC_ID: 0,
            }).unwrap();
            mission::task_end(request, &clients, state).unwrap();
        };
        let coordinates = Item::new(ItemType::General, 1);
        let keys = |state: &ShardServerState| {
            state.get_player(1).unwrap().find_items(ItemLocation::Inven, |i| *i == coordinates)
        };
        let defeat_and_open = |state: &mut ShardServerState, mob, chest| {
            approach(state, mob);
            let target = state.get_npc_mut(mob).unwrap();
            let hp = target.get_hp();
            assert!(hp > 0);
            assert_eq!(target.take_damage(hp, Some(EntityID::Player(1))), hp);
            assert!(target.is_dead());
            helpers::on_mob_defeated(mob, EntityID::Player(1), state, &mut rand::thread_rng()).unwrap();
            let player = state.get_player(1).unwrap();
            let reward = Item::new(ItemType::Chest, chest);
            let slots = player.find_items(ItemLocation::Inven, |i| *i == reward);
            assert_eq!(slots.len(), 1, "Expected one crate {chest}");
            let request = Packet::new(P_CL2FE_REQ_ITEM_CHEST_OPEN, &sP_CL2FE_REQ_ITEM_CHEST_OPEN {
                eIL: ItemLocation::Inven as i32, iSlotNum: slots[0] as i32, ChestItem: Some(reward).into_proto(),
            }).unwrap();
            item_chest_open(request, clients.get_sender(), state).unwrap();
            let opened = state.get_player(1).unwrap().get_item(ItemLocation::Inven, slots[0]).unwrap().unwrap();
            assert_ne!(opened, reward);
            opened.get_stats().unwrap();
            opened
        };

        let technician = nearest(&state, 681);
        let albedo = nearest(&state, 697);
        for route in [5, 321] {
            assert!(warp_use_npc(portal(technician, route, Some(0)), &clients, &mut state).is_err());
            assert_eq!(state.get_player(1).unwrap().instance_id, InstanceID::default());
        }
        approach(&mut state, albedo);
        start(&mut state, 5132, albedo);
        let mini = nearest(&state, 3169);
        assert_eq!(defeat_and_open(&mut state, mini, 1196), coordinates);
        finish(&mut state, 5132, 0);
        start(&mut state, 5133, 0);
        approach(&mut state, albedo);
        finish(&mut state, 5133, albedo);
        assert_eq!(keys(&state).len(), 2, "Albedo gives a second copy of the coordinates");
        start(&mut state, 5134, albedo);
        approach(&mut state, technician);

        for (route, map) in [(5, 3), (321, 4)] {
            let available = keys(&state);
            let payment = available[0];
            travel(&mut state, &clients, portal(technician, route, Some(payment)), map);
            assert_eq!(keys(&state).len(), available.len() - 1);
            assert!(state.get_player(1).unwrap().get_item(ItemLocation::Inven, payment).unwrap().is_none());
            let arrival = nearest(&state, 1594);
            state.entity_map.validate_proximity(&[EntityID::Player(1), EntityID::NPC(arrival)], RANGE_TRIGGER).unwrap();
            if map == 3 {
                finish(&mut state, 5134, arrival);
                start(&mut state, 5135, 0);
            }
            let boss = nearest(&state, 3172);
            let equipment = defeat_and_open(&mut state, boss, 1197);
            // The chest handler substitutes a gumball when a loot table is missing.
            assert_ne!(equipment.ty, ItemType::General);
            if map == 3 {
                let bunker = nearest(&state, 682);
                approach(&mut state, bunker);
                travel(&mut state, &clients, portal(bunker, 6, None), 3);
            }
            let exit = nearest(&state, 683);
            approach(&mut state, exit);
            travel(&mut state, &clients, portal(exit, 7, None), ID_OVERWORLD);
            if map == 3 {
                let precipice = nearest(&state, 1584);
                approach(&mut state, precipice);
                finish(&mut state, 5135, precipice);
                start(&mut state, 5136, 0);
                approach(&mut state, albedo);
                finish(&mut state, 5136, albedo);
                assert!(state.get_player(1).unwrap().mission_journal.is_mission_completed(822).unwrap());
                approach(&mut state, technician);
            }
        }
    }

    #[test]
    fn vouchers_charge_and_reward_only_on_successful_arrival() {
        use crate::{chunk::EntityMap, entity::NPC, net::ClientMessage, server::shard::item::item_use};
        use std::time::{Duration, SystemTime};

        let tables = tdata_init().unwrap();
        for (index, trip_id) in [5, 107, 89].into_iter().enumerate() {
            let trip = tables.get_trip_data(trip_id).unwrap();
            let skyway = index == 1;
            let source = if skyway {
                tables.get_skyway_data(trip.start_location).unwrap()
            } else {
                tables.get_scamper_data(trip.start_location).unwrap()
            };
            let mut state = ShardServerState::default();
            state.entity_map = EntityMap::default();
            let (connections, mut rx) = add_player(&mut state, source.pos, 1);
            let clients = ClientMap::new(1, &connections);
            let mut receive = |id| {
                std::iter::from_fn(|| rx.try_recv().ok()).find_map(|message| match message {
                    ClientMessage::SendPacket(p) if p.id() == id => Some(p),
                    _ => None,
                }).unwrap_or_else(|| panic!("Missing {id:?} for trip {trip_id}"))
            };
            let player = state.get_player_mut(1).unwrap();
            let mut stack = Item::new(ItemType::General, 185 + index as i16);
            stack.quantity = 2;
            player.set_item(ItemLocation::Inven, 3, Some(stack)).unwrap();
            // Activate the other two services and guarantee a matching reward on arrival.
            let bit = 1 << index;
            let mut saved = [7 ^ bit, 0, 0, 0];
            saved[index + 1] = 19;
            player.travel_vouchers.restore(i32::from_le_bytes(saved)).unwrap();
            for id in [trip.start_location, trip.end_location] {
                if skyway { player.unlock_skyway_location(id).unwrap(); }
                else { player.unlock_scamper_location(id).unwrap(); }
            }
            let npc = NPC::new(3, source.npc_type, source.pos, 0, player.instance_id).unwrap();
            state.entity_map.track(Box::new(npc), TickMode::Never);

            let activate = Packet::new(P_CL2FE_REQ_ITEM_USE, &sP_CL2FE_REQ_ITEM_USE {
                eIL: 1, iSlotNum: 3, iNanoSlot: 0,
            }).unwrap();
            item_use(activate.clone(), &clients, &mut state).unwrap();
            let reply = receive(P_FE2CL_TRAVEL_VOUCHERS);
            assert_eq!(reply.read_bytes().len(), 4 + 20);
            let update = reply.get::<TravelVoucherUpdate>().unwrap();
            assert_eq!((update.active, update.slot, update.remaining.iID, update.remaining.iOpt), (7, 3, stack.id, 1));
            assert!(item_use(activate.clone(), &clients, &mut state).is_err());
            receive(P_FE2CL_REP_PC_ITEM_USE_FAIL);
            let price = trip.cost * if skyway { 8 } else { 4 } / 5;
            let travel = Packet::new(P_CL2FE_REQ_PC_WARP_USE_TRANSPORTATION,
                &sP_CL2FE_REQ_PC_WARP_USE_TRANSPORTATION {
                    iNPC_ID: 3, iTransporationID: trip_id | if skyway { SKYWAY_TURBO } else { 0 },
                    eIL: 4, iSlotNum: 0,
                }).unwrap();
            state.get_player_mut(1).unwrap().set_taros(price - 1);
            assert!(warp_use_transportation(travel.clone(), &clients, &mut state).is_err());
            receive(P_FE2CL_REP_PC_WARP_USE_TRANSPORTATION_FAIL);
            let player = state.get_player_mut(1).unwrap();
            assert_eq!(player.travel_vouchers.active(), 7);
            assert_eq!(player.get_item(ItemLocation::Inven, 3).unwrap().unwrap().quantity, 1);
            player.set_taros(price);
            warp_use_transportation(travel, &clients, &mut state).unwrap();
            let ok = receive(P_FE2CL_REP_PC_WARP_USE_TRANSPORTATION_SUCC);
            assert_eq!({ ok.get::<sP_FE2CL_REP_PC_WARP_USE_TRANSPORTATION_SUCC>().unwrap().iCandy }, 0);
            if skyway {
                let player = state.get_player(1).unwrap();
                assert_eq!(player.get_taros(), price);
                assert_eq!(player.travel_vouchers.active(), 7);
                let start = SystemTime::now();
                for t in 0..2000 {
                    if state.get_player(1).unwrap().get_skyway_ride().is_none() { break; }
                    Player::tick(&mut state, 1, &(start + Duration::from_millis(t * 500)));
                }
                assert!(state.get_player(1).unwrap().get_skyway_ride().is_none());
            }
            let done = receive(P_FE2CL_TRAVEL_VOUCHERS);
            let update = done.get::<TravelVoucherUpdate>().unwrap();
            assert_eq!((update.active, update.slot, update.remaining.iID), (i32::from(7 ^ bit), -1, 0));
            let reward = receive(P_FE2CL_REP_REWARD_ITEM);
            let mut reader = PacketReader::new(&reward);
            let totals = reader.get_struct::<sP_FE2CL_REP_REWARD_ITEM>().unwrap();
            assert_eq!((totals.m_iCandy, totals.iItemCnt), (0, 1));
            let item = reader.get_struct::<sItemReward>().unwrap();
            assert_eq!((item.iSlotNum, item.sItem.iID, item.sItem.iOpt), (3, stack.id, 2));
            let player = state.get_player(1).unwrap();
            assert_eq!(player.get_taros(), 0);
            assert_eq!(player.travel_vouchers.saved(), i32::from(7 ^ bit));
            item_use(activate, &clients, &mut state).unwrap();
        }
    }

    #[test]
    fn scamper_rebuilds_mutual_visibility_after_the_trip_reply_without_movement() {
        use crate::{chunk::EntityMap, entity::NPC, net::ClientMessage};

        let tables = tdata_init().unwrap();
        let trip = tables.get_trip_data(5).unwrap();
        let source = tables.get_scamper_data(trip.start_location).unwrap();
        let destination = tables.get_scamper_data(trip.end_location).unwrap().pos;
        let mut state = ShardServerState::default();
        state.entity_map = EntityMap::default();
        let (connections, mut rx) = add_player(&mut state, source.pos, 1);
        let player = state.get_player_mut(1).unwrap();
        player.unlock_scamper_location(trip.start_location).unwrap();
        player.unlock_scamper_location(trip.end_location).unwrap();
        player.set_taros(trip.cost);
        let npc = NPC::new(3, source.npc_type, source.pos, 0, player.instance_id).unwrap();
        state.entity_map.track(Box::new(npc), TickMode::Never);

        let (tx, mut peer_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut peer = Player::new(2, 0);
        peer.set_player_id(2);
        peer.set_client(FFClient::new(tx, ClientMetadata::new(
            "127.0.0.1:39020".parse().unwrap(),
            Some(ClientType::GameClient { account_id: 2, serial_key: 2, pc_id: Some(2) }),
        )));
        peer.set_position(destination);
        let chunk = peer.get_chunk_coords();
        let id = state.entity_map.track(Box::new(peer), TickMode::Always);
        state.entity_map.update(id, Some(chunk), true);
        assert!(peer_rx.try_recv().is_err());
        let request = Packet::new(P_CL2FE_REQ_PC_WARP_USE_TRANSPORTATION,
            &sP_CL2FE_REQ_PC_WARP_USE_TRANSPORTATION {
                iNPC_ID: 3, iTransporationID: 5, eIL: 4, iSlotNum: 0,
            }).unwrap();
        warp_use_transportation(request, &ClientMap::new(1, &connections), &mut state).unwrap();
        assert_eq!(state.entity_map.get_entity_chunk(EntityID::Player(1)), Some(chunk));
        assert!(matches!(rx.try_recv(), Ok(ClientMessage::SendPacket(p))
            if p.id() == P_FE2CL_REP_PC_WARP_USE_TRANSPORTATION_SUCC));
        for (inbox, id) in [(&mut rx, 2), (&mut peer_rx, 1)] {
            let ClientMessage::SendPacket(packet) = inbox.try_recv().unwrap() else { panic!() };
            assert_eq!(packet.id(), P_FE2CL_PC_NEW);
            let data = packet.get::<sP_FE2CL_PC_NEW>().unwrap().PCAppearanceData;
            assert_eq!(data.iID, id);
            assert_eq!(Position::new(data.iX, data.iY, data.iZ), destination);
        }
    }

    #[test]
    fn skyway_turbo_halves_flight_time_and_charges_the_confirmed_fare_once() {
        use crate::{
            chunk::{EntityMap, TickMode},
            entity::{Player, NPC},
            net::{ClientMessage, ClientMetadata, ClientType},
            tabledata::tdata_init,
        };
        use std::{collections::HashMap, time::{Duration, SystemTime}};

        let tables = tdata_init().unwrap();
        let mut state = ShardServerState::default();
        state.entity_map = EntityMap::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let client = FFClient::new(tx, ClientMetadata::new(
            "127.0.0.1:39017".parse().unwrap(),
            Some(ClientType::GameClient { account_id: 1, serial_key: 1, pc_id: Some(1) }),
        ));
        let mut player = Player::new(1, 0);
        player.set_player_id(1);
        player.set_client(client.clone());
        let connections = HashMap::from([(1, client)]);
        let clients = ClientMap::new(1, &connections);
        let request = |npc, trip| Packet::new(P_CL2FE_REQ_PC_WARP_USE_TRANSPORTATION,
            &sP_CL2FE_REQ_PC_WARP_USE_TRANSPORTATION {
                iNPC_ID: npc, iTransporationID: trip, eIL: 4, iSlotNum: 0,
            }).unwrap();
        state.entity_map.track(Box::new(player), TickMode::Always);

        for trip_id in 107..=114 {
            let trip = tables.get_trip_data(trip_id).unwrap();
            let origin = tables.get_skyway_data(trip.start_location).unwrap().pos;
            let destination = tables.get_skyway_data(trip.end_location).unwrap().pos;
            let player = state.get_player_mut(1).unwrap();
            player.unlock_skyway_location(trip.start_location).unwrap();
            player.unlock_skyway_location(trip.end_location).unwrap();
            let npc = NPC::new(trip_id, trip.npc_id, origin, 0, player.instance_id).unwrap();
            state.entity_map.track(Box::new(npc), TickMode::Always);
            let mut normal_ticks = 0;
            for turbo in [false, true] {
                let player = state.get_player_mut(1).unwrap();
                player.set_position(origin);
                player.set_taros(trip.cost);
                let chunk = player.get_chunk_coords();
                state.entity_map.update(EntityID::Player(1), Some(chunk), false);
                let selection = trip_id | if turbo { SKYWAY_TURBO } else { 0 };
                let fare = if turbo { trip.cost * 2 } else { trip.cost };
                if turbo {
                    assert!(warp_use_transportation(request(trip_id, selection), &clients, &mut state).is_err());
                    let player = state.get_player_mut(1).unwrap();
                    assert!(player.get_skyway_ride().is_none());
                    assert_eq!(player.get_taros(), trip.cost);
                    player.set_taros(fare);
                }
                warp_use_transportation(request(trip_id, selection), &clients, &mut state).unwrap();
                assert_eq!(state.get_player(1).unwrap().get_taros(), fare);
                assert!(warp_use_transportation(request(trip_id, selection), &clients, &mut state).is_err());
                let start = SystemTime::now();
                let mut ticks = 0;
                while state.get_player(1).unwrap().get_skyway_ride().is_some() {
                    assert!(ticks < 1600);
                    let now = start + Duration::from_millis(ticks * 1000 / SHARD_TICKS_PER_SECOND as u64);
                    Player::tick(&mut state, 1, &now);
                    let player = state.get_player(1).unwrap();
                    let appearance = player.get_appearance_data();
                    if player.get_skyway_ride().is_some() {
                        assert_eq!(appearance.eRT, RideType::Wyvern as i32);
                        assert_eq!(player.get_position(), origin);
                        let member = player.get_group_member_info();
                        let visible = Position::new(appearance.iX, appearance.iY, appearance.iZ);
                        assert_eq!(Position::new(member.iX, member.iY, member.iZ), visible);
                        assert_eq!(state.entity_map.get_entity_chunk(EntityID::Player(1)),
                            Some(crate::chunk::ChunkCoords::from_pos_inst(visible, player.instance_id)));
                    } else {
                        assert_eq!(appearance.eRT, RideType::None as i32);
                        assert_eq!(Position::new(appearance.iX, appearance.iY, appearance.iZ), player.get_position());
                    }
                    ticks += 1;
                }
                let elapsed = ticks - 1;
                if turbo { assert_eq!(elapsed * 2, normal_ticks); } else { normal_ticks = elapsed; }
                let player = state.get_player(1).unwrap();
                assert_eq!(player.get_taros(), 0);
                assert!(player.get_position().distance_to(&destination) < RANGE_INTERACT);
                let mut confirmed = 0;
                let mut moved = false;
                while let Ok(message) = rx.try_recv() {
                    let ClientMessage::SendPacket(packet) = message else { continue };
                    match packet.id() {
                        P_FE2CL_REP_PC_WARP_USE_TRANSPORTATION_SUCC => {
                            let balance = packet.get::<sP_FE2CL_REP_PC_WARP_USE_TRANSPORTATION_SUCC>().unwrap().iCandy;
                            assert_eq!(balance, 0);
                            confirmed += 1;
                        }
                        P_FE2CL_PC_BROOMSTICK_MOVE => {
                            let speed = packet.get::<sP_FE2CL_PC_BROOMSTICK_MOVE>().unwrap().iSpeed;
                            assert_eq!(speed > 0, turbo);
                            moved = true;
                        }
                        _ => {}
                    }
                }
                assert_eq!(confirmed, 1);
                assert!(moved);
            }
        }
    }

    #[test]
    fn group_warp_detaches_each_passenger_and_rejects_other_instances() {
        use crate::{chunk::{ChunkCoords, TickMode}, entity::{Group, Player}, net::{ClientMetadata, ClientType}, tabledata::tdata_init};
        use std::collections::HashMap;
        tdata_init().unwrap();
        let mut state = ShardServerState::default();
        let mut connections = HashMap::new();
        let mut receivers = Vec::new();
        let group_id = uuid::Uuid::new_v4();
        let mut group = Group::new(EntityID::Player(1)); group.add_member(EntityID::Player(2)).unwrap();
        state.groups.insert(group_id, group);
        for id in [1, 2] {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel(); receivers.push(rx);
            let client = FFClient::new(tx, ClientMetadata::new(format!("127.0.0.1:{}", 39300 + id).parse().unwrap(),
                Some(ClientType::GameClient { account_id: id as i64, serial_key: id as i64, pc_id: Some(id) })));
            let mut player = Player::new(id as i64, 0); player.set_player_id(id); player.set_client(client.clone()); player.group_id = Some(group_id);
            let chunk = ChunkCoords::from_pos_inst(player.get_position(), player.instance_id);
            state.entity_map.track(Box::new(player), TickMode::Always);
            state.entity_map.update(EntityID::Player(id), Some(chunk), false); connections.insert(id as usize, client);
        }
        let clients = ClientMap::new(1, &connections);
        state.get_player_mut(2).unwrap().instance_id.map_num = 1;
        for id in [1, 2] {
            let player = state.get_player_mut(id).unwrap();
            player.register_recall_point(100 + id, player.get_position());
        }
        assert!(do_warp(&clients, &mut state, WarpSource::Direct, 4, 4, 0, 4, 0).is_err());
        for id in [1, 2] { assert!(state.get_player(id).unwrap().get_recall_point().is_some(), "rejected group warp preserves passenger {id}'s Recall registration"); }
        assert!(state.entity_map.get_entity_chunk(EntityID::Player(1)).is_some());
        assert!(state.entity_map.get_entity_chunk(EntityID::Player(2)).is_some());
        state.get_player_mut(2).unwrap().instance_id = state.get_player(1).unwrap().instance_id;
        let player = state.get_player_mut(2).unwrap();
        player.register_recall_point(102, player.get_position());
        do_warp(&clients, &mut state, WarpSource::Direct, 4, 4, 0, 4, 0).unwrap();
        assert_eq!(state.get_player(1).unwrap().instance_id, state.get_player(2).unwrap().instance_id);
        for id in [1, 2] {
            assert!(state.entity_map.get_entity_chunk(EntityID::Player(id)).is_none(), "passenger {id} waits for loading complete");
            assert!(state.get_player(id).unwrap().get_recall_point().is_none(), "committed group warp clears passenger {id}'s Recall registration");
        }
    }
    #[test]
    fn warp_count_preserves_legacy_presence_and_checks_exact_threshold() {
        assert!(!warp_item_quantity_allowed(0,0));
        assert!(warp_item_quantity_allowed(0,1));
        assert!(!warp_item_quantity_allowed(3,2));
        assert!(warp_item_quantity_allowed(3,3));
        assert!(warp_item_quantity_allowed(3,4));
    }

    #[test]
    fn portal_commit_retires_race_but_rejected_warp_preserves_it() {
        use std::collections::{HashMap, HashSet};
        use crate::{
            chunk::{EntityMap, TickMode}, entity::Player,
            net::{ClientMetadata, ClientType}, racing::RaceState, tabledata::tdata_init,
        };
        tdata_init().unwrap();
        let warp_id = (1..10000).find(|id| tdata_get().get_warp_data(*id).is_ok_and(|warp| {
            warp.req_task.is_none() && warp.req_completed_mission.is_none()
                && warp.req_item.is_none() && warp.req_item_consumed.is_none()
        })).expect("published unconditional portal");
        let warp = tdata_get().get_warp_data(warp_id).unwrap();
        let destination = warp.pos;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let client = FFClient::new(tx, ClientMetadata::new(
            "127.0.0.1:39013".parse().unwrap(),
            Some(ClientType::GameClient { account_id: 1, serial_key: 1, pc_id: Some(1) }),
        ));
        let mut player = Player::new(1, 0);
        player.set_player_id(1);
        player.set_client(client.clone());
        player.set_level(warp.min_level.max(1)).unwrap();
        player.set_taros(warp.cost);
        let mut state = ShardServerState {
            shard_id: None, login_server_conn_id: None, login_data: HashMap::new(),
            entity_map: EntityMap::default(), buyback_lists: HashMap::new(),
            ongoing_trades: HashMap::new(), groups: HashMap::new(), player_uid_to_id: HashMap::new(),
            pending_entering_uids: HashSet::new(), pending_buff_effects: Vec::new(),
            ongoing_races: HashMap::from([(1, RaceState::new(1, 1, RacingMode::Record, 0, None))]),
        };
        state.entity_map.track(Box::new(player), TickMode::Always);
        let clients = HashMap::from([(1, client)]);
        let clients = ClientMap::new(1, &clients);
        assert!(do_warp(&clients, &mut state, WarpSource::Direct, -1, 0, 0, 0, 0).is_err());
        assert!(state.ongoing_races.contains_key(&1));
        do_warp(&clients, &mut state, WarpSource::Direct, warp_id, 0, 0, 0, 0).unwrap();
        assert!(!state.ongoing_races.contains_key(&1));
        assert_eq!(state.get_player(1).unwrap().get_position(), destination);
    }
}
