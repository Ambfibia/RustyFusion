use crate::{
    database::{db_get, DbImpl as _},
    defines::*,
    entity::{BuddyListEntry, Entity, EntityID, Player, PlayerSearchQuery},
    error::{codes::BuddyWarpErr, *},
    net::{
        packet::{PacketID::*, *},
        ClientMap,
    },
    state::ShardServerState,
    util,
};

use std::time::SystemTime;

const ERROR_CODE_BUDDY_DENY: i32 = 6;

pub fn get_buddy_state(clients: &ClientMap, state: &mut ShardServerState) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let player = state.get_player(pc_id)?;

    let mut req = sP_FE2LS_REQ_GET_BUDDY_STATE {
        iPC_UID: player.get_uid(),
        aBuddyUID: [0; 50],
    };

    let buddy_info = player.get_all_buddy_info();
    for (i, buddy_uid) in buddy_info.iter().map(|info| info.pc_uid).enumerate() {
        req.aBuddyUID[i] = buddy_uid;
    }

    if let Some(login_server) = clients.get_login_server() {
        login_server.send_packet(P_FE2LS_REQ_GET_BUDDY_STATE, &req);
        Ok(())
    } else {
        Err(FFError::build(
            Severity::Warning,
            "No login server connected".to_string(),
        ))
    }
}

pub fn request_make_buddy(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pkt: &sP_CL2FE_REQ_REQUEST_MAKE_BUDDY = pkt.get()?;

    (|| {
        let pc_id = client.get_player_id()?;
        let buddy_id = pkt.iBuddyID;
        let buddy_uid = pkt.iBuddyPCUID;
        if buddy_id == pc_id {
            return Err(FFError::build(Severity::Warning, "Cannot friend self".to_string()));
        }

        state.entity_map.validate_proximity(
            &[EntityID::Player(pc_id), EntityID::Player(buddy_id)],
            RANGE_INTERACT,
        )?;

        let player = state.get_player(pc_id)?;
        if player.is_buddies_with(buddy_uid) {
            return Err(FFError::build(
                Severity::Warning,
                format!("{} is already buddies with player {}", player, buddy_uid),
            ));
        }

        if player.get_num_buddies() >= SIZEOF_BUDDYLIST_SLOT as usize {
            return Err(FFError::build(
                Severity::Warning,
                format!("{} has too many buddies", player),
            ));
        }

        let player_uid = player.get_uid();
        let player_has_blocked_buddy = player.has_blocked(buddy_uid);

        let req_pkt = sP_FE2CL_REP_REQUEST_MAKE_BUDDY_SUCC_TO_ACCEPTER {
            iRequestID: pc_id,
            iBuddyID: buddy_id,
            szFirstName: util::encode_utf16(&player.first_name).unwrap(),
            szLastName: util::encode_utf16(&player.last_name).unwrap(),
        };

        let buddy = state.get_player(buddy_id)?;
        if buddy.get_uid() != buddy_uid {
            return Err(FFError::build(
                Severity::Warning,
                format!(
                    "Buddy UID mismatch (client: {}, server: {})",
                    buddy_uid,
                    buddy.get_uid()
                ),
            ));
        }

        if buddy.get_num_buddies() >= SIZEOF_BUDDYLIST_SLOT as usize
            || buddy.has_blocked(player_uid)
            || player_has_blocked_buddy
        {
            // instant deny
            let deny_pkt = sP_FE2CL_REP_ACCEPT_MAKE_BUDDY_FAIL {
                iBuddyID: buddy_id,
                iBuddyPCUID: buddy_uid,
                iErrorCode: ERROR_CODE_BUDDY_DENY,
            };

            client.send_packet(P_FE2CL_REP_ACCEPT_MAKE_BUDDY_FAIL, &deny_pkt);
            return Ok(());
        }

        let buddy_client = buddy.get_client().unwrap();
        buddy_client.send_packet(P_FE2CL_REP_REQUEST_MAKE_BUDDY_SUCC_TO_ACCEPTER, &req_pkt);

        let player = state.get_player_mut(pc_id).unwrap();
        player.buddy_offered_to = Some(buddy_uid);

        Ok(())
    })().catch_fail(|| {
        let response = sP_FE2CL_REP_REQUEST_MAKE_BUDDY_FAIL {
            iBuddyID: pkt.iBuddyID, iBuddyPCUID: pkt.iBuddyPCUID, iErrorCode: ERROR_CODE_BUDDY_DENY,
        };
        client.send_packet(P_FE2CL_REP_REQUEST_MAKE_BUDDY_FAIL, &response);
    })
}

