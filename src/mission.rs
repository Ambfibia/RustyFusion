use std::{
    collections::{HashMap, HashSet},
    time::{Duration, SystemTime},
};

use crate::{
    defines::{SIZEOF_QUESTFLAG_NUMBER, SIZEOF_RQUEST_SLOT},
    enums::*,
    error::{log, FFError, FFResult, Severity},
    net::packet::sRunningQuest,
    tabledata::tdata_get,
    util::Bitfield,
};

#[derive(Debug)]
pub struct MissionDefinition {
    pub mission_id: i32,
    pub mission_name: String,
    pub first_task_id: i32,
    pub mission_type: MissionType,
}

#[derive(Debug)]
pub struct TaskDefinition {
    pub stage:crate::tabledata_contracts::mission_stage::MissionStage,
    pub inventory:crate::tabledata_contracts::mission_inventory::MissionInventory,
    pub required_bark:crate::barker::RequiredBark,
    pub task_id: i32,        // m_iHTaskID
    pub mission_id: i32,     // m_iHMissionID
    pub task_type: TaskType, // m_iHTaskType

    // prerequisites
    pub prereq_npc_type: Option<i32>,               // m_iHNPCID
    pub prereq_completed_mission_ids: HashSet<i32>, // m_iCSTReqMission
    pub prereq_nano_ids: HashSet<i16>,              // m_iCSTRReqNano
    pub prereq_level: Option<i16>,                  // m_iCTRReqLvMin
    pub prereq_guide: Option<PlayerGuide>,          // m_iCSTReqGuide
    pub prereq_map_num: Option<u32>,                // m_iRequireInstanceID

    // objectives
    pub obj_npc_type: Option<i32>,        // m_iHTerminatorNPCID
    pub obj_qitems: HashMap<i16, usize>,  // m_iCSUItemID -> m_iCSUItemNumNeeded
    pub obj_enemies: HashMap<i32, usize>, // m_iCSUEnemyID -> m_iCSUNumToKill
    pub obj_enemy_id_ordering: Vec<i32>, // m_iCSUEnemyID (needed for loading counts correctly from DB)
    pub obj_escort_npc_type: Option<i32>, // m_iCSUDEFNPCID
    pub escort_fights: bool, // m_iCSUDEFNPCAI == 6 (friendly combatant)
    pub escort_follows_player: bool, // delivery destination or m_iCSUDEPNPCFollow
    pub obj_time_limit: Option<Duration>, // m_iCSUCheckTimer, or authored STGrantTimer fallback

    // failure
    pub fail_task_id: Option<i32>,        // m_iFOutgoingTask
    pub fail_qitems: HashMap<i16, isize>, // m_iFItemID -> m_iFItemNumNeeded

    // success
    pub succ_task_id: Option<i32>,        // m_iSUOutgoingTask
    pub succ_qitems: HashMap<i16, isize>, // m_iSUItem -> m_iSUInstancename
    pub succ_reward: Option<i32>,         // m_iSUReward
    pub succ_nano_id: Option<i16>,        // m_iSTNanoID

    // misc
    pub given_qitems: HashMap<i16, isize>, // m_iSTItemID -> m_iSTItemNum
    pub dropped_qitems: HashMap<i16, f32>, // m_iSTItemID -> m_iSTItemDropRate / 100
    pub delete_qitems: HashSet<i16>,       // m_iDelItemID
    pub barks: Vec<i32>,                   // m_iHBarkerTextID
}

impl TaskDefinition {
    /// OpenFusion Missions::isGrowthNanoMission: identify the mission through
    /// AvatarGrowth's starting task, never through its reward Nano's ID.
    pub fn is_growth_nano_mission(&self) -> bool {
        (1..36).any(|level| {
            tdata_get()
                .get_player_stats(level)
                .ok()
                .and_then(|stats| stats.nano_quest_task_id)
                .and_then(|id| tdata_get().get_task_definition(id).ok())
                .is_some_and(|start| start.mission_id == self.mission_id)
        })
    }
}

