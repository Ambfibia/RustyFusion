#![allow(non_snake_case)]
#![allow(dead_code)]

use rand::{rngs::ThreadRng, seq::IteratorRandom, thread_rng, Rng};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{Map, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::OnceLock,
    time::{Duration, SystemTime},
};

use crate::{
    chunk::{world_pos_to_chunk_pos, ChunkCoords, EntityMap, InstanceID},
    config::config_get,
    defines::*,
    entity::{npc_id::{SpawnId, MEMBERS}, Egg, EntityID, NPC},
    enums::*,
    error::{log, log_error, log_if_failed, FFError, FFResult, Severity},
    item::{CrocPotData, Item, ItemStats, Reward, VendorData, VendorItem},
    mission::{MissionDefinition, TaskDefinition},
    nano::{NanoStats, NanoTuning},
    path::{Path, PathPoint},
    racing::RaceData,
    skills::Skill,
    util, Position,
};

static TABLE_DATA: OnceLock<TableData> = OnceLock::new();

struct XDTData {
    egg_catalog: crate::tabledata_contracts::egg_tips::EggTipsCatalog,
    economy: crate::tabledata_contracts::economy::EconomyCatalog,
    vendor_data: HashMap<i32, VendorData>,
    item_data: HashMap<(i16, ItemType), ItemStats>,
    crocpot_data: HashMap<i16, CrocPotData>,
    transportation_data: TransportationData,
    instance_data: InstanceData,
    nano_data: NanoData,
    skill_data: SkillData,
    mission_data: MissionData,
    respawn_data: Vec<RespawnPoint>,
    player_data: HashMap<i16, PlayerData>,
    npc_data: HashMap<i32, NPCData>,
    npc_groups: Vec<Vec<i32>>,
}
impl XDTData {
    fn load() -> Result<Self, String> {
        let root = load_json("xdt.json")?;
        Ok(Self {
            egg_catalog: crate::tabledata_contracts::egg_tips::EggTipsCatalog::from_server_root(&root)?,
            economy: crate::economy::load(&root)?,
            vendor_data: load_vendor_data(&root)
                .map_err(|e| format!("Error loading vendor data: {}", e))?,
            item_data: load_item_data(&root)
                .map_err(|e| format!("Error loading item data: {}", e))?,
            crocpot_data: load_crocpot_data(&root)
                .map_err(|e| format!("Error loading crocpot data: {}", e))?,
            transportation_data: load_transportation_data(&root)
                .map_err(|e| format!("Error loading transportation data: {}", e))?,
            instance_data: load_instance_data(&root)
                .map_err(|e| format!("Error loading instance data: {}", e))?,
            nano_data: load_nano_data(&root)
                .map_err(|e| format!("Error loading nano data: {}", e))?,
            skill_data: load_skill_data(&root)
                .map_err(|e| format!("Error loading skill data: {}", e))?,
            mission_data: load_mission_data(&root)
                .map_err(|e| format!("Error loading mission data: {}", e))?,
            respawn_data: load_respawn_data(&root)
                .map_err(|e| format!("Error loading respawn data: {}", e))?,
            player_data: load_player_data(&root)
                .map_err(|e| format!("Error loading player data: {}", e))?,
            npc_groups: get_array(get_object(&root, "m_pNpcTable")?, "m_pNpcGroupData")?
                .iter()
                .map(|row| (1..=5).filter_map(|i| {
                    let ty = i32::try_from(row.get(format!("iMember{i}"))?.as_i64()?).ok()?;
                    (ty > 0).then_some(ty)
                }).collect())
                .collect(),
            npc_data: load_npc_data(&root).map_err(|e| format!("Error loading NPC data: {}", e))?,
        })
        .and_then(|data| {
            validate_nano_skills(&data.nano_data, &data.skill_data)
                .map_err(|e| format!("Error validating nano data: {}", e))?;
            Ok(data)
        })
    }
}

/// Every tune a nano offers must grant a skill the XDT defines.
fn validate_nano_skills(nano_data: &NanoData, skill_data: &SkillData) -> Result<(), String> {
    for (nano_id, stats) in &nano_data.nano_stats {
        for (tune, skill) in stats.tunes.iter().zip(stats.skills) {
            if !skill_data.defined.contains(&skill) {
                return Err(format!(
                    "Nano {} tune {} grants skill {} which doesn't exist",
                    nano_id, tune, skill
                ));
            }
        }
    }
    Ok(())
}

#[derive(Debug)]
struct NPCSpawnData {
    source_key: i32,
    hidden: bool,
    map_icon: Option<bool>,
    interactable: bool,
    scale: f32,
    path_id: Option<i32>,
    placement_id: Option<i32>,
    group_id: Option<i32>,
    npc_type: i32,
    pos: Position,
    angle: i32,
    map_num: Option<u32>,
    followers: Vec<FollowerData>,
}

impl NPCSpawnData {
    fn spawn_id(&self) -> Option<SpawnId> {
        let key = u32::try_from(self.source_key).ok()?;
        if self.placement_id.is_some() {
            SpawnId::npc(key)
        } else if self.group_id.is_some() {
            SpawnId::group(key)
        } else {
            SpawnId::mob(key)
        }
    }
}

#[derive(Debug)]
struct EggSpawnData {
    egg_type: i32,
    pos: Position,
    map_num: Option<u32>,
}

#[derive(Debug)]
struct FollowerData {
    slot: u32,
    npc_type: i32,
    offset: Position,
}

#[derive(Debug)]
pub struct TripData {
    pub npc_id: i32,
    pub transportation_type: TransportationType,
    pub start_location: i32,
    pub end_location: i32,
    pub cost: u32,
    pub speed: i32,
    pub route_number: i32,
}

#[derive(Debug)]
pub struct TransporterData {
    pub npc_type: i32,
    pub pos: Position,
}

struct TransportationData {
    trip_data: HashMap<i32, TripData>,
    scamper_data: HashMap<i32, TransporterData>,
    monkey_skyway_data: HashMap<i32, TransporterData>,
}

#[derive(Debug)]
pub struct WarpData {
    pub pos: Position,
    pub npc_type: i32,
    pub is_instance: bool,
    pub is_group_warp: bool,
    pub map_num: u32,
    pub min_level: i16,
    pub req_task: Option<(i32, i32)>, // mission id, task id
    pub req_item: Option<(ItemType, i16)>,
    pub req_item_count: u16,
    pub req_completed_mission: Option<i32>,
    pub req_item_consumed: Option<(ItemType, i16)>,
    pub cost: u32,
}

pub struct MapData {
    pub ep_id: Option<u32>,
    pub map_square: (i32, i32),
    pub max_score: i32,
}

pub struct WorldNameData {
    pub area_name: String,
    pub zone_name: String,
}

struct WorldNameDataContainer {
    world_name_data: HashMap<i32, WorldNameData>,
    lookup_grid: HashMap<(i32, i32), i32>,
}

struct InstanceData {
    warp_data: HashMap<i32, WarpData>,
    map_data: HashMap<u32, MapData>,
    infected_by_square: HashMap<(i32, i32), u32>,
}

struct NanoData {
    nano_stats: HashMap<i16, NanoStats>,
    nano_tunings: HashMap<i16, NanoTuning>,
}

struct SkillData {
    skills: HashMap<i16, Skill>,
    /// Every skill ID the XDT defines, including types the server can't run.
    defined: HashSet<i16>,
}

struct MissionData {
    mission_definitions: HashMap<i32, MissionDefinition>,
    task_definitions: HashMap<i32, TaskDefinition>,
    rewards: HashMap<i32, Reward>,
}

struct RespawnPoint {
    pos: Position,
    map_num: u32,
}

#[derive(Debug, Default)]
pub struct PlayerStats {
    pub hp_up: u32,
    pub max_hp: u32,
    pub req_fm_nano_create: u32,
    pub req_fm_nano_tune: u32,
    pub fm_limit: u32,
    pub nano_quest_task_id: Option<i32>,
    pub nano_id: i16,
}

#[derive(Debug, Default)]
struct PlayerData {
    stats: PlayerStats,
}

#[derive(Debug)]
pub struct NPCStats {
    pub service_category: i32,
    pub team: CombatantTeam,
    pub style: CombatStyle,
    pub level: i16,
    pub max_hp: u32,
    pub power: i32,
    pub defense: i32,
    pub radius: u32,
    pub height: u32,
    pub walk_speed: i32,
    pub run_speed: i32,
    pub sight_range: u32,
    pub idle_range: u32,
    pub combat_range: u32,
    pub attack_range: u32,
    pub regen_time: u64,
    pub delay_time: u64, // generic value for various delays
    pub ai_type: u8,     // TODO investigate further
    pub bark_type: Option<usize>,
    /// Rock-paper-scissors special attack (`m_iCorruptionType`), if any.
    pub corruption: Option<NpcCorruption>,
    pub eruption: Option<NpcCorruption>,
    pub active_skill: Option<NpcCorruption>,
}

/// An NPC's corruption attack: the skill it casts and its
/// `m_iCorruptionTypeProb` weight (out of 2,000,000, like OpenFusion).
#[derive(Debug, Clone, Copy)]
pub struct NpcCorruption {
    pub skill_id: i16,
    pub prob: i32,
}

#[derive(Debug)]
struct NPCData {
    speech:crate::tabledata_contracts::npc_speech::NpcSpeech,
    ambient:Vec<crate::barker::AmbientBarker>,
    name: String,
    stats: NPCStats,
}

pub struct EggStats {
    pub nano_potions: u32,
    pub weapon_boosts: u32,
    pub crate_id: Option<i16>,
    pub effect_id: Option<i32>,
    pub effect_duration: Duration,
    pub respawn_time: Duration,
}

#[derive(Debug, Deserialize)]
struct CrateDropChance {
    DropChance: i32,
    DropChanceTotal: i32,
    CrateTypeDropWeights: Vec<i32>,
}