pub fn find_name_make_buddy(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pkt: &sP_CL2FE_REQ_PC_FIND_NAME_MAKE_BUDDY = pkt.get()?;

    (|| {
        let pc_id = client.get_player_id()?;
        let player = state.get_player(pc_id)?;
        let pc_uid = player.get_uid();
        if player.get_num_buddies() >= SIZEOF_BUDDYLIST_SLOT as usize {
            return Err(FFError::build(
                Severity::Warning,
                format!("{} has too many buddies", player),
            ));
        }

        let first_name = util::parse_utf16(&pkt.szFirstName)?;
        let last_name = util::parse_utf16(&pkt.szLastName)?;

        let search = PlayerSearchQuery::ByName(first_name, last_name);
        let res = search.execute(state);
        if res.is_none() {
            return Err(FFError::build(Severity::Warning, "Friend is not online on this shard".to_string()));
        }
        let buddy_id = res.unwrap();
        if buddy_id == pc_id {
            return Err(FFError::build(Severity::Warning, "Cannot friend self".to_string()));
        }

        let buddy = state.get_player(buddy_id).unwrap();
        let buddy_uid = buddy.get_uid();
        if buddy.is_buddies_with(pc_uid) {
            return Err(FFError::build(
                Severity::Warning,
                format!("{} is already buddies with player {}", player, buddy_id),
            ));
        }

        if buddy.get_num_buddies() >= SIZEOF_BUDDYLIST_SLOT as usize
            || buddy.has_blocked(pc_uid)
            || state
                .get_player(pc_id)
                .is_ok_and(|player| player.has_blocked(buddy_uid))
        {
            // instant deny
            let deny_pkt = sP_FE2CL_REP_PC_FIND_NAME_MAKE_BUDDY_FAIL {
                iErrorCode: ERROR_CODE_BUDDY_DENY,
                szFirstName: pkt.szFirstName,
                szLastName: pkt.szLastName,
            };

            let client = clients.get_sender();
            client.send_packet(P_FE2CL_REP_PC_FIND_NAME_MAKE_BUDDY_FAIL, &deny_pkt);
            return Ok(());
        }

        let buddy_client = buddy.get_client().unwrap();
        let player = state.get_player_mut(pc_id).unwrap();
        player.buddy_offered_to = Some(buddy_uid);
        let req_pkt = sP_FE2CL_REP_PC_FIND_NAME_MAKE_BUDDY_SUCC {
            szFirstName: util::encode_utf16(&player.first_name).unwrap(),
            szLastName: util::encode_utf16(&player.last_name).unwrap(),
            iPCUID: pc_uid,
            iNameCheckFlag: player.flags.name_check as i8,
        };
        buddy_client.send_packet(P_FE2CL_REP_PC_FIND_NAME_MAKE_BUDDY_SUCC, &req_pkt);
        Ok(())
    })().catch_fail(|| {
        let response = sP_FE2CL_REP_PC_FIND_NAME_MAKE_BUDDY_FAIL {
            szFirstName: pkt.szFirstName, szLastName: pkt.szLastName, iErrorCode: ERROR_CODE_BUDDY_DENY,
        };
        client.send_packet(P_FE2CL_REP_PC_FIND_NAME_MAKE_BUDDY_FAIL, &response);
    })
}

pub fn accept_make_buddy(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pkt: &sP_CL2FE_REQ_ACCEPT_MAKE_BUDDY = pkt.get()?;

    let pc_id = client.get_player_id()?;
    let player = state.get_player(pc_id)?;
    let player_buddy_info = BuddyListEntry::new(player);
    let pc_uid = state.get_player(pc_id)?.get_uid();
    let buddy_id = pkt.iBuddyID;
    let accepted = pkt.iAcceptFlag == 1;

    let buddy = state.get_player_mut(buddy_id)?;
    let buddy_uid = buddy.get_uid();
    if buddy.buddy_offered_to != Some(pc_uid) {
        return Err(FFError::build(
            Severity::Warning,
            format!("{} did not send buddy request to player {}", buddy, pc_id),
        ));
    }

    buddy.buddy_offered_to = None;

    (|| {
        let buddy = state.get_player_mut(buddy_id).unwrap(); // re-borrow
        if !accepted {
            // this failure will be caught and the deny packet will be sent
            return Err(FFError::build(
                Severity::Debug,
                format!("{} denied buddy request from player {}", buddy, pc_id),
            ));
        }

        // player -> buddy
        let pkt_buddy = sP_FE2CL_REP_ACCEPT_MAKE_BUDDY_SUCC {
            iBuddySlot: buddy.add_buddy(player_buddy_info.clone())? as i8,
            BuddyInfo: player_buddy_info.into(),
        };

        buddy
            .get_client()
            .unwrap()
            .send_packet(P_FE2CL_REP_ACCEPT_MAKE_BUDDY_SUCC, &pkt_buddy);

        // buddy -> player
        let buddy_buddy_info = BuddyListEntry::new(buddy);
        let player = state.get_player_mut(pc_id).unwrap();
        let pkt_player = sP_FE2CL_REP_ACCEPT_MAKE_BUDDY_SUCC {
            iBuddySlot: player.add_buddy(buddy_buddy_info.clone())? as i8,
            BuddyInfo: buddy_buddy_info.into(),
        };

        clients
            .get_sender()
            .send_packet(P_FE2CL_REP_ACCEPT_MAKE_BUDDY_SUCC, &pkt_player);

        Ok(())
    })()
    .catch_fail(|| {
        let player = state.get_player_mut(pc_id).unwrap();
        let _ = player.remove_buddy(buddy_uid);

        let buddy = state.get_player_mut(buddy_id).unwrap();
        let _ = buddy.remove_buddy(pc_uid);

        // we send the deny packet to the buddy in case of failure
        let deny_pkt = sP_FE2CL_REP_ACCEPT_MAKE_BUDDY_FAIL {
            iBuddyID: pc_id,
            iBuddyPCUID: pc_uid,
            iErrorCode: ERROR_CODE_BUDDY_DENY,
        };

        let buddy_client = buddy.get_client().unwrap();
        buddy_client.send_packet(P_FE2CL_REP_ACCEPT_MAKE_BUDDY_FAIL, &deny_pkt);
    })
}