#[derive(Debug, Clone)]
pub struct Task {
    pub completion_branch:Option<usize>,
    task_id: i32,
    pub remaining_enemy_defeats: HashMap<i32, usize>,
    pub fail_time: Option<SystemTime>,
    pub escort_npc_id: Option<i32>,
    pub(crate) escort_pickup: Option<crate::escort::Pickup>,
    pub completed: bool,
    pub failed: bool,
    pub pending_repair: bool,
}
impl Task {
    pub fn get_task_id(&self) -> i32 {
        self.task_id
    }

    pub fn get_task_def(&self) -> &'static TaskDefinition {
        tdata_get().get_task_definition(self.task_id).unwrap()
    }

    pub fn get_mission_def(&self) -> &'static MissionDefinition {
        let task_def = self.get_task_def();
        tdata_get()
            .get_mission_definition(task_def.mission_id)
            .unwrap()
    }

    pub fn get_remaining_enemy_defeats(&self) -> [usize; 3] {
        let task_def = self.get_task_def();
        let enemy_types = task_def.obj_enemy_id_ordering.as_slice();
        let mut counts = [0; 3];
        for (idx, enemy_type) in enemy_types.iter().enumerate() {
            counts[idx] = self.remaining_enemy_defeats[enemy_type];
        }
        counts
    }

    fn running_quest(&self) -> sRunningQuest {
        let task = self.get_task_def();
        let mut row = sRunningQuest::default();
        row.m_aCurrTaskID = self.task_id;
        for (i, &npc_id) in task.obj_enemy_id_ordering.iter().enumerate() {
            row.m_aKillNPCID[i] = npc_id;
            row.m_aKillNPCCount[i] = self.remaining_enemy_defeats[&npc_id] as i32;
        }
        for (i, (&item_id, &count)) in task.obj_qitems.iter().enumerate() {
            row.m_aNeededItemID[i] = item_id as i32;
            row.m_aNeededItemCount[i] = count as i32;
        }
        row
    }

    pub fn set_remaining_enemy_defeats(&mut self, counts: [usize; 3]) {
        let task_def = self.get_task_def();
        let enemy_types = task_def.obj_enemy_id_ordering.as_slice();
        self.remaining_enemy_defeats
            .clone_from(&task_def.obj_enemies);
        for (idx, enemy_type) in enemy_types.iter().enumerate() {
            self.remaining_enemy_defeats
                .insert(*enemy_type, counts[idx]);
        }
    }
}
impl From<&TaskDefinition> for Task {
    fn from(task_def: &TaskDefinition) -> Self {
        Task {
            completion_branch:None,
            task_id: task_def.task_id,
            remaining_enemy_defeats: task_def.obj_enemies.clone(),
            fail_time: task_def.obj_time_limit.map(|d| SystemTime::now() + d),
            escort_npc_id: None,
            escort_pickup: None,
            completed: false,
            failed: false,
            pending_repair: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MissionJournal {
    current_nano_mission: Option<Task>,
    current_guide_mission: Option<Task>,
    current_world_missions: Vec<Task>,
    extended_missions: Vec<Task>,
    active_mission_slot: Option<usize>,
    pub completed_mission_flags: Bitfield<i64>,
}
impl Default for MissionJournal {
    fn default() -> Self {
        MissionJournal {
            current_nano_mission: None,
            current_guide_mission: None,
            current_world_missions: Vec::new(),
            extended_missions: Vec::new(),
            active_mission_slot: None,
            completed_mission_flags: Bitfield::new(SIZEOF_QUESTFLAG_NUMBER as usize),
        }
    }
}
impl MissionJournal {
    pub(crate) fn get_task_iter(&self) -> impl Iterator<Item = &Task> {
        self.current_nano_mission.iter()
            .chain(&self.current_guide_mission)
            .chain(&self.current_world_missions)
            .chain(&self.extended_missions)
    }

    fn get_task_iter_mut(&mut self) -> impl Iterator<Item = &mut Task> {
        self.current_nano_mission.iter_mut()
            .chain(&mut self.current_guide_mission)
            .chain(&mut self.current_world_missions)
            .chain(&mut self.extended_missions)
    }

    fn task_slots(&self) -> std::ops::Range<usize> {
        0..6 + self.extended_missions.len()
    }

    fn get_current_task_by_idx(&self, idx: usize) -> Option<&Task> {
        match idx {
            0 => self.current_nano_mission.as_ref(),
            1 => self.current_guide_mission.as_ref(),
            2..=5 => self.current_world_missions.get(idx - 2),
            _ => self.extended_missions.get(idx - 6),
        }
    }

    pub fn get_current_tasks(&self) -> Vec<Task> {
        self.get_task_iter().cloned().collect()
    }

    pub fn get_running_quests(&self) -> [sRunningQuest; SIZEOF_RQUEST_SLOT as usize] {
        std::array::from_fn(|i| self.get_current_task_by_idx(i).map_or_else(Default::default, Task::running_quest))
    }

    // PC_LOAD retains the original six dedicated slots plus three extension rows.
    pub(crate) fn overflow_quests(&self) -> impl Iterator<Item = sRunningQuest> + '_ {
        self.task_slots().skip(SIZEOF_RQUEST_SLOT as usize)
            .filter_map(|i| self.get_current_task_by_idx(i))
            .map(Task::running_quest)
    }

    pub fn get_active_task_id(&self) -> Option<i32> {
        let idx = self.active_mission_slot?;
        let active_task = self.get_current_task_by_idx(idx)?;
        Some(active_task.get_task_id())
    }

    pub fn get_active_mission_id(&self) -> Option<i32> {
        let idx = self.active_mission_slot?;
        let active_task = self.get_current_task_by_idx(idx)?;
        let task_def = active_task.get_task_def();
        Some(task_def.mission_id)
    }

    pub fn get_current_task_ids(&self) -> Vec<i32> {
        let mut task_ids = Vec::new();
        for task in self.get_task_iter() {
            let task_def = task.get_task_def();
            task_ids.push(task_def.task_id);
        }
        task_ids
    }

    pub fn has_nano_mission(&self) -> bool {
        self.current_nano_mission.is_some()
    }

    pub fn is_mission_completed(&self, mission_id: i32) -> FFResult<bool> {
        self.completed_mission_flags.get((mission_id - 1) as usize)
    }

    pub fn set_mission_completed(&mut self, mission_id: i32) -> FFResult<()> {
        self.completed_mission_flags
            .set((mission_id - 1) as usize, true)?;
        Ok(())
    }

    pub fn clear_mission_completed(&mut self,mission_id:i32)->FFResult<()> {
        self.completed_mission_flags.set((mission_id-1) as usize,false)?;
        Ok(())
    }

    pub fn set_active_mission_id(&mut self, mission_id: i32) -> FFResult<usize> {
        let mut current_mission_slot = None;
        for idx in self.task_slots() {
            if let Some(task) = self.get_current_task_by_idx(idx) {
                let task_def = task.get_task_def();
                if task_def.mission_id == mission_id && task.get_mission_def().mission_type != MissionType::Technical {
                    current_mission_slot = Some(idx);
                    break;
                }
            }
        }

        match current_mission_slot {
            Some(idx) => {
                self.active_mission_slot = Some(idx);
                Ok(idx)
            }
            None => Err(FFError::build(
                Severity::Warning,
                format!("No current task for mission ID {}", mission_id),
            )),
        }
    }

    pub fn check_completed_previous_task(&self, task_def: &TaskDefinition) -> bool {
        let mission_id = task_def.mission_id;
        let mission_def = tdata_get().get_mission_definition(mission_id).unwrap();
        if mission_def.first_task_id == task_def.task_id {
            // first task in the mission, no prereq
            return true;
        }
        for running_task in self.get_task_iter() {
            let running_task_def = running_task.get_task_def();
            let next=running_task.completion_branch.and_then(|i|running_task_def.stage.completions.get(i)).map(|c|c.next_task).or(running_task_def.succ_task_id);
            if next == Some(task_def.task_id) && running_task.completed {
                // previous task is completed
                return true;
            }
        }
        false
    }

    pub fn check_failed_previous_task(&self, task_def: &TaskDefinition) -> bool {
        for running_task in self.get_task_iter() {
            let retry = running_task.escort_pickup.map(|pickup| pickup.approach_task)
                .or(running_task.get_task_def().fail_task_id);
            if running_task.failed && retry == Some(task_def.task_id) {
                // previous task is failed
                return true;
            }
        }
        false
    }

    pub fn start_task(&mut self, task: Task, player_level: i16) -> FFResult<bool> {
        self.start_task_with_policy(task,player_level,false)
    }
    pub fn start_editor_task(&mut self, task: Task, player_level: i16) -> FFResult<bool> {
        self.start_task_with_policy(task,player_level,true)
    }
    fn start_task_with_policy(&mut self, task:Task,player_level:i16,administrative:bool)->FFResult<bool> {
        let mission_def = task.get_mission_def();
        if self.is_mission_completed(mission_def.mission_id)? {
            return Ok(false);
        }

        // Ensure correct nano mission
        if !administrative && task.get_task_def().is_growth_nano_mission() {
            let expected_mission_id = tdata_get()
                .get_player_stats(player_level)
                .expect("Player loads with valid level")
                .nano_quest_task_id
                .map(|tid| tdata_get().get_task_definition(tid).unwrap().mission_id);

            match expected_mission_id {
                Some(mid) => {
                    if mid != mission_def.mission_id {
                        log(
                            Severity::Warning,
                            &format!(
                                "Discarding nano mission {} since player level {} nano mission is {}",
                                mission_def.mission_id, player_level, mid
                            ),
                        );
                        return Ok(false);
                    }
                }
                None => {
                    log(
                        Severity::Warning,
                        &format!(
                            "Discarding orphaned nano mission {} since player level {} has no nano mission",
                            mission_def.mission_id, player_level
                        ),
                    );
                    return Ok(false);
                }
            }
        }

        let mission_existing_task = self
            .get_task_iter_mut()
            .find(|t| t.get_task_def().mission_id == mission_def.mission_id);
        let new_mission = if let Some(existing_task) = mission_existing_task {
            if !existing_task.completed && !existing_task.failed {
                // Two in-progress tasks for the same mission: keep the one with
                // the higher task_id, since tasks advance forward through the
                // mission's task chain.
                if task.task_id > existing_task.task_id {
                    log(
                        Severity::Warning,
                        &format!(
                            "Replacing in-progress task {} with later task {} for mission {}",
                            existing_task.task_id, task.task_id, mission_def.mission_id
                        ),
                    );
                    *existing_task = task;
                } else {
                    log(
                        Severity::Warning,
                        &format!(
                            "Discarding task {} since later task {} for mission {} is already in progress",
                            task.task_id, existing_task.task_id, mission_def.mission_id
                        ),
                    );
                }
                return Ok(false);
            }
            *existing_task = task; // replace existing task
            false
        } else {
            match mission_def.mission_type {
                MissionType::Unknown => {
                    return Err(FFError::build(
                        Severity::Warning,
                        format!(
                            "Tried to start task {} for unknown mission type",
                            task.task_id
                        ),
                    ))
                }
                MissionType::Guide => {
                    if self.current_guide_mission.is_some() {
                        return Err(FFError::build(
                            Severity::Warning,
                            "Guide mission already in progress".to_string(),
                        ));
                    }
                    self.current_guide_mission = Some(task);
                }
                MissionType::Nano => {
                    if self.current_nano_mission.is_some() {
                        return Err(FFError::build(
                            Severity::Warning,
                            "Nano mission already in progress".to_string(),
                        ));
                    }
                    self.current_nano_mission = Some(task);
                }
                MissionType::Normal => {
                    if self.current_world_missions.len() >= 4 {
                        log(
                            Severity::Warning,
                            &format!(
                                "Discarding task {} for mission {}: no empty world mission slots",
                                task.task_id, mission_def.mission_id
                            ),
                        );
                        return Ok(false);
                    }
                    self.current_world_missions.push(task);
                }
                kind => {
                    let limit = match kind {
                        MissionType::WorldEvent => Some(12),
                        MissionType::Temporary | MissionType::Secret => Some(4),
                        MissionType::Technical => None,
                        _ => unreachable!(),
                    };
                    if limit.is_some_and(|max| self.extended_missions.iter()
                        .filter(|t| t.get_mission_def().mission_type == kind).count() >= max)
                    {
                        return Ok(false);
                    }
                    self.extended_missions.push(task);
                }
            };
            true
        };
        Ok(new_mission)
    }

    pub fn complete_task(&mut self, task_id: i32) -> FFResult<()> {
        self.complete_task_branch(task_id,None)
    }
    pub fn complete_task_branch(&mut self, task_id: i32, branch:Option<usize>) -> FFResult<()> {
        let task = self
            .get_task_iter_mut()
            .find(|t| t.get_task_id() == task_id)
            .ok_or_else(|| {
                FFError::build(
                    Severity::Warning,
                    format!("Tried to complete task {} that is not in progress", task_id),
                )
            })?;
        task.completed = true;
        task.completion_branch=branch;
        Ok(())
    }

    pub fn fail_task(&mut self, task_id: i32, reason: crate::error::codes::TaskEndErr) -> FFResult<()> {
        let task = self
            .get_task_iter_mut()
            .find(|t| t.get_task_id() == task_id)
            .ok_or_else(|| {
                FFError::build(
                    Severity::Warning,
                    format!("Tried to fail task {} that is not in progress", task_id),
                )
            })?;
        task.failed = true;
        if reason != crate::error::codes::TaskEndErr::EscortFailed {
            task.escort_pickup = None;
        }
        Ok(())
    }

    pub fn repair_task(&mut self, task_id: i32) -> FFResult<()> {
        let task = self
            .get_task_iter_mut()
            .find(|t| t.get_task_id() == task_id)
            .ok_or_else(|| {
                FFError::build(
                    Severity::Warning,
                    format!("Tried to repair task {} that is not in progress", task_id),
                )
            })?;
        task.pending_repair = true;
        Ok(())
    }

    pub fn remove_task(&mut self, task_id: i32) -> FFResult<Task> {
        let idx = self.task_slots().find(|&i| {
            self.get_current_task_by_idx(i).is_some_and(|task| task.task_id == task_id)
        }).ok_or_else(|| FFError::build(
            Severity::Warning,
            format!("Tried to remove task {} that is not in progress", task_id),
        ))?;
        // World and extended slots compact independently. Preserve the tracked
        // mission even if a save occurs before another SET_CURRENT_MISSION_ID.
        self.active_mission_slot = match self.active_mission_slot {
            Some(active) if active == idx => None,
            Some(active) if idx < active && (idx >= 6 || (idx >= 2 && active < 6)) => Some(active - 1),
            other => other,
        };
        Ok(match idx {
            0 => self.current_nano_mission.take().unwrap(),
            1 => self.current_guide_mission.take().unwrap(),
            2..=5 => self.current_world_missions.remove(idx - 2),
            _ => self.extended_missions.remove(idx - 6),
        })
    }

    pub fn mark_enemy_defeated(&mut self, enemy_type: i32) -> (HashSet<i32>, bool) {
        let mut enemy_in_tasks = HashSet::with_capacity(3);
        let mut count_updated = false;
        for task in self.get_task_iter_mut() {
            let task_id = task.get_task_id();
            let remaining_count = task.remaining_enemy_defeats.get_mut(&enemy_type);
            if let Some(remaining_count) = remaining_count {
                enemy_in_tasks.insert(task_id);
                if *remaining_count > 0 {
                    *remaining_count -= 1;
                    count_updated = true;
                }
            }
        }
        (enemy_in_tasks, count_updated)
    }
}
