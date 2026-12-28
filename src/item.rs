use std::{
    cmp::min,
    time::{Duration, SystemTime},
};

use crate::{
    defines::*,
    entity::{Combatant, Player, RewardData},
    enums::{ItemType, RewardCategory, RewardType, WeaponTargetMode},
    error::{FFError, FFResult, Severity},
    net::packet::*,
    tabledata::tdata_get,
    util,
};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Item {
    pub ty: ItemType,
    pub id: i16,
    appearance_id: Option<i16>,
    pub quantity: u16,
    expiry_time: Option<SystemTime>,
}
impl Item {
    pub fn new(ty: ItemType, id: i16) -> Self {
        if id == 0 {
            panic!("Item ID cannot be 0");
        }

        Self {
            ty,
            id,
            appearance_id: None,
            quantity: 1,
            expiry_time: None,
        }
    }

    pub fn get_stats(&self) -> FFResult<&ItemStats> {
        tdata_get().get_item_stats(self.id, self.ty)
    }

    pub fn get_expiry_time(&self) -> Option<SystemTime> {
        self.expiry_time
    }

    pub fn set_expiry_time(&mut self, time: SystemTime) {
        self.expiry_time = Some(time);
    }

    fn appearance_stats(&self) -> FFResult<&ItemStats> {
        tdata_get().get_item_stats(self.appearance_id.unwrap_or(self.id), self.ty)
    }

    pub(crate) fn can_equip_combined(&self, player: &Player) -> FFResult<bool> {
        if self.appearance_id.is_none() {
            return Ok(true);
        }

        // The original style determines who can wear the model. The stat
        // donor's level applies even if the model is a starter item.
        let style = self.appearance_stats()?;
        let gender = player.style.unwrap_or_default().gender;
        Ok(player.get_level() >= self.get_stats()?.required_level
            && !style.gender.is_some_and(|sex| sex > 0 && sex != gender)
            && !style.mentor.is_some_and(|id| id > 0 && id != player.get_guide() as i16))
    }

    /// Retrobution prices the original appearance, even when the style item has
    /// already been combined. The donor contributes its current stats instead.
    pub(crate) fn crocpot_recipe(&self, donor: &Item, gender: i8) -> FFResult<(u32, f32)> {
        let invalid = |reason: &str| FFError::build(Severity::Warning, format!("Croc Pot: {reason}"));
        if self.ty != donor.ty
            || !matches!(
                self.ty,
                ItemType::Hand | ItemType::UpperBody | ItemType::LowerBody | ItemType::Foot
            )
        {
            return Err(invalid("expected two items of the same weapon or armor category"));
        }

        let style = self.appearance_stats()?;
        let stats = donor.get_stats()?;
        if style.gender.is_some_and(|sex| sex > 0 && sex != gender) {
            return Err(invalid("appearance is restricted to the other gender"));
        }
        if stats.cash_item
            || stats.mentor.is_some_and(|id| id > 0)
            || donor.appearance_id.is_some() && donor.appearance_stats()?.mentor.is_some_and(|id| id > 0)
        {
            return Err(invalid("mentor or cash item cannot supply stats"));
        }
        if self.ty == ItemType::Hand
            && (style.target_mode.is_none() || style.target_mode != stats.target_mode)
        {
            return Err(invalid("weapon target modes do not match"));
        }

        let (Some(style_grade), Some(stats_grade)) = (style.rarity, stats.rarity) else {
            return Err(invalid("missing item rarity"));
        };
        let level_gap = (style.required_level - stats.required_level).abs();
        let recipe = tdata_get().get_crocpot_data(level_gap)?;
        let multiplier = recipe
            .rarity_diff_multipliers
            .get(style_grade.abs_diff(stats_grade) as usize)
            .ok_or_else(|| invalid("unsupported rarity gap"))?;
        let cost = style
            .buy_price
            .checked_mul(recipe.price_multiplier_looks)
            .and_then(|a| a.checked_add(stats.buy_price.checked_mul(recipe.price_multiplier_stats)?))
            .ok_or_else(|| invalid("price overflow"))?;
        Ok((cost, recipe.base_chance * multiplier))
    }

