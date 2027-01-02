use rand::{rngs::ThreadRng, Rng};
use uuid::Uuid;

use crate::{
    chunk::EntityMap,
    defines::RANGE_GROUP_PARTICIPATE,
    entity::{Combatant, Entity, EntityID, Group, Player, NPC},
    enums::*,
    error::*,
    net::{
        packet::{PacketID::*, *},
        FFClient,
    },
    state::ShardServerState,
    tabledata::tdata_get,
    util,
};

/// Strips characters the client can't render out of player-supplied text.
///
/// Unlike OpenFusion's original filter, which threw away everything outside
/// printable ASCII, this keeps non-ASCII characters so non-Latin scripts work
/// in chat, emails and the MOTD. Only C0 control characters are removed
/// (newlines optionally kept), since those are what actually break the client's
/// text rendering and the monitor line protocol.
pub fn sanitize_text(text: &str, allow_newlines: bool) -> String {
    text.chars()
        .filter(|c| {
            if *c == '\n' {
                return allow_newlines;
            }
            // drop C0 controls and DEL; keep everything else, including
            // multi-byte characters
            !c.is_control()
        })
        .collect()
}

/// Truncates a string so that its UTF-16 encoding fits in `max_units` code
/// units *including* the NUL terminator, without splitting a surrogate pair.
pub fn truncate_utf16(text: &str, max_units: usize) -> String {
    if max_units <= 1 {
        return String::new();
    }
    let budget = max_units - 1;
    let mut units = 0;
    let mut end = 0;
    for (idx, c) in text.char_indices() {
        let len = c.len_utf16();
        if units + len > budget {
            break;
        }
        units += len;
        end = idx + c.len_utf8();
    }
    text[..end].to_string()
}

pub fn broadcast_state(pc_id: i32, player_sbf: i8, state: &mut ShardServerState) {
    let bcast = sP_FE2CL_PC_STATE_CHANGE {
        iPC_ID: pc_id,
        iState: player_sbf,
    };
    state
        .entity_map
        .for_each_around(EntityID::Player(pc_id), |client| {
            client.send_packet(P_FE2CL_PC_STATE_CHANGE, &bcast);
        });
}

pub fn broadcast_monkey(pc_id: i32, ride_type: RideType, state: &mut ShardServerState) {
    let player = state.get_player(pc_id).unwrap();

    // monkey activate packet
    let pkt_monkey = sP_FE2CL_PC_RIDING {
        iPC_ID: pc_id,
        eRT: ride_type as i32,
    };

    // nano stash packets
    let pkt_nano = sP_FE2CL_REP_NANO_ACTIVE_SUCC {
        iActiveNanoSlotNum: -1,
        eCSTB___Add: 0,
    };
    let pkt_nano_bcast = sP_FE2CL_NANO_ACTIVE {
        iPC_ID: pc_id,
        Nano: None.into_proto(),
        iConditionBitFlag: player.get_condition_bit_flag(),
        eCSTB___Add: 0,
    };

    let client = player.get_client().unwrap();
    client.send_packet(P_FE2CL_REP_PC_RIDING_SUCC, &pkt_monkey);
    client.send_packet(P_FE2CL_REP_NANO_ACTIVE_SUCC, &pkt_nano);
    state
        .entity_map
        .for_each_around(EntityID::Player(pc_id), |c| {
            c.send_packet(P_FE2CL_PC_RIDING, &pkt_monkey);
            c.send_packet(P_FE2CL_NANO_ACTIVE, &pkt_nano_bcast);
        });
}