impl CrateDropChance {
    fn radar_weights(&self) -> Option<[i32; 5]> {
        // Level crates are ordered ETC, Standard, Special, Sooper, Sooper Dooper.
        // Use percentage points of the whole pool, not percentages of each tier.
        let weights: [i32; 5] = self.CrateTypeDropWeights.as_slice().try_into().ok()?;
        let total = weights.iter().try_fold(0i32, |sum, &w| sum.checked_add(w))?;
        if total <= 0 || total > i32::MAX / 100 || weights[1] * 100 < total * 8 {
            return None;
        }
        let mut adjusted = weights.map(|weight| weight * 100);
        adjusted[1] -= total * 8;
        adjusted[3] += total * 5;
        adjusted[4] += total * 3;
        Some(adjusted)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RadarBonus {
    Taros,
    FusionMatter,
    Crate,
}

#[derive(Debug, Deserialize)]
struct CrateDropType {
    CrateIDs: Vec<i32>,
}

#[derive(Debug, Deserialize)]
struct CrateData {
    ItemSetID: i32,
    RarityWeightID: i32,
}

#[derive(Debug, Deserialize)]
struct MiscDropChance {
    PotionDropChance: usize,
    PotionDropChanceTotal: usize,
    BoostDropChance: usize,
    BoostDropChanceTotal: usize,
    TaroDropChance: usize,
    TaroDropChanceTotal: usize,
    FMDropChance: usize,
    FMDropChanceTotal: usize,
}

#[derive(Debug, Deserialize)]
struct MiscDropType {
    PotionAmount: u32,
    BoostAmount: u32,
    TaroAmount: u32,
    FMAmount: u32,
}

#[derive(Debug, Deserialize)]
struct MobDrop {
    CrateDropChanceID: i32,
    CrateDropTypeID: i32,
    MiscDropChanceID: i32,
    MiscDropTypeID: i32,
}

#[derive(Debug, Deserialize)]
struct MobDropData {
    MobDropID: i32,
}

#[derive(Debug, Deserialize)]
struct RarityWeights {
    Weights: Vec<i32>,
}

#[derive(Debug, Deserialize)]
struct ItemSet {
    IgnoreRarity: bool,
    IgnoreGender: bool,
    DefaultItemWeight: i32,
    AlterRarityMap: HashMap<String, i32>,
    AlterGenderMap: HashMap<String, i32>,
    AlterItemWeightMap: HashMap<String, i32>,
    ItemReferenceIDs: Vec<i32>,
}

#[derive(Debug, Deserialize)]
struct ItemReference {
    ItemID: i32,
    Type: i32,
}

struct CrateCandidate {
    item: Item,
    rarity: i32,
    weight: i32,
}

struct EggData {
    egg_stats: HashMap<i32, EggStats>,
    eggs: Vec<EggSpawnData>,
}

#[derive(Deserialize)]
struct NanoCapsule {
    #[serde(rename = "CrateID")]
    crate_id: i16,
    #[serde(rename = "Nano")]
    nano_id: i16,
}

struct DropData {
    nano_capsules: HashMap<i16, i16>,
    code_items: HashMap<String, Vec<i32>>,
    race_data: HashMap<i32, RaceData>,
    crate_drop_chances: HashMap<i32, CrateDropChance>,
    crate_drop_types: HashMap<i32, CrateDropType>,
    crate_data: HashMap<i32, CrateData>,
    misc_drop_chances: HashMap<i32, MiscDropChance>,
    misc_drop_types: HashMap<i32, MiscDropType>,
    mob_drops: HashMap<i32, MobDrop>,
    mob_drop_data: HashMap<i32, MobDropData>,
    rarity_weights: HashMap<i32, RarityWeights>,
    item_sets: HashMap<i32, ItemSet>,
    item_refs: HashMap<i32, ItemReference>,
}

struct PathData {
    npc_routes: HashMap<i32, Path>,
    skyway_paths: HashMap<i32, Path>,
    slider_path: Path,
    npc_paths: HashMap<i32, Path>,
    npc_placement_paths: HashMap<i32, Path>,
}

pub struct TableData {
    unstable_landings: HashMap<u32, Vec<Position>>,
    xdt_data: XDTData,
    world_name_data: WorldNameDataContainer,
    npcs: Vec<NPCSpawnData>,
    drop_data: DropData,
    path_data: PathData,
    egg_data: EggData,
}
impl TableData {
    pub fn economy_loot(&self,category:crate::tabledata_contracts::economy::LootCategory,id:i32,player:&crate::entity::Player)->FFResult<Option<Vec<Item>>>{
        crate::economy::draw(&self.xdt_data.economy,category,id,player)
    }
    pub fn economy_race_loot(&self,id:i32,rank:u8,player:&crate::entity::Player)->FFResult<Option<Vec<Item>>>{
        crate::economy::draw_rank(&self.xdt_data.economy,crate::tabledata_contracts::economy::LootCategory::Race,id,player,Some(rank))
    }
    pub fn code_rewards(&self, code: &str) -> FFResult<Option<Vec<Item>>> {
        let Some(refs) = self.drop_data.code_items.get(code) else { return Ok(None); };
        let mut items = Vec::new();
        for id in refs {
            let reference = &self.drop_data.item_refs[id];
            let item = Item::new((reference.Type as i16).try_into()?, reference.ItemID as i16);
            item.get_stats()?;
            items.push(item);
        }
        Ok(Some(items))
    }
    fn new() -> FFResult<Self> {
        Self::load().map_err(|e| {
            FFError::build(Severity::Fatal, format!("Failed loading TableData: {}", e))
        })
    }

    fn load() -> Result<Self, String> {
        let file = std::path::Path::new(&config_get().general.table_data_path.get())
            .join("unstable_landings.json");
        let unstable_landings = if file.is_file() {
            let bytes = std::fs::read(&file).map_err(|e| format!("{}: {e}",file.display()))?;
            serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}",file.display()))?
        } else { HashMap::new() };
        let mut data=Self {
            unstable_landings,
            xdt_data: XDTData::load().map_err(|e| format!("Error loading XDT: {}", e))?,
            world_name_data: load_world_name_data()
                .map_err(|e| format!("Error loading world name data: {}", e))?,
            npcs: load_npcs().map_err(|e| format!("Error loading NPC data: {}", e))?,
            drop_data: load_drop_data().map_err(|e| format!("Error loading drop data: {}", e))?,
            path_data: load_path_data().map_err(|e| format!("Error loading path data: {}", e))?,
            egg_data: load_egg_data().map_err(|e| format!("Error loading egg data: {}", e))?,
        };
        // The original 3x3 tutorial district is no longer streamed in the overworld.
        if let Some(landings) = data.unstable_landings.get_mut(&ID_OVERWORLD) {
            let tutorial = 0..3 * crate::chunk::MAP_SQUARE_SIZE;
            landings.retain(|p| !(tutorial.contains(&p.x) && tutorial.contains(&p.y)));
        }
        // Some seasonal shops ship before their rewards. Filter the catalog
        // once so both the wire listing and the purchase check exclude them.
        let drops = &data.drop_data;
        let loot = &data.xdt_data.economy.loot;
        for vendor in data.xdt_data.vendor_data.values_mut() {
            vendor.retain_available_crates(|id| {
                drops.crate_data.contains_key(&i32::from(id))
                    || drops.nano_capsules.contains_key(&id)
                    || loot.iter().any(|s| s.category.is_crate() && s.id == i32::from(id))
            });
        }
        for egg in &data.xdt_data.egg_catalog.eggs {
            if egg.effect_id != 0 && data.get_skill(egg.effect_id as i16).is_err() { return Err(format!("Egg {} has unknown effect {}", egg.id, egg.effect_id)); }
            if egg.drop_crate_id != 0 && !data.xdt_data.item_data.contains_key(&(egg.drop_crate_id, ItemType::Chest)) { return Err(format!("Egg {} has unknown crate {}", egg.id, egg.drop_crate_id)); }
            data.egg_data.egg_stats.insert(egg.id, EggStats {
                crate_id: (egg.drop_crate_id != 0).then_some(egg.drop_crate_id),
                effect_id: (egg.effect_id != 0).then_some(egg.effect_id),
                effect_duration: Duration::from_secs(u64::from(egg.duration)),
                respawn_time: Duration::from_secs(u64::from(egg.regen)),
                nano_potions: egg.nano_potions, weapon_boosts: egg.weapon_boosts,
            });
        }
        for npc in &data.npcs {
            if let Some(id)=npc.path_id {
                if !data.path_data.npc_routes.contains_key(&id){return Err(format!("NPC type {} references missing path ID {id}",npc.npc_type));}
            }
        }
        crate::economy::validate_items(&data.xdt_data.economy,|id,ty|data.xdt_data.item_data.contains_key(&(id,ty)))?;
        for task in data.xdt_data.mission_data.task_definitions.values() {
            for completion in &task.stage.completions{
                if !data.xdt_data.npc_data.contains_key(&completion.npc){return Err(format!("Task {} references unknown completion NPC {}",task.task_id,completion.npc));}
                if completion.next_task>0{
                    let next=data.xdt_data.mission_data.task_definitions.get(&completion.next_task).ok_or_else(||format!("Task {} references unknown next stage {}",task.task_id,completion.next_task))?;
                    if next.mission_id!=task.mission_id{return Err(format!("Task {} has a completion branch in another mission",task.task_id));}
                }
            }
            for route in task.stage.before.iter().chain(&task.stage.after){
                let id=route.route.parse::<i32>().map_err(|_|format!("Task {} has an invalid route ID",task.task_id))?;
                if !data.path_data.npc_routes.contains_key(&id)||!data.npcs.iter().any(|npc|npc.placement_id.and_then(|id|id.checked_add(1))==Some(route.npc_id)){return Err(format!("Task {} references a missing NPC placement or route",task.task_id));}
                if route.replacement_npc>0&&!data.xdt_data.npc_data.contains_key(&route.replacement_npc){return Err(format!("Task {} references a missing replacement NPC",task.task_id));}
            }
            for rule in &task.stage.visibility{if rule.npc_ids.iter().any(|id|!data.npcs.iter().any(|npc|npc.placement_id.and_then(|id|id.checked_add(1))==Some(*id))){return Err(format!("Task {} references a missing visibility NPC placement",task.task_id));}}
            for item in task.inventory.items().chain(task.stage.completions.iter().flat_map(|c|c.conditions.inventory.items())).chain(task.stage.visibility.iter().flat_map(|v|v.conditions.inventory.items())) {
                let ty = ItemType::try_from(item.item_type).map_err(|e|format!("Task {}: {e}",task.task_id))?;
                if !data.xdt_data.item_data.contains_key(&(item.item_id,ty)) {
                    return Err(format!("Task {} references unknown inventory item {}:{}",task.task_id,item.item_type,item.item_id));
                }
            }
        }
        Ok(data)
    }

    pub fn get_item_stats(&self, item_id: i16, item_type: ItemType) -> FFResult<&ItemStats> {
        self.xdt_data
            .item_data
            .get(&(item_id, item_type))
            .ok_or(FFError::build(
                Severity::Warning,
                format!(
                    "Item with ID {} and type {:?} doesn't exist",
                    item_id, item_type
                ),
            ))
    }

    pub fn get_egg_stats(&self, egg_type: i32) -> FFResult<&EggStats> {
        self.egg_data.egg_stats.get(&egg_type).ok_or(FFError::build(
            Severity::Warning,
            format!("Stats for egg type {} don't exist", egg_type),
        ))
    }

    pub fn get_vendor_data(&self, vendor_id: i32) -> FFResult<&VendorData> {
        self.xdt_data
            .vendor_data
            .get(&vendor_id)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("Vendor with ID {} doesn't exist", vendor_id),
            ))
    }

    pub fn get_crocpot_data(&self, level_gap: i16) -> FFResult<&CrocPotData> {
        self.xdt_data
            .crocpot_data
            .get(&level_gap)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("CrocPotOdds for level gap {} don't exist", level_gap),
            ))
    }

    pub fn get_trip_data(&self, trip_id: i32) -> FFResult<&TripData> {
        self.xdt_data
            .transportation_data
            .trip_data
            .get(&trip_id)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("Trip data for trip id {} doesn't exist", trip_id),
            ))
    }

    pub fn get_scamper_data(&self, location_id: i32) -> FFResult<&TransporterData> {
        self.xdt_data
            .transportation_data
            .scamper_data
            .get(&location_id)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("Scamper data for location id {} doesn't exist", location_id),
            ))
    }

    pub fn get_skyway_data(&self, location_id: i32) -> FFResult<&TransporterData> {
        self.xdt_data
            .transportation_data
            .monkey_skyway_data
            .get(&location_id)
            .ok_or(FFError::build(
                Severity::Warning,
                format!(
                    "Monkey Skyway data for location id {} doesn't exist",
                    location_id
                ),
            ))
    }

    pub fn get_warp_data(&self, warp_id: i32) -> FFResult<&WarpData> {
        self.xdt_data
            .instance_data
            .warp_data
            .get(&warp_id)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("Warp data for warp id {} doesn't exist", warp_id),
            ))
    }

    pub fn get_nano_stats(&self, nano_id: i16) -> FFResult<&NanoStats> {
        self.xdt_data
            .nano_data
            .nano_stats
            .get(&nano_id)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("Nano stats for nano id {} doesn't exist", nano_id),
            ))
    }

    /// How many entries the client's nano book needs to hold, i.e. one past
    /// the highest nano ID the XDT defines.
    pub fn get_nano_book_size(&self) -> usize {
        self.xdt_data
            .nano_data
            .nano_stats
            .keys()
            .max()
            .map_or(0, |max_id| *max_id as usize + 1)
            .max(SIZEOF_NANO_BANK_SLOT as usize)
    }

    pub fn get_nano_tuning(&self, tuning_id: i16) -> FFResult<&NanoTuning> {
        self.xdt_data
            .nano_data
            .nano_tunings
            .get(&tuning_id)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("Nano tuning with tuning id {} doesn't exist", tuning_id),
            ))
    }

    pub fn get_skill(&self, skill_id: i16) -> FFResult<&Skill> {
        self.xdt_data
            .skill_data
            .skills
            .get(&skill_id)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("Skill with id {} doesn't exist", skill_id),
            ))
    }

    /// Race configuration for an Infected Zone, keyed by its EP id.
    pub fn get_race_data(&self, ep_id: i32) -> FFResult<&RaceData> {
        self.drop_data.race_data.get(&ep_id).ok_or(FFError::build(
            Severity::Warning,
            format!("Race data for EP {} doesn't exist", ep_id),
        ))
    }

    pub fn get_map_data(&self, map_num: u32) -> FFResult<&MapData> {
        self.xdt_data
            .instance_data
            .map_data
            .get(&map_num)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("Map data for map num {} doesn't exist", map_num),
            ))
    }

    fn make_npcs_from_spawn_data(
        spawn_data: &NPCSpawnData,
        entity_map: &mut EntityMap,
        channel_num: u8,
        spawn_id: Option<SpawnId>,
    ) -> Vec<NPC> {
        let dat = spawn_data;
        let mut npcs = Vec::new();
        let mut member_id = |slot| match spawn_id {
            Some(id) => id.network(channel_num, slot),
            None => entity_map.gen_next_npc_id(),
        };
        let mut npc = match NPC::new(
            member_id(0),
            dat.npc_type,
            Position {
                x: dat.pos.x,
                y: dat.pos.y,
                z: dat.pos.z,
            },
            dat.angle,
            InstanceID {
                channel_num,
                map_num: dat.map_num.unwrap_or(ID_OVERWORLD),
                instance_num: None,
            },
        ) {
            Ok(npc) => npc,
            Err(e) => {
                log(
                    e.get_severity(),
                    &format!("Failed to spawn NPC: {}", e.get_msg()),
                );
                return npcs;
            }
        };

        npc.hidden=dat.hidden;
        npc.authored_id=dat.placement_id.and_then(|id|id.checked_add(1));
        npc.map_icon=dat.map_icon.unwrap_or(true);
        npc.interactable=dat.interactable;
        npc.scale=dat.scale;

        for follower_data in &dat.followers {
            let id = member_id(follower_data.slot);
            let mut follower = match NPC::new(
                id,
                follower_data.npc_type,
                dat.pos + follower_data.offset,
                dat.angle,
                InstanceID {
                    channel_num,
                    map_num: dat.map_num.unwrap_or(ID_OVERWORLD),
                    instance_num: None,
                },
            ) {
                Ok(follower) => follower,
                Err(e) => {
                    log(
                        e.get_severity(),
                        &format!("Failed to spawn NPC follower: {}", e.get_msg()),
                    );
                    continue;
                }
            };

            follower.hidden=dat.hidden;
            follower.map_icon=npc.map_icon;
            follower.interactable=npc.interactable;
            follower.scale=dat.scale;
            follower.tight_follow = Some((EntityID::NPC(npc.id), follower_data.offset));
            npcs.push(follower);
        }
        npcs.push(npc);
        npcs
    }

    pub fn make_all_npcs(&self, entity_map: &mut EntityMap, channel_num: u8) -> Vec<NPC> {
        let mut npcs = Vec::new();
        for dat in &self.npcs {
            let id = dat.spawn_id().expect("validated NPC placement");
            let mut spawned = Self::make_npcs_from_spawn_data(dat, entity_map, channel_num, Some(id));
            if let Some(path) = dat.path_id.and_then(|id| self.path_data.npc_routes.get(&id)).or_else(|| dat.placement_id
                .and_then(|id| self.path_data.npc_placement_paths.get(&id))
            )
            {
                // Only the placed NPC owns an ID route; followers have their own types.
                if let Some(npc) = spawned.last_mut() {
                    npc.authored_path = Some(path.clone());
                    npc.path = Some(path.clone());
                }
            }
            if !spawned.is_empty() {
                let source = if dat.placement_id.is_some() { "npc" } else if dat.group_id.is_some() { "group" } else { "mob" };
                let key = format!("{source}:{}:{}", dat.source_key, dat.npc_type);
                entity_map.editor.record_npcs(key, dat.group_id, &spawned);
            }
            npcs.extend(spawned);
        }
        npcs
    }

    // Keep actual placement groups when available. XDT supplies additional
    // boss escorts, while ordinary ungrouped mobs can be placed as a trio.
    pub(crate) fn editor_catalog(&self) -> Vec<(i32, i32, bool)> {
        let mut groups = HashMap::new();
        for row in &self.npcs {
            if let Some(group) = row.group_id {
                if !row.followers.is_empty() {
                    let boss = row.followers.iter().any(|f| f.npc_type != row.npc_type);
                    groups.entry((row.npc_type, boss)).or_insert(group);
                }
            }
        }
        for (index, members) in self.xdt_data.npc_groups.iter().enumerate() {
            if members.len() >= 2 && members[0] != members[1] && members.iter().all(|ty|
                self.xdt_data.npc_data.get(ty).is_some_and(|n| n.stats.team == CombatantTeam::Mob && n.stats.max_hp > 0))
            {
                groups.entry((members[0], true)).or_insert(-3 - index as i32);
            }
        }
        for (&ty, data) in &self.xdt_data.npc_data {
            if data.stats.team == CombatantTeam::Mob && data.stats.max_hp > 0 &&
                !groups.contains_key(&(ty, true)) {
                groups.entry((ty, false)).or_insert(-2);
            }
        }
        let mut rows: Vec<_> = self.egg_data.egg_stats.keys().map(|&id| (id, -1, false)).collect();
        rows.extend(groups.into_iter().map(|((ty, boss), group)| (ty, group, boss)));
        rows.sort_unstable();
        rows
    }

    pub(crate) fn make_editor_group(&self, map: &mut EntityMap, channel: u8, ty: i32, group: i32,
        spawn_id: Option<SpawnId>) -> Vec<NPC> {
        if group >= 0 {
            return self.spawn_group(map, channel, group, spawn_id);
        }
        let trio = [ty; 3];
        let members = if group == -2 {
            &trio[..]
        } else if let Some(members) = self.xdt_data.npc_groups.get((-3i64 - group as i64) as usize) {
            members.as_slice()
        } else {
            return vec![];
        };
        if members.first() != Some(&ty) { return vec![]; }
        let offsets = [(-320, -270), (320, -270), (-420, 160), (420, 160)];
        let data = NPCSpawnData {
            source_key: group, hidden: false, map_icon: None, interactable: true,
            scale: 1., path_id: None, placement_id: None, group_id: None, npc_type: ty,
            pos: Position::default(), angle: 0, map_num: None,
            followers: members[1..].iter().zip(offsets).enumerate().map(|(i, (&npc_type, (x, y)))|
                FollowerData { slot: i as u32 + 1, npc_type, offset: Position::new(x, y, 0) }).collect(),
        };
        Self::make_npcs_from_spawn_data(&data, map, channel, spawn_id)
    }

    pub fn make_group_npcs(
        &self,
        entity_map: &mut EntityMap,
        channel_num: u8,
        group_id: i32,
    ) -> Vec<NPC> {
        // A GM can summon the same template repeatedly alongside its original.
        self.spawn_group(entity_map, channel_num, group_id, None)
    }

    fn spawn_group(
        &self,
        entity_map: &mut EntityMap,
        channel_num: u8,
        group_id: i32,
        spawn_id: Option<SpawnId>,
    ) -> Vec<NPC> {
        let mut npcs = Vec::new();
        for dat in &self.npcs {
            // inefficient, but not worth having a separate data structure for
            if dat.group_id == Some(group_id) {
                let mut spawned=Self::make_npcs_from_spawn_data(
                    dat,
                    entity_map,
                    channel_num,
                    spawn_id,
                );
                if let Some(path)=dat.path_id.and_then(|id|self.path_data.npc_routes.get(&id)) {
                    if let Some(npc)=spawned.last_mut(){npc.authored_path=Some(path.clone());npc.path=Some(path.clone());}
                }
                npcs.extend(spawned);
                break;
            }
        }
        npcs
    }

    pub fn make_eggs(&self, entity_map: &mut EntityMap, channel_num: u8) -> Vec<Egg> {
        let mut eggs = Vec::new();
        for dat in &self.egg_data.eggs {
            let egg = Egg::new(
                entity_map.gen_next_egg_id(),
                dat.egg_type,
                Position {
                    x: dat.pos.x,
                    y: dat.pos.y,
                    z: dat.pos.z,
                },
                InstanceID {
                    channel_num,
                    map_num: dat.map_num.unwrap_or(ID_OVERWORLD),
                    instance_num: None,
                },
                false,
            );
            entity_map.editor.record_egg(&egg);
            eggs.push(egg);
        }
        eggs
    }

    pub fn nano_capsule(&self, crate_id: i16) -> Option<i16> {
        self.drop_data.nano_capsules.get(&crate_id).copied()
    }

    fn crate_pool(&self, crate_id: i16, gender: i32) -> FFResult<(Vec<CrateCandidate>, Vec<i32>)> {
        let crate_data =
            self.drop_data
                .crate_data
                .get(&(crate_id as i32))
                .ok_or(FFError::build(
                    Severity::Warning,
                    format!("No C.R.A.T.E. data for id {}", crate_id),
                ))?;

        let item_set =
            self.drop_data
                .item_sets
                .get(&crate_data.ItemSetID)
                .ok_or(FFError::build(
                    Severity::Warning,
                    format!("No item set with id {}", crate_data.ItemSetID),
                ))?;

        let rarity_weights = self
            .drop_data
            .rarity_weights
            .get(&crate_data.RarityWeightID)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("No rarity data for id {}", crate_data.RarityWeightID),
            ))?;

        let mut pool = Vec::with_capacity(item_set.ItemReferenceIDs.len());
        for id in &item_set.ItemReferenceIDs {
            let entry = self.drop_data.item_refs.get(id).ok_or_else(|| {
                FFError::build(
                    Severity::Warning,
                    format!("Missing item reference {id} in crate {crate_id}"),
                )
            })?;
            let key = id.to_string();
            let ty = (entry.Type as i16).try_into()?;
            let stats = self.get_item_stats(entry.ItemID as i16, ty)?;
            let required = item_set
                .AlterGenderMap
                .get(&key)
                .copied()
                .unwrap_or(i32::from(stats.gender.unwrap_or(0)));
            if !item_set.IgnoreGender && required != 0 && required != gender {
                continue;
            }
            let weight = item_set
                .AlterItemWeightMap
                .get(&key)
                .copied()
                .unwrap_or(item_set.DefaultItemWeight);
            if weight <= 0 {
                continue;
            }
            // General items and chests have no m_iRarity in XDT. OpenFusion gives
            // them rarity 1. Only an explicit zero participates in every tier.
            let rarity = item_set
                .AlterRarityMap
                .get(&key)
                .copied()
                .unwrap_or(i32::from(stats.rarity.unwrap_or(1)));
            pool.push(CrateCandidate {
                item: Item::new(ty, entry.ItemID as i16),
                rarity: if item_set.IgnoreRarity { 0 } else { rarity },
                weight,
            });
        }

        // Racing crates often contain a single set. Roll only among tiers that
        // this player can actually receive, preserving the relative weights.
        let mut weights = rarity_weights.Weights.clone();
        for (index, weight) in weights.iter_mut().enumerate() {
            if !pool
                .iter()
                .any(|v| v.rarity == 0 || v.rarity == index as i32 + 1)
            {
                *weight = 0;
            }
        }
        if !weights.iter().any(|&weight| weight > 0) {
            return Err(FFError::build(
                Severity::Warning,
                format!("No eligible rewards in crate {crate_id} for gender {gender}"),
            ));
        }
        Ok((pool, weights))
    }

    pub fn get_item_from_crate(&self, crate_id: i16, gender: i32) -> FFResult<Item> {
        let (mut pool, weights) = self.crate_pool(crate_id, gender)?;
        let rarity = (util::weighted_rand(&weights) + 1) as i32;
        pool.retain(|v| v.rarity == 0 || v.rarity == rarity);
        let item_weights: Vec<_> = pool.iter().map(|v| v.weight).collect();
        Ok(pool[util::weighted_rand(&item_weights)].item)
    }

    fn mob_drop(&self, mob_type: i32) -> FFResult<&MobDrop> {
        let mapping = self.drop_data.mob_drop_data.get(&mob_type).ok_or_else(|| {
            FFError::build(
                Severity::Warning,
                format!("No mob drop data for mob type {}", mob_type),
            )
        })?;

        self.drop_data.mob_drops.get(&mapping.MobDropID).ok_or_else(|| {
            FFError::build(
                Severity::Warning,
                format!("No mob drop for mob drop id {}", mapping.MobDropID),
            )
        })
    }

    // Some boss tables contain a fixed chest and no currency. Multiplying
    // zero would silently lose the guaranteed reward on two rolls out of three.
    fn radar_drop(&self, mob_type: i32) -> Option<&MobDrop> {
        let drop = self.mob_drop(mob_type).ok()?;
        let data = &self.drop_data;
        let amounts = data.misc_drop_types.get(&drop.MiscDropTypeID)?;
        let misc = data.misc_drop_chances.get(&drop.MiscDropChanceID)?;
        let crates = &data.crate_drop_types.get(&drop.CrateDropTypeID)?.CrateIDs;
        let chance = data.crate_drop_chances.get(&drop.CrateDropChanceID)?;
        let weights = &chance.CrateTypeDropWeights;
        let total = weights.iter().try_fold(0i32, |sum, &w| sum.checked_add(w))?;
        (amounts.TaroAmount > 0
            && amounts.FMAmount > 0
            && misc.TaroDropChanceTotal > 0
            && misc.FMDropChanceTotal > 0
            && misc.PotionDropChanceTotal > 0
            && misc.BoostDropChanceTotal > 0
            && chance.DropChanceTotal > 0
            && total > 0
            && weights.iter().all(|&w| w >= 0)
            && crates.len() == weights.len()
            && crates.iter().all(|id| {
                (1..=i16::MAX as i32).contains(id) && data.crate_data.contains_key(id)
            }))
            .then_some(drop)
    }

    pub(crate) fn can_roll_radar(&self, mob_type: i32) -> bool {
        self.radar_drop(mob_type).is_some()
    }

    /// The flag protects a guaranteed chest from ordinary loot overrides.
    pub(crate) fn get_radar_reward(&self, mob_type: i32, room_for_crate: bool) -> FFResult<(Reward, bool)> {
        let drop = self.radar_drop(mob_type).ok_or_else(|| {
            FFError::build(Severity::Warning, format!("No Radar rewards for mob type {mob_type}"))
        })?;
        // Ordinary item drops are discarded when the bag is full. Always pay
        // the Radar bonus by rolling only currencies if the chest cannot fit.
        let choices = if room_for_crate { 3 } else { 2 };
        let bonus = match thread_rng().gen_range(0..choices) {
            0 => RadarBonus::Taros,
            1 => RadarBonus::FusionMatter,
            _ => RadarBonus::Crate,
        };
        let reward = self.roll_mob_reward(drop, Some(bonus));
        Ok((reward, bonus == RadarBonus::Crate))
    }

    pub fn get_mob_reward(&self, mob_type: i32) -> FFResult<Reward> {
        Ok(self.roll_mob_reward(self.mob_drop(mob_type)?, None))
    }

    fn roll_mob_reward(&self, mob_drop: &MobDrop, radar: Option<RadarBonus>) -> Reward {
        let mut rng = thread_rng();
        let mut reward = Reward::new(RewardCategory::Combat);

        let apply_misc_drop = |rng: &mut ThreadRng, reward: &mut Reward| {
            let misc_drop_type = self
                .drop_data
                .misc_drop_types
                .get(&mob_drop.MiscDropTypeID)
                .ok_or(FFError::build(
                    Severity::Warning,
                    format!("No such misc drop type {}", mob_drop.MiscDropTypeID),
                ))?;
            let misc_drop_chance = self
                .drop_data
                .misc_drop_chances
                .get(&mob_drop.MiscDropChanceID)
                .ok_or(FFError::build(
                    Severity::Warning,
                    format!("No such misc drop chance {}", mob_drop.MiscDropChanceID),
                ))?;
            if radar == Some(RadarBonus::Taros) {
                reward.taros = misc_drop_type.TaroAmount.saturating_mul(10);
            } else if rng.gen_range(0..misc_drop_chance.TaroDropChanceTotal)
                < misc_drop_chance.TaroDropChance
            {
                reward.taros = misc_drop_type.TaroAmount;
            }
            if radar == Some(RadarBonus::FusionMatter) {
                reward.fusion_matter = misc_drop_type.FMAmount.saturating_mul(5);
            } else if rng.gen_range(0..misc_drop_chance.FMDropChanceTotal)
                < misc_drop_chance.FMDropChance
            {
                reward.fusion_matter = misc_drop_type.FMAmount;
            }
            if rng.gen_range(0..misc_drop_chance.PotionDropChanceTotal)
                < misc_drop_chance.PotionDropChance
            {
                reward.nano_potions = misc_drop_type.PotionAmount;
            }
            if rng.gen_range(0..misc_drop_chance.BoostDropChanceTotal)
                < misc_drop_chance.BoostDropChance
            {
                reward.weapon_boosts = misc_drop_type.BoostAmount;
            }
            Ok(())
        };

        let apply_crate_drop = |rng: &mut ThreadRng, reward: &mut Reward| {
            // TODO event crate drops
            let crate_drop_type = self
                .drop_data
                .crate_drop_types
                .get(&mob_drop.CrateDropTypeID)
                .ok_or(FFError::build(
                    Severity::Warning,
                    format!("No such crate drop type {}", mob_drop.CrateDropTypeID),
                ))?;
            let crate_drop_chance = self
                .drop_data
                .crate_drop_chances
                .get(&mob_drop.CrateDropChanceID)
                .ok_or(FFError::build(
                    Severity::Warning,
                    format!("No such crate drop chance {}", mob_drop.CrateDropChanceID),
                ))?;
            let guaranteed = radar == Some(RadarBonus::Crate);
            // A second, ordinary chest roll would raise the marked mob's
            // total chest chance from one third to roughly 56%.
            if guaranteed
                || (radar.is_none()
                    && rng.gen_range(0..crate_drop_chance.DropChanceTotal) < crate_drop_chance.DropChance)
            {
                let adjusted = if guaranteed {
                    crate_drop_chance.radar_weights()
                } else {
                    None
                };
                let weights = adjusted.as_ref().map_or(
                    crate_drop_chance.CrateTypeDropWeights.as_slice(),
                    |w| w.as_slice(),
                );
                let crate_id = crate_drop_type.CrateIDs[util::weighted_rand(weights)];
                let crate_item = Item::new(ItemType::Chest, crate_id as i16);
                reward.items.push(crate_item);
            }
            Ok(())
        };

        log_if_failed(apply_misc_drop(&mut rng, &mut reward));
        if let Err(e) = apply_crate_drop(&mut rng, &mut reward) {
            log_error(e);
            reward.items.push(util::get_random_gumball());
        }

        reward
    }

    pub fn get_npc_path(&self, npc_type: i32) -> Option<Path> {
        self.path_data.npc_paths.get(&npc_type).cloned()
    }

    pub(crate) fn npc_routes(&self) -> &HashMap<i32, Path> {
        &self.path_data.npc_routes
    }
    pub fn get_authored_npc_route(&self,id:i32)->Option<Path>{self.path_data.npc_routes.get(&id).map(Path::once)}

    pub fn get_slider_path(&self) -> Path {
        self.path_data.slider_path.clone()
    }

    pub fn get_skyway_path(&self, path_id: i32) -> FFResult<Path> {
        self.path_data
            .skyway_paths
            .get(&path_id)
            .cloned()
            .ok_or(FFError::build(
                Severity::Warning,
                format!("No skyway path with id {}", path_id),
            ))
    }

    pub fn get_task_definition(&self, task_id: i32) -> FFResult<&TaskDefinition> {
        self.xdt_data
            .mission_data
            .task_definitions
            .get(&task_id)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("Task with id {} doesn't exist", task_id),
            ))
    }

    pub fn get_mission_definition(&self, mission_id: i32) -> FFResult<&MissionDefinition> {
        self.xdt_data
            .mission_data
            .mission_definitions
            .get(&mission_id)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("Mission with id {} doesn't exist", mission_id),
            ))
    }

    pub fn get_player_stats(&self, level: i16) -> FFResult<&PlayerStats> {
        self.xdt_data
            .player_data
            .get(&level)
            .map(|d| &d.stats)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("Player stats for level {} don't exist", level),
            ))
    }

    pub fn get_npc_name(&self, npc_type: i32) -> FFResult<&str> {
        self.xdt_data
            .npc_data
            .get(&npc_type)
            .map(|d| d.name.as_str())
            .ok_or(FFError::build(
                Severity::Warning,
                format!("NPC name for type {} doesn't exist", npc_type),
            ))
    }

    pub fn get_npc_ambient(&self,npc_type:i32)->FFResult<&[crate::barker::AmbientBarker]>{
        self.xdt_data.npc_data.get(&npc_type).map(|npc|npc.ambient.as_slice()).ok_or_else(||FFError::build(Severity::Warning,format!("Unknown NPC type {npc_type}")))
    }
    pub fn get_npc_speech(&self,npc_type:i32)->Option<&crate::tabledata_contracts::npc_speech::NpcSpeech>{self.xdt_data.npc_data.get(&npc_type).map(|npc|&npc.speech)}
    pub fn get_npc_stats(&self, npc_type: i32) -> FFResult<&NPCStats> {
        self.xdt_data
            .npc_data
            .get(&npc_type)
            .map(|d| &d.stats)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("NPC stats for type {} don't exist", npc_type),
            ))
    }

    pub fn get_mission_reward(&self, reward_id: i32) -> FFResult<Reward> {
        self.xdt_data
            .mission_data
            .rewards
            .get(&reward_id)
            .cloned()
            .ok_or(FFError::build(
                Severity::Warning,
                format!("Reward with id {} doesn't exist", reward_id),
            ))
    }

    /// Some portal and respawn coordinates are in midair or above poison.
    /// Only destinations checked against the map's actual collision are valid.
    pub fn unstable_destination(&self, current: Position, map: u32) -> Option<Position> {
        self.unstable_landings.get(&map)?.iter().copied()
            .filter(|point| *point != Position::default() && point.distance_to(&current) >= 150)
            .choose(&mut thread_rng())
    }

    pub(crate) fn landing_samples(&self, map: u32) -> &[Position] {
        self.unstable_landings.get(&map).map(Vec::as_slice).unwrap_or_default()
    }

    pub fn get_nearest_respawn_point(&self, pos: Position, map_num: u32) -> Option<Position> {
        self.xdt_data
            .respawn_data
            .iter()
            .filter_map(|rd| {
                if rd.map_num == map_num {
                    Some(rd.pos)
                } else {
                    None
                }
            })
            .min_by_key(|p| {
                let dx = p.x - pos.x;
                let dy = p.y - pos.y;
                dx.abs() + dy.abs()
            })
    }

    pub fn get_world_name_data(&self, chunk: ChunkCoords) -> Option<&WorldNameData> {
        let map_num = self.world_name_data.lookup_grid.get(&(chunk.x, chunk.y))?;

        self.world_name_data.world_name_data.get(map_num)
    }
}

