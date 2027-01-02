use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use tokio::sync::Mutex;

use crate::{
    chunk::{TickMode, MAP_SQUARE_SIZE},
    config::config_get,
    database::{db_get, DbImpl as _},
    defines::*,
    entity::{Combatant, Entity, EntityID, Player, TimeTravel},
    enums::*,
    error::*,
    helpers,
    net::{
        crypto::{self, EncryptionMode},
        packet::{PacketID::*, *},
        ClientMap, ClientType, FFClient,
    },
    state::ShardServerState,
    tabledata::tdata_get,
    util, Position,
};

#[cfg(test)]
#[path = "movement_tests.rs"]
mod movement_tests;

pub fn player_pose(pkt: Packet, client: &FFClient, state: &mut ShardServerState) -> FFResult<()> {
    let player_id = client.get_player_id()?;
    let pose = *pkt.get::<PlayerPose>()?;
    if pkt.read_bytes().len() != 8 || !(50..=100).contains(&pose.nano_percent)
        || pose.flags & !3 != 0 || !(-30..=30).contains(&pose.pitch) || !(-84..=84).contains(&pose.yaw)
        || pose.flags & 2 == 0 && (pose.pitch != 0 || pose.yaw != 0)
    {
        return Err(FFError::build(Severity::Warning, "Invalid player pose".into()));
    }
    let player = state.get_player_mut(player_id)?;
    if player.pose == pose { return Ok(()); }
    player.pose = pose;
    let update = PeerPose { player_id, pose };
    state.entity_map.for_each_around(EntityID::Player(player_id), |peer| {
        peer.send_packet(P_FE2CL_PLAYER_POSE, &update);
    });
    Ok(())
}

pub async fn pc_enter(
    pkt: Packet,
    clients: &ClientMap<'_>,
    state_lock: Arc<Mutex<ShardServerState>>,
    time: SystemTime,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_ENTER = pkt.get()?;
    let serial_key: i64 = pkt.iEnterSerialKey;
    let enter_serial_key = pkt.iEnterSerialKey;

    // Phase 1: validate, kick duplicate, reserve ID (lock held)
    let (login_data, pc_id, existing_player) = {
        let mut state = state_lock.lock().await;
        let Some(login_data) = state.login_data.remove(&serial_key) else {
            return Err(FFError::build(Severity::Warning, format!("Login data for serial key {} missing; double check your shard's external IP config", serial_key)));
        };

        log(
            Severity::Info,
            &format!(
                "Loading player {} with pending channel {}",
                login_data.iPC_UID, login_data.iChannelRequestNum
            ),
        );

        // guard against a second pc_enter for the same UID while we're doing the DB load
        if !state.pending_entering_uids.insert(login_data.iPC_UID) {
            return Err(FFError::build(
                Severity::Warning,
                format!("Player UID {} is already entering", login_data.iPC_UID),
            ));
        }

        // check if this player is already in the shard and kick if so.
        // take ownership of the existing Player to avoid a redundant DB load.
        let existing_player = if let Some(existing_client) = state
            .get_player_by_uid(login_data.iPC_UID)
            .map(|p| p.get_client().unwrap())
        {
            let existing_pc_id = existing_client.get_player_id().unwrap();
            log(
                Severity::Warning,
                &format!(
                    "Player with UID {} already in the shard as player {}; kicking...",
                    login_data.iPC_UID, existing_pc_id
                ),
            );

            let pkt = sP_FE2CL_REP_PC_EXIT_DUPLICATE {
                iErrorCode: unused!(),
            };

            existing_client.send_packet(P_FE2CL_REP_PC_EXIT_DUPLICATE, &pkt);
            existing_client.clear_player_id().unwrap();
            existing_client.disconnect();

            let existing_player = Player::remove_from_state(existing_pc_id, &mut state);
            Some(existing_player)
        } else {
            None
        };

        let pc_id = state.entity_map.gen_next_pc_id();
        (login_data, pc_id, existing_player)
        // lock released here
    };

    // Phase 2: get the player, either from the existing session or from DB (lock NOT held)
    let player_uid = login_data.iPC_UID;
    let mut player = match existing_player {
        Some(mut player) => {
            // A duplicate login reuses the live player without a database load.
            if player.get_mapnum() == ID_OVERWORLD {
                player.restore_position(player.get_position());
            }
            player
        }
        None => {
            let db = db_get();
            match db
                .load_player(login_data.iAccountID, login_data.iPC_UID)
                .await
            {
                Ok(Some(player)) => player,
                Ok(None) => {
                    state_lock
                        .lock()
                        .await
                        .pending_entering_uids
                        .remove(&player_uid);

                    return Err(FFError::build(
                        Severity::Warning,
                        format!(
                            "Player with UID {} not found for account with ID {}",
                            login_data.iPC_UID, login_data.iAccountID
                        ),
                    ));
                }
                Err(e) => {
                    // clean up pending_entering_uids on failure
                    state_lock
                        .lock()
                        .await
                        .pending_entering_uids
                        .remove(&player_uid);

                    return Err(e);
                }
            }
        }
    };

    // Phase 3: insert player into state (re-acquire lock)
    let mut state = state_lock.lock().await;
    state.pending_entering_uids.remove(&player_uid);

    let client = clients.get_sender();
    player.set_player_id(pc_id);
    player.buddy_list_synced = false;
    player.set_client(client.clone());
    client.set_client_type(ClientType::GameClient {
        account_id: login_data.iAccountID,
        serial_key: enter_serial_key,
        pc_id: Some(pc_id),
    });

    // set buddy warp timestamp from login data if present
    if login_data.iBuddyWarpTime > 0 {
        player.buddy_warp_available_at = Some(login_data.iBuddyWarpTime);
    }

    let channel_num = if login_data.iChannelRequestNum > 0 {
        login_data.iChannelRequestNum
    } else {
        state.entity_map.get_min_pop_channel_num()
    };

    player.instance_id.channel_num = channel_num;

    let resp = sP_FE2CL_REP_PC_ENTER_SUCC {
        iID: pc_id,
        PCLoadData2CL: player.get_load_data(),
        uiSvrTime: util::get_timestamp_ms(time),
    };

    let iv1: i32 = resp.iID + 1;
    let iv2: i32 = resp.PCLoadData2CL.iFusionMatter + 1;
    let e_key = crypto::gen_key(resp.uiSvrTime, iv1, iv2);
    let fe_key = login_data.uiFEKey;
    let enc_mode = EncryptionMode::FEKey;
    client.update_encryption(Some(e_key), Some(fe_key), Some(enc_mode));

    let pkt_motd = sP_FE2LS_REQ_MOTD { iPC_ID: pc_id };
    match clients.get_login_server() {
        Some(login_server) => {
            login_server.send_packet(P_FE2LS_REQ_MOTD, &pkt_motd);
        }
        None => {
            log(
                Severity::Warning,
                "P_CL2FE_REQ_PC_ENTER: No login server connected! Things may break.",
            );
        }
    }

    log(
        Severity::Info,
        &format!(
            "{} joined (channel {})",
            player, player.instance_id.channel_num
        ),
    );

    // The client sizes its nano array from the book size we send it, and it
    // has to know that size before it processes the login packet.
    send_nano_book(clients.get_sender(), &player, true);

    let player_uid = player.get_uid();
    state.entity_map.track(Box::new(player), TickMode::Always);
    state.player_uid_to_id.insert(player_uid, pc_id);

    clients
        .get_sender()
        .send_packet(P_FE2CL_REP_PC_ENTER_SUCC, &resp);
    send_mission_pages(client, state.get_player(pc_id)?)?;
    crate::mission_stage::resume_branches(clients.get_sender(),state.get_player(pc_id)?);

    // ...and the contents afterwards, while the client is loading
    let player = state.get_player(pc_id)?;
    send_nano_book(clients.get_sender(), player, false);
    player.send_unstable_state(client);
    if player.travel_vouchers.active() != 0 {
        player.send_travel_vouchers(client, -1, None);
    }
    let elapsed_ms = state.entity_map.world_time_ms(Instant::now());
    client.send_packet(
        P_FE2CL_WORLD_TIME,
        &sP_FE2CL_WORLD_TIME { elapsed_ms },
    );
    if let Some(minutes_per_second) = state.entity_map.world_rate {
        client.send_packet(P_FE2CL_WORLD_RATE, &WorldRate { elapsed_ms, minutes_per_second });
    }

    Ok(())
}