/// Admission is checked by the caller: direct invites and mission triggers
/// have different ranges, but both must publish the same roster.
pub fn add_group_npc(
    state: &mut ShardServerState,
    pc_id: i32,
    target_npc_id: i32,
) -> FFResult<()> {
    let player = state.get_player(pc_id)?;

    let group_id = player.group_id.unwrap_or(Uuid::new_v4());
    let mut group = if player.group_id.is_some() {
        state.groups.get(&group_id).unwrap().clone()
    } else {
        log(Severity::Debug, &format!("Creating group {}", group_id));
        Group::new(EntityID::Player(pc_id))
    };

    let target_npc = state.get_npc(target_npc_id)?;
    if target_npc.group_id.is_some() {
        return Err(FFError::build(
            Severity::Warning,
            format!("NPC {} is already in a group", target_npc_id),
        ));
    }
    group.add_member(EntityID::NPC(target_npc_id))?;

    let (pc_group_data, npc_group_data) = group.get_member_data(state);
    let mut pkt = PacketBuilder::new(P_FE2CL_REP_NPC_GROUP_INVITE_SUCC).with(
        &sP_FE2CL_REP_NPC_GROUP_INVITE_SUCC {
            iPC_ID: pc_id,
            iNPC_ID: target_npc_id,
            iMemberPCCnt: pc_group_data.len() as i32,
            iMemberNPCCnt: npc_group_data.len() as i32,
        },
    );

    for pc_data in &pc_group_data {
        pkt.push(pc_data);
    }
    for npc_data in &npc_group_data {
        pkt.push(npc_data);
    }

    if let Some(pkt) = log_if_failed(pkt.build()) {
        for eid in group.get_member_ids() {
            let entity = state.entity_map.get_entity_raw(*eid).unwrap();
            if let Some(client) = entity.get_client() {
                client.send_payload(pkt.clone());
            }
        }
    }

    state.groups.insert(group_id, group);
    state.get_player_mut(pc_id).unwrap().group_id = Some(group_id);
    state.get_npc_mut(target_npc_id).unwrap().group_id = Some(group_id);
    Ok(())
}

pub fn remove_group_member(
    leaver_id: EntityID,
    group_id: Uuid,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let mut group = state.groups.get(&group_id).unwrap().clone();
    group.remove_member(leaver_id)?;

    if group.should_disband() {
        // we can just tell all players that they've left the group
        // (except the leaver; that is the caller's job)
        let leaver_pkt = sP_FE2CL_PC_GROUP_LEAVE_SUCC::default();
        for eid in group.get_member_ids() {
            let entity = state.entity_map.get_entity_raw(*eid).unwrap();
            if let Some(client) = entity.get_client() {
                client.send_packet(P_FE2CL_PC_GROUP_LEAVE_SUCC, &leaver_pkt);
            }
            match eid {
                EntityID::Player(pc_id) => {
                    state.get_player_mut(*pc_id).unwrap().group_id = None;
                }
                EntityID::NPC(npc_id) => {
                    state.get_npc_mut(*npc_id).unwrap().group_id = None;
                }
                _ => unreachable!(),
            }
        }

        log(Severity::Debug, &format!("Disbanded group {}", group_id));
        state.groups.remove(&group_id);
        return Ok(());
    }

    // notify clients of the group member removal
    let (pc_group_data, npc_group_data) = group.get_member_data(state);
    match leaver_id {
        EntityID::Player(leaver_pc_id) => {
            let mut update_pkt =
                PacketBuilder::new(P_FE2CL_PC_GROUP_LEAVE).with(&sP_FE2CL_PC_GROUP_LEAVE {
                    iID_LeaveMember: leaver_pc_id,
                    iMemberPCCnt: pc_group_data.len() as i32,
                    iMemberNPCCnt: npc_group_data.len() as i32,
                });

            for pc_data in &pc_group_data {
                update_pkt.push(pc_data);
            }
            for npc_data in &npc_group_data {
                update_pkt.push(npc_data);
            }

            if let Some(update_pkt) = log_if_failed(update_pkt.build()) {
                for eid in group.get_member_ids() {
                    let entity = state.entity_map.get_entity_raw(*eid).unwrap();
                    if let Some(client) = entity.get_client() {
                        client.send_payload(update_pkt.clone());
                    }
                }
            }
        }
        EntityID::NPC(leaver_npc_id) => {
            let mut update_pkt = PacketBuilder::new(P_FE2CL_REP_NPC_GROUP_KICK_SUCC).with(
                &sP_FE2CL_REP_NPC_GROUP_KICK_SUCC {
                    iPC_ID: unused!(),
                    iNPC_ID: leaver_npc_id,
                    iMemberPCCnt: pc_group_data.len() as i32,
                    iMemberNPCCnt: npc_group_data.len() as i32,
                },
            );

            for pc_data in &pc_group_data {
                update_pkt.push(pc_data);
            }
            for npc_data in &npc_group_data {
                update_pkt.push(npc_data);
            }

            if let Some(update_pkt) = log_if_failed(update_pkt.build()) {
                for eid in group.get_member_ids() {
                    let entity = state.entity_map.get_entity_raw(*eid).unwrap();
                    if let Some(client) = entity.get_client() {
                        client.send_payload(update_pkt.clone());
                    }
                }
            }
        }
        _ => unreachable!(),
    }

    // save group state
    state.groups.insert(group_id, group);
    Ok(())
}

