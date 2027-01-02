use std::{
    any::Any,
    collections::HashMap,
    fmt::Display,
    ops::RangeInclusive,
    time::{Duration, Instant, SystemTime},
};

use crate::{
    chunk::{ChunkCoords, InstanceID},
    defines::*,
    entity::{Combatant, Entity, EntityID},
    enums::{
        BuffID, BuffType, CharType, CombatStyle, CombatantTeam, ItemLocation, ItemType,
        PlayerGuide, PlayerNameStatus, RewardCategory, RewardType, RideType, TaskType,
    },
    error::{codes, log, log_if_failed, FFError, FFResult, Severity},
    helpers,
    item::Item,
    mission::{MissionJournal, Task, TaskDefinition},
    nano::Nano,
    net::{
        packet::{
            PacketID::{self, *},
            *,
        },
        FFClient,
    },
    path::Path,
    skills::{BuffContainer, BuffInstance},
    state::ShardServerState,
    tabledata::tdata_get,
    util::{self, clamp, clamp_max, clamp_min, Bitfield},
    Position,
};

use uuid::Uuid;
#[path = "player/inventory_actions.rs"]
mod inventory_actions;
mod vouchers;
pub(crate) use vouchers::TravelService;
mod radar;
mod finders;
mod unstable;
pub(crate) use unstable::DamageScale;
#[cfg(test)]
#[path = "player/mission_tests.rs"]
mod mission_tests;

#[derive(Debug, Clone)]
pub struct PlayerMetadata {
    pub first_name: String,
    pub last_name: String,
    pub x_coord: i32,
    pub y_coord: i32,
    pub z_coord: i32,
    pub channel: u8,
}

#[derive(Debug, Clone, Copy)]
pub struct PlayerStyle {
    pub gender: i8,
    pub face_style: i8,
    pub hair_style: i8,
    pub hair_color: i32,
    pub skin_color: i8,
    pub eye_color: i32,
    pub height: i8,
    pub body: i8,
}
/// The palettes the client can build a character from.
///
/// These are the client's own editable palettes; anything outside them would
/// render wrong, so character creation and appearance changes are both
/// validated against them.
struct StylePalette;
impl StylePalette {
    const BODY: RangeInclusive<i8> = 0..=2;
    const EYE_COLOR: RangeInclusive<i8> = 1..=10;
    const GENDER: RangeInclusive<i8> = 1..=2;
    const HAIR_COLOR: RangeInclusive<i8> = 1..=54;
    // The same 72 additional swatches fit in both signed PCStyle bytes.
    const CUSTOM_COLOR: RangeInclusive<i8> = 55..=126;
    const HEIGHT: RangeInclusive<i8> = 0..=4;
    const SKIN_COLOR: RangeInclusive<i8> = 1..=36;
    // Retrobution's additional face IDs alternate between the two genders.
    const MALE_FACE_STYLE: &[i8] = &[1, 2, 3, 4, 5, 11, 13];
    const MALE_HAIR_STYLE: RangeInclusive<i8> = 1..=23;
    const FEMALE_FACE_STYLE: &[i8] = &[6, 7, 8, 9, 10, 12, 14];
    const FEMALE_HAIR_STYLE: RangeInclusive<i8> = 25..=45;
}

impl PlayerStyle {
    // The integer columns keep indexed colors intact. The tag also distinguishes
    // RGB black and very dark blues from the original palette indices.
    const RGB: i32 = 0x01000000;
    const HAIR_RGB: i8 = 0x10;
    const EYE_RGB: i8 = 0x20;

    pub(crate) fn to_wire(self) -> sPCStyle {
        let mut wire = sPCStyle {
            iGender: self.gender,
            iFaceStyle: self.face_style,
            iHairStyle: self.hair_style,
            iHairColor: self.hair_color as i8,
            iSkinColor: self.skin_color,
            iEyeColor: self.eye_color as i8,
            iHeight: self.height,
            iBody: self.body,
            ..Default::default()
        };
        // Use the two halves of the unused iClass word to keep the 76-byte layout.
        if self.hair_color >> 24 == 1 {
            wire.iBody |= Self::HAIR_RGB;
            wire.iHairColor = (self.hair_color >> 16) as i8;
            wire.iClass |= self.hair_color & 0xffff;
        }
        if self.eye_color >> 24 == 1 {
            wire.iBody |= Self::EYE_RGB;
            wire.iEyeColor = (self.eye_color >> 16) as i8;
            wire.iClass |= self.eye_color << 16;
        }
        wire
    }
}

impl TryFrom<sPCStyle> for PlayerStyle {
    type Error = FFError;

