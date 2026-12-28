use std::time::{Duration, SystemTime};

use crate::{
    database::{db_get, DbImpl as _},
    defines::*,
    entity::{Entity, Player},
    enums::{ItemLocation, ItemType, RacingMode, RewardCategory, RewardType},
    error::*,
    item::Item,
    net::{
        packet::{PacketID::*, *},
        ClientMap, FFClient,
    },
    racing::{RaceResult, RaceState},
    state::ShardServerState,
    tabledata::tdata_get,
    util,
};

const ERROR_CODE_RACE_GENERIC: i32 = 1;
// GameplayRace starts its clock on the start acknowledgement. The finish
// packet has no client timestamp, so allow its pending request window.
const RACE_NETWORK_GRACE: Duration = Duration::from_secs(12);

/// Resolves the Infected Zone a race agent NPC belongs to.
/// Returns `(ep_id, map_num)`.
fn get_ep_for_npc(
    npc_id: i32,
    category: u32,
    pc_id: i32,
    state: &ShardServerState,
) -> FFResult<(i32, u32)> {
    let npc = state.get_npc(npc_id)?;
    if npc.instance_id != state.get_player(pc_id)?.instance_id
        || tdata_get().get_npc_stats(npc.ty)?.service_category != category as i32
    {
        return Err(FFError::build(
            Severity::Warning,
            format!("Invalid race agent {npc_id} for player {pc_id}, service {category}"),
        ));
    }
    let map_num = npc.instance_id.map_num;
    let map_data = tdata_get().get_map_data(map_num)?;
    let ep_id = map_data.ep_id.ok_or_else(|| {
        FFError::build(
            Severity::Warning,
            format!("Map {} is not an Infected Zone", map_num),
        )
    })?;
    Ok((ep_id as i32, map_num))
}

pub fn race_start(pkt: Packet, clients: &ClientMap, state: &mut ShardServerState) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_EP_RACE_START = pkt.get()?;
    let start_npc_id = pkt.iStartEcomID;
    let mode = pkt.iEPRaceMode;
    let ticket_slot = pkt.iEPTicketItemSlotNum;
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;

    (|| {
        let mode: RacingMode = mode.try_into()?;
        let (ep_id, map_num) =
            get_ep_for_npc(start_npc_id, CN_EP_SECOM_NPC_TYPE_NUM, pc_id, state)?;
        let race_data = tdata_get().get_race_data(ep_id)?;

        // The ticket slot is advisory; the client keeps the ticket. We record
        // it so a future implementation can consume it without a protocol change.
        let ticket_slot = if (0..SIZEOF_INVEN_SLOT as i32).contains(&ticket_slot) {
            Some(ticket_slot as usize)
        } else {
            None
        };

        let time_limit = race_data.get_time_limit();
        state.ongoing_races.insert(
            pc_id,
            RaceState::new(ep_id, map_num, mode, start_npc_id, ticket_slot),
        );

        let resp = sP_FE2CL_REP_EP_RACE_START_SUCC {
            iStartTick: unused!(), // the client ignores this and starts its own clock
            iLimitTime: time_limit.as_secs() as i32,
        };
        client.send_packet(P_FE2CL_REP_EP_RACE_START_SUCC, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_EP_RACE_START_FAIL {
            iErrorCode: ERROR_CODE_RACE_GENERIC,
        };
        client.send_packet(P_FE2CL_REP_EP_RACE_START_FAIL, &resp);
    })
}

