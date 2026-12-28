use crate::{
    chunk::InstanceID,
    database::{db_get, DbImpl as _},
    defines::*,
    entity::{BuddyListEntry, Entity, EntityID, Player, PlayerSearchQuery},
    enums::ItemLocation,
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
    let pkt: &sP_CL2FE_REQ_PC_BUDDY_WARP = pkt.get()?;

    let pc_id = client.get_player_id()?;
    let player = state.get_player(pc_id)?;
    let player_uid = player.get_player_uid();
    let player_is_on_skyway = player.get_skyway_ride().is_some();
    let player_payzone_flag = player.get_payzone_flag();
    let player_is_warp_on_cooldown = player.is_warp_on_cooldown();
    let buddy_uid = pkt.iBuddyPCUID;

    let invalid_warp = |msg: String, error_code: i32| -> FFResult<()> {
        let response = sP_FE2CL_REP_PC_BUDDY_WARP_FAIL {
            iBuddyPCUID: buddy_uid,
            iErrorCode: error_code,
        };

        clients
            .get_sender()
            .send_packet(P_FE2CL_REP_PC_BUDDY_WARP_FAIL, &response);

        Err(FFError::build(Severity::Info, msg))
    };

    if !player.is_buddies_with(buddy_uid) {
        return invalid_warp(
            format!(
                "Buddy {} is not buddies with player {}",
                player_uid, buddy_uid
            ),
            BuddyWarpErr::CantWarpToLocation as i32,
        );
    }

    if player_is_on_skyway {
        return invalid_warp(
            format!("Player {} is currently on a skyway ride", player_uid),
            BuddyWarpErr::CantWarpToLocation as i32,
        );
    }

    if player_is_warp_on_cooldown {
        return invalid_warp(
            format!("Player {}'s buddy warp is on cooldown", player_uid),
            BuddyWarpErr::RechargeNotComplete as i32,
        );
    }

    let search = PlayerSearchQuery::ByUID(buddy_uid);
    let res = search.execute(state);
    if res.is_none() {
        let login_server = match clients.get_login_server() {
            Some(ls) => ls,
            None => {
                return Err(FFError::build(
                    Severity::Warning,
                    "No login server connected for cross-shard buddy warp".to_string(),
                ));
            }
        };

        let req_pkt = sP_FE2LS_REQ_BUDDY_WARP {
            iPCPayzoneFlag: player_payzone_flag as i8,
            iFromPCUID: player_uid,
            iBuddyPCUID: buddy_uid,
        };

        login_server.send_packet(P_FE2LS_REQ_BUDDY_WARP, &req_pkt);
        return Ok(());
    }

    let buddy_id = res.unwrap();

    let buddy = state.get_player_mut(buddy_id)?;
    let buddy_is_on_skyway = buddy.get_skyway_ride().is_some();
    let buddy_payzone_flag = buddy.get_payzone_flag();
    let buddy_instance_id = buddy.get_instance_id();
    let buddy_position = buddy.get_position();

    if buddy_is_on_skyway {
        return invalid_warp(
            format!("Buddy {} is currently on a skyway ride", buddy_uid),
            BuddyWarpErr::CantWarpToLocation as i32,
        );
    }

    if player_payzone_flag != buddy_payzone_flag {
        return invalid_warp(
            format!("Buddy {} is in a different payzone state", buddy_uid,),
            BuddyWarpErr::CantWarpToLocation as i32,
        );
    }

    if buddy_instance_id.map_num != ID_OVERWORLD {
        return invalid_warp(
            format!("Buddy {} is not in the overworld instance", buddy_uid,),
            BuddyWarpErr::CantWarpToLocation as i32,
        );
    }

    {
        let player = state.get_player_mut(pc_id).unwrap();
        let leaving_instance = player.get_instance_id().map_num != ID_OVERWORLD;
        player.set_position(buddy_position);
        player.set_instance_id(InstanceID {
            map_num: buddy_instance_id.map_num,
            channel_num: buddy_instance_id.channel_num,
            instance_num: None,
        });
        player.buddy_warp_available_at =
            Some(util::get_timestamp_sec(SystemTime::now()) + BUDDYWARP_INTERVAL);
        let taros = player.get_taros();

        if leaving_instance {
            state.ongoing_races.remove(&pc_id);
        }
        state.entity_map.update(EntityID::Player(pc_id), None, true);

        client.send_packet(
            P_FE2CL_REP_PC_BUDDY_WARP_SAME_SHARD_SUCC,
            &sP_FE2CL_REP_PC_BUDDY_WARP_SAME_SHARD_SUCC::default(),
        );

        // GOTO preserves the client's current map. Exiting an instance needs
        // the portal handshake so LOADING_COMPLETE reattaches the player.
        if leaving_instance {
            let warp = sP_FE2CL_REP_PC_WARP_USE_NPC_SUCC {
                iX: buddy_position.x,
                iY: buddy_position.y,
                iZ: buddy_position.z,
                eIL: ItemLocation::end(),
                iItemSlotNum: unused!(),
                Item: None.into_proto(),
                iCandy: taros as i32,
            };
            client.send_packet(P_FE2CL_REP_PC_WARP_USE_NPC_SUCC, &warp);
        } else {
            let goto = sP_FE2CL_REP_PC_GOTO_SUCC {
                iX: buddy_position.x,
                iY: buddy_position.y,
                iZ: buddy_position.z,
            };
            client.send_packet(P_FE2CL_REP_PC_GOTO_SUCC, &goto);
            // Same-world GOTO has no LOADING_COMPLETE handshake. Restore
            // visibility immediately, even when both buddies remain still.
            let chunk = state.get_player(pc_id)?.get_chunk_coords();
            state.entity_map.update(EntityID::Player(pc_id), Some(chunk), true);
        }

        Ok(())
    }
    .catch_fail(|| {
        let response = sP_FE2CL_REP_PC_BUDDY_WARP_FAIL {
            iBuddyPCUID: buddy_uid,
            iErrorCode: BuddyWarpErr::CantWarpToLocation as i32,
        };

        clients
            .get_sender()
            .send_packet(P_FE2CL_REP_PC_BUDDY_WARP_FAIL, &response);
    })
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
            iGender: entry.style.gender,
            iFaceStyle: entry.style.face_style,
            iHairStyle: entry.style.hair_style,
            iHairColor: entry.style.hair_color,
            iSkinColor: entry.style.skin_color,
            iEyeColor: entry.style.eye_color,
            iHeight: entry.style.height,
            iBody: entry.style.body,
            iClass: unused!(),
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
mod buddy_warp_tests {
    use super::*;
    use crate::{
        chunk::{EntityMap, TickMode},
        enums::{ItemType, RacingMode},
        item::Item,
        net::{ClientMessage, ClientMetadata, ClientType, FFClient},
        racing::RaceState,
        server::shard::pc::pc_loading_complete,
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
        Packet::new(P_CL2FE_REQ_PC_BUDDY_WARP, &sP_CL2FE_REQ_PC_BUDDY_WARP {
            iBuddyPCUID: 22, iSlotNum: 0,
        }).unwrap()
    }

    fn replies(rx: &mut UnboundedReceiver<ClientMessage>) -> Vec<Packet> {
        std::iter::from_fn(|| rx.try_recv().ok()).filter_map(|message| match message {
            ClientMessage::SendPacket(packet) => Some(packet),
            _ => None,
        }).collect()
    }

    #[test]
    fn only_committed_buddy_exit_retires_the_race_and_reloads_the_world() {
        let origin = InstanceID { map_num: 75, instance_num: Some(7), ..Default::default() };
        let (mut state, connections, mut rx) = fixture(origin);
        let clients = ClientMap::new(1, &connections);
        let pc = EntityID::Player(1);
        let from = state.entity_map.get_entity_chunk(pc).unwrap();
        state.ongoing_races.insert(1, RaceState::new(1, 75, RacingMode::Record, 10, None));
        state.get_player_mut(2).unwrap().set_instance_id(origin);
        assert!(pc_buddy_warp(request(), &clients, &mut state).is_err());
        assert_eq!(replies(&mut rx)[0].id(), P_FE2CL_REP_PC_BUDDY_WARP_FAIL);
        assert!(state.ongoing_races.contains_key(&1));
        assert_eq!(state.entity_map.get_entity_chunk(pc), Some(from));
        assert!(!state.get_player(1).unwrap().is_warp_on_cooldown());

        state.get_player_mut(2).unwrap().set_instance_id(InstanceID::default());
        pc_buddy_warp(request(), &clients, &mut state).unwrap();
        let packets = replies(&mut rx);
        assert_eq!(packets.iter().map(Packet::id).collect::<Vec<_>>(), [
            P_FE2CL_REP_PC_BUDDY_WARP_SAME_SHARD_SUCC, P_FE2CL_REP_PC_WARP_USE_NPC_SUCC,
        ]);
        let warp = packets[1].get::<sP_FE2CL_REP_PC_WARP_USE_NPC_SUCC>().unwrap();
        let destination = state.get_player(2).unwrap().get_position();
        assert_eq!(Position::new(warp.iX, warp.iY, warp.iZ), destination);
        assert_eq!({ warp.iCandy }, 1234);
        assert_eq!({ warp.eIL }, 4);
        assert_eq!({ warp.Item.iID }, 0);
        let player = state.get_player(1).unwrap();
        assert_eq!(player.get_position(), destination);
        assert_eq!(player.get_instance_id(), InstanceID::default());
        assert_eq!(player.get_item(ItemLocation::Inven, 0).unwrap().unwrap().id, 781);
        assert!(player.is_warp_on_cooldown());
        assert!(!state.ongoing_races.contains_key(&1));
        assert!(state.entity_map.get_entity_chunk(pc).is_none());

        let loaded = Packet::new(P_CL2FE_REQ_PC_LOADING_COMPLETE,
            &sP_CL2FE_REQ_PC_LOADING_COMPLETE { iPC_ID: 0 }).unwrap();
        pc_loading_complete(loaded, &clients, &mut state).unwrap();
        assert_eq!(state.entity_map.get_entity_chunk(pc), Some(state.get_player(1).unwrap().get_chunk_coords()));
        let packets = replies(&mut rx);
        assert!(packets.iter().any(|p| p.id() == P_FE2CL_REP_PC_LOADING_COMPLETE_SUCC));
        assert!(packets.iter().all(|p| p.id() != P_FE2CL_INSTANCE_MAP_INFO));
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