pub fn find_name_accept_buddy(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pkt: &sP_CL2FE_REQ_PC_FIND_NAME_ACCEPT_BUDDY = pkt.get()?;

    let accepted = pkt.iAcceptFlag == 1;

    let pc_id = client.get_player_id()?;
    let player = state.get_player(pc_id)?;
    let player_buddy_info = BuddyListEntry::new(player);
    let pc_uid = player.get_uid();
    if player.get_num_buddies() >= SIZEOF_BUDDYLIST_SLOT as usize {
        return Err(FFError::build(
            Severity::Warning,
            format!("{} has too many buddies", player),
        ));
    }

    let buddy_uid = pkt.iBuddyPCUID;
    let search = PlayerSearchQuery::ByUID(buddy_uid);
    let res = search.execute(state);
    if res.is_none() {
        // TODO cross-shard
        return Ok(());
    }
    let buddy_id = res.unwrap();

    let buddy = state.get_player_mut(buddy_id)?;
    if buddy.buddy_offered_to != Some(pc_uid) {
        return Err(FFError::build(
            Severity::Warning,
            format!("{} did not send buddy request to player {}", buddy, pc_id),
        ));
    }
    buddy.buddy_offered_to = None;

    (|| {
        let buddy = state.get_player_mut(buddy_id).unwrap(); // re-borrow
        if !accepted {
            // this failure will be caught and the deny packet will be sent
            return Err(FFError::build(
                Severity::Debug,
                format!("{} denied buddy request from player {}", buddy, pc_id),
            ));
        }

        // player -> buddy
        let pkt_buddy = sP_FE2CL_REP_ACCEPT_MAKE_BUDDY_SUCC {
            iBuddySlot: buddy.add_buddy(player_buddy_info.clone())? as i8,
            BuddyInfo: player_buddy_info.into(),
        };

        buddy
            .get_client()
            .unwrap()
            .send_packet(P_FE2CL_REP_ACCEPT_MAKE_BUDDY_SUCC, &pkt_buddy);

        // buddy -> player
        let buddy_buddy_info = BuddyListEntry::new(buddy);
        let player = state.get_player_mut(pc_id).unwrap();
        let pkt_player = sP_FE2CL_REP_ACCEPT_MAKE_BUDDY_SUCC {
            iBuddySlot: player.add_buddy(buddy_buddy_info.clone())? as i8,
            BuddyInfo: buddy_buddy_info.into(),
        };

        clients
            .get_sender()
            .send_packet(P_FE2CL_REP_ACCEPT_MAKE_BUDDY_SUCC, &pkt_player);

        Ok(())
    })()
    .catch_fail(|| {
        let player = state.get_player_mut(pc_id).unwrap();
        let _ = player.remove_buddy(buddy_uid);

        let buddy = state.get_player_mut(buddy_id).unwrap();
        let _ = buddy.remove_buddy(pc_uid);

        // we send the deny packet to the buddy in case of failure
        let deny_pkt = sP_FE2CL_REP_ACCEPT_MAKE_BUDDY_FAIL {
            iBuddyID: pc_id,
            iBuddyPCUID: pc_uid,
            iErrorCode: ERROR_CODE_BUDDY_DENY,
        };

        let buddy_client = buddy.get_client().unwrap();
        buddy_client.send_packet(P_FE2CL_REP_ACCEPT_MAKE_BUDDY_FAIL, &deny_pkt);
    })
}