    /// Croc Pot changes the appearance owner's stats, retaining its existing look
    /// and expiry. Equipment iOpt contains only the appearance ID (no stack count).
    pub fn combine_stats(&self, stats: &Item) -> Item {
        let mut result=*self;
        result.appearance_id=Some(self.appearance_id.unwrap_or(self.id));
        result.id=stats.id;
        result.quantity=0;
        result
    }

    pub fn set_appearance(&mut self, looks_item: &Item) {
        self.appearance_id = Some(looks_item.id);
    }

    pub fn split_items(from: &mut Option<Item>, mut quantity: u16) -> Option<Item> {
        if from.is_none() || quantity == 0 {
            return None;
        }

        let from_stack = from.as_mut().unwrap();
        quantity = min(quantity, from_stack.quantity);
        from_stack.quantity -= quantity;

        let mut result_stack = *from_stack;
        result_stack.quantity = quantity;

        if from_stack.quantity == 0 {
            *from = None;
        }
        Some(result_stack)
    }

    pub fn transfer_items(from: &mut Option<Item>, to: &mut Option<Item>) -> FFResult<()> {
        if from.is_none() {
            return Ok(());
        }

        if to.is_none() {
            *to = *from;
            *from = None;
            return Ok(());
        }

        let (from_stack, to_stack) = (from.as_mut().unwrap(), to.as_mut().unwrap());
        if from_stack.id != to_stack.id || from_stack.ty != to_stack.ty {
            std::mem::swap(from, to);
            return Ok(());
        }

        let max_stack_size = to_stack.get_stats()?.max_stack_size;
        // A combined item's zero quantity is the low word of iOpt. It is still
        // one piece of equipment and must swap intact, even with the same ID.
        if max_stack_size <= 1 {
            std::mem::swap(from, to);
            return Ok(());
        }
        let num_to_move = min(
            max_stack_size.saturating_sub(to_stack.quantity),
            from_stack.quantity,
        );
        to_stack.quantity += num_to_move;
        from_stack.quantity -= num_to_move;
        if from_stack.quantity == 0 {
            *from = None;
        }
        Ok(())
    }
}
impl TryFromProto<sItemBase> for Option<Item> {
    type Error = FFError;
    fn try_from_proto(value: sItemBase) -> FFResult<Self> {
        if value.iID == 0 || value.iOpt == 0 {
            Ok(None)
        } else {
            Ok(Some(Item {
                ty: value.iType.try_into()?,
                id: value.iID,
                appearance_id: {
                    let id = (value.iOpt >> 16) as i16;
                    if id == 0 {
                        None
                    } else {
                        Some(id)
                    }
                },
                quantity: value.iOpt as u16,
                expiry_time: if value.iTimeLimit == 0 {
                    None
                } else {
                    Some(util::get_systime_from_sec(value.iTimeLimit as u64))
                },
            }))
        }
    }
}
impl FromProto<Option<Item>> for sItemBase {
    fn from_proto(value: Option<Item>) -> Self {
        if let Some(value) = value {
            Self {
                iType: value.ty as i16,
                iID: value.id,
                iOpt: (value.quantity as i32) | ((value.appearance_id.unwrap_or(0) as i32) << 16),
                iTimeLimit: match value.expiry_time {
                    Some(time) => util::get_timestamp_sec(time) as i32,
                    None => 0,
                },
            }
        } else {
            Self::default()
        }
    }
}

pub struct ItemStats {
    pub buy_price: u32,
    pub sell_price: u32,
    pub sellable: bool,
    pub tradeable: bool,
    pub max_stack_size: u16,
    pub required_level: i16,
    pub mentor: Option<i16>,
    pub cash_item: bool,
    pub general_kind: Option<i32>,
    pub linked_skill: Option<i16>,
    pub stimpack_attribute: Option<i32>,
    pub rarity: Option<i8>,
    pub gender: Option<i8>,
    pub single_power: Option<i32>,
    pub multi_power: Option<i32>,
    /// How the client fires this weapon. Rockets and grenades are the two
    /// modes that produce projectiles.
    pub target_mode: Option<WeaponTargetMode>,
    /// How long a projectile from this weapon stays in the air.
    pub projectile_time: Option<Duration>,
    pub attack_range: u32,
    pub effect_area: u32,
    pub target_count: usize,
    pub attack_delay: Duration,
    pub defense: Option<i32>,
    pub speed: Option<i32>,
}