pub fn tdata_init() -> FFResult<&'static TableData> {
    if TABLE_DATA.get().is_none() {
        let load_start = SystemTime::now();
        let tdata = TableData::new()?;
        let load_time = load_start.elapsed().unwrap();

        let _ = TABLE_DATA.set(tdata);
        log(
            Severity::Info,
            &format!("Loaded TableData ({:.2}s)", load_time.as_secs_f32()),
        );
    }

    Ok(tdata_get())
}

pub(crate) fn infected_zone_at(square: (i32, i32)) -> Option<u32> {
    TABLE_DATA.get()?.xdt_data.instance_data.infected_by_square.get(&square).copied()
}

pub fn tdata_get() -> &'static TableData {
    TABLE_DATA.get().expect("TableData not initialized")
}

fn load_json(filename: &str) -> Result<Map<String, Value>, String> {
    let tdata_path = config_get().general.table_data_path.get();
    let path = std::path::Path::new(&tdata_path).join(filename);

    let file = std::fs::read_to_string(path.clone())
        .map_err(|e| format!("Couldn't read file {:?}: {}", path, e))?;
    let json = serde_json::from_str(&file)
        .map_err(|e| format!("Couldn't parse {:?} as JSON: {}", path, e))?;

    let Value::Object(root) = json else {
        return Err(format!("Malformed {:?}", path));
    };
    // TODO patching
    Ok(root)
}

fn get_object<'a>(
    root: &'a Map<String, Value>,
    key: &'static str,
) -> Result<&'a Map<String, Value>, String> {
    root.get(key)
        .ok_or(format!("Key missing: {}", key))
        .and_then(|v| {
            if let Value::Object(v) = v {
                Ok(v)
            } else {
                Err(format!("Value is not an object: {}", key))
            }
        })
}

fn get_table_values<'a>(
    root: &'a Map<String, Value>,
    key: &str,
) -> Result<Vec<&'a Value>, String> {
    match root.get(key) {
        Some(Value::Object(table)) => Ok(table.values().collect()),
        Some(Value::Array(table)) => Ok(table.iter().collect()),
        Some(_) => Err(format!("Value is not an object or array: {}", key)),
        None => Err(format!("Key missing: {}", key)),
    }
}

fn get_array<'a>(
    root: &'a Map<String, Value>,
    key: &'static str,
) -> Result<&'a Vec<Value>, String> {
    root.get(key)
        .ok_or(format!("Key missing: {}", key))
        .and_then(|v| {
            if let Value::Array(v) = v {
                Ok(v)
            } else {
                Err(format!("Value is not an array: {}", key))
            }
        })
}

fn load_item_data(
    root: &Map<String, Value>,
) -> Result<HashMap<(i16, ItemType), ItemStats>, String> {
    const ITEM_TABLE_ITEM_DATA_KEY: &str = "m_pItemData";

    fn load_item_data_for_type(
        root: &Map<String, Value>,
        map: &mut HashMap<(i16, ItemType), ItemStats>,
        item_type: ItemType,
    ) -> Result<(), String> {
        #[derive(Deserialize)]
        struct ItemDataEntry {
            m_iItemNumber: i32,
            m_iItemName: Option<i32>,
            m_iComment: Option<i32>,
            m_iTradeAble: i32,
            m_iItemPrice: i32,
            m_iItemSellPrice: i32,
            m_iSellAble: i32,
            m_iStackNumber: i16,
            m_iIcon: Option<i32>,
            m_fStyleMod_TrumpMonster: Option<f32>,
            m_fStyleMod_Trumped: Option<f32>,
            m_iEquipLoc: Option<i32>,
            m_iEquipType: Option<i32>,
            m_ibattery: Option<i32>,
            m_iBatteryDrain: Option<i32>,
            m_iMinReqLev: Option<i32>,
            m_iMentor: Option<i32>,
            m_iItemType: Option<i32>,
            m_iLinkSkill: Option<i32>,
            m_iStimPackAttri: Option<i32>,
            m_iAtkRange: Option<i32>,
            m_iAtkAngle: Option<i32>,
            m_iAtkRate: Option<i32>,
            m_iEffectArea: Option<i32>,
            m_iTargetMode: Option<i32>,
            m_iTargetNumber: Option<i32>,
            m_iInitalTime: Option<i32>,
            m_iDeliverTime: Option<i32>,
            m_iDelayTime: Option<i32>,
            m_iDurationTime: Option<i32>,
            m_iUp_power: Option<i32>,
            m_iUp_accuracy: Option<i32>,
            m_iUp_protection: Option<i32>,
            m_iUp_dodge: Option<i32>,
            m_iUp_runSpeed: Option<i32>,
            m_iUp_swimSpeed: Option<i32>,
            m_iUp_jumpHeight: Option<i32>,
            m_iUp_jumpDistance: Option<i32>,
            m_iUp_atkRate: Option<i32>,
            m_iUp_effectArea: Option<i32>,
            m_iUp_addFusionMatter: Option<i32>,
            m_iUp_addCandy: Option<i32>,
            m_iUp_addItemfind: Option<i32>,
            m_iMesh: Option<i32>,
            m_iTexture: Option<i32>,
            m_iTexture2: Option<i32>,
            m_iEffect1: Option<i32>,
            m_iSound1: Option<i32>,
            m_iReqSex: Option<i32>,
            m_iRarity: Option<i32>,
            m_iPointRat: Option<i32>,
            m_iGroupRat: Option<i32>,
            m_iDefenseRat: Option<i32>,
            m_iEffect2: Option<i32>,
            m_iSound2: Option<i32>,
            m_iCashAble: Option<i32>,
        }

        let table_key = match item_type {
            ItemType::Hand => "m_pWeaponItemTable",
            ItemType::UpperBody => "m_pShirtsItemTable",
            ItemType::LowerBody => "m_pPantsItemTable",
            ItemType::Foot => "m_pShoesItemTable",
            ItemType::Head => "m_pHatItemTable",
            ItemType::Face => "m_pGlassItemTable",
            ItemType::Back => "m_pBackItemTable",
            ItemType::General => "m_pGeneralItemTable",
            ItemType::Quest => "m_pQuestItemTable",
            ItemType::Chest => "m_pChestItemTable",
            ItemType::Vehicle => "m_pVehicleItemTable",
            _ => unimplemented!(),
        };

        let item_table = get_object(root, table_key)?;
        let item_data = get_array(item_table, ITEM_TABLE_ITEM_DATA_KEY)?;
        for i in item_data {
            let mut row = i.clone();
            // Ordinary copies of quest-table items use real inventory slots.
            // Abstract mission quest counters continue through the separate qitem path.
            if item_type == ItemType::Quest {
                let fields = row.as_object_mut().ok_or("Invalid quest item row")?;
                for (key,value) in [("m_iTradeAble",0),("m_iItemPrice",0),("m_iItemSellPrice",0),("m_iSellAble",0),("m_iStackNumber",99)] {
                    fields.entry(key).or_insert(value.into());
                }
            }
            let data: ItemDataEntry = serde_json::from_value(row)
                .map_err(|e| format!("Malformed item data entry ({:?}): {} {}", item_type, e, i))?;
            let key = (data.m_iItemNumber as i16, item_type);
            let data = ItemStats {
                buy_price: data.m_iItemPrice as u32,
                sell_price: data.m_iItemSellPrice as u32,
                sellable: data.m_iSellAble != 0,
                tradeable: data.m_iTradeAble != 0,
                max_stack_size: data.m_iStackNumber as u16,
                required_level: data.m_iMinReqLev.unwrap_or(0) as i16,
                mentor: data.m_iMentor.map(|mentor| mentor as i16),
                cash_item: data.m_iCashAble.is_some_and(|value| value > 0),
                general_kind: data.m_iItemType,
                linked_skill: data.m_iLinkSkill.filter(|id| *id > 0).map(|id| i16::try_from(id)).transpose().map_err(|_| "Linked general skill exceeds i16")?,
                stimpack_attribute: data.m_iStimPackAttri,
                rarity: data.m_iRarity.map(|v| v as i8),
                gender: data.m_iReqSex.map(|v| v as i8),
                single_power: data.m_iPointRat,
                multi_power: data.m_iGroupRat,
                target_mode: match data.m_iTargetMode {
                    Some(v) => Some(v.try_into().map_err(|e: FFError| e.get_msg().to_string())?),
                    None => None,
                },
                // Native cnWarHead::InitInfo uses DurationTime in tenths of a second.
                projectile_time: data.m_iDurationTime.map(|v| Duration::from_millis(v.max(0) as u64 * 100)),
                attack_range: data.m_iAtkRange.unwrap_or(0).max(0) as u32,
                effect_area: data.m_iEffectArea.unwrap_or(0).max(0) as u32,
                target_count: data.m_iTargetNumber.unwrap_or(1).max(1) as usize,
                attack_delay: Duration::from_millis(data.m_iDelayTime.unwrap_or(10).max(1) as u64 * 100),
                defense: data.m_iDefenseRat,
                speed: data.m_iUp_runSpeed,
            };
            map.insert(key, data);
        }
        Ok(())
    }

    let mut map = HashMap::new();
    load_item_data_for_type(root, &mut map, ItemType::Hand)?;
    load_item_data_for_type(root, &mut map, ItemType::UpperBody)?;
    load_item_data_for_type(root, &mut map, ItemType::LowerBody)?;
    load_item_data_for_type(root, &mut map, ItemType::Foot)?;
    load_item_data_for_type(root, &mut map, ItemType::Head)?;
    load_item_data_for_type(root, &mut map, ItemType::Face)?;
    load_item_data_for_type(root, &mut map, ItemType::Back)?;
    load_item_data_for_type(root, &mut map, ItemType::Vehicle)?;
    load_item_data_for_type(root, &mut map, ItemType::General)?;
    load_item_data_for_type(root, &mut map, ItemType::Chest)?;
    if root.contains_key("m_pQuestItemTable") { load_item_data_for_type(root, &mut map, ItemType::Quest)?; }
    Ok(map)
}

fn load_vendor_data(root: &Map<String, Value>) -> Result<HashMap<i32, VendorData>, String> {
    const VENDOR_TABLE_KEY: &str = "m_pVendorTable";
    const VENDOR_TABLE_ITEM_DATA_KEY: &str = "m_pItemData";

    #[derive(Deserialize)]
    struct VendorDataEntry {
        m_iNpcNumber: i32,
        m_iSortNumber: i32,
        m_iItemType: i16,
        m_iitemID: i16,
        m_iSellCost: i32,
    }

    let vendor_table = get_object(root, VENDOR_TABLE_KEY)?;
    let item_data = get_array(vendor_table, VENDOR_TABLE_ITEM_DATA_KEY)?;

    let mut vendor_data = HashMap::new();
    for v in item_data {
        let vendor_data_entry: VendorDataEntry = serde_json::from_value(v.clone())
            .map_err(|e| format!("Malformed vendor data entry: {} {}", e, v))?;
        let key = vendor_data_entry.m_iNpcNumber;
        let vendor_data_entry = VendorItem {
            native: None,
            sort_number: vendor_data_entry.m_iSortNumber,
            ty: vendor_data_entry
                .m_iItemType
                .try_into()
                .map_err(|e: FFError| e.get_msg().to_string())?,
            id: vendor_data_entry.m_iitemID,
        };

        let vendor = vendor_data.entry(key).or_insert_with(|| VendorData::new(key));
        // The 0104 vehicle catalogs repeat pages with overlapping stock. Keep
        // the first sort index for each product. Native offers can have conditions.
        if !vendor.has_item(vendor_data_entry.id, vendor_data_entry.ty) {
            vendor.insert(vendor_data_entry);
        }
    }
    for listing in crate::economy::load(root)?.vendors {
        let mut vendor=VendorData::new(listing.id);
        for (sort,rule) in listing.items.into_iter().enumerate(){
            vendor.insert(VendorItem {sort_number:sort as i32,ty:rule.item_type.try_into().map_err(|e:FFError|e.get_msg().to_owned())?,id:rule.item_id,native:Some(rule)});
        }
        vendor_data.insert(listing.id,vendor);
    }
    // Early-world guide shops have no 0104 VendorTable rows. Their paired
    // later-world shops carry the same guide-specific catalog; preserve the
    // early NPC type as the wire vendor ID and in every returned listing.
    for (early, later) in [(643, 644), (645, 646), (647, 648), (649, 650)] {
        if !vendor_data.contains_key(&early) {
            if let Some(source) = vendor_data.get(&later) {
                let catalog = source.with_vendor_id(early);
                vendor_data.insert(early, catalog);
            }
        }
    }
    Ok(vendor_data)
}

fn load_crocpot_data(root: &Map<String, Value>) -> Result<HashMap<i16, CrocPotData>, String> {
    const CROCPOT_TABLE_KEY: &str = "m_pCombiningTable";
    const CROCPOT_TABLE_CROCPOT_DATA_KEY: &str = "m_pCombiningData";

    #[derive(Deserialize)]
    struct CrocPotDataEntry {
        m_iLevelGap: i32,
        m_fSameGrade: f32,
        m_fOneGrade: f32,
        m_fTwoGrade: f32,
        m_fThreeGrade: f32,
        m_fLevelGapStandard: f32,
        m_iLookConstant: i32,
        m_iStatConstant: i32,
    }

    let crocpot_table = get_object(root, CROCPOT_TABLE_KEY)?;
    let crocpot_data = get_array(crocpot_table, CROCPOT_TABLE_CROCPOT_DATA_KEY)?;
    let mut crocpot_table = HashMap::new();
    for v in crocpot_data {
        let crocpot_data_entry: CrocPotDataEntry = serde_json::from_value(v.clone())
            .map_err(|e| format!("Malformed crocpot data entry: {} {}", e, v))?;
        let key = crocpot_data_entry.m_iLevelGap as i16;
        let crocpot_odds = CrocPotData {
            base_chance: crocpot_data_entry.m_fLevelGapStandard / 100.0,
            rarity_diff_multipliers: [
                crocpot_data_entry.m_fSameGrade / 100.0,
                crocpot_data_entry.m_fOneGrade / 100.0,
                crocpot_data_entry.m_fTwoGrade / 100.0,
                crocpot_data_entry.m_fThreeGrade / 100.0,
            ],
            price_multiplier_looks: crocpot_data_entry.m_iLookConstant as u32,
            price_multiplier_stats: crocpot_data_entry.m_iStatConstant as u32,
        };
        crocpot_table.insert(key, crocpot_odds);
    }
    Ok(crocpot_table)
}