pub fn pc_buddy_warp(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let client = clients.get_sender();
    let request = pkt.get::<sP_CL2FE_REQ_PC_BUDDY_WARP>()?;
    let pc_id = client.get_player_id()?;
    let player = state.get_player(pc_id)?;
    let buddy_uid = request.iBuddyPCUID;
    let reject = |reason: &str, code: BuddyWarpErr| {
        client.send_packet(P_FE2CL_REP_PC_BUDDY_WARP_FAIL, &sP_FE2CL_REP_PC_BUDDY_WARP_FAIL {
            iBuddyPCUID: buddy_uid,
            iErrorCode: code as i32,
        });
        Err(FFError::build(Severity::Info, format!("Buddy warp to {buddy_uid}: {reason}")))
    };
    if pkt.read_bytes().len() != 4 + size_of::<sP_CL2FE_REQ_PC_BUDDY_WARP>()
        || validate_buddy_slot(player, request.iSlotNum, buddy_uid).is_err()
        || player.has_blocked(buddy_uid)
    {
        return reject("invalid buddy", BuddyWarpErr::CantWarpToLocation);
    }
    if player.is_warp_on_cooldown() {
        return reject("on cooldown", BuddyWarpErr::RechargeNotComplete);
    }
    let Some(buddy) = state.get_player_by_uid(buddy_uid) else {
        // Another shard cannot share an instance or handle a local GOTO.
        return reject("not on this shard", BuddyWarpErr::Unavailable);
    };
    if buddy.has_blocked(player.get_uid()) || !buddy.is_buddies_with(player.get_uid()) {
        return reject("not mutual buddies", BuddyWarpErr::Unavailable);
    }
    let from = player.get_instance_id();
    let to = buddy.get_instance_id();
    let public_world = from.map_num == ID_OVERWORLD && to.map_num == ID_OVERWORLD
        && from.instance_num.is_none() && to.instance_num.is_none();
    if !public_world && from != to {
        return reject("different instance", BuddyWarpErr::DifferentInstance);
    }
    // Both eras share map 0. An admin GOTO can change the physical era without
    // advancing the time machine quest. Match RetrobutionMapLayout.Zone in cm.
    let in_future = |pos: crate::Position| {
        (563_200..768_000).contains(&pos.x) && (0..256_000).contains(&pos.y)
    };
    if player.get_payzone_flag() != buddy.get_payzone_flag()
        || public_world && in_future(player.get_position()) != in_future(buddy.get_position())
    {
        return reject("different timeline", BuddyWarpErr::DifferentTimeline);
    }
    if buddy.get_skyway_ride().is_some() || player.get_skyway_ride().is_some()
        || state.ongoing_races.contains_key(&pc_id)
    {
        return reject("incompatible destination", BuddyWarpErr::CantWarpToLocation);
    }
    if from.channel_num != to.channel_num
        && state.entity_map.get_channel_population(to.channel_num) >= crate::config::config_get().shard.max_channel_pop.get()
    {
        return reject("channel full", BuddyWarpErr::CantWarpToLocation);
    }
    let pos = buddy.get_position();
    // Detach while the old instance still owns the player, then restore interest
    // immediately. GOTO keeps the map and has no LOADING_COMPLETE handshake.
    state.entity_map.update(EntityID::Player(pc_id), None, true);
    let player = state.get_player_mut(pc_id)?;
    player.set_position(pos);
    player.set_instance_id(to);
    player.buddy_warp_available_at =
        Some(util::get_timestamp_sec(SystemTime::now()) + BUDDYWARP_INTERVAL);
    let chunk = player.get_chunk_coords();
    client.send_packet(P_FE2CL_REP_PC_BUDDY_WARP_SAME_SHARD_SUCC,
        &sP_FE2CL_REP_PC_BUDDY_WARP_SAME_SHARD_SUCC::default());
    client.send_packet(P_FE2CL_REP_PC_GOTO_SUCC, &sP_FE2CL_REP_PC_GOTO_SUCC {
        iX: pos.x, iY: pos.y, iZ: pos.z,
    });
    state.entity_map.update(EntityID::Player(pc_id), Some(chunk), true);
    Ok(())
}

/// Blocks an existing buddy. The client keeps them in the list with the
/// blocked flag set; the friendship itself is dissolved on both sides.
pub fn set_buddy_block(
    pkt: Packet,
    clients: &ClientMap<'_>,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_SET_BUDDY_BLOCK = pkt.get()?;
    let buddy_uid = pkt.iBuddyPCUID;
    let slot_num = pkt.iBuddySlot;
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;

    (|| {
        let player = state.get_player_mut(pc_id)?;
        let pc_uid = player.get_uid();
        validate_buddy_slot(player, slot_num, buddy_uid)?;
        player.block_player(buddy_uid)?;

        let resp = sP_FE2CL_REP_SET_BUDDY_BLOCK_SUCC {
            iBuddyPCUID: buddy_uid,
            iBuddySlot: slot_num,
        };
        client.send_packet(P_FE2CL_REP_SET_BUDDY_BLOCK_SUCC, &resp);

        // the block is one-sided, but the friendship isn't: drop us from
        // their list too so they don't keep a dangling buddy entry
        remove_from_other_side(buddy_uid, pc_uid, state);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_SET_BUDDY_BLOCK_FAIL {
            iBuddyPCUID: buddy_uid,
            iErrorCode: ERROR_CODE_BUDDY_DENY,
        };
        client.send_packet(P_FE2CL_REP_SET_BUDDY_BLOCK_FAIL, &resp);
    })
}

