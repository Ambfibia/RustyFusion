#![allow(clippy::needless_range_loop)]

use std::{
    alloc::{self, Layout},
    collections::{HashMap, HashSet},
    fmt::{Display, Formatter},
    time::Instant,
};

use crate::{
    config::config_get,
    defines::ID_OVERWORLD,
    entity::{Entity, EntityID, Player, NPC},
    error::{log, panic_log, FFError, FFResult, Severity},
    net::FFClient,
    Position,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InstanceID {
    pub channel_num: u8,
    pub map_num: u32,
    pub instance_num: Option<u32>,
}
impl Default for InstanceID {
    fn default() -> Self {
        Self {
            channel_num: 1,
            map_num: ID_OVERWORLD,
            instance_num: None,
        }
    }
}
impl Display for InstanceID {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}/{}:{}",
            self.channel_num,
            self.map_num,
            self.instance_num
                .map(|id| id.to_string())
                .unwrap_or("None".to_string())
        )
    }
}

pub const MAP_SQUARE_COUNT: i32 = 16; // how many map squares there are in each direction
pub const NCHUNKS: usize = MAP_SQUARE_COUNT as usize * 8; // 16 map squares with side lengths of 8 chunks
pub const MAP_SQUARE_SIZE: i32 = 51200;
pub const MAP_SIZE: i32 = MAP_SQUARE_SIZE * MAP_SQUARE_COUNT; // top corner of (16, 16)
pub const CHUNK_SIZE: usize = MAP_SIZE as usize / NCHUNKS;

pub fn world_pos_to_chunk_pos(pos: Position) -> (i32, i32) {
    (
        (pos.x * NCHUNKS as i32) / MAP_SIZE,
        (pos.y * NCHUNKS as i32) / MAP_SIZE,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChunkCoords {
    pub i: InstanceID,
    pub x: i32,
    pub y: i32,
}
impl ChunkCoords {
    pub fn from_pos_inst(pos: Position, instance_id: InstanceID) -> Self {
        let (x, y) = world_pos_to_chunk_pos(pos);
        Self {
            x,
            y,
            i: instance_id,
        }
    }
}
impl Display for ChunkCoords {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "({}, {}, {})", self.x, self.y, self.i)
    }
}

fn get_visibility_range() -> usize {
    config_get().shard.visibility_range.get()
}

#[derive(Debug, Clone, Copy)]
pub enum TickMode {
    Always,
    WhenLoaded,
    Never,
}

struct RegistryEntry {
    entity: Box<dyn Entity>,
    chunk: Option<ChunkCoords>,
    tick_mode: TickMode,
}

struct ChunkMap {
    chunks: Box<[[Chunk; NCHUNKS]; NCHUNKS]>,
    loaded_chunk_count: usize,
    loaded_entity_count: usize,
}
impl ChunkMap {
    fn get_ids(&self) -> Vec<EntityID> {
        self.chunks
            .iter()
            .flatten()
            .flat_map(|chunk| chunk.get_all())
            .cloned()
            .collect()
    }

    fn get_player_count(&self) -> usize {
        self.chunks
            .iter()
            .flatten()
            .map(|chunk| chunk.get_player_count())
            .sum()
    }
}

pub struct EntityMap {
    pub(crate) editor: crate::server::shard::editor::WorldEditor,
    world_started: Instant,
    world_phase: i32,
    pub(crate) world_rate: Option<f32>,
    registry: HashMap<EntityID, RegistryEntry>,
    tickable: HashSet<EntityID>,
    players: HashSet<i32>,
    chunk_maps: HashMap<InstanceID, ChunkMap>,
    instances_to_cleanup: HashSet<InstanceID>,
    entities_to_cleanup: HashSet<EntityID>,
    next_pc_id: u32,
    next_npc_id: u32,
    next_slider_id: u32,
    next_egg_id: u32,
}

impl EntityMap {
    /// 0104 phase since in-game midnight, shared by every channel and instance.
    pub(crate) fn world_time_ms(&self, now: Instant) -> i32 {
        const UNITS_PER_MINUTE: u128 = 5_000;
        const UNITS_PER_DAY: u128 = 24 * 60 * UNITS_PER_MINUTE;
        const DAY_START: u128 = 6 * 60;
        const NIGHT_START: u128 = 22 * 60;
        const DAY_MS_PER_MINUTE: u128 = 250;
        const NIGHT_MS_PER_MINUTE: u128 = 7_500;
        const DAY_MS: u128 = (NIGHT_START - DAY_START) * DAY_MS_PER_MINUTE;
        const CYCLE_MS: u128 = DAY_MS + (24 * 60 - NIGHT_START + DAY_START) * NIGHT_MS_PER_MINUTE;

        let elapsed = now.duration_since(self.world_started).as_millis();
        if let Some(rate) = self.world_rate {
            let speed = f64::from(rate) * UNITS_PER_MINUTE as f64 / 1000.0;
            return ((f64::from(self.world_phase) + elapsed as f64 * speed) % UNITS_PER_DAY as f64) as i32;
        }

        // Count from dawn so the night spans midnight. Keep fractional milliseconds
        // when returning from a manual rate in the middle of a minute.
        let start = DAY_START * UNITS_PER_MINUTE;
        let day = (NIGHT_START - DAY_START) * UNITS_PER_MINUTE;
        let offset = (self.world_phase as u128 + UNITS_PER_DAY - start) % UNITS_PER_DAY;
        let anchor = offset.min(day) * DAY_MS_PER_MINUTE
            + offset.saturating_sub(day) * NIGHT_MS_PER_MINUTE;
        let cycle = (elapsed * UNITS_PER_MINUTE + anchor) % (CYCLE_MS * UNITS_PER_MINUTE);
        let phase = if cycle < DAY_MS * UNITS_PER_MINUTE {
            start + cycle / DAY_MS_PER_MINUTE
        } else {
            NIGHT_START * UNITS_PER_MINUTE
                + (cycle - DAY_MS * UNITS_PER_MINUTE) / NIGHT_MS_PER_MINUTE
        };
        (phase % UNITS_PER_DAY) as i32
    }

    pub(crate) fn set_world_time(&mut self, now: Instant, phase: i32) {
        self.world_phase = phase;
        self.world_started = now;
    }

    pub(crate) fn set_world_rate(&mut self, now: Instant, rate: Option<f32>) {
        self.set_world_time(now, self.world_time_ms(now));
        self.world_rate = rate;
    }