fn load_transportation_data(root: &Map<String, Value>) -> Result<TransportationData, String> {
    const TRANSPORTATION_TABLE_KEY: &str = "m_pTransportationTable";

    fn load_trip_data(table: &Map<String, Value>) -> Result<HashMap<i32, TripData>, String> {
        const TRIP_DATA_KEY: &str = "m_pTransportationData";

        #[derive(Debug, Deserialize)]
        struct TripDataEntry {
            m_iVehicleID: i32,
            m_iNPCID: i32,
            m_iLocalString: i32,
            m_iMoveType: i32,
            m_iStartLocation: i32,
            m_iEndLocation: i32,
            m_iCost: i32,
            m_iSpeed: i32,
            m_iMesh: i32,
            m_iSound: i32,
            m_iRouteNum: i32,
        }

        let data = get_array(table, TRIP_DATA_KEY)?;
        let mut trip_map = HashMap::new();
        for v in data {
            let trip_entry: TripDataEntry = serde_json::from_value(v.clone())
                .map_err(|e| format!("Malformed trip data entry: {} {}", e, v))?;
            let key = trip_entry.m_iVehicleID;
            if key == 0 {
                continue;
            }
            let trip_entry = TripData {
                npc_id: trip_entry.m_iNPCID,
                start_location: trip_entry.m_iStartLocation,
                end_location: trip_entry.m_iEndLocation,
                cost: trip_entry.m_iCost as u32,
                speed: trip_entry.m_iSpeed,
                route_number: trip_entry.m_iRouteNum,
                transportation_type: trip_entry
                    .m_iMoveType
                    .try_into()
                    .map_err(|e: FFError| e.get_msg().to_string())?,
            };
            trip_map.insert(key, trip_entry);
        }
        Ok(trip_map)
    }

    fn load_transporter_data(
        table: &Map<String, Value>,
        data_key: &'static str,
    ) -> Result<HashMap<i32, TransporterData>, String> {
        #[derive(Debug, Deserialize)]
        struct TransporterDataEntry {
            m_iLocationID: i32,
            m_iNPCID: i32,
            m_iXpos: i32,
            m_iYpos: i32,
            m_iZpos: i32,
            m_iZone: i32,
        }

        let data = get_array(table, data_key)?;
        let mut scamper_map = HashMap::new();
        for v in data {
            let data_entry: TransporterDataEntry = serde_json::from_value(v.clone())
                .map_err(|e| format!("Malformed transporter data entry: {} {}", e, v))?;
            let key = data_entry.m_iLocationID;
            let data_entry = TransporterData {
                npc_type: data_entry.m_iNPCID,
                pos: Position {
                    x: data_entry.m_iXpos,
                    y: data_entry.m_iYpos,
                    z: data_entry.m_iZpos,
                },
            };
            scamper_map.insert(key, data_entry);
        }
        Ok(scamper_map)
    }

    let table = get_object(root, TRANSPORTATION_TABLE_KEY)?;
    Ok(TransportationData {
        trip_data: load_trip_data(table)?,
        scamper_data: load_transporter_data(table, "m_pTransportationWarpLocation")?,
        monkey_skyway_data: load_transporter_data(table, "m_pBroomstickLocation")?,
    })
}

fn load_instance_data(root: &Map<String, Value>) -> Result<InstanceData, String> {
    const INSTANCE_TABLE_KEY: &str = "m_pInstanceTable";

    fn load_warp_data(table: &Map<String, Value>) -> Result<HashMap<i32, WarpData>, String> {
        const WARP_DATA_KEY: &str = "m_pWarpData";

        #[derive(Debug, Deserialize)]
        struct WarpDataEntry {
            m_iWarpNumber: i32,
            m_iWarpGroupType: i32,
            m_iNpcNumber: i32,
            m_iIsInstance: i32,
            m_iToMapNum: i32,
            m_iToX: i32,
            m_iToY: i32,
            m_iToZ: i32,
            m_iLimit_Level: i32,
            m_iLimit_TaskID: i32,
            #[serde(default)]
            m_iLimit_ItemCount: u16,
            #[serde(default)]
            m_iLimit_CompletedMissionID: i32,
            m_iMissionID: i32,
            m_iLimit_ItemType: i32,
            m_iLimit_ItemID: i32,
            m_iLimit_UseItemType: i32,
            m_iLimit_UseItemID: i32,
            m_iCost: i32,
        }

        let data = get_array(table, WARP_DATA_KEY)?;
        let mut warp_map = HashMap::new();
        for v in data {
            let warp_data_entry: WarpDataEntry = serde_json::from_value(v.clone())
                .map_err(|e| format!("Malformed warp data entry: {} {}", e, v))?;
            if !(0..=2048).contains(&warp_data_entry.m_iLimit_CompletedMissionID) {
                return Err("Completed warp mission ID is out of range".into());
            }
            let key = warp_data_entry.m_iWarpNumber;
            let data_entry = WarpData {
                pos: Position {
                    x: warp_data_entry.m_iToX,
                    y: warp_data_entry.m_iToY,
                    z: warp_data_entry.m_iToZ,
                },
                npc_type: warp_data_entry.m_iNpcNumber,
                is_instance: warp_data_entry.m_iIsInstance != 0,
                is_group_warp: warp_data_entry.m_iWarpGroupType != 0,
                map_num: warp_data_entry.m_iToMapNum as u32,
                min_level: warp_data_entry.m_iLimit_Level as i16,
                req_item_count: warp_data_entry.m_iLimit_ItemCount,
                req_completed_mission: (warp_data_entry.m_iLimit_CompletedMissionID != 0).then_some(warp_data_entry.m_iLimit_CompletedMissionID),
                req_task: if warp_data_entry.m_iLimit_TaskID == 0 {
                    None
                } else {
                    Some((
                        warp_data_entry.m_iMissionID,
                        warp_data_entry.m_iLimit_TaskID,
                    ))
                },
                req_item: if warp_data_entry.m_iLimit_ItemID == 0 {
                    None
                } else {
                    Some((
                        (warp_data_entry.m_iLimit_ItemType as i16)
                            .try_into()
                            .map_err(|e: FFError| e.get_msg().to_string())?,
                        warp_data_entry.m_iLimit_ItemID as i16,
                    ))
                },
                req_item_consumed: if warp_data_entry.m_iLimit_UseItemID == 0 {
                    None
                } else {
                    Some((
                        (warp_data_entry.m_iLimit_UseItemType as i16)
                            .try_into()
                            .map_err(|e: FFError| e.get_msg().to_string())?,
                        warp_data_entry.m_iLimit_UseItemID as i16,
                    ))
                },
                cost: warp_data_entry.m_iCost as u32,
            };
            warp_map.insert(key, data_entry);
        }
        Ok(warp_map)
    }

    fn load_map_data(table: &Map<String, Value>) -> Result<HashMap<u32, MapData>, String> {
        const INSTANCE_DATA_KEY: &str = "m_pInstanceData";

        #[derive(Debug, Deserialize)]
        struct MapDataEntry {
            m_iInstanceNameID: u32,
            m_iIsEP: u32,
            m_iZoneX: i32,
            m_iZoneY: i32,
            m_ScoreMax: i32,
        }

        let data = get_array(table, INSTANCE_DATA_KEY)?;
        let mut map_map = HashMap::new();
        for v in data {
            let map_data_entry: MapDataEntry = serde_json::from_value(v.clone())
                .map_err(|e| format!("Malformed map data entry: {} {}", e, v))?;
            let key = map_data_entry.m_iInstanceNameID;
            let map_data_entry = MapData {
                ep_id: if map_data_entry.m_iIsEP == 0 {
                    None
                } else {
                    Some(map_data_entry.m_iIsEP as u32)
                },
                map_square: (map_data_entry.m_iZoneX, map_data_entry.m_iZoneY),
                max_score: map_data_entry.m_ScoreMax,
            };
            map_map.insert(key, map_data_entry);
        }
        Ok(map_map)
    }

    let table = get_object(root, INSTANCE_TABLE_KEY)?;
    let map_data = load_map_data(table)?;
    let infected_by_square = map_data.iter()
        .filter_map(|(&map, data)| data.ep_id.map(|_| (data.map_square, map)))
        .collect();
    Ok(InstanceData {
        warp_data: load_warp_data(table)?,
        map_data,
        infected_by_square,
    })
}

fn load_nano_data(root: &Map<String, Value>) -> Result<NanoData, String> {
    const NANO_TABLE_KEY: &str = "m_pNanoTable";

    // Tuning rows in table order. `m_iTune` selects a row, while the client
    // sends that row's `m_iTuneNumber`; extended XDTs make them differ
    // (OpenFusion TableData.cpp, "m_iTune selects an array row").
    fn load_tuning_rows(table: &Map<String, Value>) -> Result<Vec<(i16, NanoTuning)>, String> {
        const NANO_TABLE_NANO_TUNE_DATA_KEY: &str = "m_pNanoTuneData";

        #[derive(Debug, Deserialize)]
        struct NanoTuningEntry {
            m_iTuneNumber: i32,
            m_iReqFusionMatter: i32,
            m_iReqItemID: i32,
            m_iReqItemCount: i32,
            m_iSkillID: i32,
        }

        get_array(table, NANO_TABLE_NANO_TUNE_DATA_KEY)?
            .into_iter()
            .enumerate()
            .map(|(row, v)| {
                let entry: NanoTuningEntry = serde_json::from_value(v.clone())
                    .map_err(|e| format!("Malformed nano tuning entry: {} {}", e, v))?;
                let out_of_range = || format!("Nano tuning row {} exceeds i16 IDs: {}", row, v);
                Ok((
                    i16::try_from(entry.m_iTuneNumber).map_err(|_| out_of_range())?,
                    NanoTuning {
                        fusion_matter_cost: entry.m_iReqFusionMatter as u32,
                        req_item_id: entry.m_iReqItemID as i16,
                        req_item_quantity: entry.m_iReqItemCount as u16,
                        skill_id: i16::try_from(entry.m_iSkillID).map_err(|_| out_of_range())?,
                    },
                ))
            })
            .collect()
    }

    fn load_stats(
        table: &Map<String, Value>,
        tuning_rows: &[(i16, NanoTuning)],
    ) -> Result<HashMap<i16, NanoStats>, String> {
        const NANO_TABLE_NANO_DATA_KEY: &str = "m_pNanoData";

        #[derive(Debug, Deserialize)]
        struct NanoStatsEntry {
            m_iNanoNumber: i32,
            m_iStyle: i32,
            m_iTune: [i32; SIZEOF_NANO_SKILLS],
        }

        let nano_data = get_array(table, NANO_TABLE_NANO_DATA_KEY)?;
        let mut nano_table = HashMap::new();
        for (row, v) in nano_data.into_iter().enumerate() {
            let entry: NanoStatsEntry = serde_json::from_value(v.clone())
                .map_err(|e| format!("Malformed nano data entry: {} {}", e, v))?;
            // number 0 marks an empty or retired slot
            if entry.m_iNanoNumber == 0 {
                continue;
            }
            let key = i16::try_from(entry.m_iNanoNumber)
                .ok()
                .filter(|id| *id > 0)
                .ok_or(format!("Nano row {} has invalid ID {}", row, entry.m_iNanoNumber))?;

            let mut tunes = [0; SIZEOF_NANO_SKILLS];
            let mut skills = [0; SIZEOF_NANO_SKILLS];
            for (i, &tune_row) in entry.m_iTune.iter().enumerate() {
                let (tune_number, tuning) = usize::try_from(tune_row)
                    .ok()
                    .and_then(|r| tuning_rows.get(r))
                    .filter(|(tune_number, _)| *tune_number > 0)
                    .ok_or(format!(
                        "Nano {} selects tuning row {} which doesn't exist",
                        key, tune_row
                    ))?;
                tunes[i] = *tune_number;
                skills[i] = tuning.skill_id;
            }

            let stats = NanoStats {
                style: entry
                    .m_iStyle
                    .try_into()
                    .map_err(|e: FFError| e.get_msg().to_string())?,
                tunes,
                skills,
            };
            if nano_table.insert(key, stats).is_some() {
                return Err(format!("Duplicate nano ID {} at row {}", key, row));
            }
        }
        Ok(nano_table)
    }

    fn index_tunings(
        tuning_rows: Vec<(i16, NanoTuning)>,
    ) -> Result<HashMap<i16, NanoTuning>, String> {
        let mut nano_tuning_table = HashMap::new();
        for (row, (key, tuning)) in tuning_rows.into_iter().enumerate() {
            if key == 0 {
                continue;
            }
            if nano_tuning_table.insert(key, tuning).is_some() {
                return Err(format!("Duplicate nano tuning number {} at row {}", key, row));
            }
        }
        Ok(nano_tuning_table)
    }

    let table = get_object(root, NANO_TABLE_KEY)?;
    let tuning_rows = load_tuning_rows(table)?;
    Ok(NanoData {
        nano_stats: load_stats(table, &tuning_rows)?,
        nano_tunings: index_tunings(tuning_rows)?,
    })
}

fn load_skill_data(root: &Map<String, Value>) -> Result<SkillData, String> {
    const SKILL_TABLE_KEY: &str = "m_pSkillTable";
    const SKILL_TABLE_SKILL_DATA_KEY: &str = "m_pSkillData";

    #[derive(Debug, Deserialize)]
    struct SkillDataEntry {
        m_iSkillNumber: i32,
        m_iSkillType: i32,
        m_iEffectTarget: i32,
        m_iEffectType: i32,
        m_iTargetType: i32,
        m_iValueA_Type: i32,
        m_iValueA: [i32; 4],
        m_iValueB_Type: i32,
        m_iValueB: [i32; 4],
        m_iValueC_Type: i32,
        m_iValueC: [i32; 4],
        m_iEffectRange: i32,
        m_iEffectAngle: i32,
        m_iEffectArea: i32,
        m_iCoolTime: i32,
        m_iTargetNumber: i32,
        m_iBatteryDrainType: i32,
        m_iBatteryDrainUse: [i16; 4],
        m_iInitialTime: i32,
        m_iDeleverTime: i32,
        m_iDelayTime: i32,
        m_iDurationTime: [i32; 4],
        m_iDBType: i32,
        m_iIcon: i32,
        m_iEffect: i32,
        m_iTargetEffect: i32,
        m_iBuffEffect: i32,
        m_iSound: i32,
        m_iCoolType: i32,
    }

    let table = get_object(root, SKILL_TABLE_KEY)?;
    let skill_data = get_array(table, SKILL_TABLE_SKILL_DATA_KEY)?;
    let mut skill_table = HashMap::new();
    let mut skill_rows: HashMap<i32, &Value> = HashMap::new();
    let mut defined = HashSet::new();
    for v in skill_data {
        let skill_data_entry: SkillDataEntry = serde_json::from_value(v.clone())
            .map_err(|e| format!("Malformed skill data entry: {} {}", e, v))?;

        if skill_data_entry.m_iSkillNumber == 0 {
            continue;
        }
        // extended XDTs repeat some skills verbatim at later rows; only a
        // conflicting redefinition is an error
        if let Some(first) = skill_rows.insert(skill_data_entry.m_iSkillNumber, v) {
            if first != v {
                return Err(format!(
                    "Conflicting definitions for skill {}",
                    skill_data_entry.m_iSkillNumber
                ));
            }
            continue;
        }
        let key = i16::try_from(skill_data_entry.m_iSkillNumber)
            .map_err(|_| format!("Skill ID {} exceeds i16", skill_data_entry.m_iSkillNumber))?;
        defined.insert(key);

        let Ok(skill_type) = skill_data_entry.m_iSkillType.try_into() else {
            continue;
        };

        let Ok(targeting_type) = skill_data_entry.m_iEffectTarget.try_into() else {
            continue;
        };

        let Ok(target_type) = skill_data_entry.m_iTargetType.try_into() else {
            continue;
        };

        let skill = Skill {
            skill_type,
            targeting_type,
            target_type,
            passive: skill_data_entry.m_iBatteryDrainType == SKILL_DRAIN_TYPE_PASSIVE,
            range: skill_data_entry.m_iEffectArea as u32,
            cast_range: skill_data_entry.m_iEffectRange.max(0) as u32,
            target_count: skill_data_entry.m_iTargetNumber.max(0) as usize,
            cooldown: Duration::from_millis(skill_data_entry.m_iCoolTime.max(0) as u64 * 100),
            values_a: skill_data_entry.m_iValueA,
            values_b: skill_data_entry.m_iValueB.map(|v| (v != 0).then_some(v)),
            values_c: skill_data_entry.m_iValueC.map(|v| (v != 0).then_some(v)),
            costs: skill_data_entry.m_iBatteryDrainUse,
            durations: skill_data_entry
                .m_iDurationTime
                .map(|v| (v != 0).then_some(Duration::from_millis(v as u64 * 100))),
        };
        skill_table.insert(key, skill);
    }
    Ok(SkillData {
        skills: skill_table,
        defined,
    })
}