/// Puts a dynamically created NPC into the world. Temp NPCs get cleaned up
/// when they despawn rather than respawning on a timer, which is what both the
/// GM summon commands and scripted boss stages want.
pub fn spawn_temp_npc(entity_map: &mut EntityMap, mut npc: NPC) {
    npc.summoned = true;
    let (ai, tick_mode) = crate::ai::make_for_npc(&npc, true);
    npc.ai = ai;
    let chunk_coords = npc.get_chunk_coords();
    let eid = entity_map.track(Box::new(npc), tick_mode);
    entity_map.update(eid, Some(chunk_coords), true);
}

pub fn send_system_message(client: &FFClient, msg: &str) -> FFResult<()> {
    let resp = sP_FE2CL_PC_MOTD_LOGIN {
        iType: unused!(),
        szSystemMsg: util::encode_utf16(msg)?,
    };
    client.send_packet(P_FE2CL_PC_MOTD_LOGIN, &resp);
    Ok(())
}

fn give_defeat_rewards(player: &mut Player, defeated_type: i32, radar: bool, rng: &mut ThreadRng) {
    let active_task_id = player.mission_journal.get_active_task_id().unwrap_or(0);
    let client = player.get_client().unwrap();
    let mut item_rewards = Vec::new();
    let (enemy_in_tasks, count_updated) = player.mission_journal.mark_enemy_defeated(defeated_type);

    // if this kill reduced the remaining enemy count in any tasks, notify the client
    if count_updated {
        let kill_pkt = sP_FE2CL_REP_PC_KILL_QUEST_NPCs_SUCC {
            iNPCID: defeated_type,
        };
        client.send_packet(P_FE2CL_REP_PC_KILL_QUEST_NPCs_SUCC, &kill_pkt);
    }

    // go through each task that has this enemy as a target and drop quest items
    for task_id in &enemy_in_tasks {
        let task_def = tdata_get().get_task_definition(*task_id).unwrap();
        let mut chosen_qitem = None;
        for qitem in &task_def.dropped_qitems {
            let qitem_id = *qitem.0;
            let max_qitem_count = *task_def.obj_qitems.get(&qitem_id).unwrap_or(&0);
            let qitem_count = player.get_quest_item_count(qitem_id);
            if qitem_count < max_qitem_count {
                match qitem_count {
                    0 => {
                        if player.get_free_slots(ItemLocation::QInven) > 0 {
                            chosen_qitem = Some(qitem);
                            break;
                        }
                    }
                    _ => {
                        chosen_qitem = Some(qitem);
                        break;
                    }
                }
            }
        }

        if let Some((&qitem_id, &drop_chance)) = chosen_qitem {
            let roll: f32 = rng.gen();
            log(
                Severity::Debug,
                &format!(
                    "Rolled {} against {} ({:?}) for qitem {}",
                    roll,
                    drop_chance,
                    roll < drop_chance,
                    qitem_id
                ),
            );
            if roll < drop_chance {
                let new_qitem_count = player.get_quest_item_count(qitem_id) + 1;
                let qitem_slot = player
                    .set_quest_item_count(qitem_id, new_qitem_count)
                    .unwrap();
                let qitem_drop = sItemReward {
                    sItem: sItemBase {
                        iType: ItemType::Quest as i16,
                        iID: qitem_id,
                        iOpt: new_qitem_count as i32,
                        iTimeLimit: unused!(),
                    },
                    eIL: ItemLocation::QInven as i32,
                    iSlotNum: qitem_slot as i32,
                };
                if active_task_id == *task_id {
                    // active task rewards should show up first
                    item_rewards.insert(0, qitem_drop);
                } else {
                    item_rewards.push(qitem_drop);
                }

                // fresh drop so a repair won't be needed.
                // to prevent one from happening, we signal that it's already done
                player.mission_journal.repair_task(*task_id).unwrap();
            }
        }
    }

    let mut gained_taros = 0;
    let mut gained_fm = 0;
    let mut gained_potions = 0;
    let mut gained_boosts = 0;
    let tables = tdata_get();
    let reward = if radar {
        tables.get_radar_reward(defeated_type, player.get_free_slots(ItemLocation::Inven) > 0)
    } else {
        tables.get_mob_reward(defeated_type).map(|reward| (reward, false))
    };
    match reward
        .and_then(|(mut reward, guaranteed_crate)| {
            if !guaranteed_crate {
                let category = crate::tabledata_contracts::economy::LootCategory::Mob;
                if let Some(mut items) = tables.economy_loot(category, defeated_type, player)? {
                    if radar {
                        items.retain(|item| item.ty != ItemType::Chest);
                    }
                    reward.items = items;
                }
            }
            Ok(reward)
        })
        .map(|r| r.with_rates(&player.effective_reward_data()))
    {
        Ok(reward) => {
            gained_taros = reward.taros;
            gained_fm = reward.fusion_matter;
            gained_potions = reward.nano_potions;
            gained_boosts = reward.weapon_boosts;
            for item in reward.items {
                if let Ok(slot) = player.find_free_slot(ItemLocation::Inven) {
                    player
                        .set_item(ItemLocation::Inven, slot, Some(item))
                        .unwrap();
                    let item_reward = sItemReward {
                        sItem: Some(item).into_proto(),
                        eIL: ItemLocation::Inven as i32,
                        iSlotNum: slot as i32,
                    };
                    item_rewards.push(item_reward);
                }
            }
        }
        Err(e) => log_error(e),
    }

    let mut reward_pkt =
        PacketBuilder::new(P_FE2CL_REP_REWARD_ITEM).with(&sP_FE2CL_REP_REWARD_ITEM {
            m_iCandy: player.set_taros(player.get_taros() + gained_taros) as i32,
            m_iFusionMatter: player.set_fusion_matter(player.get_fusion_matter() + gained_fm)
                as i32,
            m_iBatteryN: player.set_nano_potions(player.get_nano_potions() + gained_potions) as i32,
            m_iBatteryW: player.set_weapon_boosts(player.get_weapon_boosts() + gained_boosts)
                as i32,
            iItemCnt: item_rewards.len() as i8,
            iFatigue: 100,
            iFatigue_Level: 1,
            iNPC_TypeID: defeated_type,
            iTaskID: active_task_id,
        });

    for item in &item_rewards {
        reward_pkt.push(item);
    }

    if let Some(reward_pkt) = log_if_failed(reward_pkt.build()) {
        let client = player.get_client().unwrap();
        client.send_payload(reward_pkt);
    }
}