    fn try_from(style: sPCStyle) -> FFResult<Self> {
        let bad = |field: &str, value: i8| {
            FFError::build(
                Severity::Warning,
                format!("Invalid character style: {} = {}", field, value),
            )
        };

        let body = style.iBody & !(Self::HAIR_RGB | Self::EYE_RGB);
        let hair_rgb = style.iBody & Self::HAIR_RGB != 0;
        let eye_rgb = style.iBody & Self::EYE_RGB != 0;
        if !StylePalette::BODY.contains(&body) {
            return Err(bad("body", style.iBody));
        }
        let valid_eye = if matches!(style.iFaceStyle, 13 | 14) {
            !eye_rgb && StylePalette::EYE_COLOR.contains(&style.iEyeColor)
        } else {
            eye_rgb
                || StylePalette::EYE_COLOR.contains(&style.iEyeColor)
                || StylePalette::CUSTOM_COLOR.contains(&style.iEyeColor)
        };
        if !valid_eye {
            return Err(bad("eye color", style.iEyeColor));
        }
        if !StylePalette::GENDER.contains(&style.iGender) {
            return Err(bad("gender", style.iGender));
        }
        if !hair_rgb
            && !StylePalette::HAIR_COLOR.contains(&style.iHairColor)
            && !StylePalette::CUSTOM_COLOR.contains(&style.iHairColor)
        {
            return Err(bad("hair color", style.iHairColor));
        }
        if !StylePalette::HEIGHT.contains(&style.iHeight) {
            return Err(bad("height", style.iHeight));
        }
        if !StylePalette::SKIN_COLOR.contains(&style.iSkinColor) {
            return Err(bad("skin color", style.iSkinColor));
        }

        let (face_styles, hair_styles) = if style.iGender == GENDER_MALE as i8 {
            (StylePalette::MALE_FACE_STYLE, StylePalette::MALE_HAIR_STYLE)
        } else {
            (
                StylePalette::FEMALE_FACE_STYLE,
                StylePalette::FEMALE_HAIR_STYLE,
            )
        };
        if !face_styles.contains(&style.iFaceStyle) {
            return Err(bad("face style", style.iFaceStyle));
        }
        if !hair_styles.contains(&style.iHairStyle) {
            return Err(bad("hair style", style.iHairStyle));
        }

        let color = |byte: i8, rgb: bool, low: i32| {
            if rgb {
                Self::RGB | (i32::from(byte as u8) << 16) | (low & 0xffff)
            } else {
                i32::from(byte)
            }
        };
        Ok(Self {
            gender: style.iGender,
            face_style: style.iFaceStyle,
            hair_style: style.iHairStyle,
            hair_color: color(style.iHairColor, hair_rgb, style.iClass),
            skin_color: style.iSkinColor,
            eye_color: color(style.iEyeColor, eye_rgb, style.iClass >> 16),
            height: style.iHeight,
            body,
        })
    }
}
impl Default for PlayerStyle {
    fn default() -> Self {
        Self {
            gender: 1,
            face_style: 1,
            hair_style: 1,
            hair_color: 1,
            skin_color: 1,
            eye_color: 1,
            height: 0,
            body: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlayerFlags {
    pub name_check: PlayerNameStatus,
    pub tutorial_flag: bool,
    pub payzone_flag: bool,
    pub tip_flags: Bitfield<i64>,
    pub scamper_flags: Bitfield<i32>,
    pub skyway_flags: Bitfield<i64>,
}
impl Default for PlayerFlags {
    fn default() -> Self {
        Self {
            name_check: PlayerNameStatus::Pending,
            tutorial_flag: false,
            payzone_flag: false,
            tip_flags: Bitfield::new(SIZEOF_TIP_FLAGS),
            scamper_flags: Bitfield::new(SIZEOF_SCAMPER_FLAGS),
            skyway_flags: Bitfield::new(WYVERN_LOCATION_FLAG_SIZE as usize),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct GuideData {
    current_guide: PlayerGuide,
    total_guides: usize,
}
impl Default for GuideData {
    fn default() -> Self {
        Self {
            current_guide: PlayerGuide::Computress,
            total_guides: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SkywayRideState {
    fare: u32,
    turbo: bool,
    path: Path,
    monkey_pos: Position,
    resume_time: SystemTime,
}

#[derive(Debug, Clone)]
pub struct Nanocom {
    nano_inventory: HashMap<i16, Nano>,
    equipped_ids: [Option<i16>; SIZEOF_NANO_CARRY_SLOT as usize],
    active_slot: Option<usize>,
    unstable: Option<unstable::Phase>,
}
impl Nanocom {
    pub fn as_bank(&self) -> [sNano; SIZEOF_NANO_BANK_SLOT as usize] {
        let mut bank = [None.into_proto(); SIZEOF_NANO_BANK_SLOT as usize];
        for (id, nano) in &self.nano_inventory {
            let idx = *id as usize;
            if idx < SIZEOF_NANO_BANK_SLOT as usize {
                bank[idx] = nano.presentation_entry();
            }
        }
        bank
    }

    /// The full nano book, sized to the nano table rather than the fixed
    /// prefix that fits in the login packet. The client resizes its nano
    /// array from the book size we send it.
    pub fn as_full_book(&self, book_size: usize) -> Vec<sNano> {
        let mut book = vec![None.into_proto(); book_size];
        for (id, nano) in &self.nano_inventory {
            let idx = *id as usize;
            if idx < book_size {
                book[idx] = nano.presentation_entry();
            }
        }
        book
    }

    pub fn as_slots(&self) -> [i16; SIZEOF_NANO_CARRY_SLOT as usize] {
        let mut slots = [0; SIZEOF_NANO_CARRY_SLOT as usize];
        for (idx, nano_id) in self.equipped_ids.iter().enumerate() {
            if let Some(nano_id) = nano_id {
                slots[idx] = *nano_id;
            }
        }
        slots
    }

    pub fn as_carried(&self) -> [sNano; SIZEOF_NANO_CARRY_SLOT as usize] {
        let mut carried = [None.into_proto(); SIZEOF_NANO_CARRY_SLOT as usize];
        for (idx, nano_id) in self.equipped_ids.iter().enumerate() {
            if let Some(nano_id) = nano_id {
                carried[idx] = Some(self.nano_inventory.get(nano_id).unwrap()).into_proto();
            }
        }
        carried
    }
}
impl Default for Nanocom {
    fn default() -> Self {
        Self {
            nano_inventory: HashMap::new(),
            equipped_ids: [None; SIZEOF_NANO_CARRY_SLOT as usize],
            active_slot: None,
            unstable: None,
        }
    }
}

#[derive(Debug, Clone)]
struct PlayerInventory {
    main: [Option<Item>; SIZEOF_INVEN_SLOT as usize],
    equipped: [Option<Item>; SIZEOF_EQUIP_SLOT as usize],
    quest: [Option<(i16, usize)>; SIZEOF_QINVEN_SLOT as usize],
    /// Bank 0 is the ordinary bank; 1..=4 are the membership banks the
    /// Retrobution client exposes through its own banker NPCs.
    banks: [[Option<Item>; SIZEOF_BANK_SLOT as usize]; NUM_EXTRA_BANKS + 1],
    /// Which bank `ItemLocation::Bank` currently refers to.
    active_bank: usize,
}
impl Default for PlayerInventory {
    fn default() -> Self {
        Self {
            main: [None; SIZEOF_INVEN_SLOT as usize],
            equipped: [None; SIZEOF_EQUIP_SLOT as usize],
            quest: [None; SIZEOF_QINVEN_SLOT as usize],
            banks: [[None; SIZEOF_BANK_SLOT as usize]; NUM_EXTRA_BANKS + 1],
            active_bank: 0,
        }
    }
}
impl PlayerInventory {
    fn get_quest_item_arr(&self) -> [sItemBase; SIZEOF_QINVEN_SLOT as usize] {
        self.quest.map(|vals| {
            let mut item_raw = sItemBase::default();
            if let Some((id, count)) = vals {
                item_raw.iType = ItemType::Quest as i16;
                item_raw.iID = id;
                item_raw.iOpt = count as i32;
            }
            item_raw
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct RewardRates {
    combat: f32,
    missions: f32,
    eggs: f32,
    racing: f32,
}
impl Default for RewardRates {
    fn default() -> Self {
        Self {
            combat: 1.0,
            missions: 1.0,
            eggs: 1.0,
            racing: 1.0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RewardData {
    taros: RewardRates,
    fusion_matter: RewardRates,
}
impl RewardData {
    pub fn set_reward_rate(&mut self, reward_type: RewardType, category: RewardCategory, val: f32) {
        let reward_rates = match reward_type {
            RewardType::Taros => &mut self.taros,
            RewardType::FusionMatter => &mut self.fusion_matter,
        };
        let rate = match category {
            RewardCategory::Combat => &mut reward_rates.combat,
            RewardCategory::Missions => &mut reward_rates.missions,
            RewardCategory::Eggs => &mut reward_rates.eggs,
            RewardCategory::Racing => &mut reward_rates.racing,
            RewardCategory::All => {
                for cat in 1..5 {
                    let category: RewardCategory = cat.try_into().unwrap();
                    self.set_reward_rate(reward_type, category, val);
                }
                return;
            }
        };
        *rate = val / 100.0; // val is in percent
    }

    pub fn get_reward_rate(&self, reward_type: RewardType, category: usize) -> FFResult<f32> {
        let reward_rates = match reward_type {
            RewardType::Taros => &self.taros,
            RewardType::FusionMatter => &self.fusion_matter,
        };
        match category {
            1 => Ok(reward_rates.combat),
            2 => Ok(reward_rates.missions),
            3 => Ok(reward_rates.eggs),
            4 => Ok(reward_rates.racing),
            _ => Err(FFError::build(
                Severity::Warning,
                format!("Invalid reward rate category: {}", category),
            )),
        }
    }

    pub fn get_rates_as_array(&self, reward_type: RewardType) -> [f32; 5] {
        let reward_rates = match reward_type {
            RewardType::Taros => &self.taros,
            RewardType::FusionMatter => &self.fusion_matter,
        };
        [
            unused!(),
            reward_rates.combat,
            reward_rates.missions,
            reward_rates.eggs,
            reward_rates.racing,
        ]
    }
}

/// What kind of projectile is in the air. Rockets carry the weapon item ID so
/// the client can render the right model; grenades are all the same.
#[derive(Debug, Clone, Copy)]
pub enum ProjectileKind {
    Grenade,
    Rocket(i16),
}

/// A rocket or grenade a player has fired but which hasn't detonated yet.
/// The damage numbers are locked in at fire time so that swapping weapons
/// mid-flight can't change the payload.
#[derive(Debug, Clone, Copy)]
pub struct Projectile {
    pub kind: ProjectileKind,
    pub single_power: i32,
    pub multi_power: i32,
    pub charged: bool,
    pub start_pos: Position,
    pub end_pos: Position,
    pub expires: SystemTime,
    pub instance_id: InstanceID,
    pub effect_area: u32,
    pub target_count: usize,
    /// The authored reach, independent of the movement tolerance used to validate impacts.
    pub attack_range: u32,
    pub travel_range: u32,
}
impl From<Projectile> for sPCBullet {
    fn from(value: Projectile) -> Self {
        Self {
            eAT: unused!(),
            iID: match value.kind {
                ProjectileKind::Grenade => 1,
                ProjectileKind::Rocket(item_id) => item_id as i32,
            },
            bCharged: value.charged as i32,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PreWarpData {
    pub instance_id: InstanceID,
    pub position: Position,
}

/// A registration is valid only for the current visit to this exact instance.
/// Kept separately from the lair-return/respawn entrance and never persisted.
#[derive(Debug, Clone, Copy)]
pub struct RecallPoint {
    pub npc_id: i32,
    pub instance_id: InstanceID,
    pub position: Position,
}

/// The Stim Pak condition flag that corresponds to a nano carry slot.
/// There is one per slot, so the client can show which nano is boosted.
fn stim_pak_buff_for_slot(slot: usize) -> Option<BuffID> {
    match slot {
        0 => Some(BuffID::StimPakSlot1),
        1 => Some(BuffID::StimPakSlot2),
        2 => Some(BuffID::StimPakSlot3),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct BuddyListEntry {
    pub pc_uid: i64,
    pub first_name: String,
    pub last_name: String,
    pub style: PlayerStyle,
    pub name_check: PlayerNameStatus,
    pub free_chat: bool,
    pub blocked: bool,
}
impl BuddyListEntry {
    pub fn new(player: &Player) -> Self {
        Self {
            pc_uid: player.uid,
            first_name: player.first_name.clone(),
            last_name: player.last_name.clone(),
            style: player.style.unwrap(),
            name_check: player.flags.name_check,
            free_chat: true,
            blocked: false,
        }
    }
}
impl From<BuddyListEntry> for sBuddyBaseInfo {
    fn from(value: BuddyListEntry) -> Self {
        Self {
            iID: unused!(),      // updated later
            iPCState: unused!(), // updated later
            iPCUID: value.pc_uid,
            bBlocked: value.blocked as i8,
            bFreeChat: value.free_chat as i8,
            szFirstName: util::encode_utf16(&value.first_name).unwrap(),
            szLastName: util::encode_utf16(&value.last_name).unwrap(),
            iGender: value.style.gender,
            iNameCheckFlag: value.name_check as i8,
        }
    }
}

#[derive(Debug, Clone)]
struct BuddyList {
    slots: [Option<Box<BuddyListEntry>>; SIZEOF_BUDDYLIST_SLOT as usize],
}
impl Default for BuddyList {
    fn default() -> Self {
        Self {
            slots: std::array::from_fn(|_| None),
        }
    }
}
impl BuddyList {
    fn get_buddy_slot_number(&self, pc_uid: i64) -> Option<usize> {
        self.slots
            .iter()
            .position(|entry| entry.as_ref().is_some_and(|entry| entry.pc_uid == pc_uid))
    }

    fn is_buddies_with(&self, pc_uid: i64) -> bool {
        self.get_buddy_slot_number(pc_uid).is_some()
    }

    fn insert_buddy(&mut self, buddy: BuddyListEntry) -> FFResult<usize> {
        if self.is_buddies_with(buddy.pc_uid) {
            return Err(FFError::build(
                Severity::Warning,
                format!("Player {} is already on the buddy list", buddy.pc_uid),
            ));
        }

        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if slot.is_none() {
                *slot = Some(Box::new(buddy));
                return Ok(idx);
            }
        }

        Err(FFError::build(
            Severity::Warning,
            "No free buddy slots".to_string(),
        ))
    }

    fn erase_buddy(&mut self, pc_uid: i64) -> FFResult<usize> {
        let idx = self.get_buddy_slot_number(pc_uid).ok_or(FFError::build(
            Severity::Warning,
            format!("Player {} is not on the buddy list", pc_uid),
        ))?;
        self.slots[idx] = None;
        Ok(idx)
    }

    fn block_buddy(&mut self, pc_uid: i64) -> FFResult<usize> {
        let idx = self.get_buddy_slot_number(pc_uid).ok_or(FFError::build(
            Severity::Warning,
            format!("Player {} is not on the buddy list", pc_uid),
        ))?;
        self.slots[idx].as_mut().unwrap().blocked = true;
        Ok(idx)
    }

    /// Adds an entry straight to the list in the blocked state. Used for
    /// blocking someone who was never a buddy, and when loading blocks from
    /// the DB (blocked players occupy buddy list slots on the client).
    fn insert_blocked(&mut self, mut entry: BuddyListEntry) -> FFResult<usize> {
        if let Some(idx) = self.get_buddy_slot_number(entry.pc_uid) {
            self.slots[idx].as_mut().unwrap().blocked = true;
            return Ok(idx);
        }
        entry.blocked = true;
        self.insert_buddy(entry)
    }

    fn get_entry(&self, slot_num: usize) -> Option<&BuddyListEntry> {
        self.slots.get(slot_num)?.as_deref()
    }

    fn is_blocked(&self, pc_uid: i64) -> bool {
        self.get_buddy_slot_number(pc_uid)
            .and_then(|idx| self.slots[idx].as_ref())
            .is_some_and(|entry| entry.blocked)
    }

    fn get_num_buddies(&self) -> usize {
        self.slots.iter().filter(|entry| entry.is_some()).count()
    }

    fn get_all_entries(&self) -> Vec<BuddyListEntry> {
        self.slots
            .iter()
            .filter_map(|entry| entry.as_ref().map(|entry| entry.as_ref().clone()))
            .collect()
    }
}

// Neither a shortcut ticket nor the outgoing arrival notifications survive logout.
// Saving in the lab returns to the pre-warp position. Saving in the Past
// already includes the committed rewards.
#[derive(Debug, Clone)]
pub(crate) enum TimeTravel {
    Shortcut(InstanceID),
    Arrival(Vec<Packet>),
}

#[derive(Debug, Clone, Default)]
pub struct Player {
    pub recent_barks:HashMap<(i32,i32),Instant>,
    pub ambient_attempts:HashMap<i32,Instant>,
    pub ambient_lines:HashMap<i32,Instant>,
    pub native_speech_until:HashMap<(i32,i32),Instant>,
    id: Option<i32>,
    slot_num: usize,
    uid: i64,
    pub first_name: String,
    pub last_name: String,
    client: Option<FFClient>,
    pub perms: i16,
    pub(crate) pose: PlayerPose,
    pub(crate) player_only: bool,
    pub user_view:bool,
    pub native_stage:crate::mission_stage::PlayerStage,
    pub npc_visibility:HashMap<i32,bool>,
    pub show_gm_marker: bool,
    pub invisible: bool,
    pub invulnerable: bool,
    pub in_menu: bool,
    pub in_combat: bool,
    pub last_attacked_by: Option<EntityID>,
    pub target: Option<EntityID>,
    pub freechat_muted: bool,
    pub reward_data: RewardData,
    position: Position,
    rotation: i32,
    buffs: BuffContainer,
    radar: radar::Radar,
    finders: finders::Finders,
    pub instance_id: InstanceID,
    pub style: Option<PlayerStyle>,
    pub flags: PlayerFlags,
    level: i16,
    hp: i32,
    guide_data: GuideData,
    pub nano_data: Nanocom,
    pub mission_journal: MissionJournal,
    inventory: PlayerInventory,
    taros: u32,
    fusion_matter: u32,
    nano_potions: u32,
    weapon_boosts: u32,
    owned_projectiles: HashMap<i8, Projectile>,
    item_skill_ready_at: HashMap<i16, Instant>,
    pub last_weapon_attack: Option<SystemTime>,
    pub(crate) melee_hits: u8,
    next_projectile_id: i8,
    pub buddy_list_synced: bool,
    buddy_list: BuddyList,
    pub buddy_offered_to: Option<i64>,
    pub buddy_warp_available_at: Option<u32>,
    last_heal_time: Option<SystemTime>,
    pub last_warp_away_time: Option<SystemTime>,
    /// Last time this player asked for the set of NPC types around them.
    /// Used to rate-limit a request the Retrobution client can spam.
    pub last_npc_type_sync: Option<Instant>,
    pub barber_session: Option<crate::barber::BarberSession>,
    pub skyway_ride: Option<SkywayRideState>,
    pub(crate) travel_vouchers: vouchers::TravelVouchers,
    pub(crate) achievements: crate::server::shard::editor::achievements::Progress,
    pub trade_id: Option<Uuid>,
    pub trade_offered_to: Option<i32>,
    pub group_id: Option<Uuid>,
    pub group_offered_to: Option<i32>,
    pub vehicle_speed: Option<i32>,
    pub(crate) vehicle_ready_at: Option<Instant>,
    pub(crate) vehicle_moved_at: Option<Instant>,
    pub(crate) time_travel: Option<TimeTravel>,
    pre_warp_data: PreWarpData,
    recall_point: Option<RecallPoint>,
}
impl Player {
    pub fn new(uid: i64, slot_num: usize) -> Self {
        let start_level = 1;
        let stats = tdata_get().get_player_stats(start_level).unwrap();
        Self {
            uid,
            slot_num,
            level: start_level,
            hp: stats.max_hp as i32,
            perms: CN_ACCOUNT_LEVEL__USER as i16,
            ..Default::default()
        }
    }

    // Store only the per-character restriction. Privileges always come from
    // the current account, so revoking administrator access affects every slot.
    pub(crate) fn set_character_permissions(&mut self, account_level: i16, player_only: bool) {
        self.player_only = player_only;
        self.perms = if player_only {
            CN_ACCOUNT_LEVEL__USER as i16
        } else {
            account_level
        };
    }

    pub(crate) fn matches_exchange(&self, before: &Player) -> bool {
        self.uid == before.uid && self.id == before.id && self.trade_id == before.trade_id
            && self.taros == before.taros && self.inventory.main == before.inventory.main
            && self.flags.payzone_flag == before.flags.payzone_flag
    }

    pub(crate) fn apply_exchange(&mut self, after: &Player) {
        self.inventory.main = after.inventory.main;
        self.taros = after.taros;
        self.trade_id = after.trade_id;
    }

    pub fn get_uid(&self) -> i64 {
        self.uid
    }

    pub fn get_slot_num(&self) -> usize {
        self.slot_num
    }

    pub fn get_player_id(&self) -> i32 {
        self.id.expect("Player should always have an ID")
    }

    pub fn get_player_uid(&self) -> i64 {
        self.uid
    }

    pub fn set_player_id(&mut self, pc_id: i32) {
        self.id = Some(pc_id);
    }

    pub fn set_client(&mut self, client: FFClient) {
        self.client = Some(client);
    }

    pub fn get_style(&self) -> sPCStyle {
        let style = self.style.unwrap_or_default();
        sPCStyle {
            iPC_UID: self.uid,
            iNameCheck: self.flags.name_check as i8,
            szFirstName: util::encode_utf16(&self.first_name).unwrap(),
            szLastName: util::encode_utf16(&self.last_name).unwrap(),
            ..style.to_wire()
        }
    }

    pub fn get_style_2(&self) -> sPCStyle2 {
        sPCStyle2 {
            iAppearanceFlag: if self.style.is_some() { 1 } else { 0 },
            iTutorialFlag: if self.flags.tutorial_flag { 1 } else { 0 },
            iPayzoneFlag: if self.flags.payzone_flag { 1 } else { 0 },
        }
    }

    pub fn get_mapnum(&self) -> u32 {
        self.instance_id.map_num
    }

    pub fn get_instance_id(&self) -> InstanceID {
        self.instance_id
    }

    pub fn set_instance_id(&mut self, instance_id: InstanceID) {
        if self.instance_id != instance_id {
            if self.in_time_lab_shortcut() {
                self.time_travel = None;
            }
            self.clear_recall_point();
            self.clear_projectiles();
            self.clear_radar_target();
            self.clear_finders_site();
        }
        self.instance_id = instance_id;
    }

    pub fn change_nano(&mut self, slot: usize, nano_id: Option<i16>) -> FFResult<()> {
        if !(0..SIZEOF_NANO_CARRY_SLOT as usize).contains(&slot) {
            return Err(FFError::build(
                Severity::Warning,
                format!("Invalid nano slot: {}", slot),
            ));
        }
        // Remove the previous passive before replacing or emptying its slot.
        if self.nano_data.active_slot == Some(slot) {
            self.deactivate_nano();
        }
        self.nano_data.equipped_ids[slot] = nano_id;
        Ok(())
    }

    /// Validate the complete locally saved preset before spending a Nano Summoner.
    /// The station and its individual slot operations are never unlocked by this item.
    pub(crate) fn use_nano_summoner(
        &mut self,
        inventory_slot: usize,
        nanos: [i32; SIZEOF_NANO_CARRY_SLOT as usize],
    ) -> FFResult<Option<Item>> {
        let invalid = || FFError::build(Severity::Warning, "Invalid Nano preset".into());
        if self.is_dead() || self.nano_data.as_slots().map(i32::from) == nanos {
            return Err(invalid());
        }
        let mut equipped = [None; SIZEOF_NANO_CARRY_SLOT as usize];
        for (index, id) in nanos.into_iter().enumerate() {
            if id == 0 {
                continue;
            }
            let id = i16::try_from(id).map_err(|_| invalid())?;
            if id < 0
                || equipped.contains(&Some(id))
                || self.get_nano(id).and_then(Nano::get_skill).is_none()
            {
                return Err(invalid());
            }
            equipped[index] = Some(id);
        }

        let remaining = self.consume_general_item(inventory_slot, ID_NANO_SUMMONER)?;
        // Remove the previous Nano's passive effect while its original slot is still intact.
        if self
            .get_active_nano_slot()
            .is_some_and(|i| self.nano_data.equipped_ids[i] != equipped[i])
        {
            self.deactivate_nano();
        }
        self.nano_data.equipped_ids = equipped;
        Ok(remaining)
    }

    fn consume_general_item(&mut self, inventory_slot: usize, item_id: i16) -> FFResult<Option<Item>> {
        let slot = self.get_item_mut(ItemLocation::Inven, inventory_slot)?;
        // The wire reply only admits a plain stack without an expiry or appearance.
        let mut expected = Item::new(ItemType::General, item_id);
        expected.quantity = slot.map_or(0, |item| item.quantity);
        if *slot != Some(expected)
            || !(1..=expected.get_stats()?.max_stack_size).contains(&expected.quantity)
        {
            return Err(FFError::build(Severity::Warning, "Invalid general item stack".into()));
        }
        Item::split_items(slot, 1);
        Ok(*slot)
    }

    pub(crate) fn convert_nano(
        &mut self,
        inventory_slot: usize,
        nano_id: i32,
        style: CombatStyle,
    ) -> FFResult<Option<Item>> {
        let invalid = || FFError::build(Severity::Warning, "Invalid Nano conversion".into());
        let nano = self.get_active_nano().ok_or_else(invalid)?;
        if self.is_dead() || i32::from(nano.get_id()) != nano_id || nano.style()? == style {
            return Err(invalid());
        }
        let remaining = self.consume_general_item(inventory_slot, ID_NANO_CONVERTER)?;
        // Keep the summoned instance, including its tune, passive and cooldown.
        self.get_active_nano_mut().unwrap().style_override = Some(style);
        Ok(remaining)
    }

    pub fn set_nano(&mut self, nano: Nano) {
        self.nano_data.nano_inventory.insert(nano.get_id(), nano);
    }

    /// The nano ID equipped in a carry slot, if any.
    pub fn get_equipped_nano_id(&self, slot: usize) -> Option<i16> {
        *self.nano_data.equipped_ids.get(slot)?
    }

    pub fn get_active_nano_slot(&self) -> Option<usize> {
        self.nano_data.active_slot
    }

    fn set_active_nano_slot(&mut self, slot: Option<usize>) -> FFResult<()> {
        if let Some(slot) = slot {
            if !(0..SIZEOF_NANO_CARRY_SLOT as usize).contains(&slot) {
                return Err(FFError::build(
                    Severity::Warning,
                    format!("Invalid nano slot: {}", slot),
                ));
            }
        }
        self.nano_data.active_slot = slot;
        Ok(())
    }

    pub fn deactivate_nano(&mut self) {
        self.remove_nano_passive();
        self.nano_data.active_slot = None;
    }

    fn remove_nano_passive(&mut self) {
        if let Some(buff) = self.active_nano_skill().filter(|s| s.passive).and_then(|s| s.get_buff_id()) {
            self.remove_buff(buff, Some(BuffType::Nano));
        }
    }

    pub fn item_skill_is_ready(&self, id: i16) -> bool {
        self.item_skill_ready_at.get(&id).is_none_or(|ready| Instant::now() >= *ready)
    }
    pub fn start_item_skill_cooldown(&mut self, id: i16, duration: Duration) {
        if let Some(ready) = Instant::now().checked_add(duration) { self.item_skill_ready_at.insert(id, ready); }
    }

    pub fn sync_group_auras(&mut self, desired: &[(BuffID, BuffInstance, EntityID)]) {
        self.buffs.sync_group_auras(desired);
    }

    /// The Stim Pak condition belongs to the active Nano's slot.
    pub fn get_nano_boost(&self) -> bool {
        let Some(slot) = self.nano_data.active_slot else {
            return false;
        };
        let Some(buff_id) = stim_pak_buff_for_slot(slot) else {
            return false;
        };
        self.has_buff(buff_id, None)
    }

    /// Index into a skill's per-level value arrays for this player's nano.
    /// A boosted nano uses the top tier.
    /// Reward Nano bonuses follow the accepted local OpenFusion contract:
    /// 20% normally, 23% while the active Nano is boosted; eggs are excluded.
    pub fn effective_reward_data(&self) -> RewardData {
        let mut data = self.reward_data;
        let multiplier = if self.get_nano_boost() { 1.23 } else { 1.20 };
        for (id, rates) in [
            (BuffID::RewardCash, &mut data.taros),
            (BuffID::RewardBlob, &mut data.fusion_matter),
        ] {
            if self.has_buff(id, None) {
                rates.combat *= multiplier;
                rates.missions *= multiplier;
                rates.racing *= multiplier;
            }
        }
        data
    }

    /// Revive at the current location. Self Phoenix consumes only the active
    /// Nano; group resurrection preserves carried Nano stamina.
    pub fn do_phoenix_revive(&mut self, from_group: bool) -> FFResult<()> {
        let source = if from_group { BuffType::GroupNano } else { BuffType::Nano };
        if !self.is_dead() || !self.has_buff(BuffID::Phoenix, Some(source)) {
            return Err(FFError::build(Severity::Warning, "Phoenix revive is not authorized".to_string()));
        }
        if !from_group {
            let nano = self.get_active_nano_mut().ok_or_else(|| FFError::build(
                Severity::Warning, "Phoenix requires an active Nano".to_string()))?;
            nano.set_stamina(0);
        }
        self.remove_buff(BuffID::Phoenix, Some(source));
        self.hp = self.get_max_hp() / 2;
        self.reset();
        Ok(())
    }

    pub fn get_nano_skill_level(&self) -> usize {
        if self.get_nano_boost() {
            SKILL_LEVEL_MAX
        } else {
            0
        }
    }

    pub fn activate_nano(&mut self, slot: usize) -> FFResult<bool> {
        let nano = self.get_equipped_nano_id(slot)
            .and_then(|id| self.get_nano(id))
            .ok_or_else(|| FFError::build(Severity::Warning, format!("No equipped Nano in slot {slot}")))?;
        if nano.get_stamina() <= NANO_STAMINA_MAX / 5 {
            return Err(FFError::build(Severity::Warning, "Nano is too tired to summon".into()));
        }
        self.deactivate_nano();
        self.set_active_nano_slot(Some(slot))?;
        self.roll_unstable(Instant::now());
        Ok(self.apply_nano_passive())
    }

    fn apply_nano_passive(&mut self) -> bool {
        let Some(skill) = self.active_nano_skill().filter(|skill| skill.passive) else { return false };
        let Some(buff_id) = skill.get_buff_id() else { return false };
        let buff = skill.make_buff_instance(BuffType::Nano, self.get_nano_skill_level()).unwrap();
        self.apply_buff(buff_id, buff, Some(self.get_id()));
        true
    }

    pub fn get_active_nano(&self) -> Option<&Nano> {
        match self.nano_data.active_slot {
            Some(active_slot) => {
                let nano_id =
                    self.nano_data.equipped_ids[active_slot].expect("Empty nano equipped");
                let nano = self.nano_data.nano_inventory.get(&nano_id);
                Some(nano.expect("Locked nano equipped"))
            }
            None => None,
        }
    }

    pub fn get_active_nano_mut(&mut self) -> Option<&mut Nano> {
        match self.nano_data.active_slot {
            Some(active_slot) => {
                let nano_id =
                    self.nano_data.equipped_ids[active_slot].expect("Empty nano equipped");
                let nano = self.nano_data.nano_inventory.get_mut(&nano_id);
                Some(nano.expect("Locked nano equipped"))
            }
            None => None,
        }
    }

    pub fn unlock_nano(&mut self, nano_id: i16) -> FFResult<&mut Nano> {
        tdata_get().get_nano_stats(nano_id)?;
        if nano_id <= 0 {
            return Err(FFError::build(
                Severity::Warning,
                "Invalid Nano ID".to_string(),
            ));
        }
        if self.nano_data.nano_inventory.contains_key(&nano_id) {
            return Err(FFError::build(
                Severity::Warning,
                format!("Nano {} is already unlocked", nano_id),
            ));
        }

        self.nano_data
            .nano_inventory
            .insert(nano_id, Nano::new(nano_id));
        Ok(self.get_nano_mut(nano_id).unwrap())
    }

    pub fn get_nano(&self, nano_id: i16) -> Option<&Nano> {
        self.nano_data.nano_inventory.get(&nano_id)
    }

    pub fn get_nano_mut(&mut self, nano_id: i16) -> Option<&mut Nano> {
        self.nano_data.nano_inventory.get_mut(&nano_id)
    }

    pub fn tune_nano(&mut self, nano_id: i16, skill_selection: Option<i16>) -> FFResult<()> {
        let nano = self.get_nano_mut(nano_id).ok_or(FFError::build(
            Severity::Warning,
            format!("Nano {} is locked", nano_id),
        ))?;

        let stats = tdata_get().get_nano_stats(nano_id).unwrap();

        if let Some(skill_id) = skill_selection {
            if !stats.skills.contains(&skill_id) {
                return Err(FFError::build(
                    Severity::Warning,
                    format!("Invalid skill id {} for nano {}", skill_id, nano.get_id()),
                ));
            }
        }

        nano.tune(skill_selection);
        Ok(())
    }

    pub fn get_nano_iter(&self) -> impl Iterator<Item = &Nano> {
        self.nano_data.nano_inventory.values()
    }

    pub fn get_load_data(&self) -> sPCLoadData2CL {
        sPCLoadData2CL {
            iUserLevel: self.perms, // effective character permissions
            PCStyle: self.get_style(),
            PCStyle2: self.get_style_2(),
            iLevel: self.level,
            iMentor: self.guide_data.current_guide as i16,
            iMentorCount: self.get_guide_count(),
            iHP: self.hp,
            iBatteryW: self.weapon_boosts as i32,
            iBatteryN: self.nano_potions as i32,
            iCandy: self.taros as i32,
            iFusionMatter: self.fusion_matter as i32,
            iSpecialState: self.get_special_state_bit_flag(),
            iMapNum: self.get_mapnum() as i32,
            iX: self.position.x,
            iY: self.position.y,
            iZ: self.position.z,
            iAngle: self.rotation,
            aEquip: self.inventory.equipped.map(Option::<Item>::into_proto),
            aInven: self.inventory.main.map(Option::<Item>::into_proto),
            aQInven: self.inventory.get_quest_item_arr(),
            aNanoBank: self.nano_data.as_bank(),
            aNanoSlots: self.nano_data.as_slots(),
            iActiveNanoSlotNum: match self.nano_data.active_slot {
                Some(active_slot) => active_slot as i16,
                None => -1,
            },
            iConditionBitFlag: self.get_condition_bit_flag(),
            eCSTB___Add: placeholder!(0),
            TimeBuff: sTimeBuff {
                iTimeLimit: placeholder!(0),
                iTimeDuration: placeholder!(0),
                iTimeRepeat: placeholder!(0),
                iValue: placeholder!(0),
                iConfirmNum: placeholder!(0),
            },
            aQuestFlag: self
                .mission_journal
                .completed_mission_flags
                .to_array()
                .unwrap(),
            aRepeatQuestFlag: unused!(),
            aRunningQuest: self.mission_journal.get_running_quests(),
            iCurrentMissionID: self.mission_journal.get_active_mission_id().unwrap_or(0),
            iWarpLocationFlag: self.flags.scamper_flags.get_chunk(0).unwrap(),
            aWyvernLocationFlag: self.flags.skyway_flags.to_array().unwrap(),
            iBuddyWarpTime: self
                .buddy_warp_available_at
                .map_or(0, |available_at| available_at as i32),
            iFatigue: unused!(),
            iFatigue_Level: unused!(),
            iFatigueRate: unused!(),
            iFirstUseFlag1: self.flags.tip_flags.get_chunk(0).unwrap(),
            iFirstUseFlag2: self.flags.tip_flags.get_chunk(1).unwrap(),
            aiPCSkill: [unused!(); 33],
        }
    }

    pub fn get_regen_data(&self) -> (sPCRegenData, sPCRegenDataForOtherPC) {
        let regen_data = sPCRegenData {
            iHP: self.hp,
            iMapNum: self.instance_id.map_num as i32,
            iX: self.position.x,
            iY: self.position.y,
            iZ: self.position.z,
            iActiveNanoSlotNum: match self.get_active_nano_slot() {
                Some(slot) => slot as i16,
                None => -1,
            },
            Nanos: self.nano_data.as_carried(),
        };
        let regen_data_other = sPCRegenDataForOtherPC {
            iPC_ID: self.id.unwrap(),
            iHP: self.hp,
            iX: self.position.x,
            iY: self.position.y,
            iZ: self.position.z,
            iAngle: 0,
            iConditionBitFlag: self.get_condition_bit_flag(),
            iPCState: self.get_state_bit_flag(),
            iSpecialState: self.get_special_state_bit_flag(),
            Nano: self.get_active_nano().into_proto(),
        };
        (regen_data, regen_data_other)
    }

    // Keep the departure point for persistence until landing. Peers joining
    // mid-flight need the current Skyway waypoint in their first snapshot.
    fn visible_position(&self) -> Position {
        self.skyway_ride.as_ref().map_or(self.position, |ride| ride.monkey_pos)
    }

    pub fn get_group_member_info(&self) -> sPCGroupMemberInfo {
        let pos = self.visible_position();
        sPCGroupMemberInfo {
            iPC_ID: self.get_player_id(),
            iPCUID: self.uid as u64,
            iNameCheck: self.flags.name_check as i8,
            szFirstName: util::encode_utf16(&self.first_name).unwrap(),
            szLastName: util::encode_utf16(&self.last_name).unwrap(),
            iSpecialState: self.get_special_state_bit_flag(),
            iLv: self.level,
            iHP: self.hp,
            iMaxHP: self.get_max_hp(),
            iMapType: unused!(),
            iMapNum: self.instance_id.map_num as i32,
            iX: pos.x,
            iY: pos.y,
            iZ: pos.z,
            bNano: match self.nano_data.active_slot {
                Some(_) => 1,
                None => 0,
            },
            Nano: self.get_active_nano().into_proto(),
        }
    }

    pub(crate) fn dismount_vehicle(&mut self) -> bool {
        if self.vehicle_speed.take().is_none() {
            return false;
        }
        self.vehicle_moved_at = None;
        self.vehicle_ready_at = Some(Instant::now() + Duration::from_secs(5));
        true
    }

    pub fn get_state_bit_flag(&self) -> i8 {
        let mut flags = 0;
        if self.vehicle_speed.is_some() {
            flags |= FLAG_PC_STATE_VEHICLE;
        }
        flags
    }

    pub fn get_special_state_bit_flag(&self) -> i8 {
        let mut flags = 0;
        if self.show_gm_marker {
            flags |= CN_SPECIAL_STATE_FLAG__PRINT_GM;
        }
        if self.invulnerable {
            flags |= CN_SPECIAL_STATE_FLAG__INVULNERABLE;
        }
        if self.invisible {
            flags |= CN_SPECIAL_STATE_FLAG__INVISIBLE;
        }
        if self.in_menu {
            flags |= CN_SPECIAL_STATE_FLAG__FULL_UI;
        }
        if self.in_combat {
            flags |= CN_SPECIAL_STATE_FLAG__COMBAT;
        }
        if self.freechat_muted {
            flags |= CN_SPECIAL_STATE_FLAG__MUTE_FREECHAT;
        }
        flags as i8
    }

    pub fn get_appearance_data(&self) -> sPCAppearanceData {
        let pos = self.visible_position();
        sPCAppearanceData {
            iID: self.id.unwrap_or_default(),
            PCStyle: self.get_style(),
            iConditionBitFlag: self.get_condition_bit_flag(),
            iPCState: self.get_state_bit_flag(),
            iSpecialState: self.get_special_state_bit_flag(),
            iLv: self.level,
            iHP: self.hp,
            iMapNum: self.get_mapnum() as i32,
            iX: pos.x,
            iY: pos.y,
            iZ: pos.z,
            iAngle: self.rotation,
            ItemEquip: self.inventory.equipped.map(Option::<Item>::into_proto),
            Nano: self.visible_nano(),
            eRT: if self.skyway_ride.is_some() { RideType::Wyvern } else { RideType::None } as i32,
        }
    }

    pub fn get_item(&self, location: ItemLocation, slot_num: usize) -> FFResult<&Option<Item>> {
        let err = Err(FFError::build(
            Severity::Warning,
            format!("Bad slot number: {slot_num} (location {:?})", location),
        ));
        match location {
            ItemLocation::Equip => {
                if slot_num < SIZEOF_EQUIP_SLOT as usize {
                    Ok(&self.inventory.equipped[slot_num])
                } else {
                    err
                }
            }
            ItemLocation::Inven => {
                if slot_num < SIZEOF_INVEN_SLOT as usize {
                    Ok(&self.inventory.main[slot_num])
                } else {
                    err
                }
            }
            ItemLocation::QInven => unimplemented!("Quest items not accessible by slot number"),
            ItemLocation::Bank => {
                if slot_num < SIZEOF_BANK_SLOT as usize {
                    Ok(&self.inventory.banks[self.inventory.active_bank][slot_num])
                } else {
                    err
                }
            }
        }
    }

    pub fn get_item_mut(
        &mut self,
        location: ItemLocation,
        slot_num: usize,
    ) -> FFResult<&mut Option<Item>> {
        let err_oob = Err(FFError::build(
            Severity::Warning,
            format!("Bad slot number: {slot_num} (location {:?})", location),
        ));
        let err_trading = Err(FFError::build(
            Severity::Warning,
            format!(
                "Can't mutate inventory. Player {} trading",
                self.id.unwrap_or_default()
            ),
        ));

        let res = match location {
            ItemLocation::Equip => {
                if slot_num < SIZEOF_EQUIP_SLOT as usize {
                    Ok(&mut self.inventory.equipped[slot_num])
                } else {
                    err_oob
                }
            }
            ItemLocation::Inven => {
                if slot_num < SIZEOF_INVEN_SLOT as usize {
                    Ok(&mut self.inventory.main[slot_num])
                } else {
                    err_oob
                }
            }
            ItemLocation::QInven => unimplemented!("Quest items not accessible by slot number"),
            ItemLocation::Bank => {
                if slot_num < SIZEOF_BANK_SLOT as usize {
                    let active_bank = self.inventory.active_bank;
                    Ok(&mut self.inventory.banks[active_bank][slot_num])
                } else {
                    err_oob
                }
            }
        };

        if res.as_ref().is_ok_and(|v| v.is_some()) && self.trade_id.is_some() {
            return err_trading;
        }

        res
    }

    pub fn set_item(
        &mut self,
        location: ItemLocation,
        slot_num: usize,
        item: Option<Item>,
    ) -> FFResult<Option<Item>> {
        let slot_from = self.get_item_mut(location, slot_num)?;
        let old_item = slot_from.take();
        *slot_from = item;
        Ok(old_item)
    }

    pub fn get_quest_item_count(&self, item_id: i16) -> usize {
        self.inventory
            .quest
            .iter()
            .flatten()
            .find(|(qitem_id, _)| *qitem_id == item_id)
            .map(|(_, count)| *count)
            .unwrap_or(0)
    }

    pub fn set_quest_item_count(&mut self, item_id: i16, count: usize) -> FFResult<usize> {
        let new_qitem = if count == 0 {
            None
        } else {
            Some((item_id, count))
        };
        // OpenFusion Missions::findQSlot searches an existing stack before
        // considering any empty slot. A hole earlier in the journal inventory
        // must not create duplicate stacks or leave a consumed stack alive.
        if let Some(idx) = self.inventory.quest.iter().position(|slot| slot.as_ref().is_some_and(|(id, _)| *id == item_id)) {
            self.inventory.quest[idx] = new_qitem;
            return Ok(idx);
        }
        if let Some(idx) = self.inventory.quest.iter().position(Option::is_none) {
            self.inventory.quest[idx] = new_qitem;
            return Ok(idx);
        }
        Err(FFError::build(
            Severity::Warning,
            format!(
                "No free quest item slots for player {}",
                self.get_player_id()
            ),
        ))
    }

    pub fn get_free_slots(&self, location: ItemLocation) -> usize {
        match location {
            ItemLocation::Equip => self
                .inventory
                .equipped
                .iter()
                .filter(|slot| slot.is_none())
                .count(),
            ItemLocation::Inven => self
                .inventory
                .main
                .iter()
                .filter(|slot| slot.is_none())
                .count(),
            ItemLocation::QInven => self
                .inventory
                .quest
                .iter()
                .filter(|slot| slot.is_none())
                .count(),
            ItemLocation::Bank => self.inventory.banks[self.inventory.active_bank]
                .iter()
                .filter(|slot| slot.is_none())
                .count(),
        }
    }

    pub fn find_free_slot(&self, location: ItemLocation) -> FFResult<usize> {
        let inven = match location {
            ItemLocation::Equip => self.inventory.equipped.as_slice(),
            ItemLocation::Inven => self.inventory.main.as_slice(),
            ItemLocation::QInven => unimplemented!("Quest item inventory not searchable"),
            ItemLocation::Bank => self.inventory.banks[self.inventory.active_bank].as_slice(),
        };

        for (slot_num, slot) in inven.iter().enumerate() {
            if slot.is_none() {
                return Ok(slot_num);
            }
        }
        Err(FFError::build(
            Severity::Warning,
            format!(
                "Player {} has no free slots in {:?}",
                self.get_player_id(),
                location
            ),
        ))
    }

    pub fn find_items_any(&self, f: impl Fn(&Item) -> bool) -> Vec<(ItemLocation, usize)> {
        let mut found = Vec::new();
        found.extend(
            self.find_items(ItemLocation::Equip, &f)
                .iter()
                .map(|slot_num| (ItemLocation::Equip, *slot_num)),
        );
        found.extend(
            self.find_items(ItemLocation::Inven, &f)
                .iter()
                .map(|slot_num| (ItemLocation::Inven, *slot_num)),
        );
        found.extend(
            self.find_items(ItemLocation::Bank, &f)
                .iter()
                .map(|slot_num| (ItemLocation::Bank, *slot_num)),
        );
        found
    }

    pub fn find_items(&self, location: ItemLocation, f: impl Fn(&Item) -> bool) -> Vec<usize> {
        let inven = match location {
            ItemLocation::Equip => self.inventory.equipped.as_slice(),
            ItemLocation::Inven => self.inventory.main.as_slice(),
            ItemLocation::QInven => unimplemented!("Quest item inventory not searchable"),
            ItemLocation::Bank => self.inventory.banks[self.inventory.active_bank].as_slice(),
        };

        inven
            .iter()
            .enumerate()
            .filter_map(|(slot_num, slot)| {
                if let Some(item) = slot {
                    if f(item) {
                        Some(slot_num)
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .collect()
    }

    /// Every stored item paired with its flat save slot number. Covers the
    /// equipment, the main inventory and all of the banks.
    pub fn get_item_iter(&self) -> impl Iterator<Item = (usize, &Item)> {
        let flat_max = util::total_item_slots();
        (0..flat_max).filter_map(move |slot_num| {
            let (loc, bank_num, slot_num_loc) = util::slot_num_to_location(slot_num).unwrap();
            let item = match loc {
                ItemLocation::Bank => &self.inventory.banks[bank_num][slot_num_loc],
                other => self.get_item(other, slot_num_loc).unwrap(),
            };
            item.as_ref().map(|item| (slot_num, item))
        })
    }

    /// Which bank the player currently has open.
    pub fn get_active_bank(&self) -> usize {
        self.inventory.active_bank
    }

    pub fn set_active_bank(&mut self, bank_num: usize) -> FFResult<()> {
        if bank_num > NUM_EXTRA_BANKS {
            return Err(FFError::build(
                Severity::Warning,
                format!("Bad bank number {}", bank_num),
            ));
        }
        self.inventory.active_bank = bank_num;
        Ok(())
    }

    pub fn get_bank_slot(&self, bank_num: usize, slot_num: usize) -> FFResult<&Option<Item>> {
        self.inventory
            .banks
            .get(bank_num)
            .and_then(|bank| bank.get(slot_num))
            .ok_or_else(|| {
                FFError::build(
                    Severity::Warning,
                    format!("Bad bank slot {}/{}", bank_num, slot_num),
                )
            })
    }

    pub fn set_bank_slot(
        &mut self,
        bank_num: usize,
        slot_num: usize,
        item: Option<Item>,
    ) -> FFResult<()> {
        let slot = self
            .inventory
            .banks
            .get_mut(bank_num)
            .and_then(|bank| bank.get_mut(slot_num))
            .ok_or_else(|| {
                FFError::build(
                    Severity::Warning,
                    format!("Bad bank slot {}/{}", bank_num, slot_num),
                )
            })?;
        *slot = item;
        Ok(())
    }

    /// Whether the player is carrying a given item anywhere, including in any
    /// bank. Used to check membership cards.
    pub fn has_item_anywhere(&self, ty: ItemType, id: i16) -> bool {
        let matches = |slot: &Option<Item>| slot.is_some_and(|item| item.ty == ty && item.id == id);
        self.inventory.equipped.iter().any(matches)
            || self.inventory.main.iter().any(matches)
            || self
                .inventory
                .banks
                .iter()
                .any(|bank| bank.iter().any(matches))
    }

    pub fn get_quest_item_iter(&self) -> impl Iterator<Item = (i16, usize)> + '_ {
        self.inventory
            .quest
            .iter()
            .flatten()
            .map(|(id, count)| (*id, *count))
    }

    pub fn get_equipped(&self) -> &[Option<Item>; 9] {
        &self.inventory.equipped
    }

    pub fn get_taros(&self) -> u32 {
        self.taros
    }

    pub fn get_fusion_matter(&self) -> u32 {
        self.fusion_matter
    }

    pub fn update_first_use_flag(&mut self, num: i32) -> FFResult<()> {
        self.flags.tip_flags.set((num - 1) as usize, true)?;
        Ok(())
    }

    pub fn unlock_scamper_location(&mut self, location_id: i32) -> FFResult<()> {
        self.flags
            .scamper_flags
            .set((location_id - 1) as usize, true)?;
        Ok(())
    }

    pub fn is_scamper_location_unlocked(&self, location_id: i32) -> FFResult<bool> {
        self.flags.scamper_flags.get((location_id - 1) as usize)
    }

    pub fn unlock_skyway_location(&mut self, location_id: i32) -> FFResult<()> {
        self.flags
            .skyway_flags
            .set((location_id - 1) as usize, true)?;
        Ok(())
    }

    pub fn is_skyway_location_unlocked(&self, location_id: i32) -> FFResult<bool> {
        self.flags.skyway_flags.get((location_id - 1) as usize)
    }

    const SECTOR_V_FUTURE: Position = Position { x: 632032, y: 187177, z: -5500 };

    // Both the roster and the shard load an overworld position. Recovery must
    // never replay the tutorial rewards or the time machine's quest changes.
    fn overworld_position(&self, pos: Position) -> Position {
        if pos.in_world_bounds() {
            return pos;
        }
        if self.is_future_done() {
            const TIME_MACHINE_EXIT: i32 = 76;
            if let Ok(warp) = tdata_get().get_warp_data(TIME_MACHINE_EXIT) {
                if warp.map_num == ID_OVERWORLD && warp.pos.in_world_bounds() {
                    return warp.pos;
                }
            }
        }
        Self::SECTOR_V_FUTURE
    }

    pub(crate) fn restore_position(&mut self, pos: Position) {
        self.position = self.overworld_position(pos);
    }

    pub(crate) fn position_for_save(&self) -> Position {
        let pos = if self.instance_id.instance_num.is_some() {
            self.pre_warp_data.position
        } else {
            self.position
        };
        self.overworld_position(pos)
    }

    pub fn set_tutorial_done(&mut self) {
        if self.flags.tutorial_flag {
            return;
        }
        // Tutorial combat has local HP. The shared shard can have a completely
        // different health value when the character transfers to Sector V.
        self.hp = self.get_max_hp();
        self.flags.tutorial_flag = true;
        self.restore_tutorial_missions();
        // unlock buttercup
        let buttercup_stats = tdata_get().get_nano_stats(ID_BUTTERCUP).unwrap();
        self.unlock_nano(ID_BUTTERCUP).unwrap();
        self.tune_nano(ID_BUTTERCUP, Some(buttercup_stats.skills[0]))
            .unwrap();
        self.change_nano(0, Some(ID_BUTTERCUP)).unwrap();
        // equip lightning gun
        self.set_item(
            ItemLocation::Equip,
            EQUIP_SLOT_HAND as usize,
            Some(Item::new(ItemType::Hand, ID_LIGHTNING_GUN)),
        )
        .unwrap();
        self.position = Self::SECTOR_V_FUTURE;
    }

    pub(crate) fn restore_tutorial_missions(&mut self) {
        if self.flags.tutorial_flag {
            // XDT tasks 2248–2254 complete missions 1 and 2 before leaving the tutorial.
            for mission in [1, 2] {
                self.mission_journal.set_mission_completed(mission)
                    .expect("tutorial missions fit the 0104 quest bitfield");
            }
        }
    }

    pub fn get_guide(&self) -> PlayerGuide {
        self.guide_data.current_guide
    }

    pub fn get_guide_count(&self) -> i16 {
        self.guide_data.total_guides as i16
    }

    pub(crate) fn restore_guide(&mut self, guide: PlayerGuide, count: i32) -> FFResult<()> {
        if !(0..=i32::from(i16::MAX)).contains(&count) {
            return Err(FFError::build(
                Severity::Warning,
                format!("Invalid stored mentor count: {count}"),
            ));
        }
        self.guide_data = GuideData {
            current_guide: guide,
            total_guides: count as usize,
        };
        Ok(())
    }

    pub fn update_guide(&mut self, guide: PlayerGuide) -> usize {
        self.guide_data.current_guide = guide;
        self.guide_data.total_guides =
            clamp_max(self.guide_data.total_guides + 1, i16::MAX as usize);
        self.guide_data.total_guides
    }

    pub fn set_future_done(&mut self) {
        self.flags.payzone_flag = true;
    }

    pub fn is_future_done(&self) -> bool {
        self.flags.payzone_flag
    }

    pub(crate) fn in_time_lab_shortcut(&self) -> bool {
        matches!(self.time_travel, Some(TimeTravel::Shortcut(instance)) if instance == self.instance_id)
    }

    pub fn set_taros(&mut self, taros: u32) -> u32 {
        self.taros = clamp(taros, 0, PC_CANDY_MAX);
        self.taros
    }

    pub fn set_hp(&mut self, hp: i32) -> i32 {
        let hp_max = if self.perms <= CN_ACCOUNT_LEVEL__DEVELOPER as i16 {
            i32::MAX // allow overflow for high perms
        } else {
            self.get_max_hp()
        };
        self.hp = clamp(hp, 0, hp_max);
        self.hp
    }

    pub fn set_level(&mut self, level: i16) -> FFResult<i16> {
        let new_level = clamp(level, 1, PC_LEVEL_MAX as i16);

        tdata_get().get_player_stats(new_level)?; // validate

        self.level = new_level;
        Ok(self.level)
    }

    pub fn set_fusion_matter(&mut self, fusion_matter: u32) -> u32 {
        let player_stats = tdata_get().get_player_stats(self.level).unwrap();
        // The Nano threshold fills the HUD. Bank further rewards until the
        // growth mission charges its cost, including across saved sessions.
        let fm_max = if player_stats.nano_quest_task_id.is_some()
            || self.perms <= CN_ACCOUNT_LEVEL__DEVELOPER as i16
        {
            PC_FUSIONMATTER_MAX
        } else {
            player_stats.fm_limit
        };

        self.fusion_matter = clamp(fusion_matter, 0, fm_max);

        // The time machine retires Future quests before offering Blossom.
        if self.level == FUTURE_END_LEVEL && !self.is_future_done() {
            return self.fusion_matter;
        }

        let level_up_fusion_matter = player_stats.req_fm_nano_create;
        let Some(level_up_task_id) = player_stats.nano_quest_task_id else {
            // no level up task
            return self.fusion_matter;
        };

        if let Some(client) = self.get_client() {
            if self.fusion_matter >= level_up_fusion_matter
                && !self.mission_journal.has_nano_mission()
            {
                let Ok(level_up_task_def) = tdata_get().get_task_definition(level_up_task_id)
                else {
                    log(
                        Severity::Warning,
                        &format!("Level up task with ID {} doesn't exist!", level_up_task_id),
                    );
                    return self.fusion_matter;
                };

                let level_up_mission_def = tdata_get()
                    .get_mission_definition(level_up_task_def.mission_id)
                    .unwrap();

                if self
                    .mission_journal
                    .is_mission_completed(level_up_task_def.mission_id)
                    .unwrap_or(true)
                {
                    return self.fusion_matter;
                }

                log(
                    Severity::Info,
                    &format!(
                        "{} started nano mission: {} [{}]",
                        self, level_up_mission_def.mission_name, level_up_mission_def.mission_id
                    ),
                );

                let started = self
                    .mission_journal
                    .start_task(level_up_task_def.into(), self.level)
                    .unwrap();
                if !started {
                    return self.fusion_matter;
                }

                let pkt = sP_FE2CL_REP_PC_TASK_START_SUCC {
                    iTaskNum: level_up_task_id,
                    iRemainTime: level_up_task_def
                        .obj_time_limit
                        .map(|d| d.as_secs() as i32)
                        .unwrap_or(unused!()),
                };

                if let Some(TimeTravel::Arrival(updates)) = &mut self.time_travel {
                    updates.push(Packet::new(P_FE2CL_REP_PC_TASK_START_SUCC, &pkt).unwrap());
                } else {
                    client.send_packet(P_FE2CL_REP_PC_TASK_START_SUCC, &pkt);
                }
            }
        }

        self.fusion_matter
    }

    pub fn get_weapon_boosts(&self) -> u32 {
        self.weapon_boosts
    }

    pub fn get_nano_potions(&self) -> u32 {
        self.nano_potions
    }

    /// Spends weapon boosts on an attack. Returns whether there were enough
    /// to make the shot a charged one.
    pub fn consume_weapon_boosts(&mut self, amount: u32) -> bool {
        let weapon_boosts = self.get_weapon_boosts();
        if weapon_boosts >= amount {
            self.set_weapon_boosts(weapon_boosts - amount);
            true
        } else {
            self.set_weapon_boosts(0);
            false
        }
    }

    /// Registers a projectile in flight and hands back the bullet slot the
    /// client should use to refer to it. Fails if every slot is occupied.
    pub fn add_projectile(&mut self, projectile: Projectile) -> Option<i8> {
        if self.owned_projectiles.len() >= SIZEOF_PC_BULLET_SLOT as usize {
            return None;
        }
        // find the next free slot, wrapping around
        for _ in 0..SIZEOF_PC_BULLET_SLOT {
            let bullet_id = self.next_projectile_id;
            self.next_projectile_id = (bullet_id + 1) % SIZEOF_PC_BULLET_SLOT as i8;
            if let std::collections::hash_map::Entry::Vacant(slot) =
                self.owned_projectiles.entry(bullet_id)
            {
                slot.insert(projectile);
                return Some(bullet_id);
            }
        }
        None
    }

    pub fn remove_projectile(&mut self, bullet_id: i8) -> Option<Projectile> {
        self.owned_projectiles.remove(&bullet_id)
    }

    pub fn get_projectile(&self, bullet_id: i8) -> Option<Projectile> {
        self.owned_projectiles.get(&bullet_id).copied()
    }

    pub fn projectile_count(&self) -> usize { self.owned_projectiles.len() }

    pub fn clear_projectiles(&mut self) {
        self.owned_projectiles.clear();
    }

    /// Drops projectiles that should have detonated by now, so a client that
    /// never reports a hit can't hold its bullet slots forever.
    pub fn expire_projectiles(&mut self, now: SystemTime) {
        self.owned_projectiles
            .retain(|_, projectile| projectile.expires > now);
    }

    pub fn set_weapon_boosts(&mut self, weapon_boosts: u32) -> u32 {
        self.weapon_boosts = clamp(weapon_boosts, 0, PC_BATTERY_MAX);
        self.weapon_boosts
    }

    pub fn set_nano_potions(&mut self, nano_potions: u32) -> u32 {
        self.nano_potions = clamp(nano_potions, 0, PC_BATTERY_MAX);
        self.nano_potions
    }

    pub fn set_pre_warp(&mut self) {
        self.clear_finders_site();
        // we only save pre-warp when we're not in an instance
        if self.instance_id.instance_num.is_none() {
            self.pre_warp_data = PreWarpData {
                instance_id: self.instance_id,
                position: self.position,
            }
        }
    }

    pub fn get_pre_warp(&self) -> &PreWarpData {
        &self.pre_warp_data
    }

    pub fn register_recall_point(&mut self, npc_id: i32, position: Position) {
        self.recall_point = Some(RecallPoint { npc_id, instance_id: self.instance_id, position });
    }

    pub fn clear_recall_point(&mut self) {
        self.recall_point = None;
    }

    pub fn get_recall_point(&self) -> Option<RecallPoint> {
        self.recall_point.filter(|point| point.instance_id == self.instance_id)
    }

    pub fn start_skyway_ride(&mut self, mut path: Path, fare: u32, turbo: bool) {
        path.start();
        self.skyway_ride = Some(SkywayRideState {
            fare,
            turbo,
            path,
            monkey_pos: self.position,
            resume_time: SystemTime::now(),
        });
    }

    pub fn get_skyway_ride(&self) -> Option<&SkywayRideState> {
        self.skyway_ride.as_ref()
    }

    pub fn do_revive(&mut self) {
        self.hp = self.get_max_hp() / 2;
        for nano_id in self.nano_data.equipped_ids.into_iter().flatten() {
            self.get_nano_mut(nano_id)
                .unwrap()
                .set_stamina(NANO_STAMINA_MAX / 2);
        }
        self.reset();
    }

    pub fn is_buddies_with(&self, pc_uid: i64) -> bool {
        self.buddy_list.is_buddies_with(pc_uid)
    }

    pub fn add_buddy(&mut self, buddy_info: BuddyListEntry) -> FFResult<usize> {
        self.buddy_list.insert_buddy(buddy_info)
    }

    pub fn remove_buddy(&mut self, pc_uid: i64) -> FFResult<usize> {
        self.buddy_list.erase_buddy(pc_uid)
    }

    pub fn block_player(&mut self, pc_uid: i64) -> FFResult<usize> {
        self.buddy_list.block_buddy(pc_uid)
    }

    pub fn add_blocked_player(&mut self, entry: BuddyListEntry) -> FFResult<usize> {
        self.buddy_list.insert_blocked(entry)
    }

    pub fn has_blocked(&self, pc_uid: i64) -> bool {
        self.buddy_list.is_blocked(pc_uid)
    }

    pub fn get_buddy_slot_num(&self, pc_uid: i64) -> Option<usize> {
        self.buddy_list.get_buddy_slot_number(pc_uid)
    }

    pub fn get_buddy_at_slot(&self, slot_num: usize) -> Option<&BuddyListEntry> {
        self.buddy_list.get_entry(slot_num)
    }

    pub fn get_num_buddies(&self) -> usize {
        self.buddy_list.get_num_buddies()
    }

    pub fn get_all_buddy_info(&self) -> Vec<BuddyListEntry> {
        self.buddy_list.get_all_entries()
    }

    pub fn get_buddy_uids(&self) -> Vec<i64> {
        self.get_all_buddy_info()
            .iter()
            .filter_map(|b| if !b.blocked { Some(b.pc_uid) } else { None })
            .collect()
    }

    pub fn get_blocked_uids(&self) -> Vec<i64> {
        self.get_all_buddy_info()
            .iter()
            .filter_map(|b| if b.blocked { Some(b.pc_uid) } else { None })
            .collect()
    }

    pub fn get_payzone_flag(&self) -> bool {
        self.flags.payzone_flag
    }

    pub fn is_warp_on_cooldown(&self) -> bool {
        self.buddy_warp_available_at
            .is_some_and(|available_at| util::get_timestamp_sec(SystemTime::now()) < available_at)
    }

    pub fn remove_from_state(pc_id: i32, state: &mut ShardServerState) -> Player {
        let player = state.get_player(pc_id).unwrap();
        log(
            Severity::Info,
            &format!(
                "{} left (channel {})",
                player, player.instance_id.channel_num
            ),
        );

        let uid = player.get_uid();
        let player_snapshot = player.clone();

        state.player_uid_to_id.remove(&uid);
        // an unfinished IZ race dies with the player leaving the shard
        state.ongoing_races.remove(&pc_id);

        let id = EntityID::Player(pc_id);
        let entity_map = &mut state.entity_map;
        entity_map.update(id, None, true);
        let player = entity_map.untrack(id);
        player.cleanup(state);
        player_snapshot
    }

    fn tick_skyway_ride(
        state: &mut ShardServerState,
        pc_id: i32,
        time: &SystemTime,
    ) {
        let player = state.get_player_mut(pc_id).unwrap();
        let Some(ride) = player.skyway_ride.as_mut() else { return };
        if &ride.resume_time > time {
            return;
        }

        if ride.path.is_done() {
            let final_pos = ride.monkey_pos;
            let fare = ride.fare;
            player.skyway_ride = None;
            player.set_taros(player.get_taros().saturating_sub(fare));
            player.set_position(final_pos);
            player.complete_trip(TravelService::Skyway);
            helpers::broadcast_monkey(pc_id, RideType::None, state);
            return;
        }

        // Both fares traverse identical segments. Turbo halves the time between
        // packets, including the last partial segment before dismounting.
        let segment_start = ride.monkey_pos;
        let distance_to_cover = ride.path.get_speed() as u32;
        let mut distance = 0;
        while distance < distance_to_cover {
            let old_pos = ride.monkey_pos;
            ride.path.tick(&mut ride.monkey_pos);
            distance += old_pos.distance_to(&ride.monkey_pos);
            if ride.path.is_done() {
                break;
            }
        }

        ride.resume_time = *time + Duration::from_millis(if ride.turbo { 500 } else { 1000 });
        let player_eid = EntityID::Player(pc_id);
        let chunk_coords = ChunkCoords::from_pos_inst(ride.monkey_pos, player.instance_id);
        let pkt = sP_FE2CL_PC_BROOMSTICK_MOVE {
            iPC_ID: pc_id,
            iToX: ride.monkey_pos.x,
            iToY: ride.monkey_pos.y,
            iToZ: ride.monkey_pos.z,
            // Original clients infer a one-second segment when iSpeed is zero.
            iSpeed: if ride.turbo { segment_start.distance_to(&ride.monkey_pos) as i32 * 2 } else { 0 },
        };

        // PC_NEW emitted by update must see the ride and its new position.
        state.entity_map.update(player_eid, Some(chunk_coords), true);
        state.entity_map.for_each_around(player_eid, |c| {
            c.send_packet(PacketID::P_FE2CL_PC_BROOMSTICK_MOVE, &pkt)
        });
    }

    fn check_task_failure(
        state: &ShardServerState,
        player: &Player,
        task: &Task,
        task_def: &TaskDefinition,
        time: &SystemTime,
    ) -> Option<codes::TaskEndErr> {
        if task_def.obj_time_limit.is_some() {
            match task.fail_time {
                Some(fail_time) => {
                    if time > &fail_time {
                        return Some(codes::TaskEndErr::TimeLimitExceeded);
                    }
                }
                None => {
                    // user re-logged; auto-fail
                    return Some(codes::TaskEndErr::TimeLimitExceeded);
                }
            }
        }

        if let Some(req_map_num) = task_def.prereq_map_num {
            if player.get_mapnum() != req_map_num {
                return Some(codes::TaskEndErr::InstanceLeft);
            }
        }

        // Live NPC IDs do not survive logout. A restored journal cannot
        // finish a delivery without returning to the pickup first.
        if task_def.escort_follows_player && task.escort_npc_id.is_none() {
            return Some(codes::TaskEndErr::EscortFailed);
        }
        if let Some(escort_npc_id) = task.escort_npc_id {
            if let Ok(escort_npc) = state.get_npc(escort_npc_id) {
                if task_def.escort_follows_player
                    && !escort_npc.mission_escort.as_ref().is_some_and(|escort|
                        escort.player_id == player.get_player_id()
                            && escort.task_id == task.get_task_id())
                {
                    return Some(codes::TaskEndErr::EscortFailed);
                }
                if escort_npc.is_dead() {
                    return Some(codes::TaskEndErr::EscortFailed);
                }
            } else {
                return Some(codes::TaskEndErr::EscortFailed);
            }
        }

        None
    }

    fn check_task_repair(player: &Player, task: &Task, task_def: &TaskDefinition) -> Option<i16> {
        // There are rare cases where the clients qitem state gets corrupted, usually due to XDT bugs
        // (e.g. tasks that don't clean up quest items properly due to a missing iDelItemID entry).
        // We can attempt to fix this by checking if the player has the required quest items for the
        // current task and, if so, re-sending one to force a completion request out of the client.
        // This check is pretty strict to avoid false positives.

        if task.pending_repair {
            // already sent repair packet
            return None;
        }

        if task_def.task_type != TaskType::Defeat {
            // only "get X item from Y mob" tasks have this issue
            return None;
        }

        for (qitem_id, req_count) in &task_def.obj_qitems {
            if player.get_quest_item_count(*qitem_id) < *req_count {
                return None;
            }
        }

        let (qitem_id, _) = task_def.dropped_qitems.iter().next()?;
        Some(*qitem_id)
    }

    fn tick_missions(state: &mut ShardServerState, pc_id: i32, time: &SystemTime) {
        let player = state.get_player(pc_id).unwrap();
        let client = player.get_client().unwrap();
        let active_tasks = player.mission_journal.get_current_tasks();
        for task in active_tasks {
            // Completion/failure remains in the journal until the client starts
            // its authored successor. A successful escort releases its NPC
            // before that next packet, so checking it again would emit a
            // contradictory EscortFailed after TASK_END_SUCC. Failed stages
            // likewise must not repeat their failure items/replies each tick.
            if task.completed || task.failed {
                continue;
            }
            let task_def = tdata_get().get_task_definition(task.get_task_id()).unwrap();

            // check for task failure
            let fail_code = {
                let player = state.get_player(pc_id).unwrap();
                Self::check_task_failure(state, player, &task, task_def, time)
            };
            if let Some(fail_code) = fail_code {
                let player = state.get_player_mut(pc_id).unwrap();
                player
                    .mission_journal
                    .fail_task(task.get_task_id(), fail_code)
                    .unwrap();

                // failure qitem changes
                if !task_def.fail_qitems.is_empty() {
                    let qitem_pkt = sP_FE2CL_REP_REWARD_ITEM {
                        m_iCandy: player.get_taros() as i32,
                        m_iFusionMatter: player.get_fusion_matter() as i32,
                        m_iBatteryN: player.get_nano_potions() as i32,
                        m_iBatteryW: player.get_weapon_boosts() as i32,
                        iItemCnt: task_def.fail_qitems.len() as i8,
                        iFatigue: 100,
                        iFatigue_Level: 1,
                        iNPC_TypeID: 0,
                        iTaskID: task_def.task_id,
                    };

                    let mut pkt = PacketBuilder::new(P_FE2CL_REP_REWARD_ITEM).with(&qitem_pkt);

                    for (qitem_id, qitem_count_mod) in &task_def.fail_qitems {
                        let curr_count = player.get_quest_item_count(*qitem_id) as isize;
                        let new_count = (curr_count + *qitem_count_mod).max(0) as usize;
                        let qitem_slot = player.set_quest_item_count(*qitem_id, new_count).unwrap();
                        let qitem_reward = sItemReward {
                            sItem: sItemBase {
                                iType: if new_count == 0 { 0 } else { ItemType::Quest as i16 },
                                iID: if new_count == 0 { 0 } else { *qitem_id },
                                iOpt: new_count as i32,
                                iTimeLimit: unused!(),
                            },
                            eIL: ItemLocation::QInven as i32,
                            iSlotNum: qitem_slot as i32,
                        };
                        pkt.push(&qitem_reward);
                    }

                    if let Some(pkt) = log_if_failed(pkt.build()) {
                        client.send_payload(pkt);
                    }
                }

                // As with a successful branch, publish the selected successor
                // before the terminal reply. Variant zero means retry at pickup.
                if fail_code == codes::TaskEndErr::EscortFailed {
                    if let Some(pickup) = task.escort_pickup {
                        client.send_packet(P_FE2CL_COMPLETION_BRANCH, &NativeCompletionBranch {
                            task: task.get_task_id(),
                            variant: 0,
                            npc: task_def.obj_escort_npc_type.unwrap(),
                            next_task: pickup.approach_task,
                        });
                    }
                }
                let pkt = sP_FE2CL_REP_PC_TASK_END_FAIL {
                    iTaskNum: task.get_task_id(),
                    iErrorCode: fail_code as i32,
                };
                client.send_packet(P_FE2CL_REP_PC_TASK_END_FAIL, &pkt);
                crate::mission_stage::reset(state,pc_id,task_def.mission_id);
                continue;
            }

            // check for repair
            let repair_qitem_id = {
                let player = state.get_player(pc_id).unwrap();
                Self::check_task_repair(player, &task, task_def)
            };
            if let Some(repair_qitem_id) = repair_qitem_id {
                log(
                    Severity::Warning,
                    &format!("Detected desync on task {}; repairing...", task_def.task_id),
                );
                let player = state.get_player_mut(pc_id).unwrap();
                player
                    .mission_journal
                    .repair_task(task_def.task_id)
                    .unwrap();

                let mut reward_pkt =
                    PacketBuilder::new(P_FE2CL_REP_REWARD_ITEM).with(&sP_FE2CL_REP_REWARD_ITEM {
                        m_iCandy: player.get_taros() as i32,
                        m_iFusionMatter: player.get_fusion_matter() as i32,
                        m_iBatteryN: player.get_nano_potions() as i32,
                        m_iBatteryW: player.get_weapon_boosts() as i32,
                        iItemCnt: 1,
                        iFatigue: 100,
                        iFatigue_Level: 1,
                        iNPC_TypeID: 0,
                        iTaskID: task_def.task_id,
                    });

                let qitem_amt = player.get_quest_item_count(repair_qitem_id);
                let qitem_slot = player
                    .set_quest_item_count(repair_qitem_id, qitem_amt)
                    .unwrap(); // no-op

                reward_pkt.push(&sItemReward {
                    sItem: sItemBase {
                        iType: ItemType::Quest as i16,
                        iID: repair_qitem_id,
                        iOpt: qitem_amt as i32,
                        iTimeLimit: unused!(),
                    },
                    eIL: ItemLocation::QInven as i32,
                    iSlotNum: qitem_slot as i32,
                });

                if let Some(reward_pkt) = log_if_failed(reward_pkt.build()) {
                    client.send_payload(reward_pkt);
                }
            }
        }
    }

    fn tick_nanos(&mut self) -> bool {
        let mut changed = false;

        let active_nano_id = self.get_active_nano().map(|n| n.get_id());
        let equipped_nano_ids = self.nano_data.equipped_ids;
        for nano_id in equipped_nano_ids.into_iter().flatten() {
            if active_nano_id.is_some_and(|id| id == nano_id) {
                // don't regen active nano
                continue;
            }

            let nano = self.get_nano_mut(nano_id).unwrap();
            changed |= nano.tick_regen();
        }

        let level = self.get_nano_skill_level();
        let skill = self.active_nano_skill();
        if let Some(nano) = self.get_active_nano_mut() {
            changed |= nano.tick_wear(level, skill);
        }

        changed
    }

    fn tick_regen(&mut self, time: &SystemTime) -> bool {
        const REGEN_INTERVAL: Duration = Duration::from_secs(4);

        if self.in_combat || self.has_buff(BuffID::Infection, None) {
            return false;
        }

        if self.hp >= self.get_max_hp() {
            return false;
        }

        if self
            .last_heal_time
            .is_some_and(|t| time.duration_since(t).unwrap_or_default() < REGEN_INTERVAL)
        {
            return false;
        }

        let max_hp = self.get_max_hp();
        let heal_amt = max_hp / 5;
        self.hp = clamp_max(self.hp + heal_amt, max_hp);
        self.last_heal_time = Some(*time);
        true
    }

    pub fn tick(state: &mut ShardServerState, pc_id: i32, time: &SystemTime) {
        crate::mission_stage::tick_player(state,pc_id);
        let player_eid = EntityID::Player(pc_id);
        if state.get_player(pc_id).unwrap().is_dead() {
            state.get_player_mut(pc_id).unwrap().clear_radar_target();
            Self::tick_finders(state, pc_id, Instant::now());
            return;
        }

        Self::tick_skyway_ride(state, pc_id, time);

        Self::tick_missions(state, pc_id, time);
        Self::tick_unstable(state, pc_id, Instant::now());

        let mut pending_buff_effects = std::mem::take(&mut state.pending_buff_effects);
        let buff_updates = state
            .get_player_mut(pc_id)
            .unwrap()
            .buffs
            .tick(player_eid, &mut pending_buff_effects);
        state.pending_buff_effects = pending_buff_effects;

        let player = state.get_player_mut(pc_id).unwrap();
        let condition_bit_flag = player.buffs.get_bit_flags();
        let buffs_changed = !buff_updates.is_empty();
        if let Some(client) = player.get_client() {
            for update in buff_updates {
                let mut pkt: sP_FE2CL_PC_BUFF_UPDATE = update.into();
                pkt.iConditionBitFlag = condition_bit_flag;
                client.send_packet(P_FE2CL_PC_BUFF_UPDATE, &pkt);
            }
        }

        if buffs_changed {
            let timeout = sP_FE2CL_CHAR_TIME_BUFF_TIME_OUT { eCT: CharType::Player as i32,
                iID: pc_id, iConditionBitFlag: condition_bit_flag };
            state.entity_map.for_each_around(player_eid, |c| c.send_packet(P_FE2CL_CHAR_TIME_BUFF_TIME_OUT, &timeout));
        }
        let player = state.get_player_mut(pc_id).unwrap();
        let mut transmit = false;
        transmit |= player.tick_regen(time);
        transmit |= player.tick_nanos();

        if player
            .get_active_nano()
            .is_some_and(|n| n.get_stamina() == 0)
        {
            Self::dismiss_exhausted_nano(state, pc_id);
            transmit = true;
        }

        Self::tick_radar(state, pc_id, Instant::now());
        Self::tick_finders(state, pc_id, Instant::now());
        if !transmit {
            return;
        }

        state.get_player(pc_id).unwrap().send_status_tick();
    }

    pub(crate) fn dismiss_exhausted_nano(state: &mut ShardServerState, pc_id: i32) {
        let player = state.get_player_mut(pc_id).unwrap();
        player.deactivate_nano();
        // Observers track the active model through NANO_ACTIVE, including
        // movement powers which do not send a Nano skill result.
        let pkt = sP_FE2CL_NANO_ACTIVE {
            iPC_ID: pc_id,
            Nano: None.into_proto(),
            iConditionBitFlag: player.get_condition_bit_flag(),
            eCSTB___Add: false as i32,
        };
        state.entity_map.for_each_around(EntityID::Player(pc_id), |c| {
            c.send_packet(P_FE2CL_NANO_ACTIVE, &pkt);
        });
    }

    pub(crate) fn send_status_tick(&self) {
        let pkt = sP_FE2CL_REP_PC_TICK {
            iHP: self.hp,
            aNano: self.nano_data.as_carried(),
            iBatteryN: self.nano_potions as i32,
            bResetMissionFlag: unused!(),
        };

        if let Some(client) = self.get_client() {
            client.send_packet(P_FE2CL_REP_PC_TICK, &pkt);
        }
    }
}
impl Combatant for Player {
    fn get_condition_bit_flag(&self) -> i32 {
        self.buffs.get_bit_flags()
    }

    fn get_group_id(&self) -> Option<Uuid> {
        self.group_id
    }

    fn get_level(&self) -> i16 {
        self.level
    }

    fn get_hp(&self) -> i32 {
        self.hp
    }

    fn get_max_hp(&self) -> i32 {
        tdata_get().get_player_stats(self.level).unwrap().max_hp as i32
    }

    fn get_style(&self) -> Option<CombatStyle> {
        self.active_nano_style()
    }

    fn get_team(&self) -> CombatantTeam {
        CombatantTeam::Friendly
    }

    fn get_char_type(&self) -> CharType {
        CharType::Player
    }

    fn hidden_from_mobs(&self) -> bool {
        self.invisible
    }

    fn get_aggro_factor(&self) -> f32 {
        if self.hidden_from_mobs() {
            return 0.0;
        }
        // Movement normally arrives every 100 ms. A stalled stream without a
        // final STOP must not keep a stationary rider hidden indefinitely.
        let riding = self.vehicle_speed.is_some()
            && self.vehicle_moved_at.is_some_and(|t| t.elapsed() < Duration::from_millis(500));
        if riding || self.has_buff(BuffID::UpStealth, None) {
            // Both reduce sight during target acquisition only and do not stack.
            1.0 / 3.0
        } else {
            1.0
        }
    }

    fn get_target(&self) -> Option<EntityID> {
        self.target.or(self.last_attacked_by)
    }

    fn is_dead(&self) -> bool {
        self.hp <= 0
    }

    fn has_buff(&self, buff_id: BuffID, buff_type: Option<BuffType>) -> bool {
        self.buffs.has_buff(buff_id, buff_type)
    }

    fn get_single_power(&self) -> i32 {
        let base_power = self.level as i32 * 2 + 8;
        let weapon = self
            .get_item(ItemLocation::Equip, EQUIP_SLOT_HAND as usize)
            .unwrap();
        base_power
            + match weapon {
                Some(weapon) => weapon.get_stats().unwrap().single_power.unwrap_or(0),
                None => 0,
            }
    }

    fn get_multi_power(&self) -> i32 {
        let base_power = self.level as i32 * 2 + 8;
        let weapon = self
            .get_item(ItemLocation::Equip, EQUIP_SLOT_HAND as usize)
            .unwrap();
        base_power
            + match weapon {
                Some(weapon) => weapon.get_stats().unwrap().multi_power.unwrap_or(0),
                None => 0,
            }
    }

    fn get_defense(&self) -> i32 {
        // OpenFusion Items::setItemStats
        let base_defense = self.level as i32 * 4 + 16;
        let mut total_from_armor = 0;
        for item in self.get_equipped().iter().flatten() {
            total_from_armor += item.get_stats().unwrap().defense.unwrap_or(0);
        }
        base_defense + total_from_armor
    }

    fn take_damage(&mut self, damage: i32, source: Option<EntityID>) -> i32 {
        // A mob's periodic damage can outlive its original target lock.
        if self.invulnerable || self.buffs.has_buff(BuffID::Invulnerable, None)
            || (self.hidden_from_mobs() && matches!(source, Some(EntityID::NPC(_))))
        {
            return 0;
        }

        if let Some(source) = source {
            self.last_attacked_by = Some(source);
        }

        self.remove_buff(BuffID::Sleep, None);
        let init_hp = self.hp;
        let damage = if matches!(source, Some(EntityID::NPC(_))) {
            self.incoming_damage(damage)
        } else {
            damage
        };
        self.hp = clamp_min(self.hp - damage.max(0), 0);
        init_hp - self.hp
    }

    fn heal(&mut self, amount: i32) -> i32 {
        let init_hp = self.hp;
        self.hp = clamp_max(self.hp + amount, self.get_max_hp());
        self.hp - init_hp
    }

    fn apply_buff(
        &mut self,
        buff_id: BuffID,
        buff: BuffInstance,
        source: Option<EntityID>,
    ) -> bool {
        self.buffs.add_buff(buff_id, buff, source)
    }

    fn remove_buff(&mut self, buff_id: BuffID, buff_type: Option<BuffType>) -> bool {
        // A Nano can be dismissed and resummoned between two shard ticks.
        let finding = buff_id == BuffID::MiniMapTreasure && self.sees_white_eggs();
        let removed = self.buffs.remove_buff(buff_id, buff_type);
        if finding && !self.sees_white_eggs() {
            self.cool_down_finders(Instant::now());
        }
        removed
    }

    fn reset(&mut self) {
        self.target = None;
        self.melee_hits = 0;
        self.last_attacked_by = None;
        self.last_heal_time = Some(SystemTime::now());
    }
}
impl Entity for Player {
    fn get_client(&self) -> Option<FFClient> {
        self.client.clone()
    }

    fn get_id(&self) -> EntityID {
        EntityID::Player(self.get_player_id())
    }

    fn get_position(&self) -> Position {
        self.position
    }

    fn get_rotation(&self) -> i32 {
        self.rotation
    }

    fn get_speed(&self, _running: bool) -> i32 {
        if self.has_buff(BuffID::Stun, None) || self.has_buff(BuffID::Sleep, None)
            || self.has_buff(BuffID::KnockDown, None) { return 0; }
        let positive = self.buffs.get_buff_value(BuffID::UpMoveSpeed).unwrap_or(0);
        let negative = self.buffs.get_buff_value(BuffID::DnMoveSpeed).unwrap_or(0);
        self.vehicle_speed.unwrap_or(PLAYER_RUN_SPEED).max(PLAYER_RUN_SPEED + positive)
            .saturating_sub(negative).max(0)
    }

    fn get_chunk_coords(&self) -> ChunkCoords {
        ChunkCoords::from_pos_inst(self.position, self.instance_id)
    }

    fn set_position(&mut self, pos: Position) {
        self.position = pos;
        self.vehicle_moved_at = None;
    }

    fn set_rotation(&mut self, rotation: i32) {
        self.rotation = rotation.rem_euclid(360);
    }

    fn send_enter(&self, client: &FFClient) {
        let pkt = sP_FE2CL_PC_NEW {
            PCAppearanceData: self.get_appearance_data(),
        };
        client.send_packet(PacketID::P_FE2CL_PC_NEW, &pkt);
        if self.pose != PlayerPose::default() {
            client.send_packet(P_FE2CL_PLAYER_POSE, &PeerPose {
                player_id: self.get_player_id(), pose: self.pose,
            });
        }
    }

    fn send_exit(&self, client: &FFClient) {
        let pkt = sP_FE2CL_PC_EXIT {
            iID: self.get_player_id(),
            iExitType: unused!(),
        };
        client.send_packet(PacketID::P_FE2CL_PC_EXIT, &pkt);
    }

    fn cleanup(self: Box<Self>, state: &mut ShardServerState) {
        let pc_id = self.get_player_id();

        // cleanup the buyback list
        if state.buyback_lists.contains_key(&pc_id) {
            state.buyback_lists.remove(&pc_id);
        }

        // cleanup ongoing trade
        if let Some(trade_id) = self.trade_id {
            if let Some(trade) = state.ongoing_trades.remove(&trade_id) {
            if let Ok(player_other) = trade.get_other_id(pc_id).and_then(|id| state.get_player_mut(id)) {
                if player_other.trade_id == Some(trade_id) { player_other.trade_id = None; }
                if let Some(client_other) = player_other.get_client() {
                    let pkt_cancel = sP_FE2CL_REP_PC_TRADE_CONFIRM_CANCEL {
                        iID_Request: pc_id,
                        iID_From: trade.get_id_from(),
                        iID_To: trade.get_id_to(),
                    };
                    client_other.send_packet(P_FE2CL_REP_PC_TRADE_CONFIRM_CANCEL, &pkt_cancel);
                }
            }
        }

        }
        // cleanup group
        if let Some(group_id) = self.group_id {
            helpers::remove_group_member(EntityID::Player(pc_id), group_id, state).unwrap();
        }
    }

    fn as_combatant(&self) -> Option<&dyn Combatant> {
        Some(self)
    }

    fn as_combatant_mut(&mut self) -> Option<&mut dyn Combatant> {
        Some(self)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}
impl Display for Player {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let acc_level_to_title = |acc_level| {
            if acc_level <= CN_ACCOUNT_LEVEL__MASTER as i16 {
                return Some("Master");
            } else if acc_level <= CN_ACCOUNT_LEVEL__GM as i16 {
                return Some("GM");
            } else if acc_level <= CN_ACCOUNT_LEVEL__CS as i16 {
                return Some("Mod");
            }
            None
        };

        let title = acc_level_to_title(self.perms);
        let title = match title {
            Some(title) => format!("[{}] ", title),
            None => String::new(),
        };
        write!(
            f,
            "{}{} {} ({})",
            title,
            self.first_name,
            self.last_name,
            self.id
                .map(|id| id.to_string())
                .unwrap_or("???".to_string()),
        )
    }
}

#[derive(Debug)]
pub enum PlayerSearchQuery {
    ByID(i32),
    ByUID(i64),
    ByName(String, String),
}
impl PlayerSearchQuery {
    pub fn execute(&self, state: &ShardServerState) -> Option<i32> {
        match self {
            PlayerSearchQuery::ByID(pc_id) => {
                if state.get_player(*pc_id).is_ok() {
                    Some(*pc_id)
                } else {
                    None
                }
            }
            PlayerSearchQuery::ByUID(pc_uid) => {
                state.get_player_by_uid(*pc_uid).map(|p| p.get_player_id())
            }
            PlayerSearchQuery::ByName(first_name, last_name) => state
                .entity_map
                .find_players(|player| {
                    player.first_name.eq_ignore_ascii_case(first_name)
                        && player.last_name.eq_ignore_ascii_case(last_name)
                })
                .first()
                .copied(),
        }
    }
}