fn load_mission_data(root: &Map<String, Value>) -> Result<MissionData, String> {
    const MISSION_TABLE_KEY: &str = "m_pMissionTable";
    const MISSION_TABLE_MISSION_DATA_KEY: &str = "m_pMissionData";
    const MISSION_TABLE_MISSION_STRINGS_KEY: &str = "m_pMissionStringData";
    const MISSION_TABLE_REWARD_DATA_KEY: &str = "m_pRewardData";

    #[derive(Debug, Deserialize)]
    struct MissionDataEntry {
        m_iHTaskID: i32,
        m_iHMissionID: i32,
        m_iHMissionName: usize,
        m_iHNPCID: i32,
        m_iHMissionType: i32,
        m_iHTaskType: i32,
        m_iSUOutgoingTask: i32,
        m_iSUItem: [i16; MAX_NEED_SORT_OF_ITEM as usize],
        m_iSUInstancename: [isize; MAX_NEED_SORT_OF_ITEM as usize],
        m_iSUReward: i32,
        m_iFOutgoingTask: i32,
        m_iFItemID: [i16; MAX_NEED_SORT_OF_ITEM as usize],
        m_iFItemNumNeeded: [isize; MAX_NEED_SORT_OF_ITEM as usize],
        m_iCSTReqMission: [i32; MAX_REQUIRE_MISSION as usize],
        m_iCSTRReqNano: [i16; MAX_REQUIRE_NANO as usize],
        m_iCTRReqLvMin: i16,
        m_iCSTReqGuide: i16,
        m_iCSUDEFNPCID: i32,
        m_iCSUCheckTimer: u64,
        m_iSTGrantTimer: u64,
        m_iHTerminatorNPCID: i32,
        m_iRequireInstanceID: u32,
        m_iCSUItemID: [i16; MAX_NEED_SORT_OF_ITEM as usize],
        m_iCSUItemNumNeeded: [usize; MAX_NEED_SORT_OF_ITEM as usize],
        m_iCSUEnemyID: [i32; MAX_NEED_SORT_OF_ENEMY as usize],
        m_iCSUNumToKill: [usize; MAX_NEED_SORT_OF_ENEMY as usize],
        m_iSTItemID: [i16; MAX_NEED_SORT_OF_ITEM as usize],
        m_iSTItemNumNeeded: [isize; MAX_NEED_SORT_OF_ITEM as usize],
        m_iSTItemDropRate: [i16; MAX_NEED_SORT_OF_ITEM as usize],
        m_iSTNanoID: i16,
        m_iDelItemID: [i16; 4],
        m_iHBarkerTextID: [i32; 4],
    }

    #[derive(Debug, Deserialize)]
    struct MissionStringEntry {
        m_pstrNameString: String,
    }

    #[derive(Debug, Deserialize)]
    struct MissionRewardEntry {
        m_iMissionRewardID: i32,
        m_iCash: u32,
        m_iFusionMatter: u32,
        m_iMissionRewardItemID: Vec<i16>,
        m_iMissionRewarItemType: Vec<i16>,
    }

    let table = get_object(root, MISSION_TABLE_KEY)?;
    let mission_data = get_array(table, MISSION_TABLE_MISSION_DATA_KEY)?;
    let mission_strings = get_array(table, MISSION_TABLE_MISSION_STRINGS_KEY)?;
    let reward_data = get_array(table, MISSION_TABLE_REWARD_DATA_KEY)?;

    let mut mission_defs = HashMap::new();
    let mut task_defs: HashMap<i32, TaskDefinition> = HashMap::new();
    for v in mission_data.iter().skip(1) {
        let entry: MissionDataEntry = serde_json::from_value(v.clone())
            .map_err(|e| format!("Malformed mission data entry: {} {}", e, v))?;
        let task_id = entry.m_iHTaskID;
        let mission_id = entry.m_iHMissionID;
        let mission_type: MissionType = entry
            .m_iHMissionType
            .try_into()
            .map_err(|e: FFError| e.get_msg().to_string())?;
        let mission_name = match mission_strings.get(entry.m_iHMissionName) {
            Some(val) => {
                let mission_string_entry: MissionStringEntry = serde_json::from_value(val.clone())
                    .map_err(|e| format!("Malformed mission string entry: {} {}", e, val))?;
                mission_string_entry.m_pstrNameString
            }
            _ => format!("Mission #{}", mission_id),
        };

        // Guide missions can serialize a retry stage before the actual giver.
        let mission = mission_defs
            .entry(mission_id)
            .or_insert_with(|| MissionDefinition {
                mission_id,
                mission_name,
                first_task_id: task_id,
                mission_type,
            });
        if matches!(mission.mission_type, MissionType::Guide)
            && entry.m_iHNPCID > 0
            && task_defs.get(&mission.first_task_id).is_some_and(|first| first.prereq_npc_type.is_none())
        {
            mission.first_task_id = task_id;
        }

        // create task definition
        let task_def = TaskDefinition {
            stage:crate::tabledata_contracts::mission_stage::MissionStage::from_row(v)?,
            inventory:crate::tabledata_contracts::mission_inventory::MissionInventory::from_row(v)?,
            task_id,
            mission_id,
            task_type: entry
                .m_iHTaskType
                .try_into()
                .map_err(|e: FFError| e.get_msg().to_string())?,
            succ_task_id: match entry.m_iSUOutgoingTask {
                0 => None,
                x => Some(x),
            },
            fail_task_id: match entry.m_iFOutgoingTask {
                0 => None,
                x => Some(x),
            },
            prereq_completed_mission_ids: entry
                .m_iCSTReqMission
                .iter()
                .flat_map(|id| match id {
                    0 => None,
                    x => Some(*x),
                })
                .collect(),
            prereq_nano_ids: entry
                .m_iCSTRReqNano
                .iter()
                .flat_map(|id| match id {
                    0 => None,
                    x => Some(*x),
                })
                .collect(),
            prereq_level: match entry.m_iCTRReqLvMin {
                0 => None,
                x => Some(x),
            },
            prereq_guide: match entry.m_iCSTReqGuide {
                0 => None,
                x => Some(x.try_into().map_err(|e: FFError| e.get_msg().to_string())?),
            },
            // Four original defeat stages grant a client timer without a
            // CSU timer. OpenFusion's expiry path uses STGrantTimer; the
            // authoritative server must still enforce those failure edges.
            obj_time_limit: match if entry.m_iCSUCheckTimer > 0 { entry.m_iCSUCheckTimer } else { entry.m_iSTGrantTimer } {
                0 => None,
                x => Some(Duration::from_secs(x)),
            },
            obj_npc_type: match entry.m_iHTerminatorNPCID {
                0 => None,
                x => Some(x),
            },
            required_bark:{let requirement:crate::barker::RequiredBark=serde_json::from_value(v.clone()).map_err(|e|e.to_string())?;requirement.validate()?;requirement},
            prereq_map_num: match entry.m_iRequireInstanceID {
                0 => None,
                x => Some(x),
            },
            obj_escort_npc_type: match entry.m_iCSUDEFNPCID {
                0 => None,
                x => Some(x),
            },
            escort_fights: v.get("m_iCSUDEFNPCAI").and_then(Value::as_i64) == Some(6),
            escort_follows_player: entry.m_iCSUDEFNPCID > 0
                && (v.get("m_iCSUDEPNPCFollow").and_then(Value::as_i64).unwrap_or(0) != 0
                    || (entry.m_iHTaskType == 6 && entry.m_iHTerminatorNPCID > 0)),
            prereq_npc_type: match entry.m_iHNPCID {
                0 => None,
                x => Some(x),
            },
            obj_qitems: entry
                .m_iCSUItemID
                .iter()
                .zip(entry.m_iCSUItemNumNeeded.iter())
                .flat_map(|(id, num)| match id {
                    0 => None,
                    x => Some((*x, *num)),
                })
                .collect(),
            obj_enemies: entry
                .m_iCSUEnemyID
                .iter()
                .zip(entry.m_iCSUNumToKill.iter())
                .flat_map(|(id, num)| match id {
                    0 => None,
                    x => Some((*x, *num)),
                })
                .collect(),
            obj_enemy_id_ordering: entry
                .m_iCSUEnemyID
                .iter()
                .flat_map(|id| match id {
                    0 => None,
                    x => Some(*x),
                })
                .collect(),
            fail_qitems: entry
                .m_iFItemID
                .iter()
                .zip(entry.m_iFItemNumNeeded.iter())
                .flat_map(|(id, num)| match id {
                    0 => None,
                    x => Some((*x, *num)),
                })
                .collect(),
            succ_qitems: entry
                .m_iSUItem
                .iter()
                .zip(entry.m_iSUInstancename.iter())
                .flat_map(|(id, num)| match id {
                    0 => None,
                    x => Some((*x, *num)),
                })
                .collect(),
            succ_reward: match entry.m_iSUReward {
                0 => None,
                x => Some(x),
            },
            succ_nano_id: match entry.m_iSTNanoID {
                0 => None,
                x => Some(x),
            },
            given_qitems: entry
                .m_iSTItemID
                .iter()
                .zip(entry.m_iSTItemNumNeeded.iter())
                .flat_map(|(id, num)| {
                    if *id != 0 && *num != 0 {
                        Some((*id, *num))
                    } else {
                        None
                    }
                })
                .collect(),
            dropped_qitems: entry
                .m_iSTItemID
                .iter()
                .zip(entry.m_iSTItemDropRate.iter())
                .flat_map(|(id, rate)| {
                    if *id != 0 && *rate != 0 {
                        let drop_rate = *rate as f32 / 100.0;
                        Some((*id, drop_rate))
                    } else {
                        None
                    }
                })
                .collect(),
            delete_qitems: entry
                .m_iDelItemID
                .iter()
                .flat_map(|id| match id {
                    0 => None,
                    x => Some(*x),
                })
                .collect(),
            barks: entry
                .m_iHBarkerTextID
                .iter()
                .flat_map(|id| if *id != 0 { Some(*id) } else { None })
                .collect(),
        };
        task_defs.insert(task_id, task_def);
    }

    let mut rewards = HashMap::new();
    for v in reward_data {
        let entry: MissionRewardEntry = serde_json::from_value(v.clone())
            .map_err(|e| format!("Malformed reward data entry: {} {}", e, v))?;
        let mut item_types = Vec::with_capacity(entry.m_iMissionRewarItemType.len());
        for ty in entry.m_iMissionRewarItemType.iter() {
            let item_type: ItemType = (*ty)
                .try_into()
                .map_err(|e: FFError| e.get_msg().to_string())?;
            item_types.push(item_type);
        }
        let reward_id = entry.m_iMissionRewardID;
        let mut reward = Reward::new(RewardCategory::Missions);
        reward.taros = entry.m_iCash;
        reward.fusion_matter = entry.m_iFusionMatter;
        for (id, ty) in entry
            .m_iMissionRewardItemID
            .iter()
            .zip(item_types.iter())
            .filter(|(id, _)| **id != 0)
        {
            let item = Item::new(*ty, *id);
            reward.items.push(item);
        }
        rewards.insert(reward_id, reward);
    }

    Ok(MissionData {
        mission_definitions: mission_defs,
        task_definitions: task_defs,
        rewards,
    })
}

fn load_respawn_data(root: &Map<String, Value>) -> Result<Vec<RespawnPoint>, String> {
    const RESPAWN_TABLE_KEY: &str = "m_pXComTable";
    const RESPAWN_TABLE_RESPAWN_DATA_KEY: &str = "m_pXComData";

    #[derive(Debug, Deserialize)]
    struct RespawnPointEntry {
        m_iXpos: i32,
        m_iYpos: i32,
        m_iZpos: i32,
        m_iZone: u32,
    }

    let table = get_object(root, RESPAWN_TABLE_KEY)?;
    let respawn_data = get_array(table, RESPAWN_TABLE_RESPAWN_DATA_KEY)?;
    let mut respawn_points = Vec::new();
    for v in respawn_data {
        let entry: RespawnPointEntry = serde_json::from_value(v.clone())
            .map_err(|e| format!("Malformed respawn data entry: {} {}", e, v))?;
        let respawn_point = RespawnPoint {
            pos: Position {
                x: entry.m_iXpos,
                y: entry.m_iYpos,
                z: entry.m_iZpos,
            },
            map_num: entry.m_iZone,
        };
        respawn_points.push(respawn_point);
    }
    Ok(respawn_points)
}

fn load_player_data(root: &Map<String, Value>) -> Result<HashMap<i16, PlayerData>, String> {
    const PLAYER_TABLE_KEY: &str = "m_pAvatarTable";
    const PLAYER_TABLE_PLAYER_DATA_KEY: &str = "m_pAvatarGrowData";

    #[derive(Debug, Deserialize)]
    struct PlayerStatsEntry {
        m_iLevel: i16,
        m_iHpUp: u32,
        m_iMaxHP: u32,
        m_iAccuracy: u32,
        m_iDodge: u32,
        m_iPower: u32,
        m_iProtection: u32,
        m_iReqBlob_NanoCreate: u32,
        m_iReqBlob_NanoTune: u32,
        m_iFMLimit: u32,
        m_iMobFM: u32,
        m_iNanoQuestTaskID: i32,
        m_iNanoID: i16,
        m_iBonusFM: u32,
        m_iDeathFM: u32,
    }

    let table = get_object(root, PLAYER_TABLE_KEY)?;
    let player_data = get_array(table, PLAYER_TABLE_PLAYER_DATA_KEY)?;
    let mut player_data_table = HashMap::new();
    for v in player_data {
        let entry: PlayerStatsEntry = serde_json::from_value(v.clone())
            .map_err(|e| format!("Malformed player data entry: {} {}", e, v))?;

        let key = entry.m_iLevel;
        let player_stats = PlayerStats {
            hp_up: entry.m_iHpUp,
            max_hp: entry.m_iMaxHP,
            req_fm_nano_create: entry.m_iReqBlob_NanoCreate,
            req_fm_nano_tune: entry.m_iReqBlob_NanoTune,
            fm_limit: entry.m_iFMLimit,
            nano_quest_task_id: match entry.m_iNanoQuestTaskID {
                0 => None,
                tid => Some(tid),
            },
            nano_id: entry.m_iNanoID,
        };

        let player_data = PlayerData {
            stats: player_stats,
        };

        player_data_table.insert(key, player_data);
    }

    Ok(player_data_table)
}

fn load_npc_data(root: &Map<String, Value>) -> Result<HashMap<i32, NPCData>, String> {
    const NPC_TABLE_KEY: &str = "m_pNpcTable";
    const NPC_TABLE_NPC_DATA_KEY: &str = "m_pNpcData";
    const NPC_TABLE_NPC_STRINGS_KEY: &str = "m_pNpcStringData";

    #[derive(Deserialize)]
    struct NPCStatsEntry {
        m_iNpcType: i32,
        m_iNpcNumber: i32,
        m_iNpcName: i32,
        m_iTeam: i32,
        m_iNpcLevel: i16,
        m_iHP: u32,
        m_iPower: i32,
        m_iProtection: i32,
        m_iNpcStyle: i32,
        m_iRadius: u32,
        m_iHeight: u32,
        m_iWalkSpeed: i32,
        m_iRunSpeed: i32,
        m_iSightRange: u32,
        m_iIdleRange: u32,
        m_iCombatRange: u32,
        m_iAtkRange: u32,
        m_iRegenTime: u64,
        m_iDelayTime: u64,
        m_iAiType: u8,
        m_iBarkerType: usize,
        #[serde(default)]
        m_iActiveSkill1: i16,
        #[serde(default)]
        m_iActiveSkill1Prob: i32,
        #[serde(default)]
        m_iCorruptionType: i16,
        #[serde(default)]
        m_iCorruptionTypeProb: i32,
        #[serde(default)]
        m_iMegaType: i16,
        #[serde(default)]
        m_iMegaTypeProb: i32,
    }

    #[derive(Deserialize)]
    struct NPCStringsEntry {
        m_strName: String,
    }

    let table = get_object(root, NPC_TABLE_KEY)?;
    let npc_data = get_array(table, NPC_TABLE_NPC_DATA_KEY)?;
    let npc_strings = get_array(table, NPC_TABLE_NPC_STRINGS_KEY)?;
    let mut npc_data_table = HashMap::new();
    for v in npc_data {
        let entry: NPCStatsEntry = serde_json::from_value(v.clone())
            .map_err(|e| format!("Malformed NPC data entry: {} {}", e, v))?;
        let key = entry.m_iNpcNumber;
        let npc_stats = NPCStats {
            service_category: entry.m_iNpcType,
            team: entry
                .m_iTeam
                .try_into()
                .map_err(|e: FFError| e.get_msg().to_string())?,
            level: entry.m_iNpcLevel,
            max_hp: entry.m_iHP,
            power: entry.m_iPower,
            defense: entry.m_iProtection,
            radius: entry.m_iRadius,
            height: entry.m_iHeight,
            walk_speed: entry.m_iWalkSpeed,
            run_speed: entry.m_iRunSpeed,
            sight_range: entry.m_iSightRange,
            style: entry
                .m_iNpcStyle
                .try_into()
                .map_err(|e: FFError| e.get_msg().to_string())?,
            idle_range: entry.m_iIdleRange,
            combat_range: entry.m_iCombatRange,
            attack_range: entry.m_iAtkRange,
            regen_time: entry.m_iRegenTime,
            delay_time: entry.m_iDelayTime,
            ai_type: entry.m_iAiType,
            bark_type: match entry.m_iBarkerType {
                0 => None,
                x => Some(x),
            },
            active_skill: (entry.m_iActiveSkill1 > 0 && entry.m_iActiveSkill1Prob > 0).then_some(NpcCorruption {
                skill_id: entry.m_iActiveSkill1, prob: entry.m_iActiveSkill1Prob,
            }),
            corruption: (entry.m_iCorruptionType > 0 && entry.m_iCorruptionTypeProb > 0).then_some(
                NpcCorruption {
                    skill_id: entry.m_iCorruptionType,
                    prob: entry.m_iCorruptionTypeProb,
                },
            ),
            eruption: (entry.m_iMegaType > 0 && entry.m_iMegaTypeProb > 0).then_some(
                NpcCorruption { skill_id: entry.m_iMegaType, prob: entry.m_iMegaTypeProb },
            ),
        };

        let npc_strings = npc_strings.get(entry.m_iNpcName as usize).ok_or(format!(
            "NPC string for ID {} doesn't exist",
            entry.m_iNpcName
        ))?;

        let npc_string_entry: NPCStringsEntry = serde_json::from_value(npc_strings.clone())
            .map_err(|e| format!("Malformed NPC string entry: {} {}", e, npc_strings))?;

        let mut ids=Vec::new();
        if let Some(id)=v["m_iBarkerNumber"].as_i64().filter(|id|*id>0){ids.push(id);}
        if let Some(values)=v.get("_ffoneBarkerSets") {for value in values.as_array().ok_or("Barker sets must be a list")? {let id=value.as_i64().filter(|id|*id>0&&*id<=i64::from(i32::MAX/4)).ok_or("Invalid barker set ID")?;if !ids.contains(&id){ids.push(id);}}}
        let mut ambient=Vec::new();
        for id in ids {
            let row=table.get("m_pNpcBarkerData").and_then(Value::as_array).and_then(|rows|rows.get(id as usize)).ok_or_else(||format!("NPC {key} references missing barker set {id}"))?;
            let conditions:crate::barker::BarkerConditions=serde_json::from_value(row.clone()).map_err(|e|e.to_string())?;conditions.validate()?;
            let lines=["m_strName","m_strComment","m_strComment1","m_strComment2"].map(|field|row[field].as_str().unwrap_or_default().to_owned());
            ambient.push(crate::barker::AmbientBarker {set:id as i32,lines,conditions});
        }
        let npc_data = NPCData {ambient,speech:crate::tabledata_contracts::npc_speech::NpcSpeech::from_row(v)?,
            stats: npc_stats,
            name: npc_string_entry.m_strName,
        };

        if npc_data_table.insert(key, npc_data).is_some() {
            return Err(format!("Duplicate NPC type {}", key));
        }
    }

    Ok(npc_data_table)
}

// Match OpenFusion's conversion of JSON spawn coordinates to integer positions.
fn deserialize_spawn_integer<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<i32, D::Error> {
    let value = f64::deserialize(deserializer)?;
    let truncated = value.trunc();
    if !value.is_finite() || truncated < i32::MIN as f64 || truncated > i32::MAX as f64 {
        return Err(serde::de::Error::custom("spawn coordinate outside i32 range"));
    }
    Ok(truncated as i32)
}

fn load_npcs() -> Result<Vec<NPCSpawnData>, String> {
    const NPC_TABLE_KEY: &str = "NPCs";
    const MOB_TABLE_KEY: &str = "mobs";
    const MOB_GROUP_TABLE_KEY: &str = "groups";

    fn unit_scale() -> f32 {1.}
    fn default_interactable() -> bool {true}

    fn load_npc_table(
        table: &Map<String, Value>,
        is_group: bool,
        has_placement_ids: bool,
    ) -> Result<Vec<NPCSpawnData>, String> {
        #[derive(Deserialize)]
        struct FollowerDataEntry {
            iGroupSlot: Option<u32>,
            iNPCType: i32,
            #[serde(deserialize_with = "deserialize_spawn_integer")]
            iOffsetX: i32,
            #[serde(deserialize_with = "deserialize_spawn_integer")]
            iOffsetY: i32,
        }

        #[derive(Deserialize)]
        struct NPCSpawnDataEntry {
            #[serde(default)]
            bHidden: bool,
            bMapIcon: Option<bool>,
            #[serde(default = "default_interactable")]
            bInteractable: bool,
            #[serde(default = "unit_scale")]
            fScale: f32,
            iPathID: Option<i32>,
            aFollowers: Option<Vec<FollowerDataEntry>>,
            #[serde(deserialize_with = "deserialize_spawn_integer")]
            iAngle: i32,
            iMapNum: Option<u32>,
            iNPCType: i32,
            #[serde(deserialize_with = "deserialize_spawn_integer")]
            iX: i32,
            #[serde(deserialize_with = "deserialize_spawn_integer")]
            iY: i32,
            #[serde(deserialize_with = "deserialize_spawn_integer")]
            iZ: i32,
        }

        let mut npc_data = Vec::new();
        for (k, v) in table {
            let npc_data_entry: NPCSpawnDataEntry = serde_json::from_value(v.clone())
                .map_err(|e| format!("Malformed NPC data entry: {}", e))?;
            let key: i32 = k.parse().map_err(|e| format!("Malformed NPC key: {}", e))?;
            if &key.to_string() != k {
                return Err(format!("Non-canonical NPC placement key {k}"));
            }
            if !npc_data_entry.fScale.is_finite() || !(0.01..=100.).contains(&npc_data_entry.fScale) {return Err(format!("Invalid NPC scale at {key}"));}
            let members = npc_data_entry.aFollowers.unwrap_or_default();
            if !members.is_empty() && !is_group || members.len() >= MEMBERS as usize {
                return Err(format!("Invalid follower count at placement {key}"));
            }
            // Legacy tables used array order. Explicit slots survive moving or
            // deleting another member even when their NPC types are identical.
            let mut used = [false; MEMBERS as usize];
            let mut followers = Vec::with_capacity(members.len());
            for (index, member) in members.into_iter().enumerate() {
                let slot = member.iGroupSlot.unwrap_or(index as u32 + 1);
                if !(1..MEMBERS).contains(&slot) || used[slot as usize] {
                    return Err(format!("Invalid or duplicate follower slot {slot} in group {key}"));
                }
                used[slot as usize] = true;
                followers.push(FollowerData {
                    slot,
                    npc_type: member.iNPCType,
                    offset: Position::new(member.iOffsetX, member.iOffsetY, 0),
                });
            }
            let npc_data_entry = NPCSpawnData {
                source_key: key,
                hidden: npc_data_entry.bHidden,
                map_icon: npc_data_entry.bMapIcon,
                interactable: npc_data_entry.bInteractable,
                scale: npc_data_entry.fScale,
                path_id: npc_data_entry.iPathID,
                placement_id: has_placement_ids.then_some(key),
                group_id: if is_group { Some(key) } else { None },
                npc_type: npc_data_entry.iNPCType,
                pos: Position {
                    x: npc_data_entry.iX,
                    y: npc_data_entry.iY,
                    z: npc_data_entry.iZ,
                },
                angle: npc_data_entry.iAngle,
                map_num: npc_data_entry.iMapNum,
                followers,
            };
            if npc_data_entry.spawn_id().is_none() {
                return Err(format!("NPC placement key outside the network ID range: {key}"));
            }
            npc_data.push(npc_data_entry);
        }
        Ok(npc_data)
    }

    let mut npc_data = Vec::new();

    let npc_root = load_json("NPCs.json")?;
    let npc_table = get_object(&npc_root, NPC_TABLE_KEY)?;
    npc_data.extend(load_npc_table(npc_table, false, true)?);

    let mob_root = load_json("mobs.json")?;
    let mob_table = get_object(&mob_root, MOB_TABLE_KEY)?;
    npc_data.extend(load_npc_table(mob_table, false, false)?);
    let grouped_mob_table = get_object(&mob_root, MOB_GROUP_TABLE_KEY)?;
    npc_data.extend(load_npc_table(grouped_mob_table, true, false)?);

    Ok(npc_data)
}