    pub fn get_entity<T: Entity + 'static>(&self, id: EntityID) -> Option<&T> {
        self.registry.get(&id).and_then(|entry| {
            let any_ref = entry.entity.as_ref().as_any();
            any_ref.downcast_ref()
        })
    }

    pub fn get_entity_mut<T: Entity + 'static>(&mut self, id: EntityID) -> Option<&mut T> {
        self.registry.get_mut(&id).and_then(|entry| {
            let any_ref = entry.entity.as_mut().as_any_mut();
            any_ref.downcast_mut()
        })
    }

    pub fn get_entity_raw(&self, id: EntityID) -> Option<&dyn Entity> {
        self.registry.get(&id).map(|entry| entry.entity.as_ref())
    }

    pub fn get_entity_raw_mut(&mut self, id: EntityID) -> Option<&mut dyn Entity> {
        // compiler doesn't like the use of a closure here
        match self.registry.get_mut(&id) {
            Some(entry) => Some(entry.entity.as_mut()),
            None => None,
        }
    }

    pub fn get_all_ids(&self) -> impl Iterator<Item = EntityID> + '_ {
        self.registry.keys().cloned()
    }

    pub fn get_tickable_ids(&self) -> impl Iterator<Item = EntityID> + '_ {
        self.tickable.iter().copied()
    }

    fn refresh_tick(&mut self, id: EntityID) {
        let Some(entry) = self.registry.get(&id) else { return };
        let active = match entry.tick_mode {
            TickMode::Always => true,
            TickMode::Never => false,
            // Dead mobs awaiting respawn have no chunk.
            TickMode::WhenLoaded => entry.chunk.is_none_or(|c| self.get_chunk(c).is_some_and(Chunk::is_loaded)),
        };
        if active { self.tickable.insert(id); }
        else { self.tickable.remove(&id); }
    }

    pub fn get_entity_chunk(&self, id: EntityID) -> Option<ChunkCoords> {
        self.registry.get(&id).and_then(|entry| entry.chunk)
    }

    pub fn get_around_entity(&mut self, id: EntityID) -> HashSet<EntityID> {
        let mut entities = HashSet::new();
        if let Some(coords) = self.registry.get(&id).and_then(|entry| entry.chunk) {
            for coords in Self::get_coords_around(coords, get_visibility_range()) {
                if let Some(chunk) = self.get_chunk(coords) {
                    entities.extend(chunk.get_all());
                }
            }
        }
        entities
    }

    /// Scan occupied cells in this instance independently of client visibility.
    /// The caller checks exact distance and per-player visibility.
    pub(crate) fn npcs_in_cells(&self, center: ChunkCoords, range: usize) -> impl Iterator<Item = &NPC> {
        Self::get_coords_around(center, range)
            .into_iter()
            .filter_map(|cell| self.get_chunk(cell))
            .flat_map(|chunk| chunk.get_all())
            .filter_map(|&id| match id {
                EntityID::NPC(_) => self.get_entity::<NPC>(id),
                _ => None,
            })
    }

    pub fn get_player_ids(&self) -> impl Iterator<Item = i32> + '_ {
        self.players.iter().copied()
    }

    pub fn find_players(&self, f: impl Fn(&Player) -> bool) -> Vec<i32> {
        self.get_player_ids().filter(|id| self.get_entity(EntityID::Player(*id)).is_some_and(&f)).collect()
    }

    pub fn get_npc_ids(&self) -> impl Iterator<Item = i32> + '_ {
        self.registry.keys().filter_map(|id| {
            if let EntityID::NPC(npc_id) = id {
                Some(*npc_id)
            } else {
                None
            }
        })
    }

    pub fn find_npcs(&self, f: impl Fn(&NPC) -> bool) -> Vec<i32> {
        self.registry
            .values()
            .filter_map(|entry| {
                let entity_id = entry.entity.get_id();
                if let EntityID::NPC(npc_id) = entity_id {
                    let npc = self.get_entity(entity_id).unwrap();
                    if f(npc) {
                        return Some(npc_id);
                    }
                }
                None
            })
            .collect()
    }

    pub fn validate_proximity(&self, ids: &[EntityID], range: u32) -> FFResult<()> {
        for observer in ids.iter().filter_map(|id| self.registry.get(id)).filter(|e| matches!(e.entity.get_id(), EntityID::Player(_))) {
            for target in ids.iter().filter_map(|id| self.registry.get(id)) {
                if !target.entity.visible_to(observer.entity.as_ref()) {
                    return Err(FFError::build(Severity::Warning, "Hidden NPC is not available to this player".into()));
                }
            }
        }
        let mut locations = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(entry) = self.registry.get(id) {
                locations.push((
                    entry.entity.get_position(),
                    entry.entity.get_chunk_coords().i,
                ));
            } else {
                return Err(FFError::build(
                    Severity::Warning,
                    format!("Entity with ID {:?} doesn't exist", id),
                ));
            }
        }

        for i in 0..locations.len() {
            for j in (i + 1)..locations.len() {
                let inst1 = locations[i].1;
                let inst2 = locations[j].1;
                if inst1 != inst2 {
                    return Err(FFError::build(
                        Severity::Warning,
                        format!(
                            "Entity with ID {:?} is in a different instance than entity with ID {:?} ({} != {})",
                            ids[i], ids[j], inst1, inst2
                        ),
                    ));
                }

                let pos1 = locations[i].0;
                let pos2 = locations[j].0;
                let distance = pos1.distance_to(&pos2);
                if distance > range {
                    return Err(FFError::build(
                        Severity::Warning,
                        format!(
                            "Entity with ID {:?} is too far from entity with ID {:?} ({} > {}; XYZ {:?} vs {:?}; instance {:?})",
                            ids[i], ids[j], distance, range, pos1, pos2, inst1
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Narrows a list of entity IDs down to the ones within `range` of a point
    /// in a given instance. Used to validate a projectile's blast radius.
    pub fn filter_ids_in_proximity(
        &self,
        point: Position,
        instance_id: InstanceID,
        ids: &[EntityID],
        range: u32,
    ) -> Vec<EntityID> {
        let mut within_range = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(entry) = self.registry.get(id) else {
                continue;
            };
            if entry.entity.get_chunk_coords().i != instance_id {
                continue;
            }
            if entry.entity.get_position().distance_to(&point) > range {
                continue;
            }
            within_range.push(*id);
        }
        within_range
    }

    pub fn gen_next_pc_id(&mut self) -> i32 {
        let id = self.next_pc_id;
        if id == u32::MAX {
            panic_log("Ran out of PC IDs");
        }
        self.next_pc_id += 1;
        id as i32
    }

    /// Only for transient actors, including copies in private instances.
    pub fn gen_next_npc_id(&mut self) -> i32 {
        let id = self.next_npc_id;
        if id > i32::MAX as u32 {
            panic_log("Ran out of NPC IDs");
        }
        self.next_npc_id += 1;
        id as i32
    }

    pub fn gen_next_slider_id(&mut self) -> i32 {
        let id = self.next_slider_id;
        if id == u32::MAX {
            panic_log("Ran out of slider IDs");
        }
        self.next_slider_id += 1;
        id as i32
    }

    pub fn gen_next_egg_id(&mut self) -> i32 {
        let id = self.next_egg_id;
        if id == u32::MAX {
            panic_log("Ran out of egg IDs");
        }
        self.next_egg_id += 1;
        id as i32
    }

    pub fn track(&mut self, entity: Box<dyn Entity>, tick_mode: TickMode) -> EntityID {
        let id = entity.get_id();
        if self.registry.contains_key(&id) {
            panic_log(&format!("Already tracking entity with id {:?}", id));
        }
        let entry = RegistryEntry {
            entity,
            chunk: None,
            tick_mode,
        };
        self.registry.insert(id, entry);
        if let EntityID::Player(pc) = id { self.players.insert(pc); }
        self.refresh_tick(id);
        id
    }

    pub fn untrack(&mut self, id: EntityID) -> Box<dyn Entity> {
        self.editor.untrack(id);
        if let EntityID::Player(pc) = id { self.players.remove(&pc); }
        self.tickable.remove(&id);
        self.registry
            .remove(&id)
            .unwrap_or_else(|| {
                panic_log(&format!("Entity with id {:?} already untracked", id));
            })
            .entity
    }

    pub fn mark_for_cleanup(&mut self, id: EntityID) {
        self.entities_to_cleanup.insert(id);
    }

    pub fn update(&mut self, id: EntityID, to_chunk: Option<ChunkCoords>, broadcast: bool) {
        let entry = self.registry.get_mut(&id).unwrap_or_else(|| {
            panic_log(&format!("Entity with id {:?} untracked", id));
        });
        let from_chunk = entry.chunk;
        if from_chunk == to_chunk {
            return;
        }

        let mut around_from = self.remove_from_chunk(id);
        let mut around_to = self.insert_into_chunk(id, to_chunk);
        self.refresh_tick(id);
        if matches!(id, EntityID::Player(_)) {
            // Only cells entering or leaving this player's visibility can change
            // activation. Check their final load counts to handle overlapping players.
            for &other in around_from.symmetric_difference(&around_to) {
                self.refresh_tick(other);
            }
        }
        if let Some(coords) = from_chunk {
            if to_chunk.is_none() && self.should_cleanup_instance(coords.i) {
                self.instances_to_cleanup.insert(coords.i);
            }
        }

        if !broadcast {
            return;
        }

        // Extend just the visible set, after updating activation counts. A distant
        // civilian must not activate mob AI or widen interaction and attack queries.
        self.extend_npc_view(id, from_chunk, &mut around_from);
        self.extend_npc_view(id, to_chunk, &mut around_to);
        self.extend_zone_view(id, from_chunk, &mut around_from);
        self.extend_zone_view(id, to_chunk, &mut around_to);
        // A warp can keep the same civilian in view but change whether it offers services.
        // Send a fresh interest entry (and therefore the correct settings) on the new map.
        if matches!(id, EntityID::Player(_))
            && matches!((from_chunk, to_chunk), (Some(a), Some(b)) if a.i != b.i)
        {
            around_from.retain(|other| !matches!(other, EntityID::NPC(_)) || !around_to.contains(other));
        }
        let removed = around_from.difference(&around_to);
        for e in removed {
            // us to them
            let from = self.get_entity_raw(id).unwrap();
            if let Some(from_client) = from.get_client() {
                // possible for the ID to be unregistered if the instance was cleaned up
                if let Some(to) = self.get_entity_raw(*e) {
                    if to.visible_to(from) {to.send_exit(&from_client);}
                }
            }

            // them to us
            // possible for the ID to be unregistered if the instance was cleaned up
            if let Some(from) = self.get_entity_raw(*e) {
                if let Some(from_client) = from.get_client() {
                    let to = self.get_entity_raw(id).unwrap();
                    if to.visible_to(from) {to.send_exit(&from_client);}
                }
            }
        }

        let added = around_to.difference(&around_from);
        for e in added {
            // us to them
            let from = self.get_entity_raw(id).unwrap();
            if let Some(from_client) = from.get_client() {
                let to = self.get_entity_raw(*e).unwrap();
                if to.visible_to(from) {to.send_enter_for(&from_client,from);}
            }

            // them to us
            let from = self.get_entity_raw(*e).unwrap();
            if let Some(from_client) = from.get_client() {
                let to = self.get_entity_raw(id).unwrap();
                if to.visible_to(from) {to.send_enter_for(&from_client,from);}
            }
        }

        // if let EntityID::Player(pc_id) = id {
        //     log(
        //         Severity::Debug,
        //         &match self.registry[&id].chunk {
        //             Some(coords) => format!("Moved {} to {}", pc_id, coords),
        //             None => format!("Removed {} from map", pc_id),
        //         },
        //     );
        // }
    }

    pub fn set_tick(&mut self, id: EntityID, tick_mode: TickMode) -> FFResult<()> {
        let entry = self.registry.get_mut(&id).ok_or(FFError::build(
            Severity::Warning,
            format!("Entity with ID {:?} doesn't exist", id),
        ))?;
        entry.tick_mode = tick_mode;
        self.refresh_tick(id);
        Ok(())
    }

    fn is_friendly_npc(&self, id: EntityID) -> bool {
        matches!(id, EntityID::NPC(_))
            && self.get_entity::<NPC>(id).is_some_and(|npc| npc.team == crate::enums::CombatantTeam::Friendly)
    }

    fn extend_npc_view(&self, id: EntityID, center: Option<ChunkCoords>, result: &mut HashSet<EntityID>) {
        const VIEW: usize = 30_000;
        let Some(center) = center else { return };
        let player = matches!(id, EntityID::Player(_));
        if !player && !self.is_friendly_npc(id) {
            return;
        }
        let near = get_visibility_range();
        let far = VIEW.div_ceil(CHUNK_SIZE);
        if near >= far {
            return;
        }
        // Membership only changes at chunk boundaries. Test the closest two
        // edges so a player at either edge can see at least 300 m ahead.
        for cell in Self::get_coords_around(center, far) {
            let dx = center.x.abs_diff(cell.x) as usize;
            let dy = center.y.abs_diff(cell.y) as usize;
            if dx.max(dy) <= near {
                continue;
            }
            let x = dx.saturating_sub(1) * CHUNK_SIZE;
            let y = dy.saturating_sub(1) * CHUNK_SIZE;
            if x * x + y * y > VIEW * VIEW {
                continue;
            }
            if let Some(chunk) = self.get_chunk(cell) {
                result.extend(chunk.get_all().iter().copied().filter(|other| {
                    if player { self.is_friendly_npc(*other) }
                    else { matches!(other, EntityID::Player(_)) }
                }));
            }
        }
    }

    // An infected square has a single public template and potentially many private
    // race copies. Only public placements can be seen through its boundary.
    // Keep these neighbours out of AI, mission, interaction and proximity queries.
    fn extend_zone_view(&self, id: EntityID, center: Option<ChunkCoords>, result: &mut HashSet<EntityID>) {
        let Some(center) = center else { return };
        const CHUNKS_PER_SQUARE: i32 = NCHUNKS as i32 / MAP_SQUARE_COUNT;
        let square = |cell: ChunkCoords| (cell.x / CHUNKS_PER_SQUARE, cell.y / CHUNKS_PER_SQUARE);
        let Some(ep) = crate::tabledata::infected_zone_at(square(center)) else { return };
        let other_map = match center.i.map_num {
            ID_OVERWORLD => ep,
            map if map == ep => ID_OVERWORLD,
            _ => return,
        };
        let scenery = |id: EntityID| {
            use crate::enums::CombatantTeam;
            matches!(id, EntityID::NPC(_)) && self.get_entity::<NPC>(id).is_some_and(|npc| {
                matches!(npc.team, CombatantTeam::Friendly | CombatantTeam::Mob)
                    && npc.private_owner.is_none() && !npc.summoned && npc.mission_escort.is_none()
            })
        };
        let range = get_visibility_range();
        if matches!(id, EntityID::Player(_)) {
            let public = InstanceID {
                channel_num: center.i.channel_num,
                map_num: other_map,
                instance_num: None,
            };
            for cell in Self::get_coords_around(ChunkCoords { i: public, ..center }, range) {
                if square(cell) != square(center) { continue; }
                if let Some(chunk) = self.get_chunk(cell) {
                    result.extend(chunk.get_all().iter().copied().filter(|id| scenery(*id)));
                }
            }
        } else if center.i.instance_num.is_none() && scenery(id) {
            // Moving traffic in the main world is visible to each race copy, never vice versa.
            for player in self.players.iter().copied().map(EntityID::Player) {
                let Some(cell) = self.get_entity_chunk(player) else { continue };
                if cell.i.channel_num == center.i.channel_num && cell.i.map_num == other_map
                    && square(cell) == square(center)
                    && cell.x.abs_diff(center.x).max(cell.y.abs_diff(center.y)) as usize <= range
                {
                    result.insert(player);
                }
            }
        }
    }

    pub(crate) fn for_each_npc_viewer(&mut self, id: EntityID, mut f: impl FnMut(&FFClient)) {
        self.for_each_around(id, &mut f);
        let mut spectators = HashSet::new();
        self.extend_zone_view(id, self.get_entity_chunk(id), &mut spectators);
        let Some(npc) = self.get_entity_raw(id) else { return };
        for player in spectators {
            let Some(observer) = self.get_entity_raw(player) else { continue };
            if npc.visible_to(observer) {
                if let Some(client) = observer.get_client() { f(&client); }
            }
        }
    }

    pub fn for_each_around(&mut self, id: EntityID, mut f: impl FnMut(&FFClient)) {
        let mut neighbors = self.get_around_entity(id);
        if matches!(id, EntityID::NPC(_)) {
            self.extend_npc_view(id, self.get_entity_chunk(id), &mut neighbors);
        }
        for eid in &neighbors {
            let e = self.registry.get(eid).unwrap().entity.as_ref();
            if let Some(client) = e.get_client() {
                if self.registry.get(&id).is_some_and(|source| source.entity.visible_to(e)) {f(&client);}
            }
        }
    }

    pub fn get_channel_population(&self, channel_num: u8) -> usize {
        self.chunk_maps
            .iter()
            .filter(|(instance_id, _)| instance_id.channel_num == channel_num)
            .map(|(_, chunk_map)| chunk_map.get_player_count())
            .sum()
    }

    pub fn get_min_pop_channel_num(&self) -> u8 {
        let num_channels = config_get().shard.num_channels.get();
        (1..=num_channels)
            .min_by_key(|channel_num| self.get_channel_population(*channel_num))
            .unwrap()
    }

    pub fn get_num_instances(&self) -> usize {
        self.chunk_maps.len()
    }

    pub fn get_num_base_instances(&self) -> usize {
        self.chunk_maps
            .keys()
            .filter(|iid| iid.instance_num.is_none())
            .count()
    }

    pub fn get_num_chunks(&self) -> usize {
        self.chunk_maps.len() * NCHUNKS * NCHUNKS
    }

    pub fn get_num_loaded_chunks(&self) -> usize {
        self.chunk_maps
            .values()
            .map(|cm| cm.loaded_chunk_count)
            .sum()
    }

    pub fn get_num_loaded_entities(&self) -> usize {
        self.chunk_maps
            .values()
            .map(|cm| cm.loaded_entity_count)
            .sum()
    }

    fn remove_from_chunk(&mut self, id: EntityID) -> HashSet<EntityID> {
        let mut affected = HashSet::new();
        let entry = self.registry.get_mut(&id).unwrap();
        if let Some(coords) = entry.chunk {
            entry.chunk = None;
            let instance_id = coords.i;
            let chunk = self.get_chunk_mut(coords).unwrap();
            if !chunk.remove(id) {
                panic_log(&format!(
                    "Chunk {:?} did not contain entity with ID {:?}",
                    coords, id
                ));
            }
            let chunk_was_loaded = chunk.is_loaded();
            let is_player = matches!(id, EntityID::Player(_));
            let mut chunks_unloaded = 0;
            let mut entities_in_unloaded = 0;
            let coords_around = Self::get_coords_around(coords, get_visibility_range());
            for coords in coords_around {
                if let Some(chunk) = self.get_chunk_mut(coords) {
                    affected.extend(chunk.get_all());
                    if is_player {
                        let was_loaded = chunk.is_loaded();
                        chunk.load_count -= 1;
                        if was_loaded && chunk.load_count == 0 {
                            chunks_unloaded += 1;
                            entities_in_unloaded += chunk.tracked.len();
                        }
                    }
                }
            }
            let cm = self.chunk_maps.get_mut(&instance_id).unwrap();
            if chunk_was_loaded {
                cm.loaded_entity_count -= 1;
            }
            cm.loaded_chunk_count -= chunks_unloaded;
            cm.loaded_entity_count -= entities_in_unloaded;
        }
        affected
    }

    fn insert_into_chunk(
        &mut self,
        id: EntityID,
        to_chunk: Option<ChunkCoords>,
    ) -> HashSet<EntityID> {
        let mut affected = HashSet::new();
        if let Some(coords) = to_chunk {
            let instance_id = coords.i;
            if let Some(chunk) = self.get_chunk_mut(coords) {
                if !chunk.insert(id) {
                    panic_log(&format!(
                        "Chunk {:?} already contained entity with ID {:?}",
                        coords, id
                    ));
                }
                let chunk_already_loaded = chunk.is_loaded();
                let entry = self.registry.get_mut(&id).unwrap();
                entry.chunk = to_chunk;
                let is_player = matches!(id, EntityID::Player(_));
                let mut chunks_loaded = 0;
                let mut entities_in_loaded = 0;
                let coords_around = Self::get_coords_around(coords, get_visibility_range());
                for coords in coords_around {
                    if let Some(chunk) = self.get_chunk_mut(coords) {
                        if is_player {
                            let was_loaded = chunk.is_loaded();
                            chunk.load_count += 1;
                            if !was_loaded {
                                chunks_loaded += 1;
                                entities_in_loaded += chunk.tracked.len();
                            }
                        }
                        affected.extend(chunk.get_all());
                    }
                }
                affected.remove(&id); // we don't want ourself in this
                let cm = self.chunk_maps.get_mut(&instance_id).unwrap();
                if chunk_already_loaded {
                    cm.loaded_entity_count += 1;
                }
                cm.loaded_chunk_count += chunks_loaded;
                cm.loaded_entity_count += entities_in_loaded;
            }
        }
        affected
    }

    fn get_chunk(&self, coords: ChunkCoords) -> Option<&Chunk> {
        if (0..NCHUNKS as i32).contains(&coords.x) && (0..NCHUNKS as i32).contains(&coords.y) {
            let chunk_map = self.chunk_maps.get(&coords.i)?;
            let chunk = &chunk_map.chunks[coords.x as usize][coords.y as usize];
            return Some(chunk);
        }
        None
    }

    fn get_chunk_mut(&mut self, coords: ChunkCoords) -> Option<&mut Chunk> {
        if (0..NCHUNKS as i32).contains(&coords.x) && (0..NCHUNKS as i32).contains(&coords.y) {
            let chunk_map = self.init_instance(coords.i);
            let chunk = &mut chunk_map.chunks[coords.x as usize][coords.y as usize];
            return Some(chunk);
        }
        None
    }

    fn get_coords_around(coords: ChunkCoords, range: usize) -> Vec<ChunkCoords> {
        let num_around = (range * 2 + 1) * (range * 2 + 1);
        let mut coords_around = Vec::with_capacity(num_around);
        let range = range as i32;
        for x in (coords.x - range)..=(coords.x + range) {
            for y in (coords.y - range)..=(coords.y + range) {
                coords_around.push(ChunkCoords { x, y, i: coords.i });
            }
        }
        coords_around
    }

    fn init_instance(&mut self, instance_id: InstanceID) -> &mut ChunkMap {
        let new = !self.chunk_maps.contains_key(&instance_id);
        self.chunk_maps.entry(instance_id).or_insert_with(|| {
            let chunks = unsafe {
                let ptr = alloc::alloc(Layout::new::<[[Chunk; NCHUNKS]; NCHUNKS]>())
                    as *mut [[Chunk; NCHUNKS]; NCHUNKS];
                if ptr.is_null() {
                    panic_log("Failed to allocate memory for chunk map");
                }
                for x in 0..NCHUNKS {
                    for y in 0..NCHUNKS {
                        let chunk_ptr = &mut (*ptr)[x][y] as *mut Chunk;
                        chunk_ptr.write(Chunk::default());
                    }
                }
                Box::from_raw(ptr)
            };
            let chunk_map = ChunkMap {
                chunks,
                loaded_chunk_count: 0,
                loaded_entity_count: 0,
            };
            log(
                Severity::Debug,
                &format!("Initialized instance {}", instance_id),
            );
            chunk_map
        });
        if instance_id.instance_num.is_some() && new {
            let main_instance = InstanceID {
                channel_num: instance_id.channel_num,
                map_num: instance_id.map_num,
                instance_num: None,
            };
            // Empty authored maps have no NPC template chunks at startup.
            // OpenFusion's createInstance copies an empty template list in this
            // case; the player's private chunk map still has a valid lifetime.
            if !self.chunk_maps.contains_key(&main_instance) {
                return self.chunk_maps.get_mut(&instance_id).unwrap();
            }
            let mut npc_count = 0;
            let mut id_mappings = HashMap::new();
            let mut tight_follow_mappings = HashMap::new();
            for x in 0..NCHUNKS {
                for y in 0..NCHUNKS {
                    let template_chunks = &self.chunk_maps.get(&main_instance).unwrap().chunks;
                    let template_chunk = &template_chunks[x][y];
                    for id in template_chunk.get_all().clone() {
                        let tick_mode = self.registry[&id].tick_mode;
                        if let EntityID::NPC(_) = id {
                            let mut npc = self.get_entity::<NPC>(id).unwrap().clone();
                            npc.instance_id = instance_id;
                            let new_id = self.gen_next_npc_id();
                            id_mappings.insert(id, EntityID::NPC(new_id));
                            npc.id = new_id;

                            // since there's no guarantee on what order the NPCs will be iterated upon,
                            // we update follow ids after everyone is cloned
                            if let Some(tight_follow) = npc.tight_follow {
                                tight_follow_mappings.insert(new_id, tight_follow);
                            }

                            let chunk_pos = npc.get_chunk_coords();
                            let new_npc_id = self.track(Box::new(npc), tick_mode);
                            self.update(new_npc_id, Some(chunk_pos), false);
                            npc_count += 1;
                        }
                    }
                }
            }

            // update leaders
            for (new_npc_id, (old_leader_id, offset)) in tight_follow_mappings {
                let npc: &mut NPC = self.get_entity_mut(EntityID::NPC(new_npc_id)).unwrap();
                let new_leader_id = id_mappings[&old_leader_id];
                npc.tight_follow = Some((new_leader_id, offset));
            }

            log(
                Severity::Debug,
                &format!("Copied {} NPCs to instance {}", npc_count, instance_id),
            );
        }
        self.chunk_maps.get_mut(&instance_id).unwrap()
    }

    pub fn garbage_collect_instances(&mut self) -> Vec<Box<dyn Entity>> {
        let mut entities = Vec::new();
        let instances_to_cleanup = self.instances_to_cleanup.clone();
        for instance_id in instances_to_cleanup {
            entities.extend(self.cleanup_instance(instance_id));
        }
        self.instances_to_cleanup.clear();
        entities
    }

    pub fn garbage_collect_entities(&mut self) -> Vec<Box<dyn Entity>> {
        let mut entities = Vec::new();
        let entities_to_cleanup = self.entities_to_cleanup.clone();
        for id in entities_to_cleanup {
            entities.push(self.untrack(id));
        }
        self.entities_to_cleanup.clear();
        entities
    }

    fn cleanup_instance(&mut self, instance_id: InstanceID) -> Vec<Box<dyn Entity>> {
        let mut entities = Vec::new();
        let chunk_map = self.chunk_maps.get(&instance_id).unwrap();
        for id in chunk_map.get_ids() {
            entities.push(self.untrack(id));
        }
        self.chunk_maps.remove(&instance_id);
        log(
            Severity::Debug,
            &format!("Cleaned up instance {}", instance_id),
        );
        entities
    }

    fn should_cleanup_instance(&mut self, instance_id: InstanceID) -> bool {
        if instance_id.instance_num.is_none() {
            return false; // don't clean up the main instance
        }

        let chunk_map = self.chunk_maps.get(&instance_id).unwrap();
        chunk_map.get_player_count() == 0
    }
}
impl Default for EntityMap {
    fn default() -> Self {
        Self {
            editor: Default::default(),
            world_started: Instant::now(),
            world_phase: 12 * 60 * 5_000,
            world_rate: None,
            registry: HashMap::new(),
            tickable: HashSet::new(),
            players: HashSet::new(),
            chunk_maps: HashMap::new(),
            instances_to_cleanup: HashSet::new(),
            entities_to_cleanup: HashSet::new(),
            next_pc_id: 1,
            next_npc_id: crate::entity::npc_id::FIRST_TRANSIENT,
            next_slider_id: 1,
            next_egg_id: 1,
        }
    }
}

#[derive(Default, Clone)]
pub struct Chunk {
    load_count: usize,
    tracked: HashSet<EntityID>,
}

impl Chunk {
    fn is_loaded(&self) -> bool {
        self.load_count > 0
    }

    fn get_all(&self) -> &HashSet<EntityID> {
        &self.tracked
    }

    fn get_player_count(&self) -> usize {
        self.tracked
            .iter()
            .filter(|id| matches!(id, EntityID::Player(_)))
            .count()
    }

    fn insert(&mut self, id: EntityID) -> bool {
        self.tracked.insert(id)
    }

    fn remove(&mut self, id: EntityID) -> bool {
        self.tracked.remove(&id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        entity::{Combatant, Entity, EntityID},
        net::FFClient,
        state::ShardServerState,
        Position,
    };
    use std::any::Any;

    /// Minimal mock entity for testing chunk operations.
    #[derive(Debug)]
    struct MockEntity {
        id: EntityID,
        position: Position,
        instance_id: InstanceID,
    }
    impl MockEntity {
        fn new_player(pc_id: i32, pos: Position, instance_id: InstanceID) -> Self {
            Self {
                id: EntityID::Player(pc_id),
                position: pos,
                instance_id,
            }
        }

        fn new_npc(npc_id: i32, pos: Position, instance_id: InstanceID) -> Self {
            Self {
                id: EntityID::NPC(npc_id),
                position: pos,
                instance_id,
            }
        }
    }
    impl Display for MockEntity {
        fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
            write!(f, "MockEntity {:?}", self)
        }
    }
    impl Entity for MockEntity {
        fn get_id(&self) -> EntityID {
            self.id
        }
        fn get_client(&self) -> Option<FFClient> {
            None
        }
        fn get_position(&self) -> Position {
            self.position
        }
        fn get_rotation(&self) -> i32 {
            0
        }
        fn get_speed(&self, _: bool) -> i32 {
            0
        }
        fn get_chunk_coords(&self) -> ChunkCoords {
            ChunkCoords::from_pos_inst(self.position, self.instance_id)
        }
        fn set_position(&mut self, pos: Position) {
            self.position = pos;
        }
        fn set_rotation(&mut self, _: i32) {}
        fn send_enter(&self, _: &FFClient) {}
        fn send_exit(&self, _: &FFClient) {}
        fn cleanup(self: Box<Self>, _state: &mut ShardServerState) {}
        fn as_combatant(&self) -> Option<&dyn Combatant> {
            None
        }
        fn as_combatant_mut(&mut self) -> Option<&mut dyn Combatant> {
            None
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    /// Position that maps to chunk (x, y) in the grid.
    /// Each chunk spans MAP_SIZE / NCHUNKS units.
    fn pos_for_chunk(x: i32, y: i32) -> Position {
        let chunk_size = MAP_SIZE / NCHUNKS as i32;
        Position {
            x: x * chunk_size + chunk_size / 2,
            y: y * chunk_size + chunk_size / 2,
            z: 0,
        }
    }

    fn default_instance() -> InstanceID {
        InstanceID::default()
    }

    /// Place an entity into the map and return its chunk coords.
    fn place_entity(map: &mut EntityMap, entity: MockEntity) -> (EntityID, ChunkCoords) {
        let id = entity.get_id();
        let chunk = entity.get_chunk_coords();
        map.track(Box::new(entity), TickMode::WhenLoaded);
        map.update(id, Some(chunk), false);
        (id, chunk)
    }

    #[test]
    fn infected_views_only_share_public_scenery_in_the_matching_region() {
        crate::tabledata::tdata_init().unwrap();
        let mut map = EntityMap::default();
        let world = default_instance();
        let template = InstanceID { map_num: 6, ..world };
        let race = InstanceID { instance_num: Some(777), ..template };
        let pos = pos_for_chunk(66, 50); // XDT infected square (8, 6)
        let (pc, cell) = place_entity(&mut map, MockEntity::new_player(1, pos, world));
        let (runner, on_course) = place_entity(&mut map, MockEntity::new_player(2, pos, race));
        let mut add_npc = |id, ty, instance, private| {
            let mut npc = NPC::new(id, ty, pos, 0, instance).unwrap();
            npc.private_owner = private;
            let location = npc.get_chunk_coords();
            let id = map.track(Box::new(npc), TickMode::WhenLoaded);
            map.update(id, Some(location), true);
            id
        };
        let local = add_npc(1, 719, world, None);
        let remote = add_npc(2, 719, template, None);
        add_npc(3, 719, race, None);
        add_npc(4, 719, template, Some(1));
        add_npc(5, 719, InstanceID { channel_num: 2, ..template }, None);
        add_npc(6, 719, InstanceID { map_num: 7, ..template }, None);
        let local_mob = add_npc(7, 59, world, None);
        let remote_mob = add_npc(8, 59, template, None);
        add_npc(9, 59, template, Some(1));
        add_npc(10, 59, race, None);
        let mut visible = HashSet::new();
        map.extend_zone_view(pc, Some(cell), &mut visible);
        assert_eq!(visible, HashSet::from([remote, remote_mob]));
        visible.clear();
        map.extend_zone_view(runner, Some(on_course), &mut visible);
        assert_eq!(visible, HashSet::from([local, local_mob]));
        visible.clear();
        map.extend_zone_view(local, Some(cell), &mut visible);
        assert_eq!(visible, HashSet::from([runner]));
        assert!(!map.get_around_entity(pc).contains(&remote));
        assert!(map.validate_proximity(&[pc, remote], 100).is_err());
        assert!(map.validate_proximity(&[runner, local], 100).is_err());
        assert!(!map.get_tickable_ids().any(|id| id == remote));
        assert!(!map.get_tickable_ids().any(|id| id == remote_mob));
        assert!(!map.get_around_entity(remote_mob).contains(&pc));
        assert!(!map.get_around_entity(local_mob).contains(&runner));
        assert!(map.validate_proximity(&[pc, remote_mob], 100).is_err());
        assert!(map.validate_proximity(&[runner, local_mob], 100).is_err());
    }

    #[test]
    fn zone_crossing_changes_service_flags_without_changing_the_npc_id() {
        use crate::net::{packet::*, packet::PacketID::*, ClientMessage, ClientMetadata, ClientType};
        crate::tabledata::tdata_init().unwrap();
        let mut map = EntityMap::default();
        let world = default_instance();
        let template = InstanceID { map_num: 6, ..world };
        let pos = pos_for_chunk(66, 50);
        let npc = NPC::new(1, 719, pos, 0, template).unwrap();
        let location = npc.get_chunk_coords();
        let id = map.track(Box::new(npc), TickMode::WhenLoaded);
        map.update(id, Some(location), true);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let client = FFClient::new(tx, ClientMetadata::new(
            "127.0.0.1:0".parse().unwrap(),
            Some(ClientType::GameClient { account_id: 1, serial_key: 1, pc_id: Some(1) }),
        ));
        let mut player = Player::new(1, 0);
        player.set_player_id(1);
        player.set_client(client);
        player.set_position(pos);
        let pc = map.track(Box::new(player), TickMode::Always);
        for (instance, expected) in [(world, 12), (template, 2), (world, 12)] {
            map.get_entity_mut::<Player>(pc).unwrap().set_instance_id(instance);
            map.update(pc, Some(ChunkCoords::from_pos_inst(pos, instance)), true);
            let Ok(ClientMessage::SendPacket(enter)) = rx.try_recv() else { panic!("missing NPC entry") };
            assert_eq!(enter.id(), P_FE2CL_NPC_ENTER);
            let Ok(ClientMessage::SendPacket(settings)) = rx.try_recv() else { panic!("missing NPC settings") };
            assert_eq!(settings.id(), P_FE2CL_NPC_EDITOR_SETTINGS);
            let data = PacketReader::new(&settings).get_struct::<NpcEditorSettings>().unwrap();
            let (npc_id, flags) = (data.id, data.flags);
            assert_eq!((npc_id, flags), (1, expected));
            assert!(rx.try_recv().is_err());
        }
        map.update(pc, None, true);
        let Ok(ClientMessage::SendPacket(exit)) = rx.try_recv() else { panic!("missing NPC exit") };
        assert_eq!(exit.id(), P_FE2CL_NPC_EXIT);
    }

    #[test]
    fn civilian_preload_is_symmetric_without_widening_simulation() {
        crate::tabledata::tdata_init().unwrap();
        let mut map = EntityMap::default();
        let instance = default_instance();
        let (pc, cell) = place_entity(&mut map, MockEntity::new_player(1, pos_for_chunk(40, 40), instance));
        let other_pos = pos_for_chunk(45, 40);
        let civilian = NPC::new(1, 719, other_pos, 0, instance).unwrap();
        let other = civilian.get_chunk_coords();
        let id = map.track(Box::new(civilian), TickMode::WhenLoaded);
        map.update(id, Some(other), true);
        let (neighbor, _) = place_entity(&mut map, MockEntity::new_player(2, other_pos, instance));
        let (mob, _) = place_entity(&mut map, MockEntity::new_npc(2, other_pos, instance));
        let mut visible = HashSet::new();
        map.extend_npc_view(pc, Some(cell), &mut visible);
        assert!(visible.contains(&id));
        assert!(!visible.contains(&neighbor));
        assert!(!visible.contains(&mob));
        assert!(!map.get_around_entity(pc).contains(&id));
        visible.clear();
        map.extend_npc_view(id, Some(other), &mut visible);
        assert!(visible.contains(&pc));
        map.update(neighbor, None, true);
        assert!(!map.get_tickable_ids().any(|entry| entry == id));
        visible.clear();
        map.extend_npc_view(pc, Some(ChunkCoords { x: 39, ..cell }), &mut visible);
        assert!(!visible.contains(&id));
    }

    #[test]
    fn tick_membership_follows_visibility_respawn_and_mode() {
        let mut map = EntityMap::default();
        let pos = pos_for_chunk(64, 64);
        let (npc, chunk) = place_entity(&mut map, MockEntity::new_npc(1, pos, default_instance()));
        assert!(!map.get_tickable_ids().any(|id| id == npc));
        let (a, _) = place_entity(&mut map, MockEntity::new_player(1, pos, default_instance()));
        let (b, _) = place_entity(&mut map, MockEntity::new_player(2, pos, default_instance()));
        map.update(a, None, false);
        assert!(map.get_tickable_ids().any(|id| id == npc));
        map.update(b, None, false);
        assert!(!map.get_tickable_ids().any(|id| id == npc));
        map.update(npc, None, false);
        assert!(map.get_tickable_ids().any(|id| id == npc));
        map.set_tick(npc, TickMode::Never).unwrap();
        assert!(!map.get_tickable_ids().any(|id| id == npc));
        map.set_tick(npc, TickMode::Always).unwrap();
        map.update(npc, Some(chunk), false);
        assert!(map.get_tickable_ids().any(|id| id == npc));
        for id in [a, b, npc] {
            map.update(id, None, false);
            map.untrack(id);
        }
        assert_eq!(map.get_tickable_ids().count(), 0);
        assert_eq!(map.get_player_ids().count(), 0);
    }

    #[test]
    fn test_loaded_counts_zero_initially() {
        let map = EntityMap::default();
        assert_eq!(map.get_num_loaded_chunks(), 0);
        assert_eq!(map.get_num_loaded_entities(), 0);
    }

    #[test]
    fn empty_private_instance_loads_cleans_up_and_can_be_entered_again() {
        let mut map = EntityMap::default();
        let instance = InstanceID {
            channel_num: 1,
            map_num: 1,
            instance_num: Some(7),
        };
        let player = MockEntity::new_player(1, pos_for_chunk(64, 64), instance);
        let (player_id, chunk) = place_entity(&mut map, player);
        assert_eq!(map.get_num_base_instances(), 0);
        assert_eq!(map.get_num_instances(), 1);
        assert_eq!(map.get_num_loaded_chunks(), 9);
        assert_eq!(map.get_num_loaded_entities(), 1);

        map.update(player_id, None, false);
        assert_eq!(map.get_num_loaded_chunks(), 0);
        assert!(map.garbage_collect_instances().is_empty());
        assert_eq!(map.get_num_instances(), 0);

        map.update(player_id, Some(chunk), false);
        assert_eq!(map.get_num_base_instances(), 0);
        assert_eq!(map.get_num_instances(), 1);
        assert_eq!(map.get_num_loaded_chunks(), 9);
        assert_eq!(map.get_num_loaded_entities(), 1);
    }

    #[test]
    fn test_player_loads_surrounding_chunks() {
        let mut map = EntityMap::default();
        let inst = default_instance();

        // Place a player at chunk (64, 64) — safely in the middle
        let pos = pos_for_chunk(64, 64);
        let player = MockEntity::new_player(1, pos, inst);
        place_entity(&mut map, player);

        // With visibility_range=1, a player loads a 3x3 grid = 9 chunks
        assert_eq!(map.get_num_loaded_chunks(), 9);
        // The player itself is in a loaded chunk
        assert_eq!(map.get_num_loaded_entities(), 1);
    }

    #[test]
    fn test_npc_in_loaded_chunk_counted() {
        let mut map = EntityMap::default();
        let inst = default_instance();
        let pos = pos_for_chunk(64, 64);

        // Place an NPC first (chunk is unloaded, so not counted)
        let npc = MockEntity::new_npc(1, pos, inst);
        place_entity(&mut map, npc);
        assert_eq!(map.get_num_loaded_chunks(), 0);
        assert_eq!(map.get_num_loaded_entities(), 0);

        // Now place a player at the same position — NPC's chunk becomes loaded
        let player = MockEntity::new_player(1, pos, inst);
        place_entity(&mut map, player);
        assert_eq!(map.get_num_loaded_chunks(), 9);
        // Both the player and the NPC are in loaded chunks
        assert_eq!(map.get_num_loaded_entities(), 2);
    }

    #[test]
    fn test_removing_player_unloads_chunks() {
        let mut map = EntityMap::default();
        let inst = default_instance();
        let pos = pos_for_chunk(64, 64);

        let player = MockEntity::new_player(1, pos, inst);
        let (player_id, _) = place_entity(&mut map, player);

        assert_eq!(map.get_num_loaded_chunks(), 9);
        assert_eq!(map.get_num_loaded_entities(), 1);

        // Remove player from the map
        map.update(player_id, None, false);

        assert_eq!(map.get_num_loaded_chunks(), 0);
        assert_eq!(map.get_num_loaded_entities(), 0);
    }

    #[test]
    fn test_two_players_overlapping_visibility() {
        let mut map = EntityMap::default();
        let inst = default_instance();

        // Two players in the same chunk
        let pos = pos_for_chunk(64, 64);
        let p1 = MockEntity::new_player(1, pos, inst);
        let p2 = MockEntity::new_player(2, pos, inst);
        place_entity(&mut map, p1);
        place_entity(&mut map, p2);

        // Same 3x3 grid, but load_count=2 on each. Still 9 loaded chunks.
        assert_eq!(map.get_num_loaded_chunks(), 9);
        // Both players are in loaded chunks
        assert_eq!(map.get_num_loaded_entities(), 2);
    }

    #[test]
    fn test_removing_one_of_two_overlapping_players() {
        let mut map = EntityMap::default();
        let inst = default_instance();
        let pos = pos_for_chunk(64, 64);

        let p1 = MockEntity::new_player(1, pos, inst);
        let p2 = MockEntity::new_player(2, pos, inst);
        let (p1_id, _) = place_entity(&mut map, p1);
        place_entity(&mut map, p2);

        // Remove one player — chunks still loaded by the other
        map.update(p1_id, None, false);
        assert_eq!(map.get_num_loaded_chunks(), 9);
        // Only p2 remains
        assert_eq!(map.get_num_loaded_entities(), 1);
    }

    #[test]
    fn test_npc_added_to_already_loaded_chunk() {
        let mut map = EntityMap::default();
        let inst = default_instance();
        let pos = pos_for_chunk(64, 64);

        // Player first
        let player = MockEntity::new_player(1, pos, inst);
        place_entity(&mut map, player);
        assert_eq!(map.get_num_loaded_entities(), 1);

        // Add NPC to the same loaded chunk
        let npc = MockEntity::new_npc(1, pos, inst);
        place_entity(&mut map, npc);
        assert_eq!(map.get_num_loaded_entities(), 2);

        // Add another NPC
        let npc2 = MockEntity::new_npc(2, pos, inst);
        place_entity(&mut map, npc2);
        assert_eq!(map.get_num_loaded_entities(), 3);
    }

    #[test]
    fn test_npc_removed_from_loaded_chunk() {
        let mut map = EntityMap::default();
        let inst = default_instance();
        let pos = pos_for_chunk(64, 64);

        let player = MockEntity::new_player(1, pos, inst);
        let npc = MockEntity::new_npc(1, pos, inst);
        place_entity(&mut map, player);
        let (npc_id, _) = place_entity(&mut map, npc);
        assert_eq!(map.get_num_loaded_entities(), 2);

        // Remove NPC — player still loaded, count goes to 1
        map.update(npc_id, None, false);
        assert_eq!(map.get_num_loaded_entities(), 1);
        assert_eq!(map.get_num_loaded_chunks(), 9);
    }

    #[test]
    fn test_player_moving_between_chunks() {
        let mut map = EntityMap::default();
        let inst = default_instance();

        let pos1 = pos_for_chunk(64, 64);
        let player = MockEntity::new_player(1, pos1, inst);
        let (player_id, _) = place_entity(&mut map, player);
        assert_eq!(map.get_num_loaded_chunks(), 9);

        // Move player to a distant chunk (no overlap with the old 3x3)
        let pos2 = pos_for_chunk(80, 80);
        let new_coords = ChunkCoords::from_pos_inst(pos2, inst);
        map.update(player_id, Some(new_coords), false);

        // Old chunks unloaded, new 3x3 loaded
        assert_eq!(map.get_num_loaded_chunks(), 9);
        assert_eq!(map.get_num_loaded_entities(), 1);
    }

    #[test]
    fn test_npcs_in_chunk_counted_on_load_transition() {
        let mut map = EntityMap::default();
        let inst = default_instance();
        let pos = pos_for_chunk(64, 64);

        // Place several NPCs first (no player = unloaded)
        for i in 1..=5 {
            let npc = MockEntity::new_npc(i, pos, inst);
            place_entity(&mut map, npc);
        }
        assert_eq!(map.get_num_loaded_entities(), 0);

        // A player arrives — all 5 NPCs become loaded
        let player = MockEntity::new_player(1, pos, inst);
        place_entity(&mut map, player);
        assert_eq!(map.get_num_loaded_entities(), 6); // 5 NPCs + 1 player

        // Player leaves — all unloaded again
        map.update(EntityID::Player(1), None, false);
        assert_eq!(map.get_num_loaded_entities(), 0);
        assert_eq!(map.get_num_loaded_chunks(), 0);
    }

    #[test]
    fn test_entity_at_chunk_boundary() {
        let mut map = EntityMap::default();
        let inst = default_instance();

        // Player at chunk (1, 1) — visibility includes (0,0) through (2,2)
        let player_pos = pos_for_chunk(1, 1);
        let player = MockEntity::new_player(1, player_pos, inst);
        place_entity(&mut map, player);

        // NPC at chunk (2, 2) — within the visibility of the player
        let npc_pos = pos_for_chunk(2, 2);
        let npc = MockEntity::new_npc(1, npc_pos, inst);
        place_entity(&mut map, npc);
        assert_eq!(map.get_num_loaded_entities(), 2);

        // NPC at chunk (3, 3) — outside the player's 3x3 visibility
        let far_npc_pos = pos_for_chunk(3, 3);
        let far_npc = MockEntity::new_npc(2, far_npc_pos, inst);
        place_entity(&mut map, far_npc);
        // The far NPC is in an unloaded chunk, shouldn't be counted
        assert_eq!(map.get_num_loaded_entities(), 2);
    }

    #[test]
    fn world_time_changes_speed_without_jumping_and_can_pause() {
        let mut world = EntityMap::default();
        let at = world.world_started + std::time::Duration::from_secs(5);
        world.set_world_rate(at, Some(2.5));
        assert_eq!(world.world_time_ms(at), 3_700_000);
        let later = at + std::time::Duration::from_secs(2);
        world.set_world_rate(later, Some(0.0));
        assert_eq!(world.world_time_ms(later + std::time::Duration::from_secs(8)), 3_725_000);
        world.set_world_time(later, 7_195_001);
        world.set_world_rate(later, None);
        assert_eq!(world.world_time_ms(later), 7_195_001);
        assert_eq!(world.world_time_ms(later + std::time::Duration::from_millis(7500)), 1);
        world.set_world_time(later, 6_599_999);
        assert_eq!(world.world_time_ms(later), 6_599_999);
        assert_eq!(world.world_time_ms(later + std::time::Duration::from_millis(7501)), 6_605_000);
    }

    #[test]
    fn world_time_switches_at_22_and_6_and_wraps_at_midnight() {
        let world = EntityMap::default();
        let time = |ms| world.world_time_ms(world.world_started + std::time::Duration::from_millis(ms));
        assert_eq!(time(0), 3_600_000);
        assert_eq!(time(249) / 5_000, 720);
        assert_eq!(time(250) / 5_000, 721);
        assert_eq!(time(149_999), 6_599_980);
        assert_eq!(time(150_000), 6_600_000);
        assert_eq!(time(157_500), 6_605_000);
        assert_eq!(time(1_049_999), 7_199_999);
        assert_eq!(time(1_050_000), 0);
        assert_eq!(time(3_749_999), 1_799_999);
        assert_eq!(time(3_750_000), 1_800_000);
        assert_eq!(time(3_751_000), 1_820_000);
        assert_eq!(time(3_840_000), 3_600_000);
        assert_eq!(time(3_840_000 * 3_000 + 5_321), 3_706_420);
    }

    #[test]
    fn interaction_proximity_uses_exact_id_instance_and_inclusive_boundary() {
        let mut map = EntityMap::default();
        let inst = default_instance();
        let origin = pos_for_chunk(64, 64);
        let player_id = EntityID::Player(1);
        let npc_id = EntityID::NPC(2248);
        place_entity(&mut map, MockEntity::new_player(1, origin, inst));
        let at_limit = Position { x: origin.x + 800, ..origin };
        place_entity(&mut map, MockEntity::new_npc(2248, at_limit, inst));
        place_entity(&mut map, MockEntity::new_npc(2249, origin, inst));
        assert!(map.validate_proximity(&[player_id, npc_id], 800).is_ok());

        let beyond_limit = Position { x: origin.x + 801, ..origin };
        map.get_entity_mut::<MockEntity>(npc_id).unwrap().set_position(beyond_limit);
        assert!(map.validate_proximity(&[player_id, npc_id], 800).is_err());
        assert!(map.validate_proximity(&[player_id, EntityID::NPC(9999)], 800).is_err());

        map.get_entity_mut::<MockEntity>(npc_id).unwrap().set_position(origin);
        assert!(map.validate_proximity(&[player_id, npc_id], 800).is_ok());
        map.get_entity_mut::<MockEntity>(npc_id).unwrap().instance_id =
            InstanceID { map_num: 41, ..inst };
        assert!(map.validate_proximity(&[player_id, npc_id], 800).is_err());
    }
}