/// Only send rows beyond the 0104 PC_LOAD prefix, before any pending branch acknowledgements.
pub(super) fn send_mission_pages(client: &FFClient, player: &Player) -> FFResult<()> {
    // At most 4 + 8 + 64 * 52 bytes per frame.
    const PAGE_SIZE: usize = 64;
    let rows: Vec<_> = player.mission_journal.overflow_quests().collect();
    for (index, page) in rows.chunks(PAGE_SIZE).enumerate() {
        let header = NativeMissionPage {
            offset: SIZEOF_RQUEST_SLOT as i32 + (index * PAGE_SIZE) as i32,
            count: page.len() as i32,
        };
        let mut packet = PacketBuilder::new(P_FE2CL_MISSION_PAGE).with(&header);
        for row in page {
            packet.push(row);
        }
        client.send_payload(packet.build()?);
    }
    Ok(())
}

/// Streams the nano book to the client in chunks.
///
/// The login packet only carries a fixed 37-nano prefix, which isn't enough
/// for XDTs that define more. This packet lets the client resize its nano
/// array and then receive the contents.
fn send_nano_book(client: &FFClient, player: &Player, resize_only: bool) {
    let book_size = tdata_get().get_nano_book_size();
    let mut pkt = sP_FE2CL_REP_NANO_BOOK_SUBSET {
        // Despite the field name, FFOne associates this page with the live
        // shard player ID, not the persistent database character UID.
        PCUID: i64::from(player.get_player_id()),
        bookSize: book_size as i32,
        elementOffset: 0,
        element: Default::default(),
    };

    if resize_only {
        // an empty subset just triggers the array resize
        client.send_packet(P_FE2CL_REP_NANO_BOOK_SUBSET, &pkt);
        return;
    }

    let book = player.nano_data.as_full_book(book_size);
    for (chunk_idx, chunk) in book.chunks(NANO_BOOK_SUBSET_SIZE).enumerate() {
        pkt.elementOffset = (chunk_idx * NANO_BOOK_SUBSET_SIZE) as i32;
        pkt.element = Default::default();
        pkt.element[..chunk.len()].copy_from_slice(chunk);
        client.send_packet(P_FE2CL_REP_NANO_BOOK_SUBSET, &pkt);
    }
}

