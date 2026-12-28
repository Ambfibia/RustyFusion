use crate::{
    defines::{RANGE_INTERACT, RANGE_TRIGGER},
    entity::{Combatant, Entity, EntityID},
    enums::{ItemLocation, ItemType, MissionType, TaskType},
    error::*,
    mission::Task,
    net::{
        packet::{PacketID::*, *},
        ClientMap, FFClient,
    },
    state::ShardServerState,
    tabledata::tdata_get,
};

pub fn task_start(pkt: Packet, client: &FFClient, state: &mut ShardServerState) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_TASK_START = pkt.get()?;
    start_requested_task(pkt,client,state,false)
}
pub(super) fn start_requested_task(pkt:&sP_CL2FE_REQ_PC_TASK_START,client:&FFClient,state:&mut ShardServerState,administrative:bool)->FFResult<()> {
    start_requested_task_with_reply(pkt,client,state,administrative,true)
}
fn start_requested_task_with_reply(pkt:&sP_CL2FE_REQ_PC_TASK_START,client:&FFClient,state:&mut ShardServerState,administrative:bool,reply:bool)->FFResult<()> {
    let mut inventory_full=false;
    (|| {
        let pc_id = client.get_player_id()?;
        let player = state.get_player(pc_id)?;
        let task_def = tdata_get().get_task_definition(pkt.iTaskNum)?;

        // check if already started
        if player
            .mission_journal
            .get_current_tasks()
            .iter()
            .any(|t| t.get_task_id() == pkt.iTaskNum && !t.completed && !t.failed)
        {
            // benign client bug; ignore
            return Ok(());
        }

        if !administrative {
        // check giver NPC type + proximity
        if let Some(giver_npc_type) = task_def.prereq_npc_type {
            let req_npc_id = pkt.iNPC_ID;
            let req_npc = state.get_npc(req_npc_id)?;
            if !req_npc.interactable||!req_npc.visible_to(player) {return Err(FFError::build(Severity::Warning,"NPC interaction is disabled or hidden".into()));}
            if req_npc.ty != giver_npc_type && !(task_def.task_type==TaskType::SelfCompleting&&!reply&&task_def.stage.completion(req_npc.ty).is_some()) {
                return Err(FFError::build(
                    Severity::Warning,
                    format!(
                        "Tried to start task {} from NPC type {}, should be {}",
                        pkt.iTaskNum, req_npc.ty, giver_npc_type
                    ),
                ));
            }
            state.entity_map.validate_proximity(
                &[EntityID::Player(pc_id), EntityID::NPC(req_npc_id)],
                RANGE_INTERACT,
            )?;
        }

        // check min level
        if let Some(min_level) = task_def.prereq_level {
            let player_level = player.get_level();
            if player_level < min_level {
                return Err(FFError::build(
                    Severity::Warning,
                    format!(
                        "Tried to start task {} with level {} < {}",
                        pkt.iTaskNum, player_level, min_level
                    ),
                ));
            }
        }

        // check guide
        if let Some(guide) = task_def.prereq_guide {
            if player.get_guide() != guide {
                return Err(FFError::build(
                    Severity::Warning,
                    format!(
                        "Tried to start task {} with guide {:?} != {:?}",
                        pkt.iTaskNum,
                        player.get_guide(),
                        guide
                    ),
                ));
            }
        }

        // check nanos
        for nano_id in &task_def.prereq_nano_ids {
            if player.get_nano(*nano_id).is_none() {
                return Err(FFError::build(
                    Severity::Warning,
                    format!(
                        "Tried to start task {} without nano {}",
                        pkt.iTaskNum, nano_id
                    ),
                ));
            }
        }

        // check if already completed
        if player
            .mission_journal
            .is_mission_completed(task_def.mission_id)
            .unwrap()
        {
            return Err(FFError::build(
                Severity::Warning,
                format!(
                    "Tried to start task for already completed mission {}",
                    task_def.mission_id
                ),
            ));
        }

        // check prereq missions
        for prereq_mission_id in &task_def.prereq_completed_mission_ids {
            if !player
                .mission_journal
                .is_mission_completed(*prereq_mission_id)?
            {
                return Err(FFError::build(
                    Severity::Warning,
                    format!(
                        "Tried to start task {} without completing prereq mission {}",
                        pkt.iTaskNum, prereq_mission_id
                    ),
                ));
            }
        }

        // check map number
        if let Some(map_num) = task_def.prereq_map_num {
            if player.get_mapnum() != map_num {
                return Err(FFError::build(
                    Severity::Warning,
                    format!(
                        "Tried to start task {} in mapnum {} != {}",
                        pkt.iTaskNum,
                        player.get_mapnum(),
                        map_num
                    ),
                ));
            }
        }

        // check previous task for completion or failure
        if !player
            .mission_journal
            .check_completed_previous_task(task_def)
            && !player.mission_journal.check_failed_previous_task(task_def)
        {
            return Err(FFError::build(
                Severity::Warning,
                format!(
                    "Tried to start task {} without completing previous task",
                    pkt.iTaskNum
                ),
            ));
        }

        }
        // check escort npc
        if let Some(escort_npc_type) = task_def.obj_escort_npc_type {
            let escort_npc_id = pkt.iEscortNPC_ID;
            let escort_npc = state.get_npc(escort_npc_id)?;
            if escort_npc.instance_id != player.instance_id {
                return Err(FFError::build(
                    Severity::Warning,
                    format!(
                        "Tried to start task {} with escort NPC instance {} != player instance {}",
                        pkt.iTaskNum, escort_npc.instance_id, player.instance_id
                    ),
                ));
            }
            if escort_npc.ty != escort_npc_type {
                return Err(FFError::build(
                    Severity::Warning,
                    format!(
                        "Tried to start task {} with escort NPC type {}, should be {}",
                        pkt.iTaskNum, escort_npc.ty, escort_npc_type
                    ),
                ));
            }
            if escort_npc.is_dead() || escort_npc.mission_escort.is_some()
                || escort_npc.group_id.is_some() && escort_npc.group_id != player.group_id
            {
                return Err(FFError::build(Severity::Warning,
                    format!("Escort NPC {} is dead or already assigned", escort_npc_id)));
            }
            if task_def.escort_follows_player {
                // GotoLocation completes at trigger distance, then the client
                // immediately starts its outgoing escort. Requiring interaction
                // distance here strands Eduardo's 575 -> 576 chain.
                let range = if task_def.prereq_npc_type.is_none()
                    && player
                        .mission_journal
                        .get_current_tasks()
                        .iter()
                        .any(|previous| {
                            let definition = previous.get_task_def();
                            previous.completed
                                && definition.task_type == TaskType::GotoLocation
                                && definition.succ_task_id == Some(pkt.iTaskNum)
                        })
                {
                    RANGE_TRIGGER
                } else {
                    RANGE_INTERACT
                };
                state.entity_map.validate_proximity(
                    &[EntityID::Player(pc_id), EntityID::NPC(escort_npc_id)],
                    range,
                )?;
            }
        }

        // check for free qitem slots. this is stricter than it needs to be but
        // we can keep it as long as we don't run into problems
        if task_def.given_qitems.len() > player.get_free_slots(ItemLocation::QInven) {
            return Err(FFError::build(
                Severity::Warning,
                format!(
                    "Tried to start task {} with {} qitems but only {} qitem slots",
                    pkt.iTaskNum,
                    task_def.given_qitems.len(),
                    player.get_free_slots(ItemLocation::QInven)
                ),
            ));
        }

        if !administrative&&!task_def.required_bark.allows(player){return Err(FFError::build(Severity::Warning,"Required NPC bark is missing or expired".into()));}
        if !player.mission_requirements_allowed(&task_def.inventory){return Err(FFError::build(Severity::Warning,"Required item, equipment or currency is missing".into()));}
        let inventory_plan=if task_def.inventory.start.is_empty(){None}else{
            if player.mission_journal.get_current_tasks().iter().any(|t|t.get_task_id()==pkt.iTaskNum&&!t.completed&&!t.failed){return Err(FFError::build(Severity::Warning,"Inventory start actions already applied".into()));}
            Some(player.plan_mission_inventory(&task_def.inventory,false,&[]).map_err(|e|{inventory_full=e.get_msg()=="Mission item destination is full";e})?)
        };

        // all clear, start the task
        let mut task: Task = task_def.into();
        let mission_def = task.get_mission_def();

        // Store the entity on the task before starting; movement is assigned
        // only after the journal accepts the task.
        if task_def.obj_escort_npc_type.is_some() {
            task.escort_npc_id = Some(pkt.iEscortNPC_ID);
            if task_def.escort_follows_player {
                task.escort_pickup = crate::escort::pickup(player, state.get_npc(pkt.iEscortNPC_ID)?, task_def)?;
            }
        }

        let player = state.get_player_mut(pc_id).unwrap();
        let level=player.get_level();
        let started=if administrative {player.mission_journal.start_editor_task(task,level)?} else {player.mission_journal.start_task(task,level)?};
        if !player.mission_journal.get_current_tasks().iter().any(|t|t.get_task_id()==pkt.iTaskNum) {
            return Err(FFError::build(Severity::Warning,"Mission journal rejected the task".into()));
        }
        if let Some(plan)=inventory_plan {player.commit_mission_inventory(plan,task_def.task_id)?;}
        if started {
            log(
                Severity::Info,
                &format!(
                    "{} started mission: {} [{}]",
                    player, mission_def.mission_name, mission_def.mission_id
                ),
            );
        }

        if task_def.obj_escort_npc_type.is_some() {
            crate::escort::start(state, pkt.iEscortNPC_ID, pc_id, pkt.iTaskNum);
        }
        let player = state.get_player_mut(pc_id).unwrap();

        // grant qitems
        if !task_def.given_qitems.is_empty() {
            let mut qitem_pkt =
                PacketBuilder::new(P_FE2CL_REP_REWARD_ITEM).with(&sP_FE2CL_REP_REWARD_ITEM {
                    m_iCandy: player.get_taros() as i32,
                    m_iFusionMatter: player.get_fusion_matter() as i32,
                    m_iBatteryN: player.get_nano_potions() as i32,
                    m_iBatteryW: player.get_weapon_boosts() as i32,
                    iItemCnt: task_def.given_qitems.len() as i8,
                    iFatigue: 100,
                    iFatigue_Level: 1,
                    iNPC_TypeID: 0,
                    iTaskID: task_def.task_id,
                });

            for (qitem_id, qitem_count_mod) in &task_def.given_qitems {
                let curr_count = player.get_quest_item_count(*qitem_id) as isize;
                let new_count = (curr_count + *qitem_count_mod).max(0) as usize;
                let qitem_slot = player.set_quest_item_count(*qitem_id, new_count).unwrap();
                qitem_pkt.push(&sItemReward {
                    sItem: sItemBase {
                        iType: if new_count == 0 { 0 } else { ItemType::Quest as i16 },
                        iID: if new_count == 0 { 0 } else { *qitem_id },
                        iOpt: new_count as i32,
                        iTimeLimit: unused!(),
                    },
                    eIL: ItemLocation::QInven as i32,
                    iSlotNum: qitem_slot as i32,
                });
            }

            if let Some(qitem_pkt) = log_if_failed(qitem_pkt.build()) {
                client.send_payload(qitem_pkt);
            }
        }

        let resp = sP_FE2CL_REP_PC_TASK_START_SUCC {
            iTaskNum: pkt.iTaskNum,
            iRemainTime: task_def
                .obj_time_limit
                .map(|d| d.as_secs() as i32)
                .unwrap_or(unused!()),
        };

        if reply {client.send_packet(P_FE2CL_REP_PC_TASK_START_SUCC, &resp);}
        if reply{crate::mission_stage::stage_started(state,pc_id,pkt.iTaskNum,false);}
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_TASK_START_FAIL {
            iTaskNum: pkt.iTaskNum,
            iErrorCode: if inventory_full {13}else{unused!()},
        };

        if reply {client.send_packet(P_FE2CL_REP_PC_TASK_START_FAIL, &resp);}
    })
}