fn load_code_items(root: &Map<String, Value>, references: &Map<String, Value>) -> Result<HashMap<String, Vec<i32>>, String> {
    #[derive(Deserialize)]
    struct CodeItem { Code: String, ItemReferenceIDs: Vec<i32> }
    let mut result = HashMap::new();
    // Older data files have no codes; do not invent production rewards.
    if !root.contains_key("CodeItems") { return Ok(result); }
    for value in get_table_values(root, "CodeItems")? {
        let row: CodeItem = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
        let code = row.Code.to_ascii_lowercase();
        if code.is_empty() || code.len() > 256 || code.chars().any(char::is_whitespace) || row.ItemReferenceIDs.is_empty() {
            return Err(format!("Invalid redeem code definition: {}", code));
        }
        for id in &row.ItemReferenceIDs {
            let reference = references.values().find(|v| v.get("ItemReferenceID").and_then(Value::as_i64) == Some(*id as i64))
                .ok_or_else(|| format!("Unknown item reference {} for code {}", id, code))?;
            let item: ItemReference = serde_json::from_value(reference.clone()).map_err(|e| e.to_string())?;
            if item.ItemID <= 0 || item.ItemID > i16::MAX as i32 || i16::try_from(item.Type).ok().and_then(|ty| ItemType::try_from(ty).ok()).is_none() {
                return Err(format!("Invalid item reference {} for code {}", id, code));
            }
        }
        if result.insert(code.clone(), row.ItemReferenceIDs).is_some() { return Err(format!("Duplicate redeem code: {}", code)); }
    }
    Ok(result)
}

fn load_drop_data() -> Result<DropData, String> {
    const RACING_TABLE_KEY: &str = "Racing";
    const RACING_ID_KEY: &str = "EPID";
    const CRATE_DROP_CHANCES_TABLE_KEY: &str = "CrateDropChances";
    const CRATE_DROP_TYPES_TABLE_KEY: &str = "CrateDropTypes";
    const CRATE_DATA_TABLE_KEY: &str = "Crates";
    const MISC_DROP_CHANCES_TABLE_KEY: &str = "MiscDropChances";
    const MISC_DROP_TYPES_TABLE_KEY: &str = "MiscDropTypes";
    const MOB_DROPS_TABLE_KEY: &str = "MobDrops";
    const MOB_DROP_DATA_TABLE_KEY: &str = "Mobs";
    const RARITY_WEIGHTS_TABLE_KEY: &str = "RarityWeights";
    const ITEM_SETS_TABLE_KEY: &str = "ItemSets";
    const ITEM_REFERENCES_TABLE_KEY: &str = "ItemReferences";

    const CRATE_DROP_CHANCES_ID_KEY: &str = "CrateDropChanceID";
    const CRATE_DROP_TYPES_ID_KEY: &str = "CrateDropTypeID";
    const CRATE_DATA_ID_KEY: &str = "CrateID";
    const MISC_DROP_CHANCES_ID_KEY: &str = "MiscDropChanceID";
    const MISC_DROP_TYPES_ID_KEY: &str = "MiscDropTypeID";
    const MOB_DROP_ID_KEY: &str = "MobDropID";
    const MOB_DROP_DATA_ID_KEY: &str = "MobID";
    const RARITY_WEIGHTS_ID_KEY: &str = "RarityWeightID";
    const ITEM_SETS_ID_KEY: &str = "ItemSetID";
    const ITEM_REFERENCES_ID_KEY: &str = "ItemReferenceID";

    fn load_drop_table<T: DeserializeOwned>(
        table: &Map<String, Value>,
        id_key: &str,
    ) -> Result<HashMap<i32, T>, String> {
        let mut data_map = HashMap::new();
        for (_, v) in table {
            let key = v.get(id_key).ok_or(format!("Key missing: {}", id_key))?;
            let Value::Number(key) = key else {
                return Err(format!("Key not numeric: {}", key));
            };
            let key = key.as_i64().ok_or(format!("Key not an integer: {}", key))?;
            let val: T = serde_json::from_value(v.clone())
                .map_err(|e| format!("Malformed drops data entry: {}", e))?;
            data_map.insert(key as i32, val);
        }
        Ok(data_map)
    }

    let drop_root = load_json("drops.json")?;
    let capsules: Vec<NanoCapsule> = drop_root.get("NanoCapsules").cloned()
        .map(serde_json::from_value).transpose()
        .map_err(|e| format!("Malformed NanoCapsules table: {e}"))?.unwrap_or_default();
    let mut nano_capsules = HashMap::new();
    for capsule in capsules {
        if capsule.crate_id <= 0 || capsule.nano_id <= 0 ||
            nano_capsules.insert(capsule.crate_id, capsule.nano_id).is_some() {
            return Err(format!("Invalid or duplicate Nano capsule {}", capsule.crate_id));
        }
    }


    let crate_drop_chances_table = get_object(&drop_root, CRATE_DROP_CHANCES_TABLE_KEY)?;
    let crate_drop_types_table = get_object(&drop_root, CRATE_DROP_TYPES_TABLE_KEY)?;
    let crate_data_table = get_object(&drop_root, CRATE_DATA_TABLE_KEY)?;

    let misc_drop_chances_table = get_object(&drop_root, MISC_DROP_CHANCES_TABLE_KEY)?;
    let misc_drop_types_table = get_object(&drop_root, MISC_DROP_TYPES_TABLE_KEY)?;

    let mob_drops_table = get_object(&drop_root, MOB_DROPS_TABLE_KEY)?;
    let mob_drop_data_table = get_object(&drop_root, MOB_DROP_DATA_TABLE_KEY)?;

    let rarity_weights_table = get_object(&drop_root, RARITY_WEIGHTS_TABLE_KEY)?;
    let item_sets_table = get_object(&drop_root, ITEM_SETS_TABLE_KEY)?;
    let item_references_table = get_object(&drop_root, ITEM_REFERENCES_TABLE_KEY)?;
    let racing_table = get_object(&drop_root, RACING_TABLE_KEY)?;

    let race_data: HashMap<i32, RaceData> = load_drop_table(racing_table, RACING_ID_KEY)?;
    for race in race_data.values() {
        race.validate()?;
    }

    Ok(DropData {
        nano_capsules,
        code_items: load_code_items(&drop_root, item_references_table)?,
        race_data,
        crate_drop_chances: load_drop_table(crate_drop_chances_table, CRATE_DROP_CHANCES_ID_KEY)?,
        crate_drop_types: load_drop_table(crate_drop_types_table, CRATE_DROP_TYPES_ID_KEY)?,
        crate_data: load_drop_table(crate_data_table, CRATE_DATA_ID_KEY)?,

        misc_drop_chances: load_drop_table(misc_drop_chances_table, MISC_DROP_CHANCES_ID_KEY)?,
        misc_drop_types: load_drop_table(misc_drop_types_table, MISC_DROP_TYPES_ID_KEY)?,

        mob_drops: load_drop_table(mob_drops_table, MOB_DROP_ID_KEY)?,
        mob_drop_data: load_drop_table(mob_drop_data_table, MOB_DROP_DATA_ID_KEY)?,

        rarity_weights: load_drop_table(rarity_weights_table, RARITY_WEIGHTS_ID_KEY)?,
        item_sets: load_drop_table(item_sets_table, ITEM_SETS_ID_KEY)?,
        item_refs: load_drop_table(item_references_table, ITEM_REFERENCES_ID_KEY)?,
    })
}

fn load_egg_data() -> Result<EggData, String> {
    const EGG_TYPES_TABLE_KEY: &str = "EggTypes";
    const EGG_TABLE_KEY: &str = "Eggs";

    fn load_egg_stats(table: Vec<&Value>) -> Result<HashMap<i32, EggStats>, String> {
        #[derive(Deserialize)]
        struct EggStatsEntry {
            Id: i32,
            DropCrateId: i16,
            EffectId: i32,
            Duration: usize,
            Regen: usize,
        }

        let mut egg_stats = HashMap::new();
        for v in table {
            let egg_stats_entry: EggStatsEntry = serde_json::from_value(v.clone())
                .map_err(|e| format!("Malformed egg stats entry: {} {}", e, v))?;
            let key = egg_stats_entry.Id;
            let egg_stats_entry = EggStats {
                nano_potions: 0,
                weapon_boosts: 0,
                crate_id: match egg_stats_entry.DropCrateId {
                    0 => None,
                    x => Some(x),
                },
                effect_id: match egg_stats_entry.EffectId {
                    0 => None,
                    x => Some(x),
                },
                effect_duration: Duration::from_secs(egg_stats_entry.Duration as u64),
                respawn_time: Duration::from_secs(egg_stats_entry.Regen as u64),
            };
            egg_stats.insert(key, egg_stats_entry);
        }
        Ok(egg_stats)
    }

    fn load_eggs(table: Vec<&Value>) -> Result<Vec<EggSpawnData>, String> {
        #[derive(Deserialize)]
        struct EggSpawnDataEntry {
            iType: i32,
            iX: i32,
            iY: i32,
            iZ: i32,
            iMapNum: Option<u32>,
        }

        let mut eggs = Vec::new();
        for v in table {
            let egg_data_entry: EggSpawnDataEntry = serde_json::from_value(v.clone())
                .map_err(|e| format!("Malformed egg data entry: {} {}", e, v))?;
            let egg_data_entry = EggSpawnData {
                egg_type: egg_data_entry.iType,
                pos: Position {
                    x: egg_data_entry.iX,
                    y: egg_data_entry.iY,
                    z: egg_data_entry.iZ,
                },
                map_num: egg_data_entry.iMapNum,
            };
            eggs.push(egg_data_entry);
        }
        Ok(eggs)
    }

    let egg_root = load_json("eggs.json")?;

    let egg_types_table = get_table_values(&egg_root, EGG_TYPES_TABLE_KEY)?;
    let eggs_table = get_table_values(&egg_root, EGG_TABLE_KEY)?;

    Ok(EggData {
        egg_stats: load_egg_stats(egg_types_table)?,
        eggs: load_eggs(eggs_table)?,
    })
}

fn load_path_data() -> Result<PathData, String> {
    #[derive(Deserialize)]
    struct PathPointEntry {
        iX: i32,
        iY: i32,
        iZ: i32,
        bStop: Option<bool>,
        iStopTicks: Option<usize>,
    }

    fn load_skyway_paths(root: &Map<String, Value>) -> Result<HashMap<i32, Path>, String> {
        const SKYWAY_TABLE_KEY: &str = "skyway";

        #[derive(Deserialize)]
        struct SkywayPathEntry {
            iRouteID: i32,
            iMonkeySpeed: i32,
            aPoints: Vec<PathPointEntry>,
        }

        let skyway_table = get_object(root, SKYWAY_TABLE_KEY)?;
        let mut skyway_paths = HashMap::new();
        for (_, v) in skyway_table {
            let skyway_path_entry: SkywayPathEntry = serde_json::from_value(v.clone())
                .map_err(|e| format!("Malformed skyway path entry: {} {}", e, v))?;
            let key = skyway_path_entry.iRouteID;
            let speed = skyway_path_entry.iMonkeySpeed;
            let mut points = Vec::new();
            for point in &skyway_path_entry.aPoints {
                points.push(PathPoint {
                    pos: Position {
                        x: point.iX,
                        y: point.iY,
                        z: point.iZ,
                    },
                    speed,
                    stop_ticks: 0,
                });
            }
            let skyway_path = Path::new(points, false);
            skyway_paths.insert(key, skyway_path);
        }
        Ok(skyway_paths)
    }

    fn load_slider_path(root: &Map<String, Value>) -> Result<Path, String> {
        const SLIDER_TABLE_KEY: &str = "slider";
        const SLIDER_SPEED: i32 = 2000;
        const SLIDER_SPEED_SLOW: i32 = 450;
        const SLIDER_STOP_SECONDS: usize = 16;

        let slider_table = get_object(root, SLIDER_TABLE_KEY)?;
        let mut points = Vec::new();
        let mut was_stop = false;
        for (_, v) in slider_table {
            let point: PathPointEntry = serde_json::from_value(v.clone())
                .map_err(|e| format!("Malformed slider path entry: {} {}", e, v))?;
            let is_stop = point.bStop.unwrap();
            points.push(PathPoint {
                pos: Position {
                    x: point.iX,
                    y: point.iY,
                    z: point.iZ,
                },
                // we go slow if we're approaching or leaving a stop.
                speed: if is_stop || was_stop {
                    SLIDER_SPEED_SLOW
                } else {
                    SLIDER_SPEED
                },
                stop_ticks: if is_stop { SLIDER_STOP_SECONDS } else { 0 },
            });
            was_stop = is_stop;
        }
        Ok(Path::new(points, true))
    }

    fn load_npc_paths(root: &Map<String, Value>) -> Result<(HashMap<i32, Path>, HashMap<i32, Path>, HashMap<i32, Path>), String> {
        const NPC_TABLE_KEY: &str = "npc";

        #[derive(Deserialize)]
        struct NPCPathEntry {
            aNPCTypes: Option<Vec<i32>>,
            aNPCIDs: Option<Vec<i32>>,
            bLoop: Option<bool>,
            iBaseSpeed: i32,
            aPoints: Vec<PathPointEntry>,
        }

        let npc_table = get_object(root, NPC_TABLE_KEY)?;
        let mut npc_paths = HashMap::new();
        let mut placement_paths = HashMap::new();
        let mut routes=HashMap::new();
        for (key, v) in npc_table {
            let npc_path_entry: NPCPathEntry = serde_json::from_value(v.clone())
                .map_err(|e| format!("Malformed NPC path entry: {} {}", e, v))?;
            let mut points = Vec::new();
            for point in &npc_path_entry.aPoints {
                points.push(PathPoint {
                    pos: Position {
                        x: point.iX,
                        y: point.iY,
                        z: point.iZ,
                    },
                    speed: npc_path_entry.iBaseSpeed,
                    stop_ticks: point.iStopTicks.unwrap(),
                });
            }
            if points.len() < 2 {
                return Err("NPC path requires at least two points".into());
            }
            let closed = points[0] == points[points.len() - 1];
            let cycle = npc_path_entry.bLoop.unwrap_or(closed);
            if closed {
                // cyclic NPC paths in tdata have the starting point
                // duplicated at the end, but this messes up our math.
                points.pop();
            }
            let mut npc_path = Path::new(points, cycle);
            if cycle {
                npc_path.start();
            }
            let id:i32=key.parse().map_err(|_|format!("Invalid NPC route ID {key}"))?;
            if id<0{return Err(format!("Invalid NPC route ID {key}"));}
            routes.insert(id,npc_path.clone());
            for id in npc_path_entry.aNPCIDs.unwrap_or_default() {
                // paths.json uses the server NPC ID (NPCs.json key + 1).
                // Keep placement_id in the NPCs.json key space so an ID route
                // cannot attach to the next, unrelated placed NPC.
                let placement_id = id
                    .checked_sub(1)
                    .filter(|id| *id >= 0)
                    .ok_or_else(|| format!("Invalid NPC path ID {id}"))?;
                placement_paths.insert(placement_id, npc_path.clone());
            }
            for npc_type in &npc_path_entry.aNPCTypes.unwrap_or_default() {
                // currently, OpenFusion tabledata for paths does not
                // have a field for initial path state; however,
                // we really only want non-cyclic paths to wait,
                // so we can auto-start the rest.
                let mut path_cloned = npc_path.clone();
                if cycle {
                    path_cloned.start();
                }
                npc_paths.insert(*npc_type, path_cloned);
            }
        }
        Ok((npc_paths, placement_paths, routes))
    }

    let paths_root = load_json("paths.json")?;
    let (npc_paths, npc_placement_paths, npc_routes) = load_npc_paths(&paths_root)?;
    Ok(PathData {
        npc_routes,
        skyway_paths: load_skyway_paths(&paths_root)?,
        slider_path: load_slider_path(&paths_root)?,
        npc_paths,
        npc_placement_paths,
    })
}