pub async fn pc_exit(clients: &ClientMap<'_>, state: Arc<Mutex<ShardServerState>>) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;

    let exit_code = if clients.get_login_server().is_some() {
        EXIT_CODE_REQ_BY_PC
    } else {
        EXIT_CODE_SERVER_ERROR
    };

    let resp = sP_FE2CL_REP_PC_EXIT_SUCC {
        iID: pc_id,
        iExitCode: exit_code as i32,
    };

    let player = {
        let mut state = state.lock().await;
        Player::remove_from_state(pc_id, &mut state)
    };

    // save to db
    let db = db_get();
    // A snapshot taken before removal must finish before the final save.
    let _snapshot = db.snapshots.read().await;
    if let Err(error) = db.save_player(&player).await {
        // Never confirm exit when the authoritative player snapshot was not
        // persisted. The client treats EOF without an ack as a failed exit.
        client.clear_player_id()?;
        client.disconnect();
        return Err(error);
    }

    client.send_packet(P_FE2CL_REP_PC_EXIT_SUCC, &resp);
    client.clear_player_id().unwrap();
    client.disconnect();
    Ok(())
}

pub fn pc_loading_complete(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let _pkt: &sP_CL2FE_REQ_PC_LOADING_COMPLETE = pkt.get()?;

    let resp = sP_FE2CL_REP_PC_LOADING_COMPLETE_SUCC { iPC_ID: unused!() };
    let pc_id = clients.get_sender().get_player_id()?;
    let player = state.get_player(pc_id)?;
    let map_num = player.instance_id.map_num;
    let chunk = player.get_chunk_coords();
    state.entity_map.update(player.get_id(), Some(chunk), true);
    let client = clients.get_sender();
    client.send_packet(P_FE2CL_REP_PC_LOADING_COMPLETE_SUCC, &resp);
    let player = state.get_player_mut(pc_id)?;
    if let Some(TimeTravel::Arrival(updates)) = &mut player.time_travel {
        for update in updates.drain(..) {
            client.send_payload(update);
        }
        player.time_travel = None;
    }
    state.entity_map.editor.sync_edits(client)?;
    super::editor::achievements::sync(state, pc_id, client)?;

    // map info sync
    if map_num != ID_OVERWORLD {
        let map_data = tdata_get().get_map_data(map_num)?;
        let x_min = map_data.map_square.0 * MAP_SQUARE_SIZE;
        let y_min = map_data.map_square.1 * MAP_SQUARE_SIZE;
        let mut map_info_pkt = sP_FE2CL_INSTANCE_MAP_INFO {
            iInstanceMapNum: map_num as i32,
            iCreateTick: unused!(),
            iMapCoordX_Min: x_min,
            iMapCoordX_Max: x_min + MAP_SQUARE_SIZE,
            iMapCoordY_Min: y_min,
            iMapCoordY_Max: y_min + MAP_SQUARE_SIZE,
            iMapCoordZ_Min: i32::MIN,
            iMapCoordZ_Max: i32::MAX,
            iEP_ID: unused!(),
            iEPTopRecord_Score: unused!(),
            iEPTopRecord_Rank: unused!(),
            iEPTopRecord_Time: unused!(),
            iEPTopRecord_RingCount: unused!(),
            iEPSwitch_StatusON_Cnt: unused!(),
        };

        if let Some(ep_id) = map_data.ep_id {
            map_info_pkt.iEP_ID = ep_id as i32;
            // TODO remaining EP data
        }
        client.send_packet(P_FE2CL_INSTANCE_MAP_INFO, &map_info_pkt);
    }

    // buddy list sync.
    // we only want to do this once and we can't do it on initial load
    let player = state.get_player_mut(pc_id).unwrap();
    if !player.buddy_list_synced {
        // A duplicate login can retain holes in the live list. Warp, remove
        // and block requests must continue to refer to the original slots.
        let count = (0..SIZEOF_BUDDYLIST_SLOT as usize)
            .rfind(|&slot| player.get_buddy_at_slot(slot).is_some())
            .map_or(0, |slot| slot + 1);
        let mut buddy_list_pkt = PacketBuilder::new(P_FE2CL_REP_PC_BUDDYLIST_INFO_SUCC).with(
            &sP_FE2CL_REP_PC_BUDDYLIST_INFO_SUCC {
                iID: unused!(),
                iPCUID: unused!(),
                iListNum: 0, // we don't need to chunk the buddy list
                iBuddyCnt: count as i8,
            },
        );

        for slot in 0..count {
            let buddy_pkt = player.get_buddy_at_slot(slot).cloned().map(sBuddyBaseInfo::from).unwrap_or_default();
            buddy_list_pkt.push(&buddy_pkt);
        }

        let buddy_list_pkt = buddy_list_pkt.build()?;
        client.send_payload(buddy_list_pkt);
        player.buddy_list_synced = true;
    }

    Ok(())
}

pub fn pc_move(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
    time: SystemTime,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_PC_MOVE = pkt.get()?;
    let pos = Position {
        x: pkt.iX,
        y: pkt.iY,
        z: pkt.iZ,
    };

    let angle = pkt.iAngle;

    // TODO anticheat

    let resp = sP_FE2CL_PC_MOVE {
        iCliTime: pkt.iCliTime,
        iX: pkt.iX,
        iY: pkt.iY,
        iZ: pkt.iZ,
        fVX: pkt.fVX,
        fVY: pkt.fVY,
        fVZ: pkt.fVZ,
        iAngle: pkt.iAngle,
        cKeyValue: pkt.cKeyValue,
        iSpeed: pkt.iSpeed,
        iID: pc_id,
        iSvrTime: util::get_timestamp_ms(time),
    };

    relay_player_movement(state, pc_id, pos, Some(angle), P_FE2CL_PC_MOVE, &resp)
}