pub fn task_stop(pkt: Packet, client: &FFClient, state: &mut ShardServerState) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_TASK_STOP = pkt.get()?;
    let pc_id = client.get_player_id()?;
    let player = state.get_player_mut(pc_id)?;

    let task_def = tdata_get().get_task_definition(pkt.iTaskNum)?;
    let mission_def = tdata_get().get_mission_definition(task_def.mission_id)?;
    if mission_def.mission_type == MissionType::Nano {
        return Err(FFError::build(
            Severity::Warning,
            "Tried to delete a nano mission".to_string(),
        ));
    }

    player.mission_journal.remove_task(pkt.iTaskNum)?;

    for item_id in &task_def.delete_qitems {
        let qitem_slot = player.set_quest_item_count(*item_id, 0).unwrap();
        // client doesn't automatically delete qitems clientside
        let pkt = sP_FE2CL_REP_PC_ITEM_DELETE_SUCC {
            eIL: ItemLocation::QInven as i32,
            iSlotNum: qitem_slot as i32,
        };

        client.send_packet(P_FE2CL_REP_PC_ITEM_DELETE_SUCC, &pkt);
    }

    let resp = sP_FE2CL_REP_PC_TASK_STOP_SUCC {
        iTaskNum: pkt.iTaskNum,
    };
    client.send_packet(P_FE2CL_REP_PC_TASK_STOP_SUCC, &resp);
    crate::mission_stage::reset(state,pc_id,task_def.mission_id);
    Ok(())
}