/// Blocks someone who isn't on the buddy list yet. They get added to the list
/// in the blocked state, which is how the client models it.
pub async fn set_pc_block(
    pkt: Packet,
    clients: &ClientMap<'_>,
    shard: &tokio::sync::Mutex<ShardServerState>,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_SET_PC_BLOCK = pkt.get()?;
    let block_id = pkt.iBlock_ID;
    let block_uid = pkt.iBlock_PCUID;
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;

    (async {
        let state = shard.lock().await;
        let player = state.get_player(pc_id)?;
        if player.get_uid() == block_uid {
            return Err(FFError::build(
                Severity::Warning,
                format!("Player {} tried to block themselves", pc_id),
            ));
        }
        if player.get_num_buddies() >= SIZEOF_BUDDYLIST_SLOT as usize {
            return Err(FFError::build(
                Severity::Warning,
                format!("{} has no free buddy list slots to block with", player),
            ));
        }

        // resolve the entry without holding a shared borrow of the state
        // across the DB await
        let owner = player.get_uid();
        let cached = state.get_player_by_uid(block_uid).map(BuddyListEntry::new);
        drop(state);
        let entry = match cached {
            Some(entry) => entry,
            None => lookup_buddy_entry(block_uid).await?,
        };
        let mut state = shard.lock().await;
        let player = state.get_player_mut(pc_id)?;
        if player.get_uid() != owner {
            return Err(FFError::build(Severity::Warning, "Buddy list owner changed".into()));
        }
        let slot_num = player.add_blocked_player(entry)?;

        let resp = sP_FE2CL_REP_SET_PC_BLOCK_SUCC {
            iBlock_ID: block_id,
            iBlock_PCUID: block_uid,
            iBuddySlot: slot_num as i8,
        };
        client.send_packet(P_FE2CL_REP_SET_PC_BLOCK_SUCC, &resp);
        Ok(())
    })
    .await
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_SET_PC_BLOCK_FAIL {
            iBlock_ID: block_id,
            iBlock_PCUID: block_uid,
            iErrorCode: ERROR_CODE_BUDDY_DENY,
        };
        client.send_packet(P_FE2CL_REP_SET_PC_BLOCK_FAIL, &resp);
    })
}

/// Removes a buddy list entry. The client uses this for un-buddying *and*
/// for unblocking, so we handle both.
pub fn remove_buddy(
    pkt: Packet,
    clients: &ClientMap<'_>,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_REMOVE_BUDDY = pkt.get()?;
    let buddy_uid = pkt.iBuddyPCUID;
    let slot_num = pkt.iBuddySlot;
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;

    (|| {
        let player = state.get_player_mut(pc_id)?;
        let pc_uid = player.get_uid();
        validate_buddy_slot(player, slot_num, buddy_uid)?;
        let was_blocked = player.has_blocked(buddy_uid);
        player.remove_buddy(buddy_uid)?;

        let resp = sP_FE2CL_REP_REMOVE_BUDDY_SUCC {
            iBuddyPCUID: buddy_uid,
            iBuddySlot: slot_num,
        };
        client.send_packet(P_FE2CL_REP_REMOVE_BUDDY_SUCC, &resp);

        // unblocking doesn't touch the other player; un-buddying does
        if !was_blocked {
            remove_from_other_side(buddy_uid, pc_uid, state);
        }
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_REMOVE_BUDDY_FAIL {
            iBuddyPCUID: buddy_uid,
            iErrorCode: ERROR_CODE_BUDDY_DENY,
        };
        client.send_packet(P_FE2CL_REP_REMOVE_BUDDY_FAIL, &resp);
    })
}