fn load_world_name_data() -> Result<WorldNameDataContainer, String> {
    const WORLD_NAME_TABLE_KEY: &str = "m_pWorldNameData";

    #[derive(Deserialize)]
    struct Area {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    }

    #[derive(Deserialize)]
    struct WorldNameDataEntry {
        Area: Area,
        DongName: String,
        ZoneName: String,
    }

    let world_name_root = load_json("worldnames.json")?;
    let world_name_table = get_object(&world_name_root, WORLD_NAME_TABLE_KEY)?;
    let mut world_name_data = HashMap::new();
    let mut lookup_grid = HashMap::new();
    for (k, v) in world_name_table.iter().skip(1) {
        let entry: WorldNameDataEntry = serde_json::from_value(v.clone())
            .map_err(|e| format!("Malformed world name data entry: {} {}", e, v))?;

        let id = k
            .parse::<i32>()
            .map_err(|e| format!("Invalid key: {}", e))?;
        world_name_data.insert(
            id,
            WorldNameData {
                area_name: entry.DongName,
                zone_name: entry.ZoneName,
            },
        );

        let pos1 = Position::from_client_coords(entry.Area.x, entry.Area.y, 0.0);
        let (chunk1x, chunk1y) = world_pos_to_chunk_pos(pos1);

        let pos2 = Position::from_client_coords(
            entry.Area.x + entry.Area.width,
            entry.Area.y + entry.Area.height,
            0.0,
        );
        let (chunk2x, chunk2y) = world_pos_to_chunk_pos(pos2);

        for x in chunk1x..=chunk2x {
            for y in chunk1y..=chunk2y {
                lookup_grid.insert((x, y), id);
            }
        }
    }

    Ok(WorldNameDataContainer {
        world_name_data,
        lookup_grid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radar_guarantees_one_bonus_on_top_of_normal_mob_rewards() {
        let tables = tdata_init().unwrap();
        let drop = tables.radar_drop(1).unwrap();
        let base = tables.get_mob_reward(1).unwrap();
        assert_eq!((base.taros, base.fusion_matter), (80, 20));
        let taros = tables.roll_mob_reward(drop, Some(RadarBonus::Taros));
        let fm = tables.roll_mob_reward(drop, Some(RadarBonus::FusionMatter));
        let chest = tables.roll_mob_reward(drop, Some(RadarBonus::Crate));
        assert_eq!((taros.taros, taros.fusion_matter), (800, 20));
        assert_eq!((fm.taros, fm.fusion_matter), (80, 100));
        assert!(taros.items.is_empty() && fm.items.is_empty());
        assert_eq!((chest.taros, chest.fusion_matter), (80, 20));
        assert_eq!(chest.items.len(), 1);
        assert_eq!(chest.items[0].ty, ItemType::Chest);
        assert!((11..=15).contains(&chest.items[0].id));

        let (reward, guaranteed) = tables.get_radar_reward(1, true).unwrap();
        assert_eq!(guaranteed, (reward.taros, reward.fusion_matter) == (80, 20));
        if guaranteed {
            assert_eq!(reward.items.len(), 1);
        }
        for _ in 0..32 {
            let (reward, guaranteed) = tables.get_radar_reward(1, false).unwrap();
            assert!(!guaranteed);
            assert!(reward.items.is_empty());
            assert!(matches!((reward.taros, reward.fusion_matter), (800, 20) | (80, 100)));
        }
    }

    #[test]
    fn radar_changes_only_the_two_top_tiers_and_the_standard_weight() {
        let tables = tdata_init().unwrap();
        let chance = &tables.drop_data.crate_drop_chances[&0];
        assert_eq!(chance.radar_weights(), Some([1000, 4200, 2500, 1500, 800]));
        assert_eq!(chance.CrateTypeDropWeights, [10, 50, 25, 10, 5]);
        let scaled = CrateDropChance {
            DropChance: 0,
            DropChanceTotal: 1,
            CrateTypeDropWeights: vec![2, 10, 5, 2, 1],
        };
        assert_eq!(scaled.radar_weights(), Some([200, 840, 500, 300, 160]));

        let boss = tables.radar_drop(3285).unwrap();
        let reward = tables.roll_mob_reward(boss, Some(RadarBonus::Crate));
        assert_eq!(reward.items, [Item::new(ItemType::Chest, 1183)]);
        assert!(!tables.can_roll_radar(3172));
        assert!(tables.get_radar_reward(3172, true).is_err());
        assert!(!tables.can_roll_radar(-1));
    }

    #[test]
    fn configured_crates_and_race_rewards_have_eligible_items() {
        let tables = tdata_init().unwrap();
        let drops = &tables.drop_data;
        for &id in drops.crate_data.keys() {
            for gender in [1, 2] {
                let (pool, weights) = tables
                    .crate_pool(id as i16, gender)
                    .unwrap_or_else(|e| panic!("Crate {id}, gender {gender}: {e:?}"));
                assert!(weights.iter().any(|&w| w > 0));
                for (index, &weight) in weights.iter().enumerate() {
                    if weight > 0 {
                        assert!(
                            pool.iter()
                                .any(|v| v.weight > 0
                                    && (v.rarity == 0 || v.rarity == index as i32 + 1)),
                            "Crate {id} rolls an empty rarity for gender {gender}"
                        );
                    }
                }
            }
        }

        let prizes: Vec<_> = drops
            .race_data
            .values()
            .flat_map(|race| race.rank_rewards.iter().copied())
            .filter(|&id| id > 0)
            .collect();
        assert_eq!(drops.race_data.len(), 32);
        assert_eq!(prizes.len(), 95);
        for id in prizes {
            assert!(drops.crate_data.contains_key(&id), "Race reward {id}");
            tables.get_item_stats(id as i16, ItemType::Chest).unwrap();
        }
        for id in [1055, 1060, 1065] {
            let (pool, weights) = tables.crate_pool(id, 1).unwrap();
            assert_eq!(&weights[..3], &[0, 0, 0]);
            assert!(weights[3] > 0);
            let pieces: HashSet<_> = pool.iter().map(|v| (v.item.ty as i16, v.item.id)).collect();
            assert_eq!(pieces, HashSet::from([(1, 123), (2, 116), (3, 117)]));
        }
    }

    #[test]
    fn golden_eggs_cover_all_levels_with_power_items_and_equipment() {
        let tables = tdata_init().unwrap();
        let warps = &tables.xdt_data.instance_data.warp_data;
        for spawn in &tables.egg_data.eggs {
            tables.get_egg_stats(spawn.egg_type).unwrap();
            let map = spawn.map_num.unwrap_or(0);
            assert!(map == 0 || warps.values().any(|warp| warp.map_num == map));
        }
        for id in 1183..=1186 {
            let (items, _) = tables.crate_pool(id, 1).unwrap();
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].item.ty, ItemType::Back);
        }
        for level in 1..=36 {
            let ty = 16 + level;
            let id = 180 + level as i16;
            assert!(
                tables.egg_data.eggs.iter().any(|s| s.egg_type == ty),
                "Level {level}"
            );
            assert_eq!(tables.get_egg_stats(ty).unwrap().crate_id, Some(id));
            // The Shiny table inserts buffs between the golden egg models.
            let egg = tables
                .xdt_data
                .egg_catalog
                .eggs
                .iter()
                .find(|e| e.id == ty)
                .unwrap();
            let offset = match ty {
                17..=30 => 0,
                31..=40 => 4,
                _ => 5,
            };
            assert_eq!(egg.model_type, ty + offset);
            for gender in [1, 2] {
                let (pool, weights) = tables.crate_pool(id, gender).unwrap();
                assert_eq!(weights, [65, 35]);
                for v in pool {
                    let expected = if v.item.ty == ItemType::General { 1 } else { 2 };
                    assert_eq!(v.rarity, expected, "Level {level}, {:?}", v.item);
                }
            }
        }
    }

    #[test]
    fn coco_vendors_sell_four_eggs_each_with_openable_mystery_crates() {
        let tables = tdata_init().unwrap();
        for npc in 3213..=3217 {
            assert!(tables.npcs.iter().any(|s| s.npc_type == npc));
            let vendor = tables.get_vendor_data(npc).unwrap();
            for quality in 0..4 {
                let id = 1141 + (npc as i16 - 3213) * 8 + quality;
                assert!(vendor.has_item(id, ItemType::Chest));
                for gender in [1, 2] {
                    let mystery = tables.get_item_from_crate(id, gender).unwrap();
                    assert_eq!(mystery, Item::new(ItemType::Chest, id + 4));
                    let (pool, weights) = tables.crate_pool(mystery.id, gender).unwrap();
                    assert!(pool.iter().all(|v| (v.item.ty as i16) < 7));
                    if quality < 2 {
                        assert_eq!(weights[3], 0);
                    }
                    if quality == 3 {
                        assert_eq!(weights[0], 0);
                    }
                }
            }
        }
        assert!(tables
            .get_vendor_data(3475)
            .unwrap()
            .has_item(648, ItemType::UpperBody));
        let easter = tables.get_vendor_data(3218).unwrap();
        assert!(easter.has_item(35, ItemType::Vehicle));
        assert!(easter.has_item(1193, ItemType::Chest));
        assert!(tables.npcs.iter().any(|s| s.npc_type == 3218));
        for gender in [1, 2] {
            let (pool, weights) = tables.crate_pool(1193, gender).unwrap();
            // Estimated from the 47 visible rewards in the Retrobution opening
            // footage (YouTube Hy3Tz5ClQOQ, 0:32–1:44), grouped by XDT rarity.
            assert_eq!(weights, [8, 0, 38, 1]);
            let mut rewards: Vec<_> = pool
                .iter()
                .map(|v| (v.item.ty as i16, v.item.id, v.rarity))
                .collect();
            rewards.sort_unstable();
            assert_eq!(
                rewards,
                [
                    (1, 510, 3),
                    (2, 489, 3),
                    (3, 496, 3),
                    (4, 203, 3),
                    (4, 204, 3),
                    (4, 205, 3),
                    (4, 206, 3),
                    (4, 207, 4),
                    (4, 208, 3),
                    (5, 70, 3),
                    (5, 71, 3),
                    (6, 77, 3),
                    (6, 79, 3),
                    (6, 80, 3),
                    (7, 6, 1),
                ]
            );
        }
    }

    #[test]
    fn vehicle_shops_keep_distinct_offers_from_overlapping_pages() {
        let tables = tdata_init().unwrap();
        for (npc, count, expected) in [
            (687, 1, vec![10, 11, 12, 24, 25, 26, 27, 28, 29, 30, 39]),
            (790, 2, vec![31, 32]),
        ] {
            assert_eq!(
                tables.npcs.iter().filter(|s| s.npc_type == npc).count(),
                count
            );
            let rows = tables.get_vendor_data(npc).unwrap().as_arr().unwrap();
            let mut items = Vec::new();
            for row in rows.iter().filter(|row| row.item.iID > 0) {
                assert_eq!(row.item.iType as i32, ItemType::Vehicle as i32);
                if npc == 790 {
                    assert_eq!(row.fBuyCost as u32, 35_000);
                }
                items.push(row.item.iID);
            }
            items.sort_unstable();
            assert_eq!(items, expected);
        }
    }

    #[test]
    fn placed_shops_have_a_valid_wire_catalog() {
        let tables = tdata_init().unwrap();
        let types: HashSet<_> = tables.npcs.iter().map(|s| s.npc_type).collect();
        for (&id, vendor) in &tables.xdt_data.vendor_data {
            if !types.contains(&id) {
                continue;
            }
            let rows = vendor.as_arr().unwrap();
            assert!(rows.iter().any(|row| row.item.iID != 0), "Empty shop {id}");
            for row in rows.iter().filter(|row| row.item.iID != 0) {
                let ty = row.item.iType.try_into().unwrap();
                let price = tables.get_item_stats(row.item.iID, ty).unwrap().buy_price;
                assert!(vendor.has_item(row.item.iID, ty));
                assert_eq!(row.iVendorID as i32, id);
                assert_eq!(row.fBuyCost as u32, price, "Shop {id}");
            }
        }
    }

    #[test]
    fn mission_hand_ins_have_a_source_for_each_quest_item() {
        let tables = tdata_init().unwrap();
        let data = &tables.xdt_data.mission_data;
        for mission in data.mission_definitions.values() {
            let mut bag = HashMap::<i16, usize>::new();
            let mut seen = HashSet::new();
            let mut next = Some(mission.first_task_id);
            while let Some(id) = next {
                assert!(seen.insert(id), "Repeated step {id} in mission {}", mission.mission_id);
                let task = &data.task_definitions[&id];
                for (&item, &change) in &task.given_qitems {
                    let count = bag.entry(item).or_default();
                    *count = count.saturating_add_signed(change);
                }
                for (&item, &required) in &task.obj_qitems {
                    let count = bag.entry(item).or_default();
                    if task.dropped_qitems.get(&item).is_some_and(|rate| *rate > 0.0) {
                        assert!(!task.obj_enemies.is_empty(), "No enemy for item {item} at {id}");
                        *count = required.max(*count);
                    }
                    assert!(*count >= required, "Task {id} needs {required} of item {item}, got {count}");
                }
                // A repeating timed defence continues via the expiry edge.
                let expires = task.succ_task_id == Some(id) && task.obj_time_limit.is_some();
                let changes = if expires { &task.fail_qitems } else { &task.succ_qitems };
                for (&item, &change) in changes {
                    let count = bag.entry(item).or_default();
                    *count = count.saturating_add_signed(change);
                }
                next = if expires { task.fail_task_id } else { task.succ_task_id };
            }
        }
    }

    #[test]
    fn mission_routes_have_offers_targets_and_a_way_to_finish() {
        let tables = tdata_init().unwrap();
        let data = &tables.xdt_data.mission_data;
        let tasks = &data.task_definitions;
        let mut placements = HashMap::<i32, HashSet<u32>>::new();
        for spawn in &tables.npcs {
            let map = spawn.map_num.unwrap_or(0);
            placements.entry(spawn.npc_type).or_default().insert(map);
            for follower in &spawn.followers {
                placements.entry(follower.npc_type).or_default().insert(map);
            }
        }

        let mut remaining = HashSet::new();
        for mission in data.mission_definitions.values() {
            let first = &tasks[&mission.first_task_id];
            if !matches!(mission.mission_type, MissionType::Nano) {
                assert!(first.prereq_npc_type.is_some(), "No giver for mission {}", mission.mission_id);
            }
            let mut pending = vec![first.task_id];
            while let Some(id) = pending.pop() {
                let task = &tasks[&id];
                assert_eq!(task.mission_id, mission.mission_id, "Cross-mission transition to {id}");
                if !remaining.insert(id) {
                    continue;
                }
                pending.extend(task.succ_task_id);
                pending.extend(task.fail_task_id);
                if let Some(reward) = task.succ_reward {
                    assert!(data.rewards.contains_key(&reward), "Missing reward {reward} for {id}");
                }
                for prerequisite in &task.prereq_completed_mission_ids {
                    assert!(data.mission_definitions.contains_key(prerequisite), "Missing prerequisite {prerequisite} for {id}");
                }

                let check = |npc: i32, map: Option<u32>| {
                    let present = placements.get(&npc).is_some_and(|maps| map.is_none_or(|m| maps.contains(&m)));
                    assert!(present, "Missing NPC {npc} on map {map:?} for task {id}");
                };
                for npc in task.prereq_npc_type.into_iter().chain(task.obj_escort_npc_type) {
                    check(npc, task.prereq_map_num);
                }
                if let Some(npc) = task.obj_npc_type {
                    let arrival = matches!(task.task_type, TaskType::GotoLocation);
                    // Leaving these instances triggers InstanceLeft and advances the same step.
                    let exit = arrival && task.prereq_map_num.is_some()
                        && task.fail_task_id.is_some() && task.fail_task_id == task.succ_task_id;
                    if !exit && (id, npc) != (2252, 2378) { // Client-side tutorial location.
                        let next_map = task.succ_task_id.and_then(|next| tasks[&next].prereq_map_num);
                        check(npc, task.prereq_map_num.or(if arrival { next_map } else { None }));
                    }
                }
                for &enemy in task.obj_enemies.keys() {
                    match (id, enemy) {
                        (2248, 2676) => (), // Client-side tutorial combat.
                        (2476, 2468) => check(crate::ai::NPC_TYPE_FUSE_STAGE_1, task.prereq_map_num),
                        _ => check(enemy, task.prereq_map_num),
                    }
                }
            }
        }

        // Some loops finish on expiry, e.g. the timed defence in Making History.
        let mut finished = HashSet::new();
        while !remaining.is_empty() {
            let before = remaining.len();
            remaining.retain(|id| {
                let task = &tasks[id];
                let success = task.succ_task_id.is_none_or(|next| finished.contains(&next));
                let timeout = task.obj_time_limit.is_some()
                    && task.fail_task_id.is_some_and(|next| finished.contains(&next));
                if success || timeout {
                    finished.insert(*id);
                    return false;
                }
                true
            });
            assert!(remaining.len() < before, "No path to a finish from {remaining:?}");
        }
    }

    #[test]
    fn mini_echo_echo_has_seven_local_spawns_and_two_independent_patrols() {
        let tables = tdata_init().unwrap();
        let minis: Vec<_> = tables.npcs.iter()
            .filter(|spawn| spawn.npc_type == 3169 && spawn.map_num.unwrap_or(0) == 0)
            .collect();
        assert_eq!(minis.len(), 9);
        let mut patrols = HashSet::new();
        for spawn in minis {
            let Some(route) = spawn.path_id else { continue };
            assert!(patrols.insert(route));
            let mut path = tables.path_data.npc_routes[&route].clone();
            assert_eq!(path.get_target_pos(), spawn.pos);
            assert!(path.get_total_length() > 0);
            for _ in 0..path.get_points().len() {
                assert!(path.get_speed() > 0);
                path.advance();
            }
            assert!(!path.is_done());
            assert_eq!(path.get_target_pos(), spawn.pos);
        }
        assert_eq!(patrols.len(), 2);
    }

    #[test]
    fn mega_echo_crate_uses_the_resolved_retrobution_items_and_relative_weights() {
        let tables = tdata_init().unwrap();
        let drops = &tables.drop_data;
        // Retrobution Boss Drops, expressed in tickets per million before normalization.
        // https://docs.google.com/spreadsheets/d/1kD-EgDijdjE8mhm3yrW8D7fMWQjS7GdVvbWfP8cRTHM/
        // The local catalog has no Albedo XLR8 Helmet. Do not substitute the regular one.
        let groups: &[(i32, &[(i32, i32)])] = &[
            (25641, &[
                (3,477), (4,154), (1,446), (2,429), (3,436), (4,243), (1,536), (2,514),
                (3,520), (5,75), (1,535), (2,513), (3,519), (1,441), (2,424), (3,431),
                (4,240), (4,247), (4,246), (1,616), (4,194), (4,289),
            ]),
            (33333, &[
                (4,148), (1,425), (2,408), (3,415), (4,169), (2,468), (3,474), (1,484),
                (6,53), (1,534), (1,615), (4,241),
            ]),
            (3484, &[(1,493)]),
            (2088, &[(4,239), (1,533), (2,512), (3,518)]),
            (1393, &[(6,185), (1,641), (2,552), (3,555), (0,744)]),
            (697, &[(6,58), (6,94), (4,107)]),
        ];
        let expected: HashMap<_, _> = groups.iter()
            .flat_map(|(weight, items)| items.iter().map(move |&k| (k, *weight)))
            .collect();
        let pool = &drops.item_sets[&drops.crate_data[&1197].ItemSetID];
        assert!(pool.IgnoreRarity);
        assert_eq!(pool.ItemReferenceIDs.len(), expected.len());
        let mut actual = HashMap::new();
        for id in &pool.ItemReferenceIDs {
            let item = &drops.item_refs[id];
            let stats = tables.get_item_stats(item.ItemID as i16, (item.Type as i16).try_into().unwrap()).unwrap();
            assert_eq!(stats.gender.unwrap_or(0), 0);
            actual.insert((item.Type, item.ItemID), pool.AlterItemWeightMap[&id.to_string()]);
        }
        assert_eq!(actual, expected);
        for gender in [1, 2] {
            for (mob, chest) in [(3169, 1196), (3172, 1197), (151, 1188), (3185, 1192), (3173, 1195)] {
                let reward = tables.get_mob_reward(mob).unwrap();
                assert_eq!(reward.items, [Item::new(ItemType::Chest, chest)]);
                let item = tables.get_item_from_crate(chest, gender).unwrap();
                if mob == 3169 {
                    assert_eq!(item, Item::new(ItemType::General, 1));
                } else if mob == 3172 {
                    assert!(expected.contains_key(&(item.ty as i32, i32::from(item.id))));
                }
            }
        }
    }

    #[test]
    fn unstable_nano_excludes_the_old_tutorial_district_from_the_overworld() {
        let tables = tdata_init().unwrap();
        let landings = &tables.unstable_landings[&ID_OVERWORLD];
        assert!(!landings.is_empty());
        for point in landings {
            assert!(
                point.x >= 153_600 || point.y >= 153_600,
                "Unreachable tutorial landing: {point:?}"
            );
        }
    }

    #[test]
    fn unstable_nano_randomly_warps_again_on_every_enterable_map() {
        let tables = tdata_init().unwrap();
        let mut entrances = std::collections::BTreeMap::new();
        for (id, warp) in &tables.xdt_data.instance_data.warp_data {
            if *id > 0 && warp.pos != Position::default() {
                entrances.entry(warp.map_num).or_insert(warp.pos);
            }
        }
        let mut problems = Vec::new();
        for (&map, &entrance) in &entrances {
            let mut current = entrance;
            for cast in 1..=8 {
                let Some(next) = tables.unstable_destination(current, map) else {
                    problems.push((map, cast, current));
                    break;
                };
                assert!(next.distance_to(&current) >= 150);
                current = next;
            }
        }
        println!("{} eligible maps, 8 consecutive casts per map", entrances.len());
        assert!(problems.is_empty(), "No successive safe destination: {problems:?}");
    }

    #[test]
    fn warp_conditions_load_legacy_defaults_and_validate_authored_limits() {
        let mut root=serde_json::json!({"m_pInstanceTable":{"m_pInstanceData":[],"m_pWarpData":[{
            "m_iWarpNumber":1,"m_iWarpGroupType":0,"m_iNpcNumber":10,"m_iIsInstance":1,"m_iToMapNum":3,
            "m_iToX":1,"m_iToY":2,"m_iToZ":3,"m_iLimit_Level":0,"m_iLimit_TaskID":0,"m_iMissionID":0,
            "m_iLimit_ItemType":7,"m_iLimit_ItemID":1,"m_iLimit_UseItemType":0,"m_iLimit_UseItemID":0,"m_iCost":0
        }]}});
        let load=|root:&Value|load_instance_data(root.as_object().unwrap());
        let legacy=load(&root).unwrap();let warp=&legacy.warp_data[&1];
        assert_eq!(warp.req_item_count,0);assert_eq!(warp.req_completed_mission,None);assert_eq!(warp.req_task,None);
        let row=&mut root["m_pInstanceTable"]["m_pWarpData"][0];
        row["m_iLimit_ItemCount"]=Value::from(3);row["m_iLimit_CompletedMissionID"]=Value::from(8);
        row["m_iLimit_TaskID"]=Value::from(77);row["m_iMissionID"]=Value::from(7);
        let authored=load(&root).unwrap();let warp=&authored.warp_data[&1];
        assert_eq!(warp.req_item_count,3);assert_eq!(warp.req_completed_mission,Some(8));assert_eq!(warp.req_task,Some((7,77)));
        for count in [-1,65536] {let mut bad=root.clone();bad["m_pInstanceTable"]["m_pWarpData"][0]["m_iLimit_ItemCount"]=Value::from(count);assert!(load(&bad).is_err());}
        for mission in [-1,2049] {let mut bad=root.clone();bad["m_pInstanceTable"]["m_pWarpData"][0]["m_iLimit_CompletedMissionID"]=Value::from(mission);assert!(load(&bad).is_err());}
    }

    #[test]
    fn bundled_tabledata_loads_academy_soulo_shell() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tabledata/xdt.json");
        let root: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let npcs = load_npc_data(root.as_object().unwrap()).unwrap();
        let shell = &npcs[&3622];
        assert_eq!(shell.name, "Soulo Shell");
        assert_eq!(shell.stats.level, 1);
        assert_eq!(shell.stats.max_hp, 100);
        assert_eq!(shell.stats.radius, 60);
        assert_eq!(shell.stats.height, 80);
        assert_eq!(shell.stats.power, -260);
        assert_eq!(shell.stats.defense, 100);
    }

    #[test]
    fn redeem_definitions_validate_refs_and_normalize_codes() {
        let refs = serde_json::json!({"0": {"ItemReferenceID": 0, "ItemID": 119, "Type": 7}});
        let root = serde_json::json!({"CodeItems": [{"Code": "TEST", "ItemReferenceIDs": [0]}]});
        let parse = |root: &Value| load_code_items(root.as_object().unwrap(), refs.as_object().unwrap());
        assert_eq!(parse(&root).unwrap()["test"], [0]);
        assert!(parse(&serde_json::json!({})).unwrap().is_empty());
        for bad in [serde_json::json!({"CodeItems": [{"Code": "test", "ItemReferenceIDs": [999]}]}),
            serde_json::json!({"CodeItems": [{"Code": "test", "ItemReferenceIDs": []}]}),
            serde_json::json!({"CodeItems": [{"Code": "a b", "ItemReferenceIDs": [0]}]}),
            serde_json::json!({"CodeItems": [root["CodeItems"][0], root["CodeItems"][0]]})] {
            assert!(parse(&bad).is_err());
        }
    }

    #[test]
    fn early_guide_shops_receive_only_their_paired_stock() {
        let root = serde_json::json!({
            "m_pVendorTable": { "m_pItemData": [
                {"m_iNpcNumber": 644, "m_iSortNumber": 0, "m_iItemType": 0, "m_iitemID": 419, "m_iSellCost": 0},
                {"m_iNpcNumber": 646, "m_iSortNumber": 0, "m_iItemType": 0, "m_iitemID": 222, "m_iSellCost": 0},
                {"m_iNpcNumber": 648, "m_iSortNumber": 0, "m_iItemType": 0, "m_iitemID": 346, "m_iSellCost": 0},
                {"m_iNpcNumber": 650, "m_iSortNumber": 0, "m_iItemType": 0, "m_iitemID": 433, "m_iSellCost": 0}
            ]}
        });
        let vendors = load_vendor_data(root.as_object().unwrap()).unwrap();
        for (early, later, item) in [(643, 644, 419), (645, 646, 222), (647, 648, 346), (649, 650, 433)] {
            assert!(vendors[&early].has_item(item, ItemType::Hand));
            assert!(vendors[&later].has_item(item, ItemType::Hand));
        }
        assert!(!vendors.contains_key(&3277));
    }

    #[test]
    fn bundled_guide_shop_reply_uses_placed_shop_id_and_all_stock() {
        let tables = tdata_init().unwrap();
        for (early, later) in [(643, 644), (645, 646), (647, 648), (649, 650)] {
            let early_reply = tables.get_vendor_data(early).unwrap().as_arr().unwrap();
            let later_reply = tables.get_vendor_data(later).unwrap().as_arr().unwrap();
            assert_eq!(early_reply.len(), SIZEOF_VENDOR_TABLE_SLOT as usize);
            let count = if later == 650 { 37 } else { 36 };
            assert_eq!(early_reply.len(), 50);
            assert!(early_reply[..count].iter().all(|row| row.iVendorID == early && row.item.iID > 0));
            assert!(early_reply[count..].iter().all(|row| row.iVendorID == 0 && row.item.iID == 0));
            for (early_item, later_item) in early_reply.iter().zip(later_reply.iter()) {
                assert_eq!(early_item.item.iID, later_item.item.iID);
                assert_eq!(early_item.item.iType, later_item.item.iType);
            }
        }
    }

    #[test]
    fn spawn_numbers_match_openfusion_integer_conversion() {
        #[derive(Deserialize)]
        struct Spawn {
            #[serde(deserialize_with = "deserialize_spawn_integer")]
            coordinate: i32,
        }
        for (input, expected) in [
            ("54727.996826171875", 54727),
            ("-54727.996826171875", -54727),
            ("42", 42),
            ("2147483647", i32::MAX),
            ("-2147483648", i32::MIN),
        ] {
            let spawn: Spawn = serde_json::from_str(&format!("{{\"coordinate\":{input}}}")).unwrap();
            assert_eq!(spawn.coordinate, expected);
        }
        for input in ["2147483648", "-2147483649", "\"42\"", "null"] {
            assert!(serde_json::from_str::<Spawn>(&format!("{{\"coordinate\":{input}}}")).is_err());
        }
    }

    #[test]
    fn egg_tables_accept_objects_and_arrays_without_dropping_rows() {
        let object = serde_json::json!({"Eggs": {"0": {"iType": 60}, "1": {"iType": 61}}});
        let array = serde_json::json!({"Eggs": [{"iType": 60}, {"iType": 61}]});
        assert_eq!(
            get_table_values(object.as_object().unwrap(), "Eggs").unwrap(),
            get_table_values(array.as_object().unwrap(), "Eggs").unwrap(),
        );
        let malformed = serde_json::json!({"Eggs": null});
        assert!(get_table_values(malformed.as_object().unwrap(), "Eggs").is_err());
        assert!(get_table_values(malformed.as_object().unwrap(), "EggTypes").is_err());
    }

    #[test]
    fn placement_paths_follow_source_ids_across_channels_and_honor_loop_flag() {
        let tdata = tdata_init().expect("Failed to load tabledata");
        let mut entities = EntityMap::default();
        // These routes explicitly loop without repeating the first point at the end.
        for id in [427, 429] {
            let route = &tdata.path_data.npc_placement_paths[&id];
            assert!(route.is_started());
        }
        // Bug 73: the path IDs are OpenFusion NPC IDs, one above the
        // NPCs.json placement keys. These adjacent static actors were
        // incorrectly walking routes owned by the preceding placements.
        for (owner, static_neighbor) in [
            (136, 137),   // car route / passengercar_02 (ID 414)
            (637, 638),   // car route / Guide Changer (ID 2561)
            (758, 759),   // car route / Monkey Skyway Agent (ID 2695)
            (942, 943),   // car route / Talkingtree (ID 2900)
            (987, 988),   // car route / Dexbot Q-63 (ID 2949)
            (955, 956),   // car route / Fusion Eddy's Secret Lair (ID 2914)
            (1031, 1032), // car route / Sweet Revenge (ID 40)
            (1438, 1439), // car route / Numbuh 255 (ID 491)
        ] {
            assert!(tdata.path_data.npc_placement_paths.contains_key(&owner));
            assert!(!tdata
                .path_data
                .npc_placement_paths
                .contains_key(&static_neighbor));
        }
        // The separately reported "number 133" is placement 1116 on this
        // dataset. It has no ID path either before or after normalization.
        assert!(!tdata.path_data.npc_placement_paths.contains_key(&1116));
        for channel in [1, 2] {
            let npcs = tdata.make_all_npcs(&mut entities, channel);
            for dat in tdata.npcs.iter().filter(|dat| dat.placement_id.is_some()) {
                let Some(route) = tdata.path_data.npc_placement_paths.get(&dat.placement_id.unwrap()) else {
                    continue;
                };
                let npc = npcs.iter().find(|npc| npc.ty == dat.npc_type
                    && npc.spawn_position == dat.pos
                    && npc.instance_id.map_num == dat.map_num.unwrap_or(ID_OVERWORLD))
                    .expect("placed NPC with a route must spawn");
                let actual = npc.path.as_ref().expect("ID route must be attached at spawn");
                assert_eq!(actual.get_points(), route.get_points());
                assert_eq!(actual.is_started(), route.is_started());
                assert_eq!(npc.authored_path.as_ref().unwrap().get_points(), route.get_points());
                assert_eq!(npc.instance_id.channel_num, channel);
            }
        }
    }

    #[test]
    fn test_load() {
        tdata_init().expect("Failed to load tabledata");
    }

    #[test]
    fn published_skyways_have_flight_paths_and_land_at_the_expected_stops() {
        let data = tdata_init().unwrap();
        for (&id, trip) in &data.xdt_data.transportation_data.trip_data {
            if trip.transportation_type != TransportationType::Wyvern {
                continue;
            }
            let path = data.get_skyway_path(trip.route_number).unwrap();
            let points = path.get_points();
            assert!(points.len() >= 2 && points.iter().all(|p| p.speed > 0), "trip {id}");
        }
        for (id, from, to) in [
            (107, 31, 15), (108, 15, 31), (109, 18, 16), (110, 16, 18),
            (111, 20, 21), (112, 21, 20), (113, 25, 5), (114, 5, 25),
        ] {
            let trip = data.get_trip_data(id).unwrap();
            assert_eq!((trip.start_location, trip.end_location), (from, to));
            let path = data.get_skyway_path(trip.route_number).unwrap();
            let points = path.get_points();
            let origin = data.get_skyway_data(from).unwrap();
            let destination = data.get_skyway_data(to).unwrap();
            assert_eq!(trip.npc_id, origin.npc_type);
            assert!(points[0].pos.distance_to(&origin.pos) < RANGE_INTERACT);
            assert!(points.last().unwrap().pos.distance_to(&destination.pos) < RANGE_INTERACT);
        }
    }

    #[test]
    fn slider_cruises_at_2000_and_waits_once_at_each_station_including_the_seam() {
        let mut path = tdata_init().unwrap().get_slider_path();
        let stops: Vec<_> = path.get_points().iter()
            .filter(|point| point.stop_ticks > 0).map(|point| point.pos).collect();
        assert_eq!(stops.len(), 18);
        let mut pos = stops[0];
        path.start();
        let mut peak = 0;
        for stop in stops.iter().chain(stops.first()) {
            for _ in 0..10_000 {
                peak = peak.max(path.get_speed());
                path.tick(&mut pos);
                if path.is_waiting() { break; }
            }
            assert_eq!(pos, *stop);
            for _ in 0..16 * SHARD_TICKS_PER_SECOND {
                assert!(path.is_waiting());
                assert_eq!(path.get_speed(), 0);
                path.tick(&mut pos);
                assert_eq!(pos, *stop);
            }
            assert!(!path.is_waiting());
            path.tick(&mut pos);
            assert_ne!(pos, *stop);
        }
        assert_eq!(peak, 2000);
    }

    #[test]
    fn permanent_ids_do_not_depend_on_table_order_other_spawns_or_summons() {
        tdata_init().unwrap();
        let mut data = TableData::load().unwrap();
        let mut map = EntityMap::default();
        let snapshot = |data: &TableData, map: &mut EntityMap, channel| {
            let mut rows = HashMap::new();
            for npc in data.make_all_npcs(map, channel) {
                let identity = (npc.ty, npc.spawn_position, npc.authored_id, npc.tight_follow);
                assert!(rows.insert(npc.id, identity).is_none(), "duplicate ID {}", npc.id);
            }
            rows
        };
        let first = snapshot(&data, &mut map, 1);
        let second = snapshot(&data, &mut map, 2);
        assert!(first.keys().all(|id| !second.contains_key(id)));
        for (&id, &(_, _, authored, _)) in &first {
            if let Some(placement) = authored {
                assert_eq!(id, placement);
            }
        }

        let group = data.npcs.iter_mut().find(|row| row.followers.len() >= 2).unwrap();
        let group_id = group.group_id.unwrap();
        let removed_slot = group.followers.remove(0).slot;
        group.followers.reverse();
        let group_address = group.spawn_id().unwrap();
        let index = data.npcs.iter().position(|row| row.placement_id.is_some() && row.npc_type > 0).unwrap();
        let removed = data.npcs.remove(index);
        let mut added = load_npcs().unwrap().remove(index);
        added.source_key = 900_000;
        added.placement_id = Some(added.source_key);
        data.npcs.push(added);
        data.npcs.reverse();

        for (channel, mut original) in [(2, second), (1, first)] {
            let copy = data.make_group_npcs(&mut map, channel, group_id);
            assert!(!copy.is_empty());
            assert!(copy.iter().all(|n| n.id as u32 >= crate::entity::npc_id::FIRST_TRANSIENT));
            let mut updated = snapshot(&data, &mut map, channel);
            assert!(original.remove(&removed.spawn_id().unwrap().network(channel, 0)).is_some());
            assert!(original.remove(&group_address.network(channel, removed_slot)).is_some());
            let new_id = SpawnId::npc(900_000).unwrap().network(channel, 0);
            assert_eq!(updated.remove(&new_id).unwrap().2, Some(900_001));
            assert_eq!(updated, original);
        }
    }

    #[test]
    fn permanent_ids_are_unique_on_every_channel() {
        let data = tdata_init().unwrap();
        let mut ids = HashSet::new();
        for channel in 1..=MAX_NUM_CHANNELS as u8 {
            for row in &data.npcs {
                let id = row.spawn_id().unwrap();
                for slot in std::iter::once(0).chain(row.followers.iter().map(|f| f.slot)) {
                    let value = id.network(channel, slot);
                    assert!(value > 0 && (value as u32) < crate::entity::npc_id::FIRST_TRANSIENT);
                    assert!(ids.insert(value), "duplicate ID {value} on channel {channel}");
                }
            }
        }
    }

    #[test]
    fn explicit_editor_path_ids_apply_to_npcs_mobs_and_group_respawns() {
        tdata_init().unwrap();
        let mut tdata=TableData::load().unwrap();
        let npc=tdata.npcs.iter().position(|n|n.placement_id.is_some()).unwrap();
        let mob=tdata.npcs.iter().position(|n|n.placement_id.is_none()&&n.group_id.is_none()).unwrap();
        let group=tdata.npcs.iter().position(|n|n.group_id.is_some()).unwrap();
        let mut route=Path::new(vec![
            PathPoint{pos:Position{x:100,y:200,z:300},speed:300,stop_ticks:2},
            PathPoint{pos:Position{x:400,y:500,z:600},speed:300,stop_ticks:0},
        ],true);
        route.start();tdata.path_data.npc_routes.insert(123456,route.clone());
        for i in [npc,mob,group]{tdata.npcs[i].path_id=Some(123456);}
        let mut entities=EntityMap::default();
        let spawned=tdata.make_all_npcs(&mut entities,2);
        for i in [npc,mob,group] {
            let dat=&tdata.npcs[i];
            let actor=spawned.iter().find(|n|n.ty==dat.npc_type&&n.spawn_position==dat.pos&&n.instance_id.map_num==dat.map_num.unwrap_or(ID_OVERWORLD)).unwrap();
            assert_eq!(actor.path.as_ref().unwrap().get_points(),route.get_points());
            assert_eq!(actor.authored_path.as_ref().unwrap().get_points(),route.get_points());
            assert!(actor.path.as_ref().unwrap().is_started());
        }
        let respawned=tdata.make_group_npcs(&mut entities,2,tdata.npcs[group].group_id.unwrap());
        let leader=respawned.last().unwrap();
        assert_eq!(leader.authored_path.as_ref().unwrap().get_points(),route.get_points());
        assert_eq!(leader.path.as_ref().unwrap().get_points(),route.get_points());
    }

    fn nano_root(nanos: Value, tunes: Value) -> Map<String, Value> {
        let root = serde_json::json!({
            "m_pNanoTable": { "m_pNanoData": nanos, "m_pNanoTuneData": tunes }
        });
        root.as_object().unwrap().clone()
    }

    fn tune(number: i32, skill: i32) -> Value {
        serde_json::json!({
            "m_iTuneNumber": number, "m_iReqFusionMatter": 100,
            "m_iReqItemID": 37, "m_iReqItemCount": 5, "m_iSkillID": skill
        })
    }

    fn nano(number: i32, tune_rows: [i32; 3]) -> Value {
        serde_json::json!({ "m_iNanoNumber": number, "m_iStyle": 0, "m_iTune": tune_rows })
    }

    #[test]
    fn nano_tune_rows_resolve_to_tune_numbers_and_skills() {
        // row 3 carries tune number 7, as in extended XDTs
        let tunes = serde_json::json!([tune(0, 0), tune(1, 1), tune(2, 13), tune(7, 122)]);
        let root = nano_root(
            serde_json::json!([nano(0, [0, 0, 0]), nano(5, [1, 2, 3]), nano(0, [0, 0, 0])]),
            tunes,
        );
        let data = load_nano_data(&root).unwrap();
        let stats = &data.nano_stats[&5];
        assert_eq!(stats.tunes, [1, 2, 7]);
        assert_eq!(stats.skills, [1, 13, 122]);
        assert_eq!(data.nano_stats.len(), 1, "empty slots must not load");
        assert_eq!(data.nano_tunings[&7].skill_id, 122);
    }

    #[test]
    fn nano_table_rejects_broken_references_and_duplicates() {
        let tunes = || serde_json::json!([tune(0, 0), tune(1, 1), tune(2, 2)]);
        let err = |root: Map<String, Value>| load_nano_data(&root).err().unwrap();

        let missing_row = nano_root(serde_json::json!([nano(5, [1, 2, 9])]), tunes());
        assert!(err(missing_row).contains("Nano 5 selects tuning row 9"));

        let empty_row = nano_root(serde_json::json!([nano(5, [0, 1, 2])]), tunes());
        assert!(err(empty_row).contains("tuning row 0"));

        let dup_nano = nano_root(
            serde_json::json!([nano(5, [1, 1, 1]), nano(5, [2, 2, 2])]),
            tunes(),
        );
        assert!(err(dup_nano).contains("Duplicate nano ID 5"));

        // the collapse the bundled table had before T02: rows 1 and 2 both claim tune 1
        let dup_tune = nano_root(
            serde_json::json!([nano(5, [1, 1, 1])]),
            serde_json::json!([tune(0, 0), tune(1, 1), tune(1, 2)]),
        );
        assert!(err(dup_tune).contains("Duplicate nano tuning number 1"));
    }

    #[test]
    fn nano_skills_must_exist() {
        let root = nano_root(
            serde_json::json!([nano(5, [1, 1, 1])]),
            serde_json::json!([tune(0, 0), tune(1, 122)]),
        );
        let nano_data = load_nano_data(&root).unwrap();
        let skill_data = SkillData {
            skills: HashMap::new(),
            defined: HashSet::new(),
        };
        let e = validate_nano_skills(&nano_data, &skill_data).unwrap_err();
        assert!(e.contains("grants skill 122 which doesn't exist"), "{e}");
    }

    #[test]
    fn skill_table_tolerates_only_identical_duplicates() {
        let skill = |number: i32, cool_time: i32| {
            serde_json::json!({
                "m_iSkillNumber": number, "m_iSkillType": 1, "m_iEffectTarget": 1,
                "m_iEffectType": 1, "m_iTargetType": 1, "m_iValueA_Type": 0,
                "m_iValueA": [0, 0, 0, 0], "m_iValueB_Type": 0, "m_iValueB": [0, 0, 0, 0],
                "m_iValueC_Type": 0, "m_iValueC": [0, 0, 0, 0], "m_iEffectRange": 0,
                "m_iEffectAngle": 0, "m_iEffectArea": 0, "m_iCoolTime": cool_time,
                "m_iTargetNumber": 1, "m_iBatteryDrainType": 1,
                "m_iBatteryDrainUse": [0, 0, 0, 0], "m_iInitialTime": 0,
                "m_iDeleverTime": 0, "m_iDelayTime": 0, "m_iDurationTime": [0, 0, 0, 0],
                "m_iDBType": 0, "m_iIcon": 0, "m_iEffect": 0, "m_iTargetEffect": 0,
                "m_iBuffEffect": 0, "m_iSound": 0, "m_iCoolType": 0
            })
        };
        let root = |rows: Value| {
            serde_json::json!({ "m_pSkillTable": { "m_pSkillData": rows } })
                .as_object()
                .unwrap()
                .clone()
        };
        let same = load_skill_data(&root(serde_json::json!([skill(13, 5), skill(13, 5)])));
        assert!(same.unwrap().skills.contains_key(&13));
        let conflict = load_skill_data(&root(serde_json::json!([skill(13, 5), skill(13, 6)])));
        assert!(conflict.err().unwrap().contains("Conflicting definitions for skill 13"));
    }

    #[test]
    fn academy_incubator_nanos_use_unstable_tunes_and_defined_skills() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tabledata/xdt.json");
        let root: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let root = root.as_object().unwrap();
        let nanos = load_nano_data(root).unwrap();
        let skills = load_skill_data(root).unwrap();
        validate_nano_skills(&nanos, &skills).unwrap();
        let unstable = &nanos.nano_stats[&39];
        for id in [67, 68] {
            assert_ne!(nanos.nano_stats[&id].tunes, unstable.tunes);
            assert_eq!(nanos.nano_stats[&id].tunes, [288, 289, 290]);
            assert_eq!(nanos.nano_stats[&id].skills, [122; 3]);
        }
    }

    /// Accepted native identities (FusionForge accepted-native-identities.json
    /// and the 20260913/20260915 Nano publications) as served by the bundled
    /// tabledata. Server-side definitions only; services and placements are
    /// covered elsewhere.
    #[test]
    fn bundled_tabledata_has_accepted_npc_and_nano_identities() {
        let tdata = tdata_init().expect("Failed to load tabledata");

        // Omniverse variants 3464-3468 and Retrobution rows remapped 3430-3450 -> 3469-3489
        for ty in 3464..=3489 {
            tdata.get_npc_stats(ty).unwrap();
        }
        assert_eq!(tdata.get_npc_stats(3470).unwrap().service_category, 28);
        assert_eq!(tdata.get_npc_name(3470).unwrap(), "Sweeper Johnny");
        // pre-existing identities keep their numbers
        assert_eq!(tdata.get_npc_name(3463).unwrap(), "Otto");
        // Later accepted NPC publications use 3490; it is no longer an unknown ID.
        let e = tdata.get_npc_stats(i32::MAX).err().unwrap();
        assert_eq!(e.get_msg(), "NPC stats for type 2147483647 don't exist");

        // Progression and optional ownership numbers are independent of mesh, tune and skill IDs.
        let unstable = tdata.get_nano_stats(39).unwrap();
        assert_eq!(unstable.tunes, [291, 292, 293]);
        assert_eq!(unstable.skills, [287; 3]);
        tdata.get_skill(287).unwrap();
        assert_eq!(tdata.get_nano_stats(63).unwrap().tunes, [210, 211, 212]); // Coop
        for id in 64..=66 {
            assert_eq!(tdata.get_nano_stats(id).unwrap().tunes, [285, 286, 287]);
        }
        tdata.get_nano_stats(41).unwrap(); // Flapjack
        assert_eq!(tdata.get_nano_stats(42).unwrap().skills, [13, 4, 22]); // Johnny Bravo
        tdata.get_nano_stats(62).unwrap(); // Van Kleiss
        for id in 1..=68 { tdata.get_nano_stats(id).unwrap(); }
        assert_eq!(tdata.get_nano_book_size(), 69);

        // tune numbers are unique, so rows past 110 no longer collapse onto tune 1
        for tune in 111..=293 {
            tdata.get_nano_tuning(tune).unwrap();
        }
        assert_eq!(tdata.get_nano_tuning(1).unwrap().skill_id, 1);
    }
}