pub fn pc_jump(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
    time: SystemTime,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_PC_JUMP = pkt.get()?;
    let pos = Position {
        x: pkt.iX,
        y: pkt.iY,
        z: pkt.iZ,
    };

    let angle = pkt.iAngle;

    // TODO anticheat

    let resp = sP_FE2CL_PC_JUMP {
        iCliTime: pkt.iCliTime,
        iX: pkt.iX,
        iY: pkt.iY,
        iZ: pkt.iZ,
        iVX: pkt.iVX,
        iVY: pkt.iVY,
        iVZ: pkt.iVZ,
        iAngle: pkt.iAngle,
        cKeyValue: pkt.cKeyValue,
        iSpeed: pkt.iSpeed,
        iID: pc_id,
        iSvrTime: util::get_timestamp_ms(time),
    };

    relay_player_movement(state, pc_id, pos, Some(angle), P_FE2CL_PC_JUMP, &resp)
}

pub fn pc_stop(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
    time: SystemTime,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_PC_STOP = pkt.get()?;
    let pos = Position {
        x: pkt.iX,
        y: pkt.iY,
        z: pkt.iZ,
    };

    // TODO anticheat

    let resp = sP_FE2CL_PC_STOP {
        iCliTime: pkt.iCliTime,
        iX: pkt.iX,
        iY: pkt.iY,
        iZ: pkt.iZ,
        iID: pc_id,
        iSvrTime: util::get_timestamp_ms(time),
    };

    relay_player_movement(state, pc_id, pos, None, P_FE2CL_PC_STOP, &resp)
}

pub fn pc_movetransportation(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
    time: SystemTime,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_PC_MOVETRANSPORTATION = pkt.get()?;
    let pos = Position {
        x: pkt.iX,
        y: pkt.iY,
        z: pkt.iZ,
    };

    let angle = pkt.iAngle;

    let _slider = state.get_slider(pkt.iT_ID)?;
    // TODO anticheat

    let resp = sP_FE2CL_PC_MOVETRANSPORTATION {
        iCliTime: pkt.iCliTime,
        iLcX: pkt.iLcX,
        iLcY: pkt.iLcY,
        iLcZ: pkt.iLcZ,
        iX: pkt.iX,
        iY: pkt.iY,
        iZ: pkt.iZ,
        fVX: pkt.fVX,
        fVY: pkt.fVY,
        fVZ: pkt.fVZ,
        iT_ID: pkt.iT_ID,
        iAngle: pkt.iAngle,
        cKeyValue: pkt.cKeyValue,
        iSpeed: pkt.iSpeed,
        iPC_ID: pc_id,
        iSvrTime: util::get_timestamp_ms(time),
    };

    relay_player_movement(state, pc_id, pos, Some(angle), P_FE2CL_PC_MOVETRANSPORTATION, &resp)
}

pub fn pc_transport_warp(
    pkt: Packet,
    client: &FFClient,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_TRANSPORT_WARP = pkt.get()?;

    let slider = state.get_slider(pkt.iTransport_ID)?;
    let resp = sP_FE2CL_REP_PC_TRANSPORT_WARP_SUCC {
        TransportationAppearanceData: slider.get_appearance_data(),
        iLcX: pkt.iLcX,
        iLcY: pkt.iLcY,
        iLcZ: pkt.iLcZ,
    };

    client.send_packet(P_FE2CL_REP_PC_TRANSPORT_WARP_SUCC, &resp);
    Ok(())
}

