//! Actor type IDs, placement keys and network entity IDs occupy separate spaces.
//! Read only gameplay data here. Models, icons and other editor data stay on disk.
use super::{NPCData, NPCStats, NpcCorruption};
use crate::{
    barker::{AmbientBarker, BarkerConditions},
    defines::SIZEOF_VENDOR_TABLE_SLOT,
    enums::ItemType,
    error::FFError,
    item::{ItemStats, VendorData, VendorItem},
    tabledata_contracts::{economy::EconomyCatalog, npc_speech::NpcSpeech},
};
use serde::{de::DeserializeOwned, Deserialize};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
};

fn rows<T: DeserializeOwned>(folder: &Path, name: &str) -> Result<Vec<T>, String> {
    let path = folder.join(name);
    let file = File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    BufReader::new(file)
        .lines()
        .enumerate()
        .map(|(i, line)| {
            let line = line.map_err(|e| format!("{name}:{}: {e}", i + 1))?;
            serde_json::from_str(&line).map_err(|e| format!("{name}:{}: {e}", i + 1))
        })
        .collect()
}

#[derive(Deserialize)]
struct Row<T> {
    id: i32,
    #[serde(flatten)]
    data: T,
}

fn indexed<T: DeserializeOwned>(folder: &Path, name: &str) -> Result<HashMap<i32, T>, String> {
    let mut result = HashMap::new();
    for row in rows::<Row<T>>(folder, name)? {
        if row.id < 0 || result.insert(row.id, row.data).is_some() {
            return Err(format!("{name}: invalid or duplicate ID {}", row.id));
        }
    }
    Ok(result)
}

#[derive(Deserialize)]
struct Profiles {
    defaults: Stats,
    profiles: HashMap<String, Profile>,
}

#[derive(Deserialize)]
struct Profile {
    category: i32,
    #[serde(flatten)]
    stats: Stats,
}

