//! Server-owned map and mission edits. Authored placements keep their IDs and
//! path ownership. Only overrides are saved, never the source tabledata.
use crate::{
    ai,
    chunk::{InstanceID, TickMode, MAP_SIZE, MAP_SQUARE_SIZE},
    config::config_get,
    defines::{CN_ACCOUNT_LEVEL__DEVELOPER, CN_ACCOUNT_LEVEL__GM, ID_OVERWORLD},
    entity::{npc_id::SpawnId, Combatant, Egg, Entity, EntityID, NPC},
    error::{log, FFError, FFResult, Severity},
    net::{
        packet::{sP_CL2FE_REQ_PC_TASK_START, NativeMapInvalidation, Packet, PacketID::*},
        FFClient,
    },
    state::ShardServerState,
    tabledata::tdata_get,
    Position,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
mod routes;
pub(crate) mod achievements;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
struct Placement {
    key: String,
    ty: i32,
    kind: i32, // 0 NPC or mob, 1 egg, 2 group
    group: i32,
    map: u32,
    x: i32,
    y: i32,
    z: i32,
    angle: i32,
    revision: u32,
    deleted: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    route: String,
}
impl Placement {
    fn pos(&self) -> Position {
        Position::new(self.x, self.y, self.z)
    }
    fn set_pos(&mut self, pos: Position, angle: i32) {
        self.x = pos.x;
        self.y = pos.y;
        self.z = pos.z;
        self.angle = angle.rem_euclid(360);
    }
    fn validate(&self) -> FFResult<()> {
        if !(0..MAP_SIZE).contains(&self.x)
            || !(0..MAP_SIZE).contains(&self.y)
            || !(-1_000_000..=1_000_000).contains(&self.z)
            || !(-360..=360).contains(&self.angle)
        {
            return Err(invalid("Invalid coordinates or angle"));
        }
        match self.kind {
            0 => {
                tdata_get().get_npc_stats(self.ty)?;
            }
            1 => {
                tdata_get().get_egg_stats(self.ty)?;
            }
            2 if tdata_get()
                .editor_catalog()
                .iter()
                .any(|&(ty, group, _)| group != -1 && ty == self.ty && group == self.group) => {}
            _ => return Err(invalid("Unknown spawn type or group")),
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
struct MissionEdit {
    task: i32,
    field: String,
    en: String,
    ru: String,
    waypoint: i32,
}
impl MissionEdit {
    fn validate(&self) -> FFResult<()> {
        tdata_get().get_task_definition(self.task)?;
        match self.field.as_str() {
            "title"
            | "objective"
            | "offer_description"
            | "task_description"
            | "completion_description"
            | "mission_complete_summary"
            | "start_message"
            | "success_message"
            | "failure_message"
            | "start_bubble"
            | "success_bubble"
            | "failure_bubble" => {}
            "waypoint" if self.waypoint >= 0 => {
                if self.waypoint > 0 {
                    tdata_get().get_npc_stats(self.waypoint)?;
                }
            }
            _ => return Err(invalid("Unknown mission field")),
        }
        if self.en.contains('\0')
            || self.ru.contains('\0')
            || serde_json::to_vec(self).map_or(true, |v| v.len() > 4000)
        {
            return Err(invalid("Mission text too long or invalid"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct NpcDialogue {
    ty: i32,
    airborne: bool,
    en: String,
    ru: String,
}

impl NpcDialogue {
    fn validate(&self) -> FFResult<()> {
        let npc = tdata_get().get_npc_stats(self.ty)?;
        if npc.team != crate::enums::CombatantTeam::Friendly {
            return Err(invalid("Expected a friendly NPC"));
        }
        for line in [&self.en, &self.ru] {
            if line.contains('\0') || line.chars().count() > 240 {
                return Err(invalid("NPC dialogue too long or invalid"));
            }
        }
        Ok(())
    }
}

#[derive(Default, Serialize, Deserialize, Clone)]
struct Changes {
    placements: BTreeMap<String, Placement>,
    // Server-owned IDs for persistent new:<uuid> rows. Keep these out of the
    // editable placement payload, including when a client duplicates a row.
    #[serde(default)]
    npc_slots: BTreeMap<String, u32>,
    #[serde(default)]
    next_npc_slot: u32,
    missions: BTreeMap<String, MissionEdit>,
    #[serde(default)]
    dialogues: BTreeMap<i32, NpcDialogue>,
    #[serde(default)]
    achievements: BTreeMap<String, achievements::Definition>,
    // Replace the counter identity only when the event being counted changes.
    // Offline characters can still have the old counter in their saved data.
    #[serde(default)]
    achievement_counters: BTreeMap<String, String>,
    #[serde(default)]
    routes: BTreeMap<String, routes::Route>,
    #[serde(default)]
    route_names: BTreeMap<String, String>,
}

impl Changes {
    fn prepare_npc_slots(&mut self) -> FFResult<()> {
        let mut used = std::collections::HashSet::new();
        for (key, &slot) in &self.npc_slots {
            if SpawnId::editor(slot).is_none() || !used.insert(slot) {
                return Err(invalid(&format!("Invalid or duplicate NPC slot for {key}")));
            }
            self.next_npc_slot = self.next_npc_slot.max(slot + 1);
        }
        // Old saves only have UUIDs. BTreeMap order makes their initial
        // assignment repeatable until the next atomic world edit saves it.
        for (key, row) in &self.placements {
            if key != &row.key {
                return Err(invalid("Saved placement does not match its key"));
            }
            if row.deleted || row.kind == 1 || !key.starts_with("new:") || self.npc_slots.contains_key(key) {
                continue;
            }
            if SpawnId::editor(self.next_npc_slot).is_none() {
                return Err(invalid("No permanent editor NPC IDs left"));
            }
            self.npc_slots.insert(key.clone(), self.next_npc_slot);
            self.next_npc_slot += 1;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct WorldEditor {
    changes: Changes,
    file: Option<PathBuf>,
    live: HashMap<(u8, String), Spawn>,
    last: HashMap<i64, Vec<String>>,
    temporary_ids: HashMap<EntityID, (u8, String)>,
}
struct Spawn {
    row: Placement,
    ids: Vec<EntityID>,
    temporary: bool,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Request {
    id: i32,
    action: String,
    row: Placement,
    count: i32,
    edit: MissionEdit,
    mission: i32,
    dialogue: NpcDialogue,
    achievement: Option<achievements::Definition>,
    route: routes::Route,
}
fn invalid(reason: &str) -> FFError {
    FFError::build(Severity::Warning, reason.to_owned())
}
fn encode(id: crate::net::packet::PacketID, value: &impl Serialize) -> FFResult<Packet> {
    Packet::from_payload(
        id,
        &serde_json::to_vec(value).map_err(|_| invalid("Invalid editor response"))?,
    )
}

impl WorldEditor {
    pub(crate) fn untrack(&mut self, id: EntityID) {
        if let Some(key) = self.temporary_ids.remove(&id) {
            if self
                .live
                .get(&key)
                .is_some_and(|spawn| spawn.temporary && spawn.ids.contains(&id))
            {
                // Incomplete groups cannot be saved as if they were intact.
                self.live.remove(&key);
            }
        }
    }
    pub(crate) fn record_npcs(&mut self, key: String, group: Option<i32>, npcs: &[NPC]) {
        let Some(npc) = npcs.last() else { return };
        let mut row = Placement {
            key: key.clone(),
            kind: if group.is_some() { 2 } else { 0 },
            ty: npc.ty,
            group: group.unwrap_or(0),
            map: npc.instance_id.map_num,
            ..Default::default()
        };
        row.set_pos(npc.spawn_position, npc.get_rotation());
        self.live.insert(
            (npc.instance_id.channel_num, key),
            Spawn {
                row,
                ids: npcs.iter().map(Entity::get_id).collect(),
                temporary: false,
            },
        );
    }
    pub(crate) fn record_egg(&mut self, egg: &Egg) {
        let inst = egg.get_instance_id();
        let pos = egg.get_position();
        let ty = egg.get_type();
        let base = format!("egg:{}:{ty}:{}:{}:{}", inst.map_num, pos.x, pos.y, pos.z);
        let mut key = base.clone();
        let mut occurrence = 0;
        while self.live.contains_key(&(inst.channel_num, key.clone())) {
            occurrence += 1;
            key = format!("{base}:{occurrence}");
        }
        let mut row = Placement {
            key: key.clone(),
            kind: 1,
            ty,
            map: inst.map_num,
            ..Default::default()
        };
        row.set_pos(pos, 0);
        self.live.insert(
            (inst.channel_num, key),
            Spawn {
                row,
                ids: vec![egg.get_id()],
                temporary: false,
            },
        );
    }
    pub(crate) fn sync_edits(&self, client: &FFClient) -> FFResult<()> {
        for edit in self.changes.missions.values() {
            client.send_payload(encode(P_FE2CL_MISSION_EDIT, edit)?);
        }
        for edit in self.changes.dialogues.values() {
            if edit.validate().is_ok() {
                client.send_payload(encode(P_FE2CL_NPC_DIALOGUE_EDIT, edit)?);
            }
        }
        Ok(())
    }
    fn save(&mut self, next: Changes) -> FFResult<()> {
        let path = self
            .file
            .as_ref()
            .ok_or_else(|| invalid("World editing is read-only"))?;
        write_changes(path, &next).map_err(|error| {
            log(Severity::Warning, &format!("World edit not saved: {error}"));
            invalid("Could not save world changes")
        })?;
        self.changes = next;
        Ok(())
    }
}

fn write_changes(path: &Path, next: &Changes) -> std::io::Result<()> {
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)?;
    let result = (|| {
        serde_json::to_writer_pretty(&mut file, next)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

pub(crate) fn restore(state: &mut ShardServerState) {
    let path = PathBuf::from(config_get().general.db_path.get()).with_extension("world-edits.json");
    restore_from(state, path);
}

fn restore_from(state: &mut ShardServerState, path: PathBuf) {
    let mut changes = match fs::read(&path)
        .and_then(|bytes| serde_json::from_slice::<Changes>(&bytes).map_err(Into::into))
    {
        Ok(changes) => changes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Changes::default(),
        Err(e) => {
            log(
                Severity::Warning,
                &format!("Cannot load {}: {e}. Editor is read-only.", path.display()),
            );
            return;
        }
    };
    if let Err(error) = changes.prepare_npc_slots() {
        log(Severity::Warning, &format!("Cannot restore {}: {}. Editor is read-only.", path.display(), error.get_msg()));
        return;
    }
    let placements = changes.placements.values().cloned().collect::<Vec<_>>();
    state.entity_map.editor.changes = changes;
    for row in &placements {
        if !(0..MAP_SIZE).contains(&row.x)
            || !(0..MAP_SIZE).contains(&row.y)
            || !(-1_000_000..=1_000_000).contains(&row.z)
            || row.key.starts_with("new:") && !row.deleted && row.validate().is_err()
        {
            log(
                Severity::Warning,
                &format!("Invalid saved placement {}", row.key),
            );
            continue;
        }
        if let Err(error) = apply(state, row, false) {
            log(Severity::Warning, error.get_msg());
        }
    }
    let editor = &mut state.entity_map.editor;
    editor.file = Some(path);
}

fn spawn(
    state: &mut ShardServerState,
    row: &Placement,
    channel: u8,
    temporary: bool,
) -> FFResult<()> {
    let map = &mut state.entity_map;
    let inst = InstanceID {
        map_num: row.map,
        channel_num: channel,
        instance_num: None,
    };
    let mut ids = Vec::new();
    if row.kind == 1 {
        let egg = Egg::new(map.gen_next_egg_id(), row.ty, row.pos(), inst, temporary);
        let chunk = egg.get_chunk_coords();
        let id = map.track(Box::new(egg), TickMode::Always);
        map.update(id, Some(chunk), true);
        ids.push(id);
    } else {
        let spawn_id = if temporary {
            None
        } else {
            Some(map.editor.changes.npc_slots.get(&row.key).copied()
                .and_then(SpawnId::editor).ok_or_else(|| invalid("Missing permanent NPC ID"))?)
        };
        let npcs = if row.kind == 2 {
            tdata_get().make_editor_group(map, channel, row.ty, row.group, spawn_id)
        } else {
            vec![NPC::new(
                spawn_id.map_or_else(|| map.gen_next_npc_id(), |id| id.network(channel, 0)),
                row.ty,
                row.pos(),
                row.angle,
                inst,
            )?]
        };
        if npcs.last().map(|n| n.ty) != Some(row.ty) {
            return Err(invalid("Group template unavailable"));
        }
        for mut npc in npcs {
            npc.instance_id = inst;
            let pos = row.pos()
                + npc
                    .tight_follow
                    .map(|(_, offset)| offset)
                    .unwrap_or_default();
            npc.spawn_position = pos;
            npc.set_position(pos);
            npc.set_rotation(row.angle);
            // A summon must not follow the route of its source placement.
            npc.path = None;
            npc.authored_path = None;
            if !row.route.is_empty() && npc.tight_follow.is_none() {
                routes::attach(&mut npc, row, &map.editor.changes)?;
            }
            npc.summoned = temporary;
            let (ai, tick) = ai::make_for_npc(&npc, temporary);
            npc.ai = ai;
            let chunk = npc.get_chunk_coords();
            let id = map.track(Box::new(npc), tick);
            map.update(id, Some(chunk), true);
            ids.push(id);
        }
    }
    if temporary {
        for &id in &ids {
            map.editor
                .temporary_ids
                .insert(id, (channel, row.key.clone()));
        }
    }
    map.editor.live.insert(
        (channel, row.key.clone()),
        Spawn {
            row: row.clone(),
            ids,
            temporary,
        },
    );
    Ok(())
}

fn apply(state: &mut ShardServerState, row: &Placement, broadcast: bool) -> FFResult<()> {
    for channel in 1..=config_get().shard.num_channels.get() {
        let key = (channel, row.key.clone());
        let route = if row.deleted || row.route.is_empty() {
            None
        } else {
            Some(routes::assigned_path(row, &state.entity_map.editor.changes)?)
        };
        let Some(mut slot) = state.entity_map.editor.live.remove(&key) else {
            if row.key.starts_with("new:") {
                if !row.deleted {
                    spawn(state, row, channel, false)?;
                }
                continue;
            }
            return Err(invalid("Source placement no longer exists"));
        };
        let offset = Position::new(row.x - slot.row.x, row.y - slot.row.y, row.z - slot.row.z);
        for &id in &slot.ids {
            if state.entity_map.get_entity_raw(id).is_none() {
                continue;
            }
            state.entity_map.update(id, None, broadcast);
            if row.deleted || slot.temporary {
                if broadcast {
                    state.entity_map.mark_for_cleanup(id);
                } else {
                    state.entity_map.untrack(id);
                }
                continue;
            }
            let chunk = match id {
                EntityID::NPC(id) => {
                    let npc = state.get_npc_mut(id)?;
                    npc.spawn_position = npc.spawn_position + offset;
                    npc.set_position(npc.spawn_position);
                    npc.set_rotation(row.angle);
                    if let Some(path) = &route {
                        npc.authored_path = Some(path.clone());
                    } else if let Some(path) = npc.authored_path.as_mut() {
                        path.translate(offset);
                    }
                    npc.path = npc.authored_path.clone();
                    npc.get_chunk_coords()
                }
                EntityID::Egg(id) => {
                    let egg = state.get_egg_mut(id)?;
                    egg.set_position(row.pos());
                    egg.get_chunk_coords()
                }
                _ => unreachable!(),
            };
            if route.is_some() {
                state.entity_map.set_tick(id, TickMode::Always)?;
            }
            state.entity_map.update(id, Some(chunk), broadcast);
        }
        if !row.deleted {
            if slot.temporary {
                spawn(state, row, channel, false)?;
            } else {
                slot.row = row.clone();
                state.entity_map.editor.live.insert(key, slot);
            }
        }
    }
    Ok(())
}

fn invalidate_maps(state: &mut ShardServerState) {
    let pcs: Vec<_> = state.entity_map.get_player_ids().collect();
    for pc in pcs {
        let Ok(player) = state.get_player_mut(pc) else {
            continue;
        };
        player.last_npc_type_sync = None;
        if let Some(client) = player.get_client() {
            client.send_packet(
                P_FE2CL_NPC_MAP_INVALIDATE,
                &NativeMapInvalidation { revision: 1 },
            );
        }
    }
}

fn restart(
    state: &mut ShardServerState,
    client: &FFClient,
    pc: i32,
    mission_id: i32,
) -> FFResult<bool> {
    let mission = tdata_get().get_mission_definition(mission_id)?;
    let task = tdata_get().get_task_definition(mission.first_task_id)?;
    let player = state.get_player(pc)?;
    let origin = player.get_position();
    let inst = player.instance_id;
    let active = player
        .mission_journal
        .get_current_tasks()
        .iter()
        .any(|t| t.get_mission_def().mission_id == mission_id);
    let completed = player.mission_journal.is_mission_completed(mission_id)?;
    let giver = task.prereq_npc_type.and_then(|ty| {
        state
            .entity_map
            .get_npc_ids()
            .filter_map(|id| state.get_npc(id).ok())
            .filter(|n| {
                n.ty == ty
                    && n.instance_id.channel_num == inst.channel_num
                    && n.instance_id.map_num == ID_OVERWORLD
                    && n.private_owner.is_none()
                    && !n.summoned
            })
            .min_by_key(|n| n.get_position().distance_to(&origin))
            .map(Entity::get_position)
    });
    if !active {
        let escort = if let Some(ty) = task.obj_escort_npc_type {
            state
                .entity_map
                .get_npc_ids()
                .filter_map(|id| state.get_npc(id).ok())
                .filter(|n| {
                    n.ty == ty && n.instance_id == inst && !n.is_dead() && n.visible_to(player)
                })
                .min_by_key(|n| n.get_position().distance_to(&origin))
                .map(|n| n.id)
                .ok_or_else(|| invalid("Escort NPC not available in this instance"))?
        } else {
            0
        };
        let journal = player.mission_journal.clone();
        if completed {
            state
                .get_player_mut(pc)?
                .mission_journal
                .clear_mission_completed(mission_id)?;
        }
        let req = sP_CL2FE_REQ_PC_TASK_START {
            iTaskNum: task.task_id,
            iNPC_ID: 0,
            iEscortNPC_ID: escort,
        };
        if let Err(e) = super::mission::start_requested_task(&req, client, state, true) {
            state.get_player_mut(pc)?.mission_journal = journal;
            return Err(e);
        }
    }
    if let Some(pos) = giver {
        super::gm::gm_warp(client, state, pc, pos)?;
        return Ok(true);
    }
    Ok(false)
}

fn same_square(row: &Placement, map: u32, pos: Position) -> bool {
    row.map == map
        && row.x.div_euclid(MAP_SQUARE_SIZE) == pos.x.div_euclid(MAP_SQUARE_SIZE)
        && row.y.div_euclid(MAP_SQUARE_SIZE) == pos.y.div_euclid(MAP_SQUARE_SIZE)
}

fn editable(state: &ShardServerState, row: &Placement) -> FFResult<()> {
    for channel in 1..=config_get().shard.num_channels.get() {
        let Some(slot) = state
            .entity_map
            .editor
            .live
            .get(&(channel, row.key.clone()))
        else {
            continue;
        };
        for id in &slot.ids {
            match *id {
                EntityID::NPC(id) => {
                    let npc = state.get_npc(id)?;
                    if npc.mission_escort.is_some()
                        || !npc.interacting_pcs.is_empty()
                        || npc.target_id.is_some()
                        || npc.is_dead()
                    {
                        return Err(invalid("NPC is busy, in combat or dead"));
                    }
                }
                EntityID::Egg(id) if !state.get_egg(id)?.is_live() => {
                    return Err(invalid("Egg is respawning"))
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn execute(
    mut req: Request,
    client: &FFClient,
    state: &mut ShardServerState,
) -> FFResult<(Vec<Value>, bool)> {
    let pc = client.get_player_id()?;
    let player = state.get_player(pc)?;
    let inst = player.instance_id;
    let pos = player.get_position();
    let angle = player.get_rotation();
    let uid = player.get_uid();
    let mut result = Vec::new();
    if player.perms > CN_ACCOUNT_LEVEL__DEVELOPER as i16 {
        return Err(invalid("Access denied"));
    }
    if matches!(req.action.as_str(), "routes" | "saveRoute" | "renameRoute" | "playRoute") {
        return routes::execute(req, client, state);
    }
    if matches!(req.action.as_str(), "achievement" | "resetAchievement" | "updateAchievement" | "deleteAchievement") {
        achievements::edit(state, pc, req, client)?;
        return Ok((result, false));
    }
    if req.action == "start" {
        return Ok((result, restart(state, client, pc, req.mission)?));
    }
    if matches!(req.action.as_str(), "mission" | "dialogue") {
        let mut next = state.entity_map.editor.changes.clone();
        let packet = if req.action == "dialogue" {
            req.dialogue.validate()?;
            let packet = encode(P_FE2CL_NPC_DIALOGUE_EDIT, &req.dialogue)?;
            next.dialogues.insert(req.dialogue.ty, req.dialogue);
            packet
        } else {
            req.edit.validate()?;
            let packet = encode(P_FE2CL_MISSION_EDIT, &req.edit)?;
            let owner = if req.edit.field == "title" {
                -tdata_get().get_task_definition(req.edit.task)?.mission_id
            } else {
                req.edit.task
            };
            next.missions
                .insert(format!("{}:{}", owner, req.edit.field), req.edit);
            packet
        };
        state.entity_map.editor.save(next)?;
        for id in state.entity_map.get_player_ids() {
            if let Some(client) = state.get_player(id)?.get_client() {
                client.send_payload(packet.clone());
            }
        }
        return Ok((result, false));
    }
    if player.perms > CN_ACCOUNT_LEVEL__GM as i16 {
        return Err(invalid("GM permission required"));
    }
    if req.action == "catalog" {
        for (ty, group, boss) in tdata_get().editor_catalog() {
            result
                .push(json!({"ty":ty,"group":group,"kind":if group == -1 {1}else{2},"boss":boss}));
        }
        return Ok((result, false));
    }
    if inst.instance_num.is_some() {
        return Err(invalid("Cannot edit private instances"));
    }
    let channel = inst.channel_num;
    let editor = &state.entity_map.editor;
    let mut changes = Vec::new();
    match req.action.as_str() {
        "nearby" | "waypoints" => {
            for ((ch, _), slot) in &editor.live {
                if *ch == channel
                    && (if req.action == "waypoints" {
                        slot.row.ty == req.row.ty
                            && slot.row.kind == 0
                            && !slot.temporary
                            && slot.row.map == inst.map_num
                    } else {
                        same_square(&slot.row, inst.map_num, pos)
                    })
                    && slot
                        .ids
                        .iter()
                        .all(|id| state.entity_map.get_entity_raw(*id).is_some())
                {
                    let mut row = json!(&slot.row);
                    row["temporary"] = json!(slot.temporary);
                    result.push(row);
                }
            }
            return Ok((result, false));
        }
        "summon" | "add" => {
            if !(1..=100).contains(&req.count) {
                return Err(invalid("Count must be between 1 and 100"));
            }
            let mut row = Placement {
                kind: req.row.kind,
                ty: req.row.ty,
                group: req.row.group,
                map: inst.map_num,
                ..Default::default()
            };
            if req.action == "summon" {
                row.set_pos(pos, angle);
            } else {
                row.set_pos(req.row.pos(), req.row.angle);
            }
            row.validate()?;
            for _ in 0..req.count {
                row.key = format!("new:{}", uuid::Uuid::new_v4());
                changes.push(row.clone());
            }
            if req.action == "summon" {
                for row in &changes {
                    spawn(state, row, channel, true)?;
                }
                state
                    .entity_map
                    .editor
                    .last
                    .insert(uid, changes.into_iter().map(|row| row.key).collect());
                invalidate_maps(state);
                return Ok((result, false));
            }
        }
        "persist" => {
            let keys = editor
                .last
                .get(&uid)
                .ok_or_else(|| invalid("No recent summon"))?;
            for key in keys {
                let slot = editor
                    .live
                    .get(&(channel, key.clone()))
                    .filter(|s| s.temporary && s.row.map == inst.map_num)
                    .ok_or_else(|| invalid("Last summon is no longer available here"))?;
                editable(state, &slot.row)?;
                changes.push(slot.row.clone());
            }
        }
        "move" | "moveWaypoint" | "delete" | "goto" | "assignRoute" => {
            let slot = editor
                .live
                .get(&(channel, std::mem::take(&mut req.row.key)))
                .filter(|s| {
                    s.row.revision == req.row.revision
                        && if req.action == "moveWaypoint"
                            || req.action == "goto" && req.edit.waypoint > 0
                        {
                            s.row.ty == req.edit.waypoint
                                && s.row.kind == 0
                                && !s.temporary
                                && s.row.map == inst.map_num
                        } else {
                            same_square(&s.row, inst.map_num, pos)
                        }
                })
                .ok_or_else(|| invalid("Placement has changed; refresh the list"))?;
            let mut row = slot.row.clone();
            if req.action == "goto" {
                if inst.map_num != ID_OVERWORLD {
                    return Err(invalid("Destination is not in the overworld"));
                }
                let pos = slot
                    .ids
                    .last()
                    .and_then(|id| state.entity_map.get_entity_raw(*id))
                    .map(Entity::get_position)
                    .unwrap_or(row.pos());
                super::gm::gm_warp(client, state, pc, pos)?;
                return Ok((result, true));
            }
            editable(state, &row)?;
            if req.action == "delete" {
                row.deleted = true;
                if slot.temporary {
                    apply(state, &row, true)?;
                    invalidate_maps(state);
                    return Ok((result, false));
                }
            } else {
                if slot.temporary {
                    return Err(invalid("Make this summon permanent before editing"));
                }
                if req.action == "assignRoute" {
                    if row.kind != 0 {
                        return Err(invalid("Expected an individual NPC"));
                    }
                    let path = routes::resolve(&editor.changes, &req.route.key, row.map)?;
                    row.set_pos(path.get_points()[0].pos, row.angle);
                    row.route = req.route.key;
                } else {
                    row.set_pos(req.row.pos(), req.row.angle);
                }
                if !(0..MAP_SIZE).contains(&row.x)
                    || !(0..MAP_SIZE).contains(&row.y)
                    || !(-1_000_000..=1_000_000).contains(&row.z)
                {
                    return Err(invalid("Coordinates out of bounds"));
                }
            }
            row.revision += 1;
            changes.push(row);
        }
        _ => return Err(invalid("Unknown editor action")),
    }
    let mut next = state.entity_map.editor.changes.clone();
    for row in &changes {
        if !row.deleted && !row.route.is_empty() {
            routes::assigned_path(row, &next)?;
        }
        if row.deleted && row.key.starts_with("new:") {
            next.placements.remove(&row.key);
            next.npc_slots.remove(&row.key);
        } else {
            next.placements.insert(row.key.clone(), row.clone());
        }
    }
    next.prepare_npc_slots()?;
    state.entity_map.editor.save(next)?;
    for row in &changes {
        apply(state, row, true)?;
    }
    if req.action == "persist" {
        state.entity_map.editor.last.remove(&uid);
    }
    invalidate_maps(state);
    Ok((result, false))
}

pub(crate) fn handle(pkt: Packet, client: &FFClient, state: &mut ShardServerState) -> FFResult<()> {
    let req: Request = serde_json::from_slice(&pkt.read_bytes()[4..])
        .map_err(|_| invalid("Malformed world edit"))?;
    let id = req.id;
    let (rows, warped) = match execute(req, client, state) {
        Ok(value) => value,
        Err(error) => {
            let reason: String = error.get_msg().chars().take(256).collect();
            client.send_payload(encode(
                P_FE2CL_WORLD_EDIT_REPLY,
                &json!({"id":id,"error":reason}),
            )?);
            return Ok(());
        }
    };
    let mut chunks = rows.chunks(12).peekable();
    loop {
        let part = chunks.next().unwrap_or(&[]);
        let more = chunks.peek().is_some();
        client.send_payload(encode(
            P_FE2CL_WORLD_EDIT_REPLY,
            &json!({"id":id,"more":more,"rows":part,"warped":warped}),
        )?);
        if !more {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{net::ClientMessage, server::shard::xdt_identity_tests::fixture};
    struct IsolatedFile(PathBuf);
    impl IsolatedFile {
        fn new() -> Self {
            let folder = PathBuf::from("target/admin-editor-tests");
            fs::create_dir_all(&folder).unwrap();
            Self(folder.join(format!("{}.json", uuid::Uuid::new_v4())))
        }
    }
    impl Drop for IsolatedFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn request(value: Value) -> Request {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn editor_authorizes_every_operation_and_correlates_denials() {
        let (mut state, clients, mut rx) = fixture();
        let client = &clients[&1];
        state.get_player_mut(1).unwrap().perms = 99;
        for action in [
            "catalog",
            "nearby",
            "waypoints",
            "summon",
            "persist",
            "add",
            "delete",
            "move",
            "moveWaypoint",
            "goto",
            "mission",
            "start",
            "routes",
            "saveRoute",
            "renameRoute",
            "playRoute",
            "assignRoute",
            "achievement",
            "resetAchievement",
            "updateAchievement",
            "deleteAchievement",
        ] {
            let pkt = encode(P_CL2FE_WORLD_EDIT, &json!({"action":action,"id":43})).unwrap();
            handle(pkt, client, &mut state).unwrap();
            let ClientMessage::SendPacket(reply) = rx.try_recv().unwrap() else {
                panic!()
            };
            assert_eq!(reply.id(), P_FE2CL_WORLD_EDIT_REPLY);
            let value: Value = serde_json::from_slice(&reply.read_bytes()[4..]).unwrap();
            assert_eq!(value["id"], 43);
            assert_eq!(value["error"], "Access denied");
        }
        state.get_player_mut(1).unwrap().perms = 50;
        assert!(execute(
            request(json!({"action":"add","count":1,"row":{"ty":253}})),
            client,
            &mut state
        )
        .is_err());
        assert_eq!(state.entity_map.get_npc_ids().count(), 0);
    }

    #[test]
    fn named_routes_persist_play_and_drive_only_the_selected_npc() {
        let (mut state, clients, mut rx) = fixture();
        let client = &clients[&1];
        let file = IsolatedFile::new();
        restore_from(&mut state, file.0.clone());
        let pos = Position::new(390034, 371673, -5956);
        state.get_player_mut(1).unwrap().set_position(pos);
        let send =
            |state: &mut ShardServerState, v| execute(request(v), client, state).map(|r| r.0);
        let first = Position::new(pos.x + 250, pos.y, pos.z);
        let points = json!([first, pos]);
        for route in [
            json!({"name":"  ", "points":points}),
            json!({"name":"Test", "points":[first]}),
            json!({"name":"Test", "points":[first, first]}),
            json!({"name":"Test", "points":[first, Position::new(-1, 0, 0)]}),
            json!({"name":"Test", "points":points, "map":42}),
        ] {
            assert!(send(&mut state, json!({"action":"saveRoute", "route":route})).is_err());
        }
        let key = send(&mut state, json!({"action":"saveRoute","route":{
            "name":"Тест","points":points,"fast":true,"cycle":true
        }})).unwrap()[0]["key"].clone();
        send(&mut state, json!({"action":"renameRoute","route":{"key":"npc:0","name":"Работа"}})).unwrap();
        send(&mut state, json!({"action":"add", "count":1, "row":{"ty":3470,"x":pos.x,"y":pos.y,"z":pos.z}})).unwrap();
        let row = send(&mut state, json!({"action":"nearby"})).unwrap()[0].clone();
        let assignment = json!({"action":"assignRoute","row":row,"route":{"key":key}});
        send(&mut state, assignment.clone()).unwrap();
        assert!(send(&mut state, assignment).is_err());
        let (mut restored, _, _) = fixture();
        restore_from(&mut restored, file.0.clone());
        let rows = send(&mut restored, json!({"action":"routes"})).unwrap();
        assert!(rows.iter().any(|r| r["name"] == "Работа" && r["key"] == "npc:0"));
        assert!(rows.iter().any(|r| r["name"] == "Тест" && r["key"] == key));
        let id = restored.entity_map.get_npc_ids().next().unwrap();
        let npc = restored.get_npc(id).unwrap();
        assert_eq!(npc.spawn_position, first);
        let mut path = npc.path.clone().unwrap();
        assert!(path.run && path.is_cyclic());
        assert_eq!(path.get_speed(), 800);
        path.advance();
        assert_eq!(path.get_target_pos(), pos);
        path.advance();
        assert_eq!(path.get_target_pos(), first);
        let rows = send(&mut state, json!({"action":"playRoute","route":{"key":key}})).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1]["speed"], 800);
        assert_eq!(state.get_player(1).unwrap().get_position(), first);
        let mut goto = false;
        while let Ok(ClientMessage::SendPacket(packet)) = rx.try_recv() {
            if packet.id() == P_FE2CL_REP_PC_GOTO_SUCC {
                let position = packet.get::<crate::net::packet::sP_FE2CL_REP_PC_GOTO_SUCC>().unwrap();
                let x = position.iX;
                assert_eq!(x, first.x);
                goto = true;
            }
        }
        assert!(goto);

        let npc_id = state.entity_map.get_npc_ids().next().unwrap();
        for fast in [true, false] {
            if !fast {
                let slow = send(&mut state, json!({"action":"saveRoute","route":{
                    "name":"Шаг","points":points
                }})).unwrap()[0]["key"].clone();
                let row = send(&mut state, json!({"action":"nearby"})).unwrap()[0].clone();
                send(&mut state, json!({
                    "action":"assignRoute","row":row,"route":{"key":slow}
                })).unwrap();
            }
            assert!(state.entity_map.get_tickable_ids().any(|id| id == EntityID::NPC(npc_id)));
            let mut path = state.get_npc(npc_id).unwrap().path.clone().unwrap();
            path.advance();
            NPC::tick_movement_along_path(npc_id, &mut path, &mut state);
            let mut style = None;
            while let Ok(ClientMessage::SendPacket(packet)) = rx.try_recv() {
                if packet.id() == P_FE2CL_NPC_MOVE {
                    style = Some(packet.get::<crate::net::packet::sP_FE2CL_NPC_MOVE>().unwrap().iMoveStyle);
                }
            }
            assert_eq!(style, Some(i16::from(fast)));
        }
    }

    #[test]
    fn editor_trios_and_boss_escorts_are_team_placements() {
        let (mut state, clients, _) = fixture();
        let client = &clients[&1];
        let templates = tdata_get().editor_catalog();
        for (ty, boss) in [(253, false), (1154, true)] {
            let &(_, group, _) = templates
                .iter()
                .find(|r| r.0 == ty && r.1 != -1 && r.2 == boss)
                .unwrap();
            let req = request(
                json!({"action":"summon","count":1,"row":{"ty":ty,"kind":2,"group":group}}),
            );
            execute(req, client, &mut state).unwrap();
            let slot = state
                .entity_map
                .editor
                .live
                .values()
                .find(|s| s.row.ty == ty)
                .unwrap();
            assert!(slot.temporary);
            assert_eq!(slot.ids.len(), 3);
            let leader = slot.ids[2];
            for &id in &slot.ids[..2] {
                let follower = state.entity_map.get_entity::<NPC>(id).unwrap();
                let (owner, offset) = follower.tight_follow.unwrap();
                assert_eq!(owner, leader);
                assert_ne!(offset, Position::default());
                assert_eq!(follower.get_position(), slot.row.pos() + offset);
                assert_eq!(follower.ty != ty, boss);
            }
        }
        let unknown = request(
            json!({"action":"summon","count":1,"row":{"ty":253,"kind":2,"group":2147483647}}),
        );
        assert!(execute(unknown, client, &mut state).is_err());
    }

    #[test]
    fn persistent_npc_ids_survive_deletion_addition_and_restore() {
        let (mut state, clients, _) = fixture();
        let client = &clients[&1];
        let file = IsolatedFile::new();
        restore_from(&mut state, file.0.clone());
        let pos = Position::new(390034, 371673, -5956);
        state.get_player_mut(1).unwrap().set_position(pos);
        let add = json!({"action":"add", "count":2, "row":{
            "ty":3470, "x":pos.x, "y":pos.y, "z":pos.z
        }});
        execute(request(add.clone()), client, &mut state).unwrap();
        let group = tdata_get().editor_catalog().into_iter()
            .find(|&(ty, group, boss)| ty == 253 && group != -1 && !boss).unwrap().1;
        execute(request(json!({"action":"summon","count":1,"row":{"ty":253,"kind":2,"group":group}})),
            client, &mut state).unwrap();
        execute(request(json!({"action":"persist"})), client, &mut state).unwrap();
        let before: HashMap<_, _> = state.entity_map.editor.live.iter()
            .map(|(key, slot)| (key.clone(), slot.ids.clone())).collect();
        let victim = state.entity_map.editor.changes.placements.values()
            .find(|row| row.kind == 0).unwrap().clone();
        execute(request(json!({"action":"delete","row":victim})), client, &mut state).unwrap();
        execute(request(add), client, &mut state).unwrap();
        let (mut restored, _, _) = fixture();
        for _ in 0..10 {
            restored.entity_map.gen_next_npc_id();
        }
        restore_from(&mut restored, file.0.clone());
        for (key, slot) in &restored.entity_map.editor.live {
            assert_ne!(key.1, victim.key);
            assert_eq!(slot.ids, state.entity_map.editor.live[key].ids);
            if let Some(old) = before.get(key) {
                assert_eq!(&slot.ids, old);
            } else {
                assert!(!before.values().any(|ids| ids.contains(&slot.ids[0])));
            }
            if slot.row.kind == 2 {
                assert_eq!(slot.ids.len(), 3);
                for id in &slot.ids[..2] {
                    let npc = restored.entity_map.get_entity::<NPC>(*id).unwrap();
                    assert_eq!(npc.tight_follow.unwrap().0, slot.ids[2]);
                }
            }
        }
        assert_eq!(restored.entity_map.editor.live.len(), before.len() + config_get().shard.num_channels.get() as usize);
    }

    #[test]
    fn legacy_editor_placement_ids_are_assigned_once_and_conflicts_are_rejected() {
        let mut saved: Changes = serde_json::from_value(json!({
            "placements": {
                "new:b": {"key":"new:b","kind":0},
                "new:c": {"key":"new:c","kind":2},
                "new:egg": {"key":"new:egg","kind":1},
                "npc:1:2": {"key":"npc:1:2","kind":0}
            }, "missions": {}
        })).unwrap();
        saved.prepare_npc_slots().unwrap();
        assert_eq!(saved.npc_slots.len(), 2);
        let slot = saved.npc_slots["new:b"];
        let mut restored: Changes = serde_json::from_value(json!(saved)).unwrap();
        restored.placements.insert("new:a".into(), Placement { key: "new:a".into(), ..Default::default() });
        restored.prepare_npc_slots().unwrap();
        assert_eq!(restored.npc_slots["new:b"], slot);
        assert_ne!(restored.npc_slots["new:a"], slot);
        restored.npc_slots.insert("new:c".into(), slot);
        assert!(restored.prepare_npc_slots().is_err());
    }

    #[test]
    fn editor_promotes_moves_reloads_and_deletes_without_changing_the_source() {
        let (mut state, clients, _) = fixture();
        let client = &clients[&1];
        let file = IsolatedFile::new();
        let pos = Position::new(390034, 371673, -5956);
        state.get_player_mut(1).unwrap().set_position(pos);
        let send =
            |state: &mut ShardServerState, v| execute(request(v), client, state).map(|r| r.0);
        send(
            &mut state,
            json!({"action":"summon","count":1,"row":{"ty":3470}}),
        )
        .unwrap();
        assert!(send(&mut state, json!({"action":"persist"})).is_err());
        assert!(state.entity_map.editor.live.values().all(|s| s.temporary));
        restore_from(&mut state, file.0.clone());
        send(&mut state, json!({"action":"persist"})).unwrap();
        assert!(send(&mut state, json!({"action":"persist"})).is_err());
        let rows = send(&mut state, json!({"action":"nearby"})).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["temporary"], false);
        let mut row = rows[0].clone();
        row["angle"] = json!(-90);
        row["x"] = json!(pos.x + 60);
        send(&mut state, json!({"action":"move","row":row})).unwrap();
        assert!(send(&mut state, json!({"action":"delete","row":row})).is_err());
        let (mut restored, _, _) = fixture();
        restore_from(&mut restored, file.0.clone());
        let id = restored.entity_map.get_npc_ids().next().unwrap();
        let npc = restored.get_npc(id).unwrap();
        assert_eq!(npc.spawn_position.x, pos.x + 60);
        assert_eq!(npc.get_rotation(), 270);
        assert!(!npc.summoned);
        restored.get_player_mut(1).unwrap().set_position(pos);
        let rows = send(&mut restored, json!({"action":"nearby"})).unwrap();
        send(&mut restored, json!({"action":"delete","row":rows[0]})).unwrap();
        assert!(restored.entity_map.editor.live.is_empty());
        assert!(
            serde_json::from_slice::<Changes>(&fs::read(&file.0).unwrap())
                .unwrap()
                .placements
                .is_empty()
        );
    }

    #[test]
    fn defeat_achievement_uses_the_mob_type_and_freezes_after_unlock() {
        let (mut state, clients, mut rx) = fixture();
        let file = IsolatedFile::new();
        restore_from(&mut state, file.0.clone());
        let item = json!({
            "key": "565589c75b7b4ee1ae1ca7571d95be11", "title": "First victory",
            "description": "", "icon": 0, "secret": false,
            "defeat": true, "npc": 249, "comparison": 0, "value": 1
        });
        let add = request(json!({"action":"achievement","achievement":item}));
        execute(add, &clients[&1], &mut state).unwrap();
        let origin = state.get_player(1).unwrap().get_position();
        for id in [901, 902] {
            let mob = NPC::new(id, 249, origin, 0, InstanceID::default()).unwrap();
            state.entity_map.track(Box::new(mob), TickMode::WhenLoaded);
            crate::helpers::on_mob_defeated(id, EntityID::Player(1), &mut state, &mut rand::thread_rng()).unwrap();
        }
        let mut notifications = 0;
        while let Ok(ClientMessage::SendPacket(packet)) = rx.try_recv() {
            if packet.id() != P_FE2CL_ACHIEVEMENT { continue; }
            let update: Value = serde_json::from_slice(&packet.read_bytes()[4..]).unwrap();
            if update["notify"] == true {
                notifications += 1;
                assert_eq!(update["count"], 1);
                assert_eq!(update["unlocked"], true);
            }
        }
        assert_eq!(notifications, 1);
    }

    #[test]
    fn achievement_edits_keep_progress_and_delete_persistently() {
        let (mut state, clients, mut rx) = fixture();
        let file = IsolatedFile::new();
        restore_from(&mut state, file.0.clone());
        let client = &clients[&1];
        let mut item = json!({
            "key": "565589c75b7b4ee1ae1ca7571d95be11", "title": "Talk",
            "description": "Hidden text", "secretDescription": true, "icon": 0, "secret": false,
            "defeat": false, "npc": 1982, "comparison": 0, "value": 2
        });
        let edit = |action: &str, data: &Value| request(json!({"action":action,"achievement":data}));
        let mut read = || {
            let ClientMessage::SendPacket(update) = rx.try_recv().unwrap() else { panic!() };
            assert_eq!(update.id(), P_FE2CL_ACHIEVEMENT);
            serde_json::from_slice::<Value>(&update.read_bytes()[4..]).unwrap()
        };
        assert!(execute(edit("updateAchievement", &item), client, &mut state).is_err());
        execute(edit("achievement", &item), client, &mut state).unwrap();
        assert_eq!(read()["achievement"]["description"], "Hidden text");
        state.get_player_mut(1).unwrap().perms = 99;
        achievements::record(&mut state, 1, 1982, false);
        assert_eq!(read()["achievement"]["description"], "");
        state.get_player_mut(1).unwrap().perms = 50;
        let stale = item.clone();
        item["title"] = json!("Edited title");
        execute(edit("updateAchievement", &item), client, &mut state).unwrap();
        let update = read();
        assert_eq!(update["count"], 1);
        assert_eq!(update["achievement"]["title"], "Edited title");
        assert!(!update["notify"].as_bool().unwrap());
        assert!(execute(edit("deleteAchievement", &stale), client, &mut state).is_err());
        achievements::record(&mut state, 1, 1982, false);
        let earned = read();
        assert!(earned["unlockedAt"].as_u64().unwrap() > 0);
        assert_eq!(earned["achievement"]["description"], "Hidden text");
        let progress = state.get_player(1).unwrap().achievements.saved();
        state.get_player_mut(1).unwrap().achievements.restore(progress).unwrap();
        achievements::sync(&state, 1, client).unwrap();
        assert_eq!(read()["unlockedAt"], earned["unlockedAt"]);
        item["value"] = json!(10000);
        assert!(execute(edit("updateAchievement", &item), client, &mut state).is_err());
        item["value"] = json!(9999);
        item["npc"] = json!(249);
        item["defeat"] = json!(true);
        execute(edit("updateAchievement", &item), client, &mut state).unwrap();
        assert_eq!(read()["count"], 0);
        execute(edit("deleteAchievement", &item), client, &mut state).unwrap();
        let deleted = read();
        assert_eq!(deleted["deleted"], true);
        assert_eq!(deleted["achievement"]["key"], item["key"]);
        assert!(execute(edit("deleteAchievement", &item), client, &mut state).is_err());
        let (mut restored, _, _) = fixture();
        restore_from(&mut restored, file.0.clone());
        assert!(restored.entity_map.editor.changes.achievements.is_empty());
    }

    #[test]
    fn achievements_are_private_until_earned_and_reset_only_for_the_owner() {
        let (mut state, clients, mut rx) = fixture();
        let file = IsolatedFile::new();
        restore_from(&mut state, file.0.clone());
        let client = &clients[&1];
        let item = json!({
            "key": "565589c75b7b4ee1ae1ca7571d95be11", "title": "Первый разговор",
            "description": "Поздороваться дважды", "icon": 1, "secret": true,
            "defeat": false, "npc": 1982, "comparison": 1, "value": 1
        });
        let add = json!({"action":"achievement","achievement":item});
        execute(request(add.clone()), client, &mut state).unwrap();
        let mut read = || {
            let ClientMessage::SendPacket(update) = rx.try_recv().ok()? else { panic!() };
            assert_eq!(update.id(), P_FE2CL_ACHIEVEMENT);
            Some(serde_json::from_slice::<Value>(&update.read_bytes()[4..]).unwrap())
        };
        assert_eq!(read().unwrap()["count"], 0);
        state.get_player_mut(1).unwrap().perms = 99;
        achievements::sync(&state, 1, client).unwrap();
        achievements::record(&mut state, 1, 1982, true);
        achievements::record(&mut state, 1, 1982, false);
        assert!(read().is_none());
        achievements::record(&mut state, 1, 1982, false);
        let unlock = read().unwrap();
        assert_eq!(unlock["notify"], true);
        assert_eq!(unlock["count"], 2);
        achievements::record(&mut state, 1, 1982, false);
        assert!(read().is_none());
        let saved = state.get_player(1).unwrap().achievements.saved();
        let (mut restored, _, _) = fixture();
        restore_from(&mut restored, file.0.clone());
        restored.get_player_mut(1).unwrap().achievements.restore(saved).unwrap();
        achievements::sync(&restored, 1, client).unwrap();
        let snapshot = read().unwrap();
        assert_eq!(snapshot["unlocked"], true);
        assert_eq!(snapshot["notify"], false);
        let reset = json!({"action":"resetAchievement","achievement":item});
        assert!(execute(request(reset.clone()), client, &mut state).is_err());
        execute(request(reset), client, &mut restored).unwrap();
        assert_eq!(read().unwrap()["count"], 0);
        achievements::sync(&state, 1, client).unwrap();
        assert_eq!(read().unwrap()["unlocked"], true);
        let mut conflict = add;
        conflict["achievement"]["value"] = json!(2);
        assert!(execute(request(conflict), client, &mut restored).is_err());
    }

    #[test]
    fn dialogue_edits_are_type_scoped_persistent_and_visible_on_login() {
        let (mut state, clients, mut rx) = fixture();
        let file = IsolatedFile::new();
        restore_from(&mut state, file.0.clone());
        let client = &clients[&1];
        let edit = json!({"ty":719, "en":" ", "ru":"Слезай!", "airborne":true});
        let msg = json!({"action":"dialogue","dialogue":edit});
        execute(request(msg.clone()), client, &mut state).unwrap();
        let (mut restored, _, _) = fixture();
        restore_from(&mut restored, file.0.clone());
        restored.entity_map.editor.sync_edits(client).unwrap();
        for _ in 0..2 {
            let ClientMessage::SendPacket(update) = rx.try_recv().unwrap() else { panic!() };
            assert_eq!(update.id(), P_FE2CL_NPC_DIALOGUE_EDIT);
            let value: Value = serde_json::from_slice(&update.read_bytes()[4..]).unwrap();
            assert_eq!(value, edit);
        }
        let mut bad = msg.clone();
        bad["dialogue"]["ty"] = json!(59);
        assert!(execute(request(bad), client, &mut state).is_err());
        let mut oversized = msg;
        oversized["dialogue"]["ru"] = json!("ж".repeat(241));
        assert!(execute(request(oversized), client, &mut state).is_err());
        assert_eq!(state.entity_map.editor.changes.dialogues.len(), 1);
    }

    #[test]
    fn editor_text_is_bilingual_durable_and_framed() {
        let (mut state, clients, mut rx) = fixture();
        let file = IsolatedFile::new();
        restore_from(&mut state, file.0.clone());
        let client = &clients[&1];
        let task = tdata_get().get_mission_definition(3).unwrap().first_task_id;
        let edit = json!({"field":"title","task":task,"en":"A test","ru":"Проверка"});
        let msg = json!({"action":"mission","edit":edit,"id":7});
        handle(
            encode(P_CL2FE_WORLD_EDIT, &msg).unwrap(),
            client,
            &mut state,
        )
        .unwrap();
        let ClientMessage::SendPacket(update) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(update.id(), P_FE2CL_MISSION_EDIT);
        let value: Value = serde_json::from_slice(&update.read_bytes()[4..]).unwrap();
        assert_eq!(value["ru"], "Проверка");
        assert_eq!(value["en"], "A test");
        let (mut restored, _, _) = fixture();
        restore_from(&mut restored, file.0.clone());
        assert_eq!(restored.entity_map.editor.changes.missions.len(), 1);
        let bad = json!({"action":"mission","edit":{"task":task,"field":"waypoint","waypoint":-1}});
        assert!(execute(request(bad), client, &mut state).is_err());
        assert!(encode(P_CL2FE_WORLD_EDIT, &json!({"padding":"x".repeat(4092)})).is_err());
    }

    fn start_next_task(client: &FFClient, state: &mut ShardServerState, task: i32) -> FFResult<()> {
        let request = sP_CL2FE_REQ_PC_TASK_START {
            iTaskNum: task,
            iNPC_ID: 0,
            iEscortNPC_ID: 0,
        };
        crate::server::shard::mission::task_start(
            Packet::new(P_CL2FE_REQ_PC_TASK_START, &request)?,
            client,
            state,
        )
    }

    fn place_mission_contact(state: &mut ShardServerState, ty: i32, pos: Position) -> i32 {
        let mut point = Placement {
            ty,
            key: format!("new:{ty}"),
            ..Default::default()
        };
        point.set_pos(pos, 0);
        let changes = &mut state.entity_map.editor.changes;
        changes.placements.insert(point.key.clone(), point.clone());
        changes.prepare_npc_slots().unwrap();
        spawn(state, &point, 1, false).unwrap();
        let EntityID::NPC(id) = state.entity_map.editor.live[&(1, point.key)].ids[0] else {
            panic!("expected an NPC");
        };
        id
    }

    #[test]
    fn editor_mission_follows_only_earned_stages_without_rechecking_offer_requirements() {
        use crate::net::{packet::sP_CL2FE_REQ_PC_TASK_END, ClientMap};
        use crate::server::shard::mission;

        let (mut state, clients, _rx) = fixture();
        let client = &clients[&1];
        let mut contacts = HashMap::new();
        for ty in [701, 713, 707] {
            let id = place_mission_contact(&mut state, ty, Position::new(340000, 220000, -5100));
            contacts.insert(ty, id);
        }
        let end = |state: &mut ShardServerState, task, contact| {
            let request = sP_CL2FE_REQ_PC_TASK_END {
                iTaskNum: task,
                iNPC_ID: contacts[&contact],
                iEscortNPC_ID: 0,
                iBox1Choice: 0,
                iBox2Choice: 0,
            };
            mission::task_end(
                Packet::new(P_CL2FE_REQ_PC_TASK_END, &request)?,
                &ClientMap::new(1, &clients),
                state,
            )
        };

        // All three delivery stages repeat the level 7 and mission 3 prerequisites.
        // The editor starts the first one on a fresh level 1 character.
        execute(request(json!({"action":"start","mission":4})), client, &mut state).unwrap();
        assert_eq!(state.get_player(1).unwrap().get_quest_item_count(34), 1);
        assert!(start_next_task(client, &mut state, 45).is_err());
        assert!(end(&mut state, 44, 707).is_err());
        end(&mut state, 44, 713).unwrap();
        assert!(start_next_task(client, &mut state, 46).is_err());
        state.get_player_mut(1).unwrap().perms = 99;
        assert!(start_next_task(client, &mut state, 45).is_err());
        state.get_player_mut(1).unwrap().perms = 50;
        start_next_task(client, &mut state, 45).unwrap();
        let player = state.get_player_mut(1).unwrap();
        let saved = player.native_stage.serialize().unwrap();
        player.native_stage = crate::mission_stage::PlayerStage::load(&saved).unwrap();
        end(&mut state, 45, 707).unwrap();
        start_next_task(client, &mut state, 46).unwrap();
        end(&mut state, 46, 701).unwrap();
        assert!(end(&mut state, 46, 701).is_err());
        let player = state.get_player(1).unwrap();
        assert_eq!(player.get_quest_item_count(34), 0);
        assert!(player.native_stage.editor_missions.is_empty());
        assert!(player.mission_journal.is_mission_completed(4).unwrap());
        assert!(!player.mission_journal.is_mission_completed(3).unwrap());
    }

    #[test]
    fn editor_retry_survives_stage_reset_but_not_abandonment() {
        use crate::net::packet::sP_CL2FE_REQ_PC_TASK_STOP;
        use crate::server::shard::mission;

        let (mut state, clients, _rx) = fixture();
        let client = &clients[&1];
        restart(&mut state, client, 1, 5).unwrap();
        for (from, to) in [(25, 26), (26, 500)] {
            let journal = &mut state.get_player_mut(1).unwrap().mission_journal;
            journal.complete_task(from).unwrap();
            start_next_task(client, &mut state, to).unwrap();
        }
        let journal = &mut state.get_player_mut(1).unwrap().mission_journal;
        journal.fail_task(500, crate::error::codes::TaskEndErr::TimeLimitExceeded).unwrap();
        crate::mission_stage::reset(&mut state, 1, 5);
        assert!(start_next_task(client, &mut state, 26).is_err());
        start_next_task(client, &mut state, 27).unwrap();
        let stop = sP_CL2FE_REQ_PC_TASK_STOP { iTaskNum: 27 };
        let packet = Packet::new(P_CL2FE_REQ_PC_TASK_STOP, &stop).unwrap();
        mission::task_stop(packet, client, &mut state).unwrap();
        let player = state.get_player_mut(1).unwrap();
        assert!(player.native_stage.editor_missions.is_empty());

        // A normally acquired mission on the same developer account gets no exemption.
        let first = tdata_get().get_task_definition(25).unwrap();
        let level = player.get_level();
        player.mission_journal.start_task(first.into(), level).unwrap();
        player.mission_journal.complete_task(25).unwrap();
        assert!(start_next_task(client, &mut state, 26).is_err());
    }

    #[test]
    fn editor_restarts_completed_missions_at_giver_and_rejects_full_journals_atomically() {
        let (mut state, clients, _) = fixture();
        let client = &clients[&1];
        let origin = Position::new(340000, 220000, -5100);
        place_mission_contact(&mut state, 701, origin);
        state
            .get_player_mut(1)
            .unwrap()
            .mission_journal
            .set_mission_completed(3)
            .unwrap();
        assert!(restart(&mut state, client, 1, 3).unwrap());
        let player = state.get_player(1).unwrap();
        assert_eq!(player.get_position(), origin);
        assert!(!player.mission_journal.is_mission_completed(3).unwrap());
        let first = tdata_get().get_mission_definition(3).unwrap().first_task_id;
        assert_eq!(player.mission_journal.get_current_task_ids(), vec![first]);
        // An already active quest only teleports, never reapplies task grants.
        assert!(restart(&mut state, client, 1, 3).unwrap());
        for mission in [4, 5, 6] {
            restart(&mut state, client, 1, mission).unwrap();
        }
        let journal = &mut state.get_player_mut(1).unwrap().mission_journal;
        journal.set_mission_completed(7).unwrap();
        let ids = journal.get_current_task_ids();
        assert!(restart(&mut state, client, 1, 7).is_err());
        let journal = &state.get_player(1).unwrap().mission_journal;
        assert!(journal.is_mission_completed(7).unwrap());
        assert_eq!(ids, journal.get_current_task_ids());
    }

    #[test]
    fn finders_white_egg_can_be_placed_and_reloaded_by_the_gm_editor() {
        let (mut state, clients, _) = fixture();
        let client = &clients[&1];
        let file = IsolatedFile::new();
        restore_from(&mut state, file.0.clone());
        let send = |state: &mut ShardServerState, value|
            execute(request(value), client, state).map(|result| result.0).unwrap();
        let catalog = send(&mut state, json!({"action":"catalog"}));
        assert!(catalog.iter().any(|row| row["kind"] == 1 && row["ty"] == 141));
        send(&mut state, json!({"action":"summon","count":1,"row":{"kind":1,"ty":141}}));
        send(&mut state, json!({"action":"persist"}));
        let (mut restored, _, _) = fixture();
        restore_from(&mut restored, file.0.clone());
        let rows = send(&mut restored, json!({"action":"nearby"}));
        assert!(rows.iter().any(|row| row["kind"] == 1 && row["ty"] == 141
            && row["temporary"] == false));
        let spawn = restored.entity_map.editor.live.values().next().unwrap();
        let egg = restored.entity_map.get_entity::<Egg>(spawn.ids[0]).unwrap();
        assert!(egg.prize.is_some());
        assert!(!egg.visible_to(restored.get_player(1).unwrap()));
    }

    #[test]
    fn editor_eggs_are_single_use_until_persisted_and_bad_writes_leave_placement_untouched() {
        let (mut state, clients, _) = fixture();
        let client = &clients[&1];
        let file = IsolatedFile::new();
        let (ty, _, _) = tdata_get()
            .editor_catalog()
            .into_iter()
            .find(|r| r.1 == -1)
            .unwrap();
        let cmd = request(json!({"action":"summon","count":1,"row":{"kind":1,"ty":ty}}));
        execute(cmd, client, &mut state).unwrap();
        let egg_id =
            |state: &ShardServerState| state.entity_map.editor.live.values().next().unwrap().ids[0];
        let original = egg_id(&state);
        assert!(state
            .entity_map
            .get_entity::<Egg>(original)
            .unwrap()
            .is_summoned());
        state.entity_map.editor.file = Some(file.0.join("missing.json"));
        assert!(execute(request(json!({"action":"persist"})), client, &mut state).is_err());
        assert_eq!(egg_id(&state), original);
        assert!(state.entity_map.editor.changes.placements.is_empty());
        state.entity_map.editor.file = Some(file.0.clone());
        execute(request(json!({"action":"persist"})), client, &mut state).unwrap();
        let saved = egg_id(&state);
        assert!(!state
            .entity_map
            .get_entity::<Egg>(saved)
            .unwrap()
            .is_summoned());
        assert_ne!(saved, original);
        state.entity_map.untrack(original);
        assert_eq!(egg_id(&state), saved);
    }
}