#[derive(Clone)]
pub struct VendorItem {
    pub sort_number: i32,
    pub ty: ItemType,
    pub id: i16,
    pub native: Option<crate::tabledata_contracts::economy::EconomyItem>,
}

/// The 0104 shop lists a duration in seconds. Inventory uses an absolute expiry.
pub(crate) fn vehicle_rental_duration() -> FFResult<Duration> {
    crate::config::config_get()
        .shard
        .vehicle_duration
        .get()
        .checked_mul(60)
        .filter(|&secs| secs <= i32::MAX as u64)
        .map(Duration::from_secs)
        .ok_or_else(|| FFError::build(Severity::Warning, "Vehicle rental duration exceeds 0104 limits".into()))
}

pub struct VendorData {
    vendor_id: i32,
    items: Vec<VendorItem>,
}
impl VendorData {
    pub fn new(vendor_id: i32) -> Self {
        Self {
            vendor_id,
            items: Vec::new(),
        }
    }

    pub fn insert(&mut self, item: VendorItem) {
        self.items.push(item);
    }

    pub(crate) fn retain_available_crates(&mut self, available: impl Fn(i16) -> bool) {
        self.items.retain(|item| item.ty != ItemType::Chest || available(item.id));
    }

    pub fn with_vendor_id(&self, vendor_id: i32) -> Self {
        Self {
            vendor_id,
            items: self.items.clone(),
        }
    }

    pub fn as_arr(&self) -> FFResult<[sItemVendor; SIZEOF_VENDOR_TABLE_SLOT as usize]> {
        self.as_arr_for(None)
    }
    pub fn as_arr_for(&self, player:Option<&crate::entity::Player>) -> FFResult<[sItemVendor; SIZEOF_VENDOR_TABLE_SLOT as usize]> {
        let mut vendor_item_structs = Vec::new();
        // Hidden conditional rows must not consume slots in the wire catalog.
        for item in self.items.iter().filter(|i|i.native.as_ref().is_none_or(|r|r.visible_unavailable||player.is_none_or(|p|crate::economy::allows(&r.conditions,p)))).take(SIZEOF_VENDOR_TABLE_SLOT as usize) {
            vendor_item_structs.push(sItemVendor {
                iVendorID: self.vendor_id,
                fBuyCost: item.native.as_ref().map_or_else(||tdata_get().get_item_stats(item.id,item.ty).map(|s|s.buy_price as f32),|r|Ok(r.value as f32))?,
                item: sItemBase {
                    iType: item.ty as i16,
                    iID: item.id,
                    iOpt: 1,
                    iTimeLimit: if item.ty == ItemType::Vehicle {
                        vehicle_rental_duration()?.as_secs() as i32
                    } else {
                        0
                    },
                },
                iSortNum: item.sort_number,
            });
        }
        vendor_item_structs.resize(
            SIZEOF_VENDOR_TABLE_SLOT as usize,
            sItemVendor {
                iVendorID: 0,
                fBuyCost: 0.0,
                item: sItemBase::default(),
                iSortNum: 0,
            },
        );
        Ok(vendor_item_structs.try_into().unwrap())
    }

    pub fn has_item(&self, item_id: i16, item_type: ItemType) -> bool {
        self.items
            .iter()
            .any(|item| item_id == item.id && item_type == item.ty)
    }
    pub fn price_for(&self,item_id:i16,item_type:ItemType,player:&crate::entity::Player)->FFResult<u32>{
        // Match the visible page sent by as_arr_for: hidden conditional rows do not
        // consume one of its slots, so a later visible row must remain purchasable.
        let item=self.items.iter().filter(|i|i.native.as_ref().is_none_or(|r|r.visible_unavailable||crate::economy::allows(&r.conditions,player)))
            .take(SIZEOF_VENDOR_TABLE_SLOT as usize).find(|i|i.id==item_id&&i.ty==item_type)
            .ok_or_else(||FFError::build(Severity::Warning,"Vendor does not sell this item".into()))?;
        if let Some(rule)=&item.native {
            if !crate::economy::allows(&rule.conditions,player){return Err(FFError::build(Severity::Warning,"Vendor item conditions are not met".into()));}
            Ok(rule.value as u32)
        }else{Ok(tdata_get().get_item_stats(item_id,item_type)?.buy_price)}
    }
}