#[derive(Deserialize)]
struct Service {
    profile: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Actor {
    name: Option<usize>,
    team: Option<i32>,
    barker_type: Option<usize>,
    barker_number: Option<i32>,
    #[serde(default, rename = "_ffoneBarkerSets")]
    sets: Vec<i32>,
    #[serde(default, rename = "_ffoneNpcSpeech")]
    speech: NpcSpeech,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stats {
    team: Option<i32>,
    level: Option<i16>,
    hp: Option<u32>,
    power: Option<i32>,
    protection: Option<i32>,
    style: Option<i32>,
    radius: Option<u32>,
    height: Option<u32>,
    walk_speed: Option<i32>,
    run_speed: Option<i32>,
    sight_range: Option<u32>,
    idle_range: Option<u32>,
    combat_range: Option<u32>,
    atk_range: Option<u32>,
    regen_time: Option<u64>,
    delay_time: Option<u64>,
    ai_type: Option<u8>,
    active_skill1: Option<i16>,
    active_skill1_prob: Option<i32>,
    corruption_type: Option<i16>,
    corruption_type_prob: Option<i32>,
    mega_type: Option<i16>,
    mega_type_prob: Option<i32>,
    barker_type: Option<usize>,
    barker_number: Option<i32>,
}

fn skill(skill_id: i16, prob: i32) -> Option<NpcCorruption> {
    (skill_id > 0 && prob > 0).then_some(NpcCorruption { skill_id, prob })
}

#[derive(Deserialize)]
struct Name {
    m_strName: String,
}

#[derive(Deserialize)]
struct Bark {
    m_strName: String,
    m_strComment: String,
    m_strComment1: String,
    m_strComment2: String,
    #[serde(flatten)]
    conditions: BarkerConditions,
}

fn ambient(
    actor: i32,
    primary: i32,
    sets: Vec<i32>,
    barkers: &[Bark],
) -> Result<Vec<AmbientBarker>, String> {
    let mut ambient = Vec::new();
    let mut seen = HashSet::new();
    for set in (primary != 0).then_some(primary).into_iter().chain(sets) {
        if !seen.insert(set) {
            continue;
        }
        let bark = barkers
            .get(set as usize)
            .filter(|_| (1..=i32::MAX / 4).contains(&set))
            .ok_or_else(|| format!("NPC {actor} references missing barker set {set}"))?;
        bark.conditions.validate()?;
        ambient.push(AmbientBarker {
            set,
            conditions: bark.conditions.clone(),
            lines: [
                bark.m_strName.clone(),
                bark.m_strComment.clone(),
                bark.m_strComment1.clone(),
                bark.m_strComment2.clone(),
            ],
        });
    }
    Ok(ambient)
}

pub(super) fn load_types(folder: &Path) -> Result<HashMap<i32, NPCData>, String> {
    let file =
        File::open(folder.join("profiles.json")).map_err(|e| format!("profiles.json: {e}"))?;
    let profiles: Profiles =
        serde_json::from_reader(BufReader::new(file)).map_err(|e| format!("profiles.json: {e}"))?;
    let names = rows::<Name>(folder, "text.jsonl")?;
    let barkers = rows::<Bark>(folder, "barkers.jsonl")?;
    let mut combat = indexed::<Stats>(folder, "combat.jsonl")?;
    let mut services = indexed::<Service>(folder, "services.jsonl")?;
    let mut result = HashMap::new();
    for (id, actor) in indexed::<Actor>(folder, "types.jsonl")? {
        let c = combat
            .remove(&id)
            .ok_or_else(|| format!("NPC {id} missing combat row"))?;
        let role = services
            .remove(&id)
            .ok_or_else(|| format!("NPC {id} missing service row"))?;
        let profile = profiles
            .profiles
            .get(&role.profile)
            .ok_or_else(|| format!("NPC {id} unknown profile {}", role.profile))?;
        // An explicit zero overrides an inherited nonzero value.
        macro_rules! field {
            ($row:ident.$key:ident) => {
                $row.$key
                    .or(profile.stats.$key)
                    .or(profiles.defaults.$key)
                    .unwrap_or_default()
            };
        }
        let stats = NPCStats {
            service_category: profile.category,
            team: field!(actor.team)
                .try_into()
                .map_err(|e: FFError| e.get_msg().to_string())?,
            level: field!(c.level),
            max_hp: field!(c.hp),
            power: field!(c.power),
            defense: field!(c.protection),
            style: field!(c.style)
                .try_into()
                .map_err(|e: FFError| e.get_msg().to_string())?,
            radius: field!(c.radius),
            height: field!(c.height),
            walk_speed: field!(c.walk_speed),
            run_speed: field!(c.run_speed),
            sight_range: field!(c.sight_range),
            idle_range: field!(c.idle_range),
            combat_range: field!(c.combat_range),
            attack_range: field!(c.atk_range),
            regen_time: field!(c.regen_time),
            delay_time: field!(c.delay_time),
            ai_type: field!(c.ai_type),
            bark_type: match field!(actor.barker_type) {
                0 => None,
                value => Some(value),
            },
            active_skill: skill(field!(c.active_skill1), field!(c.active_skill1_prob)),
            corruption: skill(field!(c.corruption_type), field!(c.corruption_type_prob)),
            eruption: skill(field!(c.mega_type), field!(c.mega_type_prob)),
        };
        let name_id = actor.name.unwrap_or(id as usize);
        let name = names
            .get(name_id)
            .ok_or_else(|| format!("NPC {id} missing name {name_id}"))?
            .m_strName
            .clone();
        let ambient = ambient(id, field!(actor.barker_number), actor.sets, &barkers)?;
        actor.speech.validate()?;
        result.insert(
            id,
            NPCData {
                name,
                stats,
                ambient,
                speech: actor.speech,
            },
        );
    }
    if !combat.is_empty() || !services.is_empty() || !result.contains_key(&0) {
        return Err("Actor tables have inconsistent IDs or no reserved row".into());
    }
    Ok(result)
}

#[derive(Deserialize)]
struct Group {
    iMember1: i32,
    iMember2: i32,
    iMember3: i32,
    iMember4: i32,
    iMember5: i32,
}

pub(super) fn load_groups(
    folder: &Path,
    actors: &HashMap<i32, NPCData>,
) -> Result<Vec<Vec<i32>>, String> {
    // The world editor encodes this row index in negative group IDs.
    let mut groups = Vec::new();
    for row in rows::<Group>(folder, "groups.jsonl")? {
        let mut members = Vec::new();
        for id in [
            row.iMember1,
            row.iMember2,
            row.iMember3,
            row.iMember4,
            row.iMember5,
        ] {
            if !actors.contains_key(&id) {
                return Err(format!(
                    "Group {} references unknown NPC {id}",
                    groups.len()
                ));
            }
            if id > 0 {
                members.push(id);
            }
        }
        groups.push(members);
    }
    Ok(groups)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Product {
    #[serde(rename = "type")]
    ty: ItemType,
    item: i16,
    sort: i32,
    #[serde(rename = "sellCost")]
    sell_cost: Option<i32>,
}

#[derive(Deserialize)]
struct Catalog {
    items: Vec<Product>,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Vendor {
    Direct {
        catalog: i32,
        positions: Option<Vec<usize>>,
    },
    Inherit {
        source: i32,
    },
}

pub(super) fn load_vendors(
    folder: &Path,
    actors: &HashMap<i32, NPCData>,
    items: &HashMap<(i16, ItemType), ItemStats>,
    economy: &EconomyCatalog,
) -> Result<HashMap<i32, VendorData>, String> {
    let mut stock = HashMap::new();
    for (id, catalog) in indexed::<Catalog>(folder, "catalogs.jsonl")? {
        let mut listing = VendorData::new(id);
        let mut seen = HashSet::new();
        for product in catalog.items {
            if product.item <= 0 || !items.contains_key(&(product.item, product.ty)) {
                return Err(format!(
                    "Catalog {id}: unknown product {:?}/{}",
                    product.ty, product.item
                ));
            }
            // Repeated vehicle pages keep the first sort index on the wire.
            if seen.insert((product.item, product.ty)) {
                listing.insert(VendorItem {
                    sort_number: product.sort,
                    ty: product.ty,
                    id: product.item,
                    native: None,
                });
            }
        }
        if seen.is_empty() || seen.len() > SIZEOF_VENDOR_TABLE_SLOT as usize {
            return Err(format!("Catalog {id}: invalid product count"));
        }
        stock.insert(id, listing);
    }
    let mut vendors = HashMap::new();
    let mut aliases = Vec::new();
    let mut used = HashSet::new();
    for (id, vendor) in indexed::<Vendor>(folder, "vendors.jsonl")? {
        if id == 0 || !actors.contains_key(&id) {
            return Err(format!("Vendor references unknown NPC {id}"));
        }
        match vendor {
            Vendor::Inherit { source } => aliases.push((id, source)),
            Vendor::Direct { catalog, .. } => {
                let listing = stock
                    .get(&catalog)
                    .ok_or_else(|| format!("Vendor {id}: unknown catalog {catalog}"))?;
                vendors.insert(id, listing.with_vendor_id(id));
                used.insert(catalog);
            }
        }
    }
    if used.len() != stock.len() {
        return Err("Unused vendor catalog".into());
    }
    let direct: HashSet<_> = vendors.keys().copied().collect();
    for listing in &economy.vendors {
        let mut vendor = VendorData::new(listing.id);
        for (sort, rule) in listing.items.iter().enumerate() {
            vendor.insert(VendorItem {
                sort_number: sort as i32,
                ty: rule
                    .item_type
                    .try_into()
                    .map_err(|e: FFError| e.get_msg().to_owned())?,
                id: rule.item_id,
                native: Some(rule.clone()),
            });
        }
        vendors.insert(listing.id, vendor);
    }
    // A native conditional listing overrides an inherited listing, just as
    // it overrides a direct catalog. The recipient retains its own wire ID.
    for (id, source) in aliases {
        if !direct.contains(&source) {
            return Err(format!("Vendor {id}: missing direct source {source}"));
        }
        if !vendors.contains_key(&id) {
            let listing = vendors[&source].with_vendor_id(id);
            vendors.insert(id, listing);
        }
    }
    Ok(vendors)
}