/// Sends a buddy's appearance so the client can render their portrait.
pub fn get_buddy_style(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_GET_BUDDY_STYLE = pkt.get()?;
    let buddy_uid = pkt.iBuddyPCUID;
    let slot_num = pkt.iBuddySlot;
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;

    (|| {
        let player = state.get_player(pc_id)?;
        let entry = player
            .get_buddy_at_slot(slot_num as usize)
            .filter(|entry| entry.pc_uid == buddy_uid)
            .ok_or_else(|| {
                FFError::build(
                    Severity::Warning,
                    format!("No buddy {} in slot {}", buddy_uid, slot_num),
                )
            })?;

        let style = sPCStyle {
            iPC_UID: entry.pc_uid,
            iNameCheck: entry.name_check as i8,
            szFirstName: util::encode_utf16(&entry.first_name)?,
            szLastName: util::encode_utf16(&entry.last_name)?,
            ..entry.style.to_wire()
        };

        // equipment is only known for buddies who are online on this shard;
        // the client tolerates an empty set for everyone else
        let mut equip: [sItemBase; SIZEOF_EQUIP_SLOT as usize] = Default::default();
        if let Some(buddy) = state.get_player_by_uid(buddy_uid) {
            for (i, item) in buddy.get_equipped().iter().enumerate() {
                equip[i] = (*item).into_proto();
            }
        }

        let resp = sP_FE2CL_REP_GET_BUDDY_STYLE_SUCC {
            iBuddyPCUID: buddy_uid,
            iBuddySlot: slot_num,
            sBuddyStyle: sBuddyStyleInfo {
                sBuddyStyle: style,
                aEquip: equip,
            },
        };
        client.send_packet(P_FE2CL_REP_GET_BUDDY_STYLE_SUCC, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_GET_BUDDY_STYLE_FAIL {
            iBuddyPCUID: buddy_uid,
            iErrorCode: ERROR_CODE_BUDDY_DENY,
        };
        client.send_packet(P_FE2CL_REP_GET_BUDDY_STYLE_FAIL, &resp);
    })
}

fn validate_buddy_slot(player: &Player, slot_num: i8, buddy_uid: i64) -> FFResult<()> {
    if slot_num < 0 || slot_num as u32 >= SIZEOF_BUDDYLIST_SLOT {
        return Err(FFError::build(
            Severity::Warning,
            format!("Bad buddy slot {}", slot_num),
        ));
    }
    match player.get_buddy_at_slot(slot_num as usize) {
        Some(entry) if entry.pc_uid == buddy_uid => Ok(()),
        _ => Err(FFError::build(
            Severity::Warning,
            format!("Buddy {} is not in slot {}", buddy_uid, slot_num),
        )),
    }
}

/// Drops `pc_uid` from `other_uid`'s buddy list, if they're online here.
/// Their DB row follows on their next save.
fn remove_from_other_side(other_uid: i64, pc_uid: i64, state: &mut ShardServerState) {
    let Some(other_id) = PlayerSearchQuery::ByUID(other_uid).execute(state) else {
        return;
    };
    let Ok(other) = state.get_player_mut(other_id) else {
        return;
    };
    let Some(slot_num) = other.get_buddy_slot_num(pc_uid) else {
        return;
    };
    if other.has_blocked(pc_uid) {
        // their block on us outranks our un-buddying
        return;
    }
    if other.remove_buddy(pc_uid).is_err() {
        return;
    }
    if let Some(other_client) = other.get_client() {
        let resp = sP_FE2CL_REP_REMOVE_BUDDY_SUCC {
            iBuddyPCUID: pc_uid,
            iBuddySlot: slot_num as i8,
        };
        other_client.send_packet(P_FE2CL_REP_REMOVE_BUDDY_SUCC, &resp);
    }
}

/// Builds a buddy list entry for a player who isn't on this shard by loading
/// them from the database.
async fn lookup_buddy_entry(pc_uid: i64) -> FFResult<BuddyListEntry> {
    let db = db_get();
    let account = db
        .find_account_from_player(pc_uid)
        .await?
        .ok_or_else(|| FFError::build(Severity::Warning, format!("Player {} not found", pc_uid)))?;
    let player = db
        .load_player(account.id, pc_uid)
        .await?
        .ok_or_else(|| FFError::build(Severity::Warning, format!("Player {} not found", pc_uid)))?;
    Ok(BuddyListEntry::new(&player))
}

#[cfg(test)]
mod buddy_tests {
    use super::*;
    use crate::{
        chunk::{EntityMap, InstanceID, TickMode},
        enums::{ItemLocation, ItemType, RacingMode},
        item::Item,
        net::{ClientMessage, ClientMetadata, ClientType, FFClient},
        racing::RaceState,
        tabledata::tdata_init,
        Position,
    };
    use std::collections::HashMap;
    use tokio::sync::mpsc::UnboundedReceiver;

    fn fixture(
        origin: InstanceID,
    ) -> (ShardServerState, HashMap<usize, FFClient>, UnboundedReceiver<ClientMessage>) {
        tdata_init().unwrap();
        let mut state = ShardServerState::default();
        state.entity_map = EntityMap::default();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let client = FFClient::new(tx, ClientMetadata::new(
            "127.0.0.1:39024".parse().unwrap(),
            Some(ClientType::GameClient { account_id: 1, serial_key: 1, pc_id: Some(1) }),
        ));
        let mut buddy = Player::new(22, 0);
        buddy.set_player_id(2);
        buddy.style = Some(Default::default());
        buddy.set_position(Position::new(482400, 435900, -17997));
        let mut player = Player::new(11, 0);
        player.set_player_id(1);
        player.set_client(client.clone());
        player.style = Some(Default::default());
        buddy.add_buddy(BuddyListEntry::new(&player)).unwrap();
        player.add_buddy(BuddyListEntry::new(&buddy)).unwrap();
        player.set_instance_id(origin);
        player.set_position(Position::new(130715, 223861, -16066));
        player.set_taros(1234);
        player.set_item(ItemLocation::Inven, 0, Some(Item::new(ItemType::Hand, 781))).unwrap();
        let chunk = player.get_chunk_coords();
        state.player_uid_to_id.insert(22, 2);
        state.entity_map.track(Box::new(buddy), TickMode::Always);
        state.entity_map.track(Box::new(player), TickMode::Always);
        state.entity_map.update(EntityID::Player(1), Some(chunk), false);
        (state, HashMap::from([(1, client)]), rx)
    }

    fn request() -> Packet {
        // ProtocolSocial.Slot writes the UID, one slot byte and three padding bytes.
        let mut payload = [0; 12];
        payload[..8].copy_from_slice(&22_i64.to_le_bytes());
        Packet::from_payload(P_CL2FE_REQ_PC_BUDDY_WARP, &payload).unwrap()
    }

    fn replies(rx: &mut UnboundedReceiver<ClientMessage>) -> Vec<Packet> {
        std::iter::from_fn(|| rx.try_recv().ok()).filter_map(|message| match message {
            ClientMessage::SendPacket(packet) => Some(packet),
            _ => None,
        }).collect()
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn stored_whisper_survives_relogin_until_the_recipient_acknowledges_it() {
        use crate::database::{open_test_sqlite, DbImpl};
        use crate::server::shard::chat;
        let (mut world, mut connections, mut sent) = fixture(InstanceID::default());
        world.player_uid_to_id.remove(&22);
        let db = open_test_sqlite(":memory:").await;
        let account = db.create_account("buddy", "test").await.unwrap();
        for (slot, uid) in [11, 22].into_iter().enumerate() {
            let mut player = Player::new(uid, slot);
            player.first_name = format!("Test{uid}");
            db.init_player(account.id, &player).await.unwrap();
        }
        let shard = tokio::sync::Mutex::new(world);
        let request = Packet::new(P_CL2FE_REQ_SEND_BUDDY_FREECHAT_MESSAGE, &sP_CL2FE_REQ_SEND_BUDDY_FREECHAT_MESSAGE {
            iBuddyPCUID: 22,
            szFreeChat: util::encode_utf16("Привет!").unwrap(),
            ..Default::default()
        }).unwrap();
        chat::send_buddy_message(request, &ClientMap::new(1, &connections), &shard, &db).await.unwrap();
        let receipt = replies(&mut sent);
        assert_eq!(receipt[0].id(), P_FE2CL_REP_SEND_BUDDY_FREECHAT_MESSAGE_SUCC);
        assert_eq!(receipt[0].read_bytes().len(), 4 + 276);

        let (tx, mut received) = tokio::sync::mpsc::unbounded_channel();
        let client = FFClient::new(tx, ClientMetadata::new(
            "127.0.0.1:39026".parse().unwrap(),
            Some(ClientType::GameClient { account_id: 1, serial_key: 2, pc_id: Some(2) }),
        ));
        connections.insert(2, client.clone());
        shard.lock().await.player_uid_to_id.insert(22, 2);
        shard.lock().await.get_player_mut(2).unwrap().set_client(client);
        let id = db.buddy_messages(22).await.unwrap()[0].id;
        let ack = || Packet::new(P_CL2FE_BUDDY_MESSAGE_ACK, &BuddyMessageAck { id }).unwrap();
        chat::acknowledge_buddy_message(ack(), &ClientMap::new(1, &connections), &shard, &db).await.unwrap();
        for _ in 0..2 {
            shard.lock().await.get_player_mut(2).unwrap().buddy_list_synced = false;
            chat::deliver_buddy_messages(22, &shard, &db).await.unwrap();
            assert!(replies(&mut received).is_empty());
            shard.lock().await.get_player_mut(2).unwrap().buddy_list_synced = true;
            chat::deliver_buddy_messages(22, &shard, &db).await.unwrap();
            let inbox = replies(&mut received);
            assert_eq!(inbox.len(), 1);
            assert_eq!(inbox[0].id(), P_FE2CL_BUDDY_MESSAGE);
            assert_eq!(inbox[0].read_bytes().len(), 4 + 280);
            let msg = inbox[0].get::<BuddyMessageDelivery>().unwrap();
            assert_eq!((msg.id, msg.sender, msg.recipient), (id, 11, 22));
            assert_eq!(util::parse_utf16(&msg.text).unwrap(), "Привет!");
        }
        for _ in 0..2 {
            chat::acknowledge_buddy_message(ack(), &ClientMap::new(2, &connections), &shard, &db).await.unwrap();
        }
        assert!(db.buddy_messages(22).await.unwrap().is_empty());
    }

    #[test]
    fn buddy_warp_rejects_both_physical_era_crossings_even_with_equal_progress() {
        let (mut state, connections, mut rx) = fixture(InstanceID::default());
        let clients = ClientMap::new(1, &connections);
        let past = Position::new(482400, 435900, -17997);
        let future = Position::new(632032, 187177, -5500);
        for (start, end) in [(past, future), (future, past)] {
            state.get_player_mut(1).unwrap().set_position(start);
            state.get_player_mut(2).unwrap().set_position(end);
            assert!(pc_buddy_warp(request(), &clients, &mut state).is_err());
            let packets = replies(&mut rx);
            assert_eq!(packets.len(), 1);
            assert_eq!(packets[0].id(), P_FE2CL_REP_PC_BUDDY_WARP_FAIL);
            let error = packets[0].get::<sP_FE2CL_REP_PC_BUDDY_WARP_FAIL>().unwrap().iErrorCode;
            assert_eq!(error, BuddyWarpErr::DifferentTimeline as i32);
            let player = state.get_player(1).unwrap();
            assert_eq!(player.get_position(), start);
            assert!(!player.is_warp_on_cooldown());
        }
        state.get_player_mut(2).unwrap().set_position(Position::new(687410, 126260, -5263));
        pc_buddy_warp(request(), &clients, &mut state).unwrap();
        assert_eq!(replies(&mut rx)[1].id(), P_FE2CL_REP_PC_GOTO_SUCC);
    }

    #[test]
    fn buddy_warp_respects_timeline_and_instance_without_retiring_a_race() {
        let origin = InstanceID { map_num: 75, instance_num: Some(7), ..Default::default() };
        let (mut state, connections, mut rx) = fixture(origin);
        let clients = ClientMap::new(1, &connections);
        let pc = EntityID::Player(1);
        let from = state.entity_map.get_entity_chunk(pc).unwrap();
        state.ongoing_races.insert(1, RaceState::new(1, 75, RacingMode::Record, 10, None));
        assert!(pc_buddy_warp(request(), &clients, &mut state).is_err());
        assert_eq!(replies(&mut rx)[0].id(), P_FE2CL_REP_PC_BUDDY_WARP_FAIL);
        assert!(state.ongoing_races.remove(&1).is_some());
        for destination in [
            InstanceID::default(),
            InstanceID { instance_num: Some(8), ..origin },
            InstanceID { channel_num: 2, ..origin },
        ] {
            state.get_player_mut(2).unwrap().set_instance_id(destination);
            assert!(pc_buddy_warp(request(), &clients, &mut state).is_err());
            let packets = replies(&mut rx);
            assert_eq!(packets[0].id(), P_FE2CL_REP_PC_BUDDY_WARP_FAIL);
            let error = packets[0].get::<sP_FE2CL_REP_PC_BUDDY_WARP_FAIL>().unwrap().iErrorCode;
            assert_eq!(error, BuddyWarpErr::DifferentInstance as i32);
        }
        state.get_player_mut(2).unwrap().set_instance_id(origin);
        for past in [true, false] {
            state.get_player_mut(1).unwrap().flags.payzone_flag = past;
            state.get_player_mut(2).unwrap().flags.payzone_flag = !past;
            assert!(pc_buddy_warp(request(), &clients, &mut state).is_err());
            assert_eq!(replies(&mut rx)[0].id(), P_FE2CL_REP_PC_BUDDY_WARP_FAIL);
        }
        assert_eq!(state.entity_map.get_entity_chunk(pc), Some(from));
        assert!(!state.get_player(1).unwrap().is_warp_on_cooldown());

        state.get_player_mut(2).unwrap().flags.payzone_flag = false;
        pc_buddy_warp(request(), &clients, &mut state).unwrap();
        let packets = replies(&mut rx);
        assert_eq!(packets.iter().map(Packet::id).collect::<Vec<_>>(), [
            P_FE2CL_REP_PC_BUDDY_WARP_SAME_SHARD_SUCC, P_FE2CL_REP_PC_GOTO_SUCC,
        ]);
        assert_eq!(packets[0].read_bytes().len(), 5);
        let player = state.get_player(1).unwrap();
        assert_eq!(player.get_position(), state.get_player(2).unwrap().get_position());
        assert_eq!(player.get_instance_id(), origin);
        assert_eq!(player.get_item(ItemLocation::Inven, 0).unwrap().unwrap().id, 781);
        assert_eq!(player.get_taros(), 1234);
        assert!(player.is_warp_on_cooldown());
        assert_eq!(state.entity_map.get_entity_chunk(pc), Some(player.get_chunk_coords()));
        assert!(pc_buddy_warp(request(), &clients, &mut state).is_err());
    }

    #[test]
    fn overworld_buddy_warp_still_uses_goto() {
        let (mut state, connections, mut rx) = fixture(InstanceID::default());
        let destination = state.get_player(2).unwrap().get_chunk_coords();
        state.entity_map.update(EntityID::Player(2), Some(destination), false);
        pc_buddy_warp(request(), &ClientMap::new(1, &connections), &mut state).unwrap();
        let packets = replies(&mut rx);
        assert_eq!(packets.iter().map(Packet::id).collect::<Vec<_>>(), [
            P_FE2CL_REP_PC_BUDDY_WARP_SAME_SHARD_SUCC, P_FE2CL_REP_PC_GOTO_SUCC, P_FE2CL_PC_NEW,
        ]);
        let pos = packets[1].get::<sP_FE2CL_REP_PC_GOTO_SUCC>().unwrap();
        assert_eq!(Position::new(pos.iX, pos.iY, pos.iZ), state.get_player(2).unwrap().get_position());
        assert_eq!(state.entity_map.get_entity_chunk(EntityID::Player(1)), Some(destination));
        assert_eq!(packets[2].get::<sP_FE2CL_PC_NEW>().unwrap().PCAppearanceData.iID, 2);
    }
}