pub fn on_mob_defeated(
    npc_id: i32,
    defeater_id: EntityID,
    state: &mut ShardServerState,
    rng: &mut ThreadRng,
) -> FFResult<()> {
    let defeated_type = state.get_npc(npc_id).unwrap().ty;
    if let EntityID::Player(pc_id) = defeater_id {
        let radar = Player::claim_radar_reward(state, pc_id, npc_id);
        let player = state.get_player_mut(pc_id)?;
        give_defeat_rewards(player, defeated_type, radar, rng);
        crate::server::shard::editor::achievements::record(state, pc_id, defeated_type, true);
    }

    let defeater = state.get_combatant(defeater_id)?;
    if let Some(group_id) = defeater.get_group_id() {
        let position = defeater.get_position();
        let group = state.groups.get(&group_id).unwrap().clone();
        for eid in group.get_member_ids() {
            if let EntityID::Player(member_pc_id) = *eid {
                if defeater_id == *eid {
                    // already rewarded
                    continue;
                }
                let player = state.get_player(member_pc_id).unwrap();
                if player.get_position().distance_to(&position) < RANGE_GROUP_PARTICIPATE {
                    let radar = Player::claim_radar_reward(state, member_pc_id, npc_id);
                    let player = state.get_player_mut(member_pc_id)?;
                    give_defeat_rewards(player, defeated_type, radar, rng);
                    crate::server::shard::editor::achievements::record(state, member_pc_id, defeated_type, true);
                }
            }
        }
    }
    Ok(())
}