pub fn race_get_ring(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_EP_GET_RING = pkt.get()?;
    let ring_id = pkt.iRingLID;
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;

    (|| {
        let race = state.ongoing_races.get_mut(&pc_id).ok_or_else(|| {
            FFError::build(
                Severity::Warning,
                format!("Player {} isn't in a race", pc_id),
            )
        })?;
        // Ring identifiers are client-local. Limit the number of distinct
        // pickups, not the IDs themselves.
        if race.get_num_rings() >= tdata_get().get_race_data(race.ep_id)?.total_pods as usize {
            return Err(FFError::build(
                Severity::Warning,
                format!("All rings in EP {} already collected", race.ep_id),
            ));
        }
        let num_rings = race.collect_ring(ring_id)?;

        let resp = sP_FE2CL_REP_EP_GET_RING_SUCC {
            iRingLID: ring_id,
            iRingCount_Get: num_rings as i32,
        };
        client.send_packet(P_FE2CL_REP_EP_GET_RING_SUCC, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_EP_GET_RING_FAIL {
            iErrorCode: ERROR_CODE_RACE_GENERIC,
        };
        client.send_packet(P_FE2CL_REP_EP_GET_RING_FAIL, &resp);
    })
}

pub fn race_cancel(pkt: Packet, clients: &ClientMap, state: &mut ShardServerState) -> FFResult<()> {
    let _pkt: &sP_CL2FE_REQ_EP_RACE_CANCEL = pkt.get()?;
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;

    (|| {
        if state.ongoing_races.remove(&pc_id).is_none() {
            return Err(FFError::build(
                Severity::Warning,
                format!("Player {} isn't in a race", pc_id),
            ));
        }

        let resp = sP_FE2CL_REP_EP_RACE_CANCEL_SUCC { iTemp: unused!() };
        client.send_packet(P_FE2CL_REP_EP_RACE_CANCEL_SUCC, &resp);

        // This packet doubles as "I ran out of time". In that case the client
        // has already frozen the player waiting for the server to move them,
        // so we always relocate to avoid a softlock.
        let player = state.get_player_mut(pc_id)?;
        let pos = player.get_position();
        let map_num = player.instance_id.map_num;
        let respawn_pos = tdata_get()
            .get_nearest_respawn_point(pos, map_num)
            .unwrap_or(pos);
        player.set_position(respawn_pos);
        let entity_id = player.get_id();
        let chunk = player.get_chunk_coords();
        state.entity_map.update(entity_id, Some(chunk), true);

        let goto_pkt = sP_FE2CL_REP_PC_GOTO_SUCC {
            iX: respawn_pos.x,
            iY: respawn_pos.y,
            iZ: respawn_pos.z,
        };
        client.send_packet(P_FE2CL_REP_PC_GOTO_SUCC, &goto_pkt);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_EP_RACE_CANCEL_FAIL {
            iErrorCode: ERROR_CODE_RACE_GENERIC,
        };
        client.send_packet(P_FE2CL_REP_EP_RACE_CANCEL_FAIL, &resp);
    })
}

fn grant_rank_crate(
    player: &mut Player,
    client: &FFClient,
    crate_id: Option<i16>,
) -> FFResult<sItemReward> {
    let Some(crate_id) = crate_id else {
        return Ok(sItemReward::default());
    };
    let item = Item::new(ItemType::Chest, crate_id);
    let (location, slot) = match player.find_free_slot(ItemLocation::Inven) {
        Ok(slot) => {
            player.set_item(ItemLocation::Inven, slot, Some(item))?;
            (ItemLocation::Inven as i32, slot as i32)
        }
        Err(error) => {
            log_error(error);
            // The 0104 result view needs the item for its icon, but eIL__End
            // suppresses the inventory update. The warning precedes the result.
            client.send_packet(
                P_FE2CL_PC_INVEN_FULL_MSG,
                &sP_FE2CL_PC_INVEN_FULL_MSG::default(),
            );
            (ItemLocation::end(), -1)
        }
    };
    Ok(sItemReward {
        sItem: Some(item).into_proto(),
        eIL: location,
        iSlotNum: slot,
    })
}

fn take_finished_race(
    state: &mut ShardServerState,
    pc_id: i32,
    end_npc_id: i32,
    received_at: SystemTime,
) -> FFResult<(RaceState, Duration)> {
    // The client closes the run on either finish response. Retire exactly
    // this run before any database await, even if its finish is rejected.
    let race = state.ongoing_races.remove(&pc_id).ok_or_else(|| {
        FFError::build(Severity::Warning, format!("Player {pc_id} isn't in a race"))
    })?;
    let (ep_id, map_num) = get_ep_for_npc(end_npc_id, CN_EP_EECOM_NPC_TYPE_NUM, pc_id, state)?;
    if race.ep_id != ep_id || race.map_num != map_num {
        return Err(FFError::build(
            Severity::Warning,
            format!(
                "Player {pc_id} started in EP {} but finished in EP {ep_id}",
                race.ep_id
            ),
        ));
    }
    let elapsed = received_at
        .duration_since(race.start_time)
        .unwrap_or_default();
    if elapsed > tdata_get().get_race_data(ep_id)?.get_time_limit() + RACE_NETWORK_GRACE {
        return Err(FFError::build(
            Severity::Warning,
            format!("Player {pc_id} ran out of time in EP {ep_id}"),
        ));
    }
    Ok((race, elapsed))
}

pub async fn race_end(
    pkt: Packet,
    clients: &ClientMap<'_>,
    shard: &tokio::sync::Mutex<ShardServerState>,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_EP_RACE_END = pkt.get()?;
    let end_npc_id = pkt.iEndEcomID;
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let received_at = SystemTime::now();

    let result = (async {
        let mut state = shard.lock().await;
        let (race, elapsed) = take_finished_race(&mut state, pc_id, end_npc_id, received_at)?;
        let ep_id = race.ep_id;
        let race_data = tdata_get().get_race_data(ep_id)?;
        let num_rings = race.get_num_rings();
        let mode = race.mode;

        let cap_score = config_score_capped();
        let (score, base_fm) = race_data.score_run(num_rings, elapsed, cap_score);
        let rank = race_data.get_rank(score);

        let this_result = RaceResult {
            ep_id,
            pc_uid: state.get_player(pc_id)?.get_uid(),
            score,
            num_pods: num_rings as i32,
            time_s: elapsed.as_secs() as i32,
            timestamp: util::get_timestamp_sec(SystemTime::now()),
        };

        drop(state);

        // Practice runs don't go on the leaderboard, matching the client's
        // own labeling of the two modes.
        let db = db_get();
        if mode == RacingMode::Record {
            db.save_race_result(&this_result).await?;
        }

        let owner = this_result.pc_uid;
        let best = db
            .load_best_race_result(ep_id, this_result.pc_uid)
            .await?
            .unwrap_or(this_result);
        let best_rank = race_data.get_rank(best.score);

        // fusion matter reward, scaled by the racing reward rate
        let mut state = shard.lock().await;
        let player = state.get_player_mut(pc_id)?;
        if player.get_uid() != owner {
            return Err(FFError::build(
                Severity::Warning,
                "Race participant changed".into(),
            ));
        }
        let fm_rate = player
            .effective_reward_data()
            .get_reward_rate(RewardType::FusionMatter, RewardCategory::Racing as usize)
            .unwrap_or(1.0);
        let fm_reward = (base_fm as f32 * fm_rate) as u32;
        let fusion_matter = player.set_fusion_matter(player.get_fusion_matter() + fm_reward);

        let reward_item = if let Some(items) =
            tdata_get().economy_race_loot(ep_id, rank.saturating_sub(1) as u8, player)?
        {
            log_if_failed(crate::economy::give_items(player, &items));
            sItemReward::default()
        } else {
            grant_rank_crate(player, client, race_data.get_reward_crate_id(rank))?
        };

        let resp = sP_FE2CL_REP_EP_RACE_END_SUCC {
            iEPRaceMode: mode as i32,
            iEPRaceTime: this_result.time_s,
            iEPRingCnt: this_result.num_pods,
            iEPScore: this_result.score,
            iEPRank: rank as i32,
            iEPRewardFM: fm_reward as i32,
            iEPTopScore: best.score,
            iEPTopRank: best_rank as i32,
            iEPTopTime: best.time_s,
            iEPTopRingCount: best.num_pods,
            iFusionMatter: fusion_matter as i32,
            RewardItem: reward_item,
            iFatigue: 50,
            iFatigue_Level: 1,
        };
        client.send_packet(P_FE2CL_REP_EP_RACE_END_SUCC, &resp);
        Ok(())
    })
    .await;

    result.catch_fail(|| {
        let resp = sP_FE2CL_REP_EP_RACE_END_FAIL {
            iErrorCode: ERROR_CODE_RACE_GENERIC,
        };
        client.send_packet(P_FE2CL_REP_EP_RACE_END_FAIL, &resp);
    })
}

fn config_score_capped() -> bool {
    crate::config::config_get().shard.iz_race_score_capped.get()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chunk::TickMode,
        net::{ClientMessage, ClientMetadata, ClientType},
        tabledata::tdata_init,
    };
    use std::collections::{HashMap, HashSet};

    #[test]
    fn race_agents_and_ring_limits_match_every_infected_zone() {
        const POTIONS_VENDOR: i32 = 1767;
        let tables = tdata_init().unwrap();
        let mut state = ShardServerState::default();
        let mut agents = HashMap::new();
        let station_category = tables
            .get_npc_stats(TYPE_NANO_MACHINE)
            .unwrap()
            .service_category;
        for id in state.entity_map.get_npc_ids() {
            let npc = state.get_npc(id).unwrap();
            if npc.instance_id.channel_num != 1 {
                continue;
            }
            let category = tables.get_npc_stats(npc.ty).unwrap().service_category;
            if (category == station_category || npc.ty == POTIONS_VENDOR)
                && npc.instance_id.map_num != ID_OVERWORLD
            {
                let map = tables.get_map_data(npc.instance_id.map_num).unwrap();
                assert!(
                    map.ep_id.is_none(),
                    "Service NPC {id} of type {} in infected zone {}",
                    npc.ty,
                    npc.instance_id.map_num
                );
            }
            let index = match category as u32 {
                CN_EP_SECOM_NPC_TYPE_NUM => 0,
                CN_EP_EECOM_NPC_TYPE_NUM => 1,
                _ => continue,
            };
            assert!(!npc.hidden && npc.interactable);
            let pair = agents.entry(npc.instance_id).or_insert([None; 2]);
            assert!(
                pair[index].replace(id).is_none(),
                "Duplicate race agent {id}"
            );
        }

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let client = FFClient::new(
            tx,
            ClientMetadata::new(
                "127.0.0.1:0".parse().unwrap(),
                Some(ClientType::GameClient {
                    account_id: 1,
                    serial_key: 1,
                    pc_id: Some(1),
                }),
            ),
        );
        let mut player = Player::new(1, 0);
        player.set_player_id(1);
        player.perms = CN_ACCOUNT_LEVEL__USER as i16;
        player.set_client(client.clone());
        state.entity_map.track(Box::new(player), TickMode::Always);
        let connections = HashMap::from([(1, client)]);
        let clients = ClientMap::new(1, &connections);
        // A type reply gates the client's cached waypoints, while the following
        // snapshot replaces them with exact placements for the current instance.
        let overworld = state.get_player(1).unwrap().instance_id;
        for instance in std::iter::once(overworld)
            .chain(agents.keys().copied())
            .chain([overworld])
        {
            let player = state.get_player_mut(1).unwrap();
            player.set_instance_id(instance);
            player.last_npc_type_sync = None;
            let request = Packet::new(
                P_CL2FE_REQ_PRESENT_NPC_TYPES,
                &sP_CL2FE_REQ_PRESENT_NPC_TYPES::default(),
            )
            .unwrap();
            super::super::npc::present_npc_types(request, &clients, &mut state).unwrap();
            let mut types = HashSet::new();
            let (mut stations, mut vendors, mut complete) = (0, 0, false);
            while let Ok(ClientMessage::SendPacket(reply)) = rx.try_recv() {
                match reply.id() {
                    P_FE2CL_REP_PRESENT_NPC_TYPES => {
                        let data =
                            &reply.read_bytes()[4 + size_of::<sP_FE2CL_REP_PRESENT_NPC_TYPES>()..];
                        types.extend(
                            data.chunks_exact(4)
                                .map(|ty| i32::from_le_bytes(ty.try_into().unwrap())),
                        );
                    }
                    P_FE2CL_NPC_MAP_SNAPSHOT => {
                        let mut reader = PacketReader::new(&reply);
                        let header = reader.get_struct::<NpcMapSnapshotHeader>().unwrap();
                        for _ in 0..header.count {
                            let entry = reader.get_struct::<NpcMapSnapshotEntry>().unwrap();
                            stations += usize::from(entry.npc_type == TYPE_NANO_MACHINE);
                            vendors += usize::from(entry.npc_type == POTIONS_VENDOR);
                        }
                        complete = header.flags & 2 != 0;
                    }
                    _ => {}
                }
            }
            assert!(complete, "Missing map snapshot for {instance}");
            for ty in [TYPE_NANO_MACHINE, POTIONS_VENDOR] {
                assert_eq!(
                    types.contains(&ty),
                    instance == overworld,
                    "NPC type {ty} for {instance}"
                );
            }
            assert_eq!(
                vendors,
                usize::from(instance == overworld),
                "Vendor markers for {instance}"
            );
            assert_eq!(
                stations,
                if instance == overworld { 21 } else { 0 },
                "Station markers for {instance}"
            );
        }
        let start = |id, state: &mut ShardServerState| {
            let packet = Packet::new(
                P_CL2FE_REQ_EP_RACE_START,
                &sP_CL2FE_REQ_EP_RACE_START {
                    iStartEcomID: id,
                    iEPRaceMode: RacingMode::Record as i32,
                    iEPTicketItemSlotNum: 0,
                },
            )
            .unwrap();
            race_start(packet, &clients, state)
        };
        let collect = |id, state: &mut ShardServerState| {
            let packet = Packet::new(
                P_CL2FE_REQ_EP_GET_RING,
                &sP_CL2FE_REQ_EP_GET_RING { iRingLID: id },
            )
            .unwrap();
            race_get_ring(packet, &clients, state)
        };

        let mut zones = HashSet::new();
        for (instance, [start_id, end_id]) in agents {
            let (start_id, end_id) = (start_id.unwrap(), end_id.unwrap());
            let ep = tables
                .get_map_data(instance.map_num)
                .unwrap()
                .ep_id
                .unwrap() as i32;
            assert!(zones.insert(ep));
            let data = tables.get_race_data(ep).unwrap();
            assert!(start(start_id, &mut state).is_err());
            state.get_player_mut(1).unwrap().instance_id = instance;
            assert!(start(end_id, &mut state).is_err());
            start(start_id, &mut state).unwrap();
            assert!(take_finished_race(&mut state, 1, start_id, SystemTime::now()).is_err());
            assert!(state.ongoing_races.is_empty());

            start(start_id, &mut state).unwrap();
            let limit = state.ongoing_races[&1].start_time + data.get_time_limit();
            collect(1, &mut state).unwrap();
            assert!(collect(1, &mut state).is_err());
            for id in 2..=data.total_pods {
                collect(id, &mut state).unwrap();
            }
            assert!(collect(data.total_pods + 1, &mut state).is_err());
            let finish = limit + Duration::from_millis(250);
            let (run, elapsed) = take_finished_race(&mut state, 1, end_id, finish).unwrap();
            assert_eq!(run.ep_id, ep);
            assert_eq!(run.get_num_rings(), data.total_pods as usize);
            assert_eq!(elapsed.as_secs(), data.get_time_limit().as_secs());
            assert!(take_finished_race(&mut state, 1, end_id, finish).is_err());

            start(start_id, &mut state).unwrap();
            let expired = state.ongoing_races[&1].start_time
                + data.get_time_limit()
                + RACE_NETWORK_GRACE
                + Duration::from_secs(1);
            assert!(take_finished_race(&mut state, 1, end_id, expired).is_err());
            assert!(state.ongoing_races.is_empty());
        }
        assert_eq!(zones, (1..=33).filter(|id| *id != 6).collect());
    }

    #[test]
    fn race_rank_crate_distinguishes_last_slot_no_reward_and_full_inventory() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let client = FFClient::new(
            tx,
            ClientMetadata::new("127.0.0.1:0".parse().unwrap(), None),
        );
        let mut player = Player::default();
        player.set_player_id(1);
        let last = SIZEOF_INVEN_SLOT as usize - 1;
        let filler = Item::new(ItemType::General, 1);
        for slot in 0..last {
            player
                .set_item(ItemLocation::Inven, slot, Some(filler))
                .unwrap();
        }

        let granted = grant_rank_crate(&mut player, &client, Some(1035)).unwrap();
        assert_eq!(
            (granted.sItem.iID, granted.eIL, granted.iSlotNum),
            (1035, 1, last as i32)
        );
        let empty = grant_rank_crate(&mut player, &client, None).unwrap();
        assert_eq!({ empty.sItem.iID }, 0);
        assert!(rx.try_recv().is_err());

        let missed = grant_rank_crate(&mut player, &client, Some(1034)).unwrap();
        assert_eq!(
            (missed.sItem.iID, missed.eIL, missed.iSlotNum),
            (1034, 4, -1)
        );
        let ClientMessage::SendPacket(warning) = rx.try_recv().unwrap() else {
            panic!("Expected a full inventory warning");
        };
        assert_eq!(warning.id(), P_FE2CL_PC_INVEN_FULL_MSG);
        assert_eq!(warning.read_bytes().len(), 4 + 8);
        assert!(rx.try_recv().is_err());
        for slot in 0..=last {
            let expected = if slot == last {
                Item::new(ItemType::Chest, 1035)
            } else {
                filler
            };
            assert_eq!(
                *player.get_item(ItemLocation::Inven, slot).unwrap(),
                Some(expected)
            );
        }
    }
}