pub struct CrocPotData {
    pub base_chance: f32,
    pub rarity_diff_multipliers: [f32; 4],
    pub price_multiplier_looks: u32,
    pub price_multiplier_stats: u32,
}

#[derive(Debug, Clone)]
pub struct Reward {
    category: RewardCategory,
    pub taros: u32,
    pub fusion_matter: u32,
    pub weapon_boosts: u32,
    pub nano_potions: u32,
    pub items: Vec<Item>,
}
impl Reward {
    pub fn new(category: RewardCategory) -> Self {
        Self {
            category,
            taros: 0,
            fusion_matter: 0,
            weapon_boosts: 0,
            nano_potions: 0,
            items: Vec::new(),
        }
    }

    pub fn with_rates(mut self, reward_data: &RewardData) -> Self {
        let category = self.category as usize;
        let taros_factor = reward_data.get_reward_rate(RewardType::Taros, category);
        let fm_factor = reward_data.get_reward_rate(RewardType::FusionMatter, category);
        if let Ok(factor) = taros_factor {
            self.taros = (self.taros as f32 * factor) as u32;
        }
        if let Ok(factor) = fm_factor {
            self.fusion_matter = (self.fusion_matter as f32 * factor) as u32;
        }
        self
    }
}

#[cfg(test)] mod crocpot_tests {
    use super::*;

    #[test]
    fn recipe_uses_the_visible_style_and_actual_donor_stats() {
        crate::tabledata::tdata_init().unwrap();
        let shirt = |id| Item::new(ItemType::UpperBody, id);
        let weapon = |id| Item::new(ItemType::Hand, id);
        let basic = shirt(67);
        let upgraded = basic.combine_stats(&shirt(68));
        assert_eq!(upgraded.crocpot_recipe(&basic, 1).unwrap(), (948, 0.95));
        let (cost, chance) = basic.crocpot_recipe(&upgraded, 1).unwrap();
        assert_eq!(cost, 2463);
        assert!((chance - 0.956 * 0.0661157).abs() < 1e-6);

        // A sex restriction belongs to the visible style, not to the stat donor.
        let girls = shirt(107).combine_stats(&basic);
        assert!(girls.crocpot_recipe(&basic, 1).is_err());
        assert!(girls.crocpot_recipe(&basic, 2).is_ok());
        assert!(basic.crocpot_recipe(&shirt(107), 1).is_ok());
        assert!(shirt(45).crocpot_recipe(&basic, 1).is_ok()); // mentor style
        let thrown = weapon(1).combine_stats(&weapon(38));
        assert!(thrown.crocpot_recipe(&weapon(38), 1).is_err());
        assert!(thrown.crocpot_recipe(&weapon(3), 1).is_ok());
    }

    #[test] fn combining_retains_original_look_and_expiry_and_matches_openfusion_wire_item(){
        let mut looks=Item::new(ItemType::Hand,10);let mut stats=Item::new(ItemType::Hand,20);
        looks.expiry_time=Some(SystemTime::UNIX_EPOCH + Duration::from_secs(100));
        stats.quantity=1;
        let combined=looks.combine_stats(&stats);
        let wire:sItemBase=Some(combined).into_proto();
        let opt=wire.iOpt;let id=wire.iID;let expiry=wire.iTimeLimit;
        assert_eq!(id,20);assert_eq!(opt,10<<16);assert_eq!(expiry,100);
        let again=combined.combine_stats(&Item::new(ItemType::Hand,30));
        let wire:sItemBase=Some(again).into_proto();let opt=wire.iOpt;assert_eq!(opt,10<<16);
    }
}