pub fn pc_vehicle_on(clients: &ClientMap, state: &mut ShardServerState) -> FFResult<()> {
    (|| {
        let client = clients.get_sender();
        let pc_id = client.get_player_id()?;
        let player = state.get_player_mut(pc_id)?;

        let now = Instant::now();
        if player.vehicle_ready_at.is_some_and(|ready| ready > now) {
            return Err(FFError::build(
                Severity::Warning,
                format!("Player {pc_id} tried to mount during the vehicle cooldown"),
            ));
        }

        if player.instance_id.map_num != ID_OVERWORLD {
            return Err(FFError::build(
                Severity::Warning,
                format!(
                    "Player {} tried to mount a vehicle outside the overworld: {}",
                    pc_id, player.instance_id
                ),
            ));
        }

        let vehicle = player
            .get_item(ItemLocation::Equip, EQUIP_SLOT_VEHICLE as usize)
            .unwrap();
        if vehicle.is_none() {
            return Err(FFError::build(
                Severity::Warning,
                format!(
                    "Player {} tried to mount a vehicle without one equipped",
                    pc_id
                ),
            ));
        }

        let vehicle = vehicle.as_ref().unwrap();

        if let Some(vehicle_speed) = vehicle.get_stats()?.speed {
            player.vehicle_speed = Some(vehicle_speed);
            player.vehicle_ready_at = None;
            player.vehicle_moved_at = None;
        } else {
            panic_log(&format!("Vehicle has no speed: {:?}", vehicle));
        }

        let flags = player.get_state_bit_flag();
        if player.get_active_nano_slot().is_some() {
            player.deactivate_nano();
            super::nano::notify_recall(client, pc_id, player.get_condition_bit_flag(), state);
        }
        helpers::broadcast_state(pc_id, flags, state);

        let resp = sP_FE2CL_PC_VEHICLE_ON_SUCC::default();
        client.send_packet(P_FE2CL_PC_VEHICLE_ON_SUCC, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_PC_VEHICLE_ON_FAIL {
            iErrorCode: unused!(),
        };

        clients
            .get_sender()
            .send_packet(P_FE2CL_PC_VEHICLE_ON_FAIL, &resp);
    })
}

pub fn pc_vehicle_off(clients: &ClientMap, state: &mut ShardServerState) -> FFResult<()> {
    (|| {
        let client = clients.get_sender();
        let pc_id = client.get_player_id()?;
        let player = state.get_player_mut(pc_id)?;

        player.dismount_vehicle();
        helpers::broadcast_state(pc_id, player.get_state_bit_flag(), state);

        let resp = sP_FE2CL_PC_VEHICLE_OFF_SUCC::default();
        client.send_packet(P_FE2CL_PC_VEHICLE_OFF_SUCC, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_PC_VEHICLE_OFF_FAIL {
            iErrorCode: unused!(),
        };

        clients
            .get_sender()
            .send_packet(P_FE2CL_PC_VEHICLE_OFF_FAIL, &resp);
    })
}

pub fn pc_special_state_switch(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_PC_SPECIAL_STATE_SWITCH = pkt.get()?;

    let player = state.get_player_mut(pc_id)?;

    match pkt.iSpecialStateFlag as u32 {
        CN_SPECIAL_STATE_FLAG__FULL_UI => {
            player.in_menu = !player.in_menu;
        }
        _ => {
            return Err(FFError::build(
                Severity::Warning,
                format!(
                    "P_CL2FE_REQ_PC_SPECIAL_STATE_SWITCH: invalid special state flag: {}",
                    pkt.iSpecialStateFlag
                ),
            ));
        }
    }

    let special_state_flags = player.get_special_state_bit_flag();

    let resp = sP_FE2CL_REP_PC_SPECIAL_STATE_SWITCH_SUCC {
        iPC_ID: pc_id,
        iReqSpecialStateFlag: pkt.iSpecialStateFlag,
        iSpecialState: special_state_flags,
    };
    state
        .entity_map
        .for_each_around(EntityID::Player(pc_id), |c| {
            c.send_packet(P_FE2CL_PC_SPECIAL_STATE_CHANGE, &resp);
        });

    client.send_packet(P_FE2CL_REP_PC_SPECIAL_STATE_SWITCH_SUCC, &resp);
    Ok(())
}

pub fn pc_combat_begin_end(
    clients: &ClientMap,
    state: &mut ShardServerState,
    in_combat: bool,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;

    let player = state.get_player_mut(pc_id)?;
    player.in_combat = in_combat; // TODO anticheat
    if !in_combat {
        player.reset();
    }

    let special_state_flags = player.get_special_state_bit_flag();

    let resp = sP_FE2CL_REP_PC_SPECIAL_STATE_SWITCH_SUCC {
        iPC_ID: pc_id,
        iReqSpecialStateFlag: CN_SPECIAL_STATE_FLAG__COMBAT as i8,
        iSpecialState: special_state_flags,
    };
    state
        .entity_map
        .for_each_around(EntityID::Player(pc_id), |c| {
            c.send_packet(P_FE2CL_PC_SPECIAL_STATE_CHANGE, &resp);
        });
    Ok(())
}

fn get_respawn_point(pos: Position, map_num: u32) -> Position {
    let respawn_pos = tdata_get().get_nearest_respawn_point(pos, map_num);
    respawn_pos.unwrap_or_else(|| {
        log(
            Severity::Warning,
            &format!("Couldn't find a respawn point in map {}", map_num),
        );
        pos
    })
}

pub fn pc_regen(pkt: Packet, clients: &ClientMap, state: &mut ShardServerState) -> FFResult<()> {
    const WARP_AWAY_COOLDOWN: Duration = Duration::from_secs(60);

    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_PC_REGEN = pkt.get()?;
    let revive_type: PCRegenType = pkt.iRegenType.try_into()?;

    let player = state.get_player_mut(pc_id)?;
    let new_chunk_coords = match revive_type {
        PCRegenType::Xcom => {
            if !player.is_dead() {
                return Err(FFError::build(
                    Severity::Warning,
                    format!("{} tried to revive while not dead", player),
                ));
            }
            player.do_revive();
            player.set_position(get_respawn_point(
                player.get_position(),
                player.instance_id.map_num,
            ));
            Some(player.get_chunk_coords())
        }
        PCRegenType::HereByPhoenix => { player.do_phoenix_revive(false)?; None }
        PCRegenType::HereByPhoenixGroup => { player.do_phoenix_revive(true)?; None }
        PCRegenType::Unstick => {
            // Warp Away shares the regen packet, but only relocates a living player.
            if player.is_dead() {
                return Err(FFError::build(
                    Severity::Warning,
                    format!("{} tried to warp away while dead", player),
                ));
            }
            // check warp away timer
            if let Some(last_warp_away) = player.last_warp_away_time {
                let time_now = SystemTime::now();
                if time_now.duration_since(last_warp_away).unwrap_or_default() < WARP_AWAY_COOLDOWN
                {
                    return Err(FFError::build(
                        Severity::Warning,
                        format!("{} tried to warp away too soon", player),
                    ));
                } else {
                    player.last_warp_away_time = Some(time_now);
                }
            }

            player.set_position(get_respawn_point(
                player.get_position(),
                player.instance_id.map_num,
            ));
            Some(player.get_chunk_coords())
        }
        other => {
            return Err(FFError::build(
                Severity::Warning,
                format!("Unsupported regen type: {:?}", other),
            ));
        }
    };
    let (regen_data, regen_data_bcast) = player.get_regen_data();

    let resp = sP_FE2CL_REP_PC_REGEN_SUCC {
        PCRegenData: regen_data,
        iFusionMatter: player.get_fusion_matter() as i32,
        // we do NOT want the client to do GC. this is because we re-chunk the player serverside.
        // we can't de-chunk and wait for the client to ask for re-chunking because the player
        // might be in an instance that would get cleaned up prematurely.
        bMoveLocation: 0,
    };
    client.send_packet(P_FE2CL_REP_PC_REGEN_SUCC, &resp);
    if let Some(new_chunk) = new_chunk_coords {
        state
            .entity_map
            .update(EntityID::Player(pc_id), Some(new_chunk), true);
    }

    let bcast = sP_FE2CL_PC_REGEN {
        PCRegenDataForOtherPC: regen_data_bcast,
    };
    state
        .entity_map
        .for_each_around(EntityID::Player(pc_id), |c| {
            c.send_packet(P_FE2CL_PC_REGEN, &bcast);
        });
    Ok(())
}

pub fn pc_first_use_flag_set(
    pkt: Packet,
    client: &FFClient,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_PC_FIRST_USE_FLAG_SET = pkt.get()?;

    let player = state.get_player_mut(pc_id)?;
    player.update_first_use_flag(pkt.iFlagCode)?;
    Ok(())
}

pub fn pc_change_mentor(
    pkt: Packet,
    client: &FFClient,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_CHANGE_MENTOR = pkt.get()?;
    (|| {
        let pc_id = client.get_player_id()?;
        let pc = EntityID::Player(pc_id);
        let guide: PlayerGuide = pkt.iMentor.try_into()?;
        // 0104 carries only the chosen guide, not the source NPC. Check the
        // actual machine nearby. Dexter and the Guide Changer share category 19.
        let neighbors = state.entity_map.get_around_entity(pc);
        let player = state.get_player(pc_id)?;
        let at_machine = neighbors.into_iter().any(|id| {
            let EntityID::NPC(npc_id) = id else { return false; };
            let Ok(npc) = state.get_npc(npc_id) else { return false; };
            let allowed = match npc.ty {
                TYPE_GUIDE_CHANGER => player.get_level() >= FUTURE_END_LEVEL,
                TYPE_TIME_MACHINE_CONSOLE => !player.is_future_done()
                    && (player.get_level() >= FUTURE_END_LEVEL || player.in_time_lab_shortcut()),
                _ => false,
            };
            allowed && npc.interactable && !npc.is_dead()
                && state.entity_map.validate_proximity(&[pc, id], RANGE_INTERACT).is_ok()
        });
        if !at_machine || player.is_dead() || guide == PlayerGuide::Computress || guide == player.get_guide() {
            return Err(FFError::build(
                Severity::Warning,
                "Guide selection requires an eligible player at a guide machine".to_string(),
            ));
        }

        let player = state.get_player_mut(pc_id)?;
        let guide_count = player.update_guide(guide);

        let resp = sP_FE2CL_REP_PC_CHANGE_MENTOR_SUCC {
            iMentor: pkt.iMentor,
            iMentorCnt: guide_count as i16,
            iFusionMatter: player.get_fusion_matter() as i32,
        };

        client.send_packet(P_FE2CL_REP_PC_CHANGE_MENTOR_SUCC, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_CHANGE_MENTOR_FAIL {
            iMentor: pkt.iMentor,
            iErrorCode: unused!(),
        };

        client.send_packet(P_FE2CL_REP_PC_CHANGE_MENTOR_FAIL, &resp);
    })
}

pub fn pc_channel_num(client: &FFClient, state: &mut ShardServerState) -> FFResult<()> {
    let player = state.get_player(client.get_player_id()?)?;
    let resp = sP_FE2CL_REP_PC_CHANNEL_NUM {
        iChannelNum: player.instance_id.channel_num as i32,
    };
    client.send_packet(P_FE2CL_REP_PC_CHANNEL_NUM, &resp);
    Ok(())
}

pub fn pc_channel_info(client: &FFClient, state: &mut ShardServerState) -> FFResult<()> {
    let player = state.get_player(client.get_player_id()?)?;
    let channel_num = player.instance_id.channel_num;
    let num_channels = config_get().shard.num_channels.get();
    let mut resp = PacketBuilder::new(P_FE2CL_REP_CHANNEL_INFO).with(&sP_FE2CL_REP_CHANNEL_INFO {
        iCurrChannelNum: channel_num as i32,
        iChannelCnt: num_channels as i32,
    });

    for channel_num in 1..=num_channels {
        resp.push(&sChannelInfo {
            iChannelNum: channel_num as i32,
            iCurrentUserCnt: state.entity_map.get_channel_population(channel_num) as i32,
        });
    }

    let pkt = resp.build()?;
    client.send_payload(pkt);
    Ok(())
}

pub fn pc_warp_channel(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_WARP_CHANNEL = pkt.get()?;

    let mut error_code = 0;
    (|| {
        let client = clients.get_sender();
        let pc_id = client.get_player_id()?;
        let channel_num = pkt.iChannelNum as u8;
        let num_channels = config_get().shard.num_channels.get();

        if channel_num == 0 || channel_num > num_channels {
            error_code = 3; // "the channel number is invalid."
            return Err(FFError::build(
                Severity::Warning,
                format!("Invalid channel number: {}", channel_num),
            ));
        }

        let max_channel_pop = config_get().shard.max_channel_pop.get();
        if state.entity_map.get_channel_population(channel_num) >= max_channel_pop {
            error_code = 4; // "the channel is full."
            return Err(FFError::build(
                Severity::Warning,
                format!("Channel {} is full", channel_num),
            ));
        }

        let player = state.get_player_mut(pc_id)?;
        if player.instance_id.channel_num == channel_num {
            error_code = 2; // "you're already in the channel."
            return Err(FFError::build(
                Severity::Warning,
                format!("Player {} is already in channel {}", pc_id, channel_num),
            ));
        }

        player.instance_id.channel_num = channel_num;
        let chunk_coords = player.get_chunk_coords();

        let resp = sP_FE2CL_REP_PC_WARP_CHANNEL_SUCC::default();
        client.send_packet(P_FE2CL_REP_PC_WARP_CHANNEL_SUCC, &resp);

        state
            .entity_map
            .update(EntityID::Player(pc_id), Some(chunk_coords), true);

        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_WARP_CHANNEL_FAIL {
            iErrorCode: error_code,
        };

        clients
            .get_sender()
            .send_packet(P_FE2CL_REP_PC_WARP_CHANNEL_FAIL, &resp);
    })
}

//
// Infected Zone movement elements.
//
// These are all the same shape: the client tells us where its physics put the
// player, we trust it (same as regular movement), keep the authoritative
// position in sync so chunking and proximity checks stay correct, and relay
// the motion to everyone nearby so they see the same animation.
//

pub fn pc_jumppad(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
    time: SystemTime,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_PC_JUMPPAD = pkt.get()?;
    let pos = Position {
        x: pkt.iX,
        y: pkt.iY,
        z: pkt.iZ,
    };

    let resp = sP_FE2CL_PC_JUMPPAD {
        iCliTime: pkt.iCliTime,
        iX: pkt.iX,
        iY: pkt.iY,
        iZ: pkt.iZ,
        iVX: pkt.iVX,
        iVY: pkt.iVY,
        iVZ: pkt.iVZ,
        iAngle: pkt.iAngle,
        cKeyValue: pkt.cKeyValue,
        iPC_ID: pc_id,
        iSvrTime: util::get_timestamp_ms(time),
    };
    let angle = pkt.iAngle;

    relay_player_movement(state, pc_id, pos, Some(angle), P_FE2CL_PC_JUMPPAD, &resp)
}

pub fn pc_launcher(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
    time: SystemTime,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_PC_LAUNCHER = pkt.get()?;
    let pos = Position {
        x: pkt.iX,
        y: pkt.iY,
        z: pkt.iZ,
    };

    let resp = sP_FE2CL_PC_LAUNCHER {
        iCliTime: pkt.iCliTime,
        iX: pkt.iX,
        iY: pkt.iY,
        iZ: pkt.iZ,
        iVX: pkt.iVX,
        iVY: pkt.iVY,
        iVZ: pkt.iVZ,
        iAngle: pkt.iAngle,
        iSpeed: pkt.iSpeed,
        iPC_ID: pc_id,
        iSvrTime: util::get_timestamp_ms(time),
    };
    let angle = pkt.iAngle;

    relay_player_movement(state, pc_id, pos, Some(angle), P_FE2CL_PC_LAUNCHER, &resp)
}

pub fn pc_zipline(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
    time: SystemTime,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_PC_ZIPLINE = pkt.get()?;
    let pos = Position {
        x: pkt.iX,
        y: pkt.iY,
        z: pkt.iZ,
    };

    let resp = sP_FE2CL_PC_ZIPLINE {
        iCliTime: pkt.iCliTime,
        iStX: pkt.iStX,
        iStY: pkt.iStY,
        iStZ: pkt.iStZ,
        fMovDistance: pkt.fMovDistance,
        fMaxDistance: pkt.fMaxDistance,
        fDummy: pkt.fDummy,
        iX: pkt.iX,
        iY: pkt.iY,
        iZ: pkt.iZ,
        fVX: pkt.fVX,
        fVY: pkt.fVY,
        fVZ: pkt.fVZ,
        bDown: pkt.bDown,
        iRollMax: pkt.iRollMax,
        iRoll: pkt.iRoll,
        iAngle: pkt.iAngle,
        iSpeed: pkt.iSpeed,
        iPC_ID: pc_id,
        iSvrTime: util::get_timestamp_ms(time),
    };
    let angle = pkt.iAngle;

    relay_player_movement(state, pc_id, pos, Some(angle), P_FE2CL_PC_ZIPLINE, &resp)
}

pub fn pc_moveplatform(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
    time: SystemTime,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_PC_MOVEPLATFORM = pkt.get()?;
    let pos = Position {
        x: pkt.iX,
        y: pkt.iY,
        z: pkt.iZ,
    };

    let resp = sP_FE2CL_PC_MOVEPLATFORM {
        iCliTime: pkt.iCliTime,
        iLcX: pkt.iLcX,
        iLcY: pkt.iLcY,
        iLcZ: pkt.iLcZ,
        iX: pkt.iX,
        iY: pkt.iY,
        iZ: pkt.iZ,
        fVX: pkt.fVX,
        fVY: pkt.fVY,
        fVZ: pkt.fVZ,
        bDown: pkt.bDown,
        iPlatformID: pkt.iPlatformID,
        iAngle: pkt.iAngle,
        cKeyValue: pkt.cKeyValue,
        iSpeed: pkt.iSpeed,
        iPC_ID: pc_id,
        iSvrTime: util::get_timestamp_ms(time),
    };
    let angle = pkt.iAngle;

    relay_player_movement(state, pc_id, pos, Some(angle), P_FE2CL_PC_MOVEPLATFORM, &resp)
}

pub fn pc_slope(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
    time: SystemTime,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_PC_SLOPE = pkt.get()?;
    let pos = Position {
        x: pkt.iX,
        y: pkt.iY,
        z: pkt.iZ,
    };

    let resp = sP_FE2CL_PC_SLOPE {
        iCliTime: pkt.iCliTime,
        iX: pkt.iX,
        iY: pkt.iY,
        iZ: pkt.iZ,
        iAngle: pkt.iAngle,
        iSpeed: pkt.iSpeed,
        cKeyValue: pkt.cKeyValue,
        iPC_ID: pc_id,
        iSvrTime: util::get_timestamp_ms(time),
        fVX: pkt.fVX,
        fVY: pkt.fVY,
        fVZ: pkt.fVZ,
        iSlopeID: pkt.iSlopeID,
    };
    let angle = pkt.iAngle;

    relay_player_movement(state, pc_id, pos, Some(angle), P_FE2CL_PC_SLOPE, &resp)
}

/// Relays an Infected Zone switch (the "IM" puzzle switches) to everyone in
/// the same instance. The switch state itself lives in the client's copy of
/// the map, so all the server has to do is keep the instance in sync.
pub fn pc_change_switch_status(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_IM_CHANGE_SWITCH_STATUS = pkt.get()?;

    let player = state.get_player(pc_id)?;
    let instance_id = player.instance_id;

    let resp = sP_FE2CL_REP_IM_CHANGE_SWITCH_STATUS {
        iMapNum: instance_id.map_num as i32,
        iSwitchLID: pkt.iSwitchLID,
        iSwitchGID: unused!(),
        iSwitchStatus: 1,
    };

    let pc_ids: Vec<i32> = state
        .entity_map
        .find_players(|p| p.instance_id == instance_id)
        .into_iter()
        .collect();
    for other_id in pc_ids {
        let Ok(other) = state.get_player(other_id) else {
            continue;
        };
        if let Some(other_client) = other.get_client() {
            other_client.send_packet(P_FE2CL_REP_IM_CHANGE_SWITCH_STATUS, &resp);
        }
    }

    Ok(())
}

/// Update interest first. Newly visible peers need PC_NEW before the first
/// motion (especially JUMP), and departed peers must only see PC_EXIT.
fn relay_player_movement<T: FFPacket>(
    state: &mut ShardServerState,
    pc_id: i32,
    pos: Position,
    angle: Option<i32>,
    packet_id: PacketID,
    movement: &T,
) -> FFResult<()> {
    // A portal detaches the player until LOADING_COMPLETE. A late movement
    // packet from the source area cannot restore that discarded interest set.
    let entity_id = EntityID::Player(pc_id);
    if state.entity_map.get_entity_chunk(entity_id).is_none() {
        return Ok(());
    }
    let player = state.get_player_mut(pc_id)?;
    if player.get_skyway_ride().is_some() {
        return Ok(());
    }
    if player.get_mapnum() == ID_OVERWORLD && !pos.in_world_bounds() {
        // Keep the last accepted position and interest set. GOTO corrects only
        // the sender without detaching the player for a new loading handshake.
        let last = player.get_position();
        if let Some(client) = player.get_client() {
            client.send_packet(
                P_FE2CL_REP_PC_GOTO_SUCC,
                &sP_FE2CL_REP_PC_GOTO_SUCC { iX: last.x, iY: last.y, iZ: last.z },
            );
        }
        return Ok(());
    }
    let packet = Packet::new(packet_id, movement)?;
    let previous = player.get_position();
    player.set_position(pos);
    // Coasting needs no keys, and a rider pressing forward against a wall
    // can report speed without actually travelling.
    if player.vehicle_speed.is_some()
        && matches!(packet_id, P_FE2CL_PC_MOVE | P_FE2CL_PC_JUMP)
        && (pos.x != previous.x || pos.y != previous.y)
    {
        player.vehicle_moved_at = Some(Instant::now());
    }
    if let Some(angle) = angle {
        player.set_rotation(angle);
    }
    let chunk = player.get_chunk_coords();
    state.entity_map.update(entity_id, Some(chunk), true);
    state.entity_map.for_each_around(entity_id, |client| {
        if client.get_player_id().ok() != Some(pc_id) {
            client.send_payload(packet.clone());
        }
    });
    crate::escort::record_movement(state, pc_id, pos, packet_id == P_FE2CL_PC_STOP);
    Ok(())
}