pub fn task_end(pkt: Packet, clients: &ClientMap, state: &mut ShardServerState) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_TASK_END = pkt.get()?;
    let mut error_code = codes::TaskEndErr::NotComplete; // N.B. true failures are handled in player tick
    let mut instant_journal=None;
    (|| {
        let pc_id = clients.get_sender().get_player_id()?;
        let definition=tdata_get().get_task_definition(pkt.iTaskNum)?;
        if definition.task_type==TaskType::SelfCompleting && !state.get_player(pc_id)?.mission_journal.get_current_tasks().iter().any(|t|t.get_task_id()==pkt.iTaskNum) {
            if !definition.inventory.start.is_empty() || !definition.given_qitems.is_empty() || definition.obj_escort_npc_type.is_some(){return Err(FFError::build(Severity::Warning,"Self-completing stages cannot have start actions or escorts".into()));}
            instant_journal=Some((pc_id,state.get_player(pc_id)?.mission_journal.clone()));
            start_requested_task_with_reply(&sP_CL2FE_REQ_PC_TASK_START{iTaskNum:pkt.iTaskNum,iNPC_ID:pkt.iNPC_ID,iEscortNPC_ID:0},clients.get_sender(),state,false,false)?;
        }
        let player = state.get_player(pc_id)?;
        let running_tasks = player.mission_journal.get_current_tasks();
        let task = running_tasks
            .iter()
            .find(|t| t.get_task_id() == pkt.iTaskNum)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("Tried to end task {} that is not active", pkt.iTaskNum),
            ))?;

        if task.failed {
            // ignore, task will get cleaned up by next start request
            return Ok(());
        }

        let task_def = task.get_task_def();
        let branch=if task_def.stage.completions.is_empty(){None}else{
            let npc=state.get_npc(pkt.iNPC_ID)?;
            let (index,branch)=task_def.stage.completion(npc.ty).ok_or_else(||FFError::build(Severity::Warning,"NPC does not own a completion variant".into()))?;
            if !crate::mission_stage::conditions_allowed(player,&branch.conditions){return Err(FFError::build(Severity::Warning,"Completion variant requirements are not met".into()));}
            Some((index,branch))
        };
        let succ_task_id=branch.map(|(_,c)|c.next_task).or(task_def.succ_task_id).filter(|id|*id>0);
        if task_def.task_type==TaskType::SelfCompleting {
            if !player.mission_requirements_allowed(&task_def.inventory){return Err(FFError::build(Severity::Warning,"Self-completing mission requirements are no longer met".into()));}
            let npc=state.get_npc(pkt.iNPC_ID)?;
            if !npc.interactable || (branch.is_none()&&task_def.prereq_npc_type!=Some(npc.ty)){return Err(FFError::build(Severity::Warning,"Invalid self-completing mission giver".into()));}
            state.entity_map.validate_proximity(&[EntityID::Player(pc_id),EntityID::NPC(pkt.iNPC_ID)],RANGE_INTERACT)?;
        }

        if task.completed
            || player
                .mission_journal
                .is_mission_completed(task_def.mission_id)?
        {
            return Err(FFError::build(
                Severity::Warning,
                "Task reward already committed".to_string(),
            ));
        }

        // Validate the acquisition before committing items, rewards or completed flags.
        // A Nano previously obtained by GM does not skip this mission's progression.
        let nano_progression = if succ_task_id.is_none() {
            if let Some(nano_id) = task_def.succ_nano_id {
                tdata_get().get_nano_stats(nano_id)?;
                if nano_id <= 0
                    || task_def
                        .prereq_level
                        .is_some_and(|min| player.get_level() < min)
                {
                    return Err(FFError::build(
                        Severity::Warning,
                        "Nano reward prerequisites not met".to_string(),
                    ));
                }
                if task_def.is_growth_nano_mission() {
                    let stats = tdata_get().get_player_stats(player.get_level())?;
                    let current_mission = stats
                        .nano_quest_task_id
                        .and_then(|id| tdata_get().get_task_definition(id).ok())
                        .map(|start| start.mission_id);
                    if current_mission != Some(task_def.mission_id)
                        || player.get_fusion_matter() < stats.req_fm_nano_create
                        || player.get_level() >= 36
                    {
                        return Err(FFError::build(
                            Severity::Warning,
                            "Growth Nano prerequisites not met".to_string(),
                        ));
                    }
                    let next_level = player.get_level() + 1;
                    tdata_get().get_player_stats(next_level)?;
                    Some((next_level, stats.req_fm_nano_create))
                } else {
                    Some((player.get_level(), 0))
                }
            } else {
                None
            }
        } else {
            None
        };

        // A shared exit NPC is not proof of arrival in the correct lair.
        if matches!(task_def.task_type, TaskType::GotoLocation) && task_def.prereq_map_num.is_none() {
            if let Some(next) = task_def.succ_task_id {
                if let Some(destination) = tdata_get().get_task_definition(next)?.prereq_map_num {
                    if player.get_mapnum() != destination {
                        return Err(FFError::build(
                            Severity::Warning,
                            format!("Task {} requires arrival on map {destination}", pkt.iTaskNum),
                        ));
                    }
                }
            }
        }

        // check target npc type + proximity
        if let Some(target_npc_type) = branch.map(|(_,c)|c.npc).or(task_def.obj_npc_type) {
            let target_npc_id = pkt.iNPC_ID;
            let target_npc = state.get_npc(target_npc_id)?;
            if !target_npc.visible_to(player)||(!target_npc.interactable && !matches!(task_def.task_type,TaskType::GotoLocation|TaskType::EscortDefence)) {return Err(FFError::build(Severity::Warning,"NPC interaction is disabled or hidden".into()));}
            if target_npc.ty != target_npc_type {
                return Err(FFError::build(
                    Severity::Warning,
                    format!(
                        "Tried to end task {} with objective NPC type {}, should be {}",
                        pkt.iTaskNum, target_npc.ty, target_npc_type
                    ),
                ));
            }
            state.entity_map.validate_proximity(
                &[EntityID::Player(pc_id), EntityID::NPC(target_npc_id)],
                match task_def.task_type {
                    TaskType::Talk => RANGE_INTERACT,
                    TaskType::GotoLocation => RANGE_TRIGGER,
                    TaskType::EscortDefence => RANGE_TRIGGER,
                    _ => RANGE_INTERACT,
                },
            )?;
        }

        // check qitems
        for (qitem_id, qitem_count) in &task_def.obj_qitems {
            let has_count = player.get_quest_item_count(*qitem_id);
            if has_count < *qitem_count {
                return Err(FFError::build(
                    Severity::Warning,
                    format!(
                        "Tried to end task {} with qitem {} count {} (need {})",
                        pkt.iTaskNum, qitem_id, has_count, qitem_count,
                    ),
                ));
            }
        }

        // check enemies
        let remaining_counts = &task.remaining_enemy_defeats;
        for enemy_id in task_def.obj_enemies.keys() {
            let remaining_count = *remaining_counts.get(enemy_id).unwrap();
            if remaining_count > 0 {
                return Err(FFError::build(
                    Severity::Warning,
                    format!(
                        "Tried to end task {} with enemy {} x {} remaining",
                        pkt.iTaskNum, enemy_id, remaining_count
                    ),
                ));
            }
        }

        // check escort NPC is alive (and at destination, if pathed)
        if task_def.escort_follows_player && task.escort_npc_id.is_none() {
            return Err(FFError::build(Severity::Warning, "Escort has not been assigned".into()));
        }
        if let Some(escort_npc_id) = task.escort_npc_id {
            let escort_npc = state.get_npc(escort_npc_id)?;
            if task_def.escort_follows_player {
                if !escort_npc.mission_escort.as_ref().is_some_and(|escort|
                    escort.player_id == pc_id && escort.task_id == pkt.iTaskNum)
                {
                    return Err(FFError::build(Severity::Warning, "Escort is no longer assigned".to_string()));
                }
                if task_def.obj_npc_type.is_some() {
                    state.entity_map.validate_proximity(
                        &[EntityID::Player(pc_id), EntityID::NPC(pkt.iNPC_ID), EntityID::NPC(escort_npc_id)],
                        500,
                    )?;
                } else if succ_task_id.and_then(|id| tdata_get().get_task_definition(id).ok())
                    .is_some_and(|next| next.escort_follows_player && next.obj_escort_npc_type == Some(escort_npc.ty))
                {
                    // While the companion catches up, keep this leg active.
                    // Releasing it out of START range would strand both legs.
                    state.entity_map.validate_proximity(
                        &[EntityID::Player(pc_id), EntityID::NPC(escort_npc_id)],
                        RANGE_INTERACT,
                    )?;
                }
            } else if task_def.obj_npc_type.is_some()
                && escort_npc.path.as_ref().is_some_and(|path| !path.is_done())
            {
                return Err(FFError::build(
                    Severity::Warning,
                    format!(
                        "Tried to end task {} with pathed escort NPC {} not at destination",
                        pkt.iTaskNum, escort_npc_id
                    ),
                ));
            }
            if escort_npc.is_dead() {
                return Err(FFError::build(
                    Severity::Warning,
                    format!(
                        "Tried to end task {} with escort NPC {} dead",
                        pkt.iTaskNum, escort_npc_id
                    ),
                ));
            }
        }

        // check time limit
        if let Some(time_limit) = task.fail_time {
            if time_limit < std::time::SystemTime::now() {
                return Err(FFError::build(
                    Severity::Warning,
                    format!("Tried to end task {} after time limit", pkt.iTaskNum),
                ));
            }
        }

        // check for inventory space for rewards
        let native_inventory=!task_def.inventory.before_finish.is_empty()||!task_def.inventory.after_finish.is_empty();
        let inventory_plan=if native_inventory {
            let rewards=task_def.succ_reward.map(|id|tdata_get().get_mission_reward(id)).transpose()?.map(|r|r.items).unwrap_or_default();
            Some(player.plan_mission_inventory(&task_def.inventory,true,&rewards).map_err(|e|{if e.get_msg()=="Mission item destination is full"{error_code=codes::TaskEndErr::InventoryFull;}e})?)
        }else{None};
        if let Some(reward_id) = task_def.succ_reward {
            let reward = tdata_get().get_mission_reward(reward_id)?;
            let inv_space = player.get_free_slots(ItemLocation::Inven);
            if !native_inventory && reward.items.len() > inv_space {
                error_code = codes::TaskEndErr::InventoryFull;
                return Err(FFError::build(
                    Severity::Warning,
                    format!(
                        "Tried to end task {} with {} items but only {} inventory space",
                        pkt.iTaskNum,
                        reward.items.len(),
                        inv_space
                    ),
                ));
            }
        }

        // check for free qitem slots for qitem rewards
        if player.get_free_slots(ItemLocation::QInven) < task_def.succ_qitems.len() {
            error_code = codes::TaskEndErr::InventoryFull;
            return Err(FFError::build(
                Severity::Warning,
                format!(
                    "Tried to end task {} with {} qitems but only {} qitem slots",
                    pkt.iTaskNum,
                    task_def.succ_qitems.len(),
                    player.get_free_slots(ItemLocation::QInven)
                ),
            ));
        }

        // all clear, mark the task completed. it'll be overwritten by the next task
        if task_def.task_type==TaskType::SelfCompleting{crate::mission_stage::stage_started(state,pc_id,pkt.iTaskNum,false);}
        let player = state.get_player_mut(pc_id).unwrap();
        player.mission_journal.complete_task_branch(pkt.iTaskNum,branch.map(|(i,_)|i))?;
        if let Some((index,_))=branch{player.native_stage.branches.insert(pkt.iTaskNum,index);}

        // if escort following, stop it
        if let Some(escort_npc_id) = task.escort_npc_id {
            crate::escort::release(state, escort_npc_id, false);
            let escort_npc = state.get_npc_mut(escort_npc_id).unwrap();
            escort_npc.loose_follow = None;
        }
        let player = state.get_player_mut(pc_id).unwrap();

        // success qitem changes
        if !task_def.succ_qitems.is_empty() {
            let mut qitem_pkt =
                PacketBuilder::new(P_FE2CL_REP_REWARD_ITEM).with(&sP_FE2CL_REP_REWARD_ITEM {
                    m_iCandy: player.get_taros() as i32,
                    m_iFusionMatter: player.get_fusion_matter() as i32,
                    m_iBatteryN: player.get_nano_potions() as i32,
                    m_iBatteryW: player.get_weapon_boosts() as i32,
                    iItemCnt: task_def.succ_qitems.len() as i8,
                    iFatigue: 100,
                    iFatigue_Level: 1,
                    iNPC_TypeID: 0,
                    iTaskID: task_def.task_id,
                });

            for (qitem_id, qitem_count_mod) in &task_def.succ_qitems {
                let curr_count = player.get_quest_item_count(*qitem_id) as isize;
                let new_count = (curr_count + *qitem_count_mod).max(0) as usize;
                let qitem_slot = player.set_quest_item_count(*qitem_id, new_count).unwrap();
                qitem_pkt.push(&sItemReward {
                    sItem: sItemBase {
                        iType: if new_count == 0 { 0 } else { ItemType::Quest as i16 },
                        iID: if new_count == 0 { 0 } else { *qitem_id },
                        iOpt: new_count as i32,
                        iTimeLimit: unused!(),
                    },
                    eIL: ItemLocation::QInven as i32,
                    iSlotNum: qitem_slot as i32,
                });
            }

            if let Some(qitem_pkt) = log_if_failed(qitem_pkt.build()) {
                clients.get_sender().send_payload(qitem_pkt);
            }
        }

        if let Some(reward_id) = task_def.succ_reward {
            match tdata_get()
                .get_mission_reward(reward_id)
                .map(|r| r.with_rates(&player.effective_reward_data()))
            {
                Err(e) => log_error(e),
                Ok(reward) => {
                    let taros_new = player.get_taros() + reward.taros;
                    let fm_new = player.get_fusion_matter() + reward.fusion_matter;
                    let mut reward_pkt = PacketBuilder::new(P_FE2CL_REP_REWARD_ITEM).with(
                        &sP_FE2CL_REP_REWARD_ITEM {
                            m_iCandy: player.set_taros(taros_new) as i32,
                            m_iFusionMatter: player.set_fusion_matter(fm_new) as i32,
                            m_iBatteryN: player.get_nano_potions() as i32,
                            m_iBatteryW: player.get_weapon_boosts() as i32,
                            iItemCnt: if native_inventory {0}else{reward.items.len() as i8},
                            iFatigue: 100,
                            iFatigue_Level: 1,
                            iNPC_TypeID: unused!(),
                            iTaskID: task_def.task_id,
                        },
                    );

                    for item in reward.items.iter().filter(|_|!native_inventory) {
                        let slot_num = player.find_free_slot(ItemLocation::Inven).unwrap();
                        let item_reward = *item;
                        player
                            .set_item(ItemLocation::Inven, slot_num, Some(item_reward))
                            .unwrap();
                        reward_pkt.push(&sItemReward {
                            sItem: Some(item_reward).into_proto(),
                            eIL: ItemLocation::Inven as i32,
                            iSlotNum: slot_num as i32,
                        });
                    }

                    if let Some(reward_pkt) = log_if_failed(reward_pkt.build()) {
                        clients.get_sender().send_payload(reward_pkt);
                    }
                }
            }
        }

        if let Some(plan)=inventory_plan {player.commit_mission_inventory(plan,task_def.task_id)?;}
        if succ_task_id.is_none() {
            // Final task, mission complete
            let mission_def = tdata_get()
                .get_mission_definition(task_def.mission_id)
                .unwrap();
            player
                .mission_journal
                .remove_task(task_def.task_id)
                .unwrap();
            player
                .mission_journal
                .set_mission_completed(task_def.mission_id)
                .unwrap();
            log(
                Severity::Info,
                &format!(
                    "{} completed mission: {} [{}]",
                    player, mission_def.mission_name, task_def.mission_id
                ),
            );
            if let Some(nano_id) = task_def.succ_nano_id {
                let nano = match player.get_nano(nano_id).cloned() {
                    Some(nano) => nano,
                    None => player
                        .unlock_nano(nano_id)
                        .expect("Nano reward validated")
                        .clone(),
                };
                let (new_level, fm_cost) = nano_progression.expect("Nano progression validated");
                let old_level = player.get_level();
                // FM can auto-start the next mission: publish the completed flag and
                // new level first so it cannot resurrect the mission just finished.
                player.set_level(new_level).expect("Growth level validated");
                player.set_fusion_matter(player.get_fusion_matter() - fm_cost);
                let resp = sP_FE2CL_REP_PC_NANO_CREATE_SUCC {
                    iPC_FusionMatter: player.get_fusion_matter() as i32,
                    iQuestItemSlotNum: -1,
                    QuestItem: None.into_proto(),
                    Nano: Some(&nano).into_proto(),
                    iPC_Level: new_level,
                };
                clients
                    .get_sender()
                    .send_packet(P_FE2CL_REP_PC_NANO_CREATE_SUCC, &resp);

                if new_level != old_level {
                    let bcast = sP_FE2CL_REP_PC_CHANGE_LEVEL {
                        iPC_ID: pc_id,
                        iPC_Level: new_level,
                    };
                    state
                        .entity_map
                        .for_each_around(EntityID::Player(pc_id), |c| {
                            c.send_packet(P_FE2CL_REP_PC_CHANGE_LEVEL, &bcast)
                        });
                }
            }
        }

        let resp = sP_FE2CL_REP_PC_TASK_END_SUCC {
            iTaskNum: pkt.iTaskNum,
        };
        if let Some((index,c))=branch{clients.get_sender().send_packet(P_FE2CL_COMPLETION_BRANCH,&NativeCompletionBranch{task:pkt.iTaskNum,variant:index as i32+1,npc:c.npc,next_task:c.next_task});}

        clients
            .get_sender()
            .send_packet(P_FE2CL_REP_PC_TASK_END_SUCC, &resp);
        crate::mission_stage::stage_started(state,pc_id,pkt.iTaskNum,true);

        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_TASK_END_FAIL {
        // A failed one-click hand-in must leave the mission unaccepted.
            iTaskNum: pkt.iTaskNum,
            iErrorCode: error_code as i32,
        };
        if let Some((pc_id,journal))=instant_journal.take(){if let Ok(player)=state.get_player_mut(pc_id){player.mission_journal=journal;}}

        clients
            .get_sender()
            .send_packet(P_FE2CL_REP_PC_TASK_END_FAIL, &resp);
    })
}

pub fn set_current_mission_id(
    pkt: Packet,
    client: &FFClient,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_PC_SET_CURRENT_MISSION_ID = pkt.get()?;

    (|| {
        let pc_id = client.get_player_id()?;
        let player = state.get_player_mut(pc_id)?;
        let active_mission_slot = player
            .mission_journal
            .set_active_mission_id(pkt.iCurrentMissionID)?;

        log(
            Severity::Debug,
            &format!(
                "Player {} set active mission slot to {}, mission ID {}",
                player.get_uid(),
                active_mission_slot,
                pkt.iCurrentMissionID
            ),
        );

        let resp = sP_FE2CL_REP_PC_SET_CURRENT_MISSION_ID {
            iCurrentMissionID: pkt.iCurrentMissionID,
        };

        client.send_packet(P_FE2CL_REP_PC_SET_CURRENT_MISSION_ID, &resp);
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_PC_SET_CURRENT_MISSION_ID {
            iCurrentMissionID: 0,
        };

        client.send_packet(P_FE2CL_REP_PC_SET_CURRENT_MISSION_ID, &resp);
    })
}
