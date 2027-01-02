use std::{
    collections::{hash_map::Entry, HashMap},
    time::{Duration, Instant},
};

use rand::Rng;

use crate::{
    chunk::InstanceID,
    defines::*,
    entity::{Combatant, DamageScale, Entity as _, EntityID, Player},
    enums::{
        BuffID, BuffType, CharType, CombatStyle, SkillTargetType, SkillType, TargetType,
        TimeBuffUpdate, WeaponTargetMode,
    },
    error::*,
    net::packet::{PacketID::*, *},
    state::ShardServerState,
    Position,
};

pub enum SkillResult {
    Damage(sSkillResult_Damage),
    Leech(SkillResultLeech),
    DotDamage(sSkillResult_DotDamage),
    HealHP(sSkillResult_Heal_HP),
    HealStamina(sSkillResult_Heal_Stamina),
    StaminaSelf(sSkillResult_Stamina_Self),
    DamageAndDebuff(sSkillResult_Damage_N_Debuff),
    Buff(sSkillResult_Buff),
    BatteryDrain(sSkillResult_BatteryDrain),
    DamageAndMove(sSkillResult_Damage_N_Move),
    Move(sSkillResult_Move),
    Resurrect(sSkillResult_Resurrect),
}

/// Local OpenFusion's explicit type-30 trailer: heal first, damage second.
#[repr(C, packed(4))]
#[derive(Debug, Clone, Copy)]
pub struct SkillResultLeech {
    pub heal: sSkillResult_Heal_HP,
    pub damage: sSkillResult_Damage,
}
impl FFPacket for SkillResultLeech {}

#[derive(Debug)]
pub struct Skill {
    pub skill_type: SkillType,
    pub targeting_type: SkillTargetType,
    pub target_type: TargetType,
    pub passive: bool,
    pub range: u32,
    /// Cast distance is distinct from the effect-area radius (`range`).
    pub cast_range: u32,
    pub target_count: usize,
    pub cooldown: Duration,
    pub values_a: [i32; SKILL_LEVEL_MAX + 1],
    pub values_b: [Option<i32>; SKILL_LEVEL_MAX + 1],
    pub values_c: [Option<i32>; SKILL_LEVEL_MAX + 1],
    pub costs: [i16; SKILL_LEVEL_MAX + 1],
    pub durations: [Option<Duration>; SKILL_LEVEL_MAX + 1],
}
impl Skill {
    pub fn get_buff_id(&self) -> Option<BuffID> {
        let buff_id = match self.skill_type {
            SkillType::Run => BuffID::UpMoveSpeed,
            SkillType::Swim => BuffID::UpSwimSpeed,
            SkillType::Jump => BuffID::UpJumpHeight,
            SkillType::Stealth => BuffID::UpStealth,
            SkillType::Phoenix => BuffID::Phoenix,
            SkillType::ProtectBattery => BuffID::ProtectBattery,
            SkillType::ProtectInfection => BuffID::ProtectInfection,
            SkillType::Snare => BuffID::DnMoveSpeed,
            SkillType::WeaponSlow => BuffID::DnAttackSpeed,
            SkillType::KnockDown => BuffID::KnockDown,
            SkillType::Stun => BuffID::Stun,
            SkillType::Sleep => BuffID::Sleep,
            SkillType::MiniMapEnemy => BuffID::MiniMapEnemy,
            SkillType::MiniMapTreasure => BuffID::MiniMapTreasure,
            SkillType::RewardBlob => BuffID::RewardBlob,
            SkillType::RewardCash => BuffID::RewardCash,
            SkillType::InfectionDamage => BuffID::Infection,
            SkillType::Freedom => BuffID::Freedom,
            SkillType::BoundingBall => BuffID::BoundingBall,
            SkillType::Invulnerable => BuffID::Invulnerable,
            SkillType::BuffHeal => BuffID::Heal,
            SkillType::NanoStimPak => BuffID::StimPakSlot1,
            SkillType::ExtraBank => BuffID::ExtraBank,
            _ => return None,
        };

        Some(buff_id)
    }

    /// Like [`Skill::make_buff_instance`], but doesn't require the skill type
    /// itself to map to a buff. Needed for E.G.G.s and gumballs, which pick
    /// the buff slot themselves.
    pub fn make_buff_instance_forced(&self, ty: BuffType, level: usize) -> FFResult<BuffInstance> {
        if level > SKILL_LEVEL_MAX {
            return Err(FFError::build(
                Severity::Warning,
                format!("Skill level {} is above max of {}", level, SKILL_LEVEL_MAX),
            ));
        }

        let duration = if self.passive {
            None
        } else {
            self.durations[level]
        };
        Ok(BuffInstance::new(
            ty,
            self.values_a[level],
            self.values_b[level],
            self.values_c[level],
            duration,
        ))
    }

    pub fn make_buff_instance(&self, ty: BuffType, level: usize) -> FFResult<BuffInstance> {
        if level > SKILL_LEVEL_MAX {
            return Err(FFError::build(
                Severity::Warning,
                format!("Skill level {} is above max of {}", level, SKILL_LEVEL_MAX),
            ));
        }

        if self.get_buff_id().is_none() {
            return Err(FFError::build(
                Severity::Warning,
                format!(
                    "Skill type {:?} does not have an associated buff",
                    self.skill_type
                ),
            ));
        }

        let value = self.values_a[level];
        let sub_value = self.values_b[level];
        let special_value = self.values_c[level];
        let duration = if self.passive {
            None
        } else {
            self.durations[level]
        };

        let mut buff = BuffInstance::new(ty, value, sub_value, special_value, duration);
        buff.passive_aura = self.passive;
        Ok(buff)
    }
}

#[derive(Debug)]
pub enum BuffUpdate {
    Added(BuffID, BuffType, sTimeBuff),
    Changed(BuffID, BuffType, sTimeBuff),
    Removed(BuffID),
}
impl From<BuffUpdate> for sP_FE2CL_PC_BUFF_UPDATE {
    fn from(update: BuffUpdate) -> Self {
        match update {
            BuffUpdate::Added(buff_id, source, time_buff) => Self {
                eTBU: TimeBuffUpdate::Add as i32,
                eTBT: source as i32,
                eCSTB: buff_id as i32,
                TimeBuff: time_buff,
                iConditionBitFlag: 0, // set by caller based on active buffs
            },
            BuffUpdate::Changed(buff_id, source, time_buff) => Self {
                eTBU: TimeBuffUpdate::Change as i32,
                eTBT: source as i32,
                eCSTB: buff_id as i32,
                TimeBuff: time_buff,
                iConditionBitFlag: 0, // set by caller based on active buffs
            },
            BuffUpdate::Removed(buff_id) => Self {
                eTBU: TimeBuffUpdate::Del as i32,
                eTBT: unused!(),
                eCSTB: buff_id as i32,
                TimeBuff: unused!(),
                iConditionBitFlag: 0, // set by caller based on active buffs
            },
        }
    }
}

#[derive(Debug)]
pub enum BuffEffect {
    Infection { target: EntityID },
    HealEntity {
        target: EntityID,
        permille_max_hp: i32,
    },
    DamageEntity {
        target: EntityID,
        source: Option<EntityID>,
        damage: i32,
    },
    /// Damage expressed as a percentage of the target's max HP. Used by
    /// Bounding Ball, which drains a fixed fraction rather than a flat amount.
    DrainEntity {
        target: EntityID,
        source: Option<EntityID>,
        percent_max_hp: i32,
    },
}

#[derive(Debug, Clone)]
pub struct BuffInstance {
    ty: BuffType,
    value: i32,
    sub_value: Option<i32>,
    _special_value: Option<i32>,
    onset: Instant,
    expires: Option<Instant>,
    source: Option<EntityID>,
    passive_aura: bool,
}
/// How often a buff that does something over time (rather than just setting a
/// condition flag) actually does it.
const BUFF_EFFECT_INTERVAL: Duration = Duration::from_secs(2);
/// OpenFusion counts two 200 ms mob combat ticks per Drain proc.
const BOUNDING_BALL_INTERVAL: Duration = Duration::from_millis(400);
const BOUNDING_BALL_DRAIN_PERCENT: i32 = 2;
impl BuffInstance {
    pub fn new(
        ty: BuffType,
        value: i32,
        sub_value: Option<i32>,
        special_value: Option<i32>,
        duration: Option<Duration>,
    ) -> Self {
        let onset = Instant::now();
        let expires = duration.map(|d| onset + d);
        Self {
            ty,
            value,
            sub_value,
            _special_value: special_value,
            expires,
            onset,
            source: None,
            passive_aura: false,
        }
    }

    fn is_expired(&self) -> bool {
        if let Some(expires) = self.expires {
            Instant::now() >= expires
        } else {
            false
        }
    }

    pub fn set_source(&mut self, source: EntityID) {
        self.source = Some(source);
    }
}

#[derive(Debug, Clone)]
struct BuffStack {
    buffs: Vec<BuffInstance>,
    applied: bool,
    changed: bool,
    remove: bool,
    last_effect: Option<Instant>,
}
impl BuffStack {
    fn new(first_stack: BuffInstance) -> Self {
        Self {
            buffs: vec![first_stack],
            applied: false,
            changed: false,
            remove: false,
            last_effect: None,
        }
    }

    fn add_stack(&mut self, buff: BuffInstance) {
        self.buffs.push(buff);
        self.changed = true;
    }

    fn remove_stacks(&mut self, buff_type: Option<BuffType>) {
        if let Some(buff_type) = buff_type {
            self.buffs.retain(|b| b.ty != buff_type);
        } else {
            self.buffs.clear();
        }
        self.changed = true;
    }

    fn tick(
        &mut self,
        buff_id: BuffID,
        target: EntityID,
        updates: &mut Vec<BuffUpdate>,
        effects: &mut Vec<BuffEffect>,
    ) {
        // Expired stacks cannot proc or continue dominating the effective value
        // for one extra tick. A surviving weaker source needs a Change packet.
        let before = self.buffs.len();
        self.buffs.retain(|buff| !buff.is_expired());
        self.changed |= before != self.buffs.len();
        if !self.buffs.is_empty() {
            if !self.applied {
                self.on_stack_apply(buff_id, target);
                self.applied = true;
                self.changed = false;
                updates.push(BuffUpdate::Added(
                    buff_id,
                    self.get_dominant_type(buff_id),
                    (&*self).into(),
                ));
            }

            if self.changed {
                self.on_stack_change(buff_id, target);
                self.changed = false;
                updates.push(BuffUpdate::Changed(
                    buff_id,
                    self.get_dominant_type(buff_id),
                    (&*self).into(),
                ));
            }

            self.on_stack_tick(buff_id, target);
            self.tick_effects(buff_id, target, effects, Instant::now());
        }

        if self.buffs.is_empty() {
            self.on_stack_remove(buff_id, target);
            self.remove = true;
            updates.push(BuffUpdate::Removed(buff_id));
        }
    }

    fn tick_effects(
        &mut self,
        buff_id: BuffID,
        target: EntityID,
        effects: &mut Vec<BuffEffect>,
        now: Instant,
    ) {
        let mut interval = BUFF_EFFECT_INTERVAL;
        let effect = match buff_id {
            BuffID::Heal => {
                // E.G.G. healing uses the same per-thousand HP units as
                // HealHP. Use the authored repeat in tenths of a second.
                let Some(egg) = self.buffs.iter()
                    .filter(|buff| buff.ty == BuffType::Shiny)
                    .max_by_key(|buff| buff.value)
                else { return; };
                if let Some(ticks) = egg.sub_value.filter(|ticks| *ticks > 0) {
                    interval = Duration::from_millis(ticks as u64 * 100);
                }
                BuffEffect::HealEntity { target, permille_max_hp: egg.value }
            }
            BuffID::Infection => BuffEffect::Infection { target },
            BuffID::BoundingBall => {
                interval = BOUNDING_BALL_INTERVAL;
                BuffEffect::DrainEntity {
                    target,
                    source: self.get_last_source(),
                    percent_max_hp: BOUNDING_BALL_DRAIN_PERCENT,
                }
            }
            _ => return,
        };

        let mut scheduled = now;
        if let Some(last) = self.last_effect {
            if now < last + interval {
                return;
            }
            // The shard ticks at 8 Hz. Keeping Drain's deadline prevents each
            // 400 ms interval rounding up to 500 ms. Skip missed procs on stalls.
            if buff_id == BuffID::BoundingBall && now < last + interval * 2 {
                scheduled = last + interval;
            }
        }
        self.last_effect = Some(scheduled);
        effects.push(effect);
    }

    fn get_last_source(&self) -> Option<EntityID> {
        self.buffs.last().and_then(|buff| buff.source)
    }

    fn get_max_value(&self) -> i32 {
        self.buffs.iter().filter(|b| !b.is_expired()).map(|b| b.value).max().unwrap_or(0)
    }

    fn get_dominant_type(&self, buff_id: BuffID) -> BuffType {
        self.buffs
            .iter()
            .filter(|b| !b.is_expired())
            // The client knows the summoned Nano. Report the other source
            // when a timed Finders Keepers overlaps a detector of equal power.
            .max_by_key(|b| (b.value, buff_id == BuffID::MiniMapTreasure && b.ty == BuffType::Shiny))
            .map(|b| b.ty)
            .unwrap_or(BuffType::Nano)
    }

    fn get_expires(&self) -> Option<Instant> {
        // if any instance doesn't expire, then the whole buff doesn't expire.
        // otherwise, the buff expires when the last instance expires.
        if self.buffs.iter().any(|b| b.expires.is_none()) {
            None
        } else {
            self.buffs.iter().map(|b| b.expires.unwrap()).max()
        }
    }

    fn get_onset(&self) -> Instant {
        self.buffs
            .iter()
            .map(|b| b.onset)
            .min()
            .unwrap_or_else(Instant::now)
    }

    fn get_duration(&self) -> Option<Duration> {
        let onset = self.get_onset();
        self.get_expires()
            .map(|expires| expires.duration_since(onset))
    }

    fn on_stack_apply(&mut self, buff_id: BuffID, target: EntityID) {
        // do stuff
        log(
            Severity::Debug,
            &format!("Buff {:?} applied to {:?}", buff_id, target),
        );
    }

    fn on_stack_change(&mut self, buff_id: BuffID, target: EntityID) {
        // do stuff
        log(
            Severity::Debug,
            &format!("Buff {:?} changed on {:?}", buff_id, target),
        );
    }

    fn on_stack_remove(&mut self, buff_id: BuffID, target: EntityID) {
        // do stuff
        log(
            Severity::Debug,
            &format!("Buff {:?} removed from {:?}", buff_id, target),
        );
    }

    fn on_stack_tick(&mut self, buff_id: BuffID, target: EntityID) -> bool {
        // do stuff
        log(
            Severity::Debug,
            &format!("Buff {:?} ticked on {:?}", buff_id, target),
        );
        false
    }
}
impl From<&BuffStack> for sTimeBuff {
    fn from(stack: &BuffStack) -> Self {
        let now = Instant::now();
        Self {
            iTimeLimit: match stack.get_expires() {
                Some(expires) => expires.saturating_duration_since(now).as_millis() as u64,
                None => 0,
            },
            iTimeDuration: stack.get_duration().map_or(0, |d| d.as_millis() as u64),
            iTimeRepeat: unused!(),
            iValue: stack.get_max_value(),
            iConfirmNum: unused!(),
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct BuffContainer {
    buff_stacks: HashMap<BuffID, BuffStack>,
}
impl BuffContainer {
    pub fn add_buff(
        &mut self,
        buff_id: BuffID,
        mut buff: BuffInstance,
        source: Option<EntityID>,
    ) -> bool {
        if let Some(source) = source {
            buff.set_source(source);
        }

        match self.buff_stacks.entry(buff_id) {
            Entry::Occupied(mut entry) => {
                entry.get_mut().add_stack(buff);
                false
            }
            Entry::Vacant(entry) => {
                entry.insert(BuffStack::new(buff));
                true
            }
        }
    }

    pub fn remove_buff(&mut self, buff_id: BuffID, buff_type: Option<BuffType>) -> bool {
        if let Some(stack) = self.buff_stacks.get_mut(&buff_id) {
            stack.remove_stacks(buff_type);
            true
        } else {
            false
        }
    }

    pub fn sync_group_auras(&mut self, desired: &[(BuffID, BuffInstance, EntityID)]) {
        for (id, stack) in &mut self.buff_stacks {
            let before = stack.buffs.len();
            stack.buffs.retain(|old| !old.passive_aura || desired.iter().any(|(want_id, want, source)|
                want_id == id && old.source == Some(*source) && old.value == want.value));
            stack.changed |= before != stack.buffs.len();
        }
        for (id, buff, source) in desired {
            if self.buff_stacks.get(id).is_some_and(|stack| stack.buffs.iter().any(|old|
                old.passive_aura && old.source == Some(*source) && old.value == buff.value)) { continue; }
            let mut buff = buff.clone(); buff.passive_aura = true;
            self.add_buff(*id, buff, Some(*source));
        }
    }

    pub fn tick(&mut self, target: EntityID, effects: &mut Vec<BuffEffect>) -> Vec<BuffUpdate> {
        let mut updates = Vec::new();
        for (buff_id, buff_stack) in self.buff_stacks.iter_mut() {
            buff_stack.tick(*buff_id, target, &mut updates, effects);
        }

        self.buff_stacks.retain(|_, buff_stack| !buff_stack.remove);
        updates
    }

    pub fn has_buff(&self, buff_id: BuffID, buff_type: Option<BuffType>) -> bool {
        match buff_type {
            Some(buff_type) => self.buff_stacks.get(&buff_id)
                .is_some_and(|stack| stack.buffs.iter().any(|b| b.ty == buff_type && !b.is_expired())),
            None => self.buff_stacks.get(&buff_id).is_some_and(|stack| stack.buffs.iter().any(|b| !b.is_expired())),
        }
    }

    pub fn get_buff_value(&self, buff_id: BuffID) -> Option<i32> {
        self.buff_stacks
            .get(&buff_id)
            .filter(|stack| stack.buffs.iter().any(|b| !b.is_expired()))
            .map(|stack| stack.get_max_value())
    }

    /// Drops every buff. Like [`BuffContainer::remove_buff`], the stacks go
    /// away (and are reported) on the next tick.
    pub fn clear(&mut self) {
        for buff_stack in self.buff_stacks.values_mut() {
            buff_stack.remove_stacks(None);
        }
    }

    pub fn get_bit_flags(&self) -> i32 {
        // Stacks count from the moment they are added or emptied, not the
        // next tick, so skill results carry the new condition like
        // OpenFusion's getCompositeCondition().
        let mut flags = 0;
        for (buff_id, buff_stack) in &self.buff_stacks {
            if buff_stack.buffs.iter().any(|b| !b.is_expired()) {
                flags |= 1 << (*buff_id as i32 - 1);
            }
        }
        flags
    }
}

/// Refresh source-owned group passives before entity ticks. Active casts and
/// item/egg buffs are not touched. Membership follows OpenFusion group targeting;
/// cross-instance targets cannot receive the aura.
pub fn refresh_group_auras(state: &mut ShardServerState) {
    let ids: Vec<_> = state.entity_map.get_player_ids().collect();
    let mut desired: HashMap<i32, Vec<(BuffID, BuffInstance, EntityID)>> = HashMap::new();
    for &caster_id in &ids {
        let Ok(caster) = state.get_player(caster_id) else { continue; };
        let Some(nano) = caster.get_active_nano() else { continue; };
        if nano.get_stamina() <= 0 { continue; }
        let Some(skill) = caster.active_nano_skill() else { continue; };
        if !skill.passive { continue; }
        let Some(buff_id) = skill.get_buff_id() else { continue; };
        if let Ok(own) = skill.make_buff_instance(BuffType::Nano, caster.get_nano_skill_level()) {
            desired.entry(caster_id).or_default().push((buff_id, own, EntityID::Player(caster_id)));
        }
        if caster.is_dead() || skill.target_type != TargetType::CasterPC { continue; }
        let Some(group_id) = caster.get_group_id() else { continue; };
        let Ok(buff) = skill.make_buff_instance(BuffType::GroupNano, caster.get_nano_skill_level()) else { continue; };
        let Some(group) = state.groups.get(&group_id) else { continue; };
        for id in group.get_member_ids() {
            let EntityID::Player(target_id) = *id else { continue; };
            if target_id == caster_id { continue; }
            let Ok(target) = state.get_player(target_id) else { continue; };
            if target.is_dead() || target.instance_id != caster.instance_id { continue; }
            desired.entry(target_id).or_default().push((buff_id, buff.clone(), EntityID::Player(caster_id)));
        }
    }
    for id in ids {
        if let Ok(player) = state.get_player_mut(id) {
            player.sync_group_auras(desired.get(&id).map(Vec::as_slice).unwrap_or(&[]));
        }
    }
}

#[derive(Clone, Copy)]
struct BasicAttack {
    power: i32,
    crit_chance: Option<f32>,
    crit_multiplier: i32,
    rocket_bonus: f64,
    attack_style: Option<CombatStyle>,
    charged: bool,
}

impl BasicAttack {
    fn for_weapon(mut self, mode: Option<WeaponTargetMode>, fourth_melee: bool, broken: bool) -> Self {
        const RIFLE_CRIT_CHANCE: f32 = 0.10;
        match mode {
            Some(WeaponTargetMode::Melee) if fourth_melee => {
                self.crit_chance = Some(1.0);
                self.crit_multiplier = 3;
            }
            Some(WeaponTargetMode::Melee | WeaponTargetMode::Pistol |
                WeaponTargetMode::Shotgun | WeaponTargetMode::Sniper) if broken => {
                self.crit_chance = Some(1.0);
            }
            Some(WeaponTargetMode::Melee) => self.crit_chance = None,
            Some(WeaponTargetMode::Sniper) => self.crit_chance = Some(RIFLE_CRIT_CHANCE),
            _ => {}
        }
        self
    }
}

/// NPC attacks use the default. Player attacks carry the weapon family and
/// projectiles preserve their original power and effect until detonation.
#[derive(Default, Clone, Copy)]
pub struct AttackContext {
    pub weapon: Option<WeaponTargetMode>,
    /// Extra fraction of final damage, capped at one at the weapon's full range.
    pub rocket_bonus: f64,
    /// Overrides the attacker's own (single-target, multi-target) power.
    pub power: Option<(i32, i32)>,
    /// Bullet slot and descriptor, when this attack is a projectile detonating.
    pub projectile: Option<(i8, sPCBullet)>,
    /// The GM-only 0104 ATTACK_CHARs request preserves mixed target namespaces.
    pub char_targets: bool,
}

/// Everything a skill handler needs to know about whoever cast it. Snapshotted
/// up front because the caster and the target can be the same entity, and we
/// can only hold one mutable borrow of the entity map at a time.
#[derive(Debug, Clone, Copy)]
struct CasterInfo {
    id: EntityID,
    char_type: CharType,
    level: i16,
    max_hp: i32,
    damage_scale: Option<DamageScale>,
    /// Where a Recall skill sends people. Only players have one.
    recall: Option<(InstanceID, Position)>,
}

struct SkillCast {
    skill: &'static Skill,
    level: usize,
    caster: CasterInfo,
}

/// Update spatial interest after releasing the skill target's mutable borrow.
#[derive(Debug)]
struct RecallWarp {
    player_id: i32,
    instance_id: InstanceID,
    position: Position,
}

pub fn do_basic_attack(
    attacker_id: EntityID,
    target_ids: &[EntityID],
    charged: bool,
    ctx: AttackContext,
    state: &mut ShardServerState,
) -> FFResult<()> {
    const CRIT_CHANCE: f32 = 0.05;

    let mut fourth_melee = false;
    if let EntityID::Player(pc_id) = attacker_id {
        let player = state.get_player_mut(pc_id)?;
        fourth_melee = ctx.weapon == Some(WeaponTargetMode::Melee) && player.melee_hits == 3;
        if let Some(eid) = target_ids.first() {
            // last_attacked_by is used by scripts as an indicator
            // of who the player is in combat with
            player.target = Some(*eid);
        }
    }

    let attacker = state.get_combatant(attacker_id)?;
    let damage_scale = attacker.as_any().downcast_ref::<Player>().and_then(Player::outgoing_damage_scale);
    let mut attacker_client = attacker.get_client();

    let (single_power, multi_power) = ctx
        .power
        .unwrap_or((attacker.get_single_power(), attacker.get_multi_power()));
    let power = if target_ids.len() == 1 {
        single_power
    } else {
        multi_power
    };
    let basic_attack = BasicAttack {
        power,
        crit_chance: Some(CRIT_CHANCE),
        crit_multiplier: 2,
        rocket_bonus: ctx.rocket_bonus,
        attack_style: attacker.get_style(),
        charged,
    };
    // OpenFusion pcAttackChars applies the GM player-versus-player formula
    // without Nano RPS or the NPC level difficulty term.
    let pc_vs_player_attack = BasicAttack {
        attack_style: None, ..basic_attack
    };
    // OpenFusion Combat::npcAttackPc: a mob hits a player with its table power
    // alone, no weapon boost, no nano-style RPS and no difficulty term. A flat
    // power bonus overwhelms low-level players (level-2 power 198 became 648).
    let npc_attacker = match attacker_id {
        EntityID::NPC(npc_id) => Some(state.get_npc(npc_id)?),
        _ => None,
    };
    let npc_vs_player_attack = npc_attacker.map(|npc| BasicAttack {
        power: npc.get_table_power(),
        attack_style: None,
        charged: false,
        ..basic_attack
    });
    // OpenFusion Combat::escortAttackNpc scales support damage to the owner's
    // single-target power. Several delivery NPCs have no table power at all.
    let escort_owner = npc_attacker
        .and_then(|npc| npc.mission_escort.as_ref())
        .filter(|escort| escort.follows)
        .map(|escort| escort.player_id);
    let escort_attack = if let Some(owner) = escort_owner {
        Some(BasicAttack {
            power: (state.get_player(owner)?.get_single_power() / 3).max(1),
            crit_chance: None,
            attack_style: None,
            charged: false,
            ..basic_attack
        })
    } else {
        None
    };

    let mut pc_attack_results = Vec::new();
    let mut npc_attack_results = Vec::new();
    let now = Instant::now();
    for target_id in target_ids {
        let broken = match target_id {
            EntityID::NPC(id) if ctx.weapon.is_some() && ctx.projectile.is_none() =>
                state.get_npc(*id).is_ok_and(|npc| npc.armor_broken(now)),
            _ => false,
        };
        let target = match state.get_combatant_mut(*target_id) {
            Ok(target) => target,
            Err(e) => {
                log_error(e);
                continue;
            }
        };
        if target.is_dead() {
            log(
                Severity::Warning,
                &format!(
                    "{:?} tried to attack dead target {:?}",
                    attacker_id, target_id
                ),
            );
            continue;
        }
        if npc_vs_player_attack.is_some() && target.hidden_from_mobs() {
            continue;
        }
        let (attack, difficulty) = match (npc_vs_player_attack, escort_attack, target_id) {
            (Some(attack), _, EntityID::Player(_)) => (attack, Some(0)),
            (_, Some(attack), EntityID::NPC(_)) => (attack, Some(0)),
            (_, _, EntityID::Player(_)) if ctx.char_targets => (pc_vs_player_attack, Some(0)),
            _ => (basic_attack, None),
        };
        let attack = attack.for_weapon(ctx.weapon, fourth_melee, broken);
        let result = handle_basic_attack(attacker_id, target, &attack, difficulty, damage_scale);
        match target_id {
            EntityID::Player(_) => pc_attack_results.push(result),
            EntityID::NPC(id) => {
                // Keep the escort as the live aggro target and packet attacker.
                // Freeze kill credit before the escort can leave its group or
                // change owners between this hit and Lua's begin_death.
                if result.iHP == 0 {
                    if let Some(owner) = escort_owner {
                        state.get_npc_mut(*id)?.last_attacked_by = Some(EntityID::Player(owner));
                    }
                }
                if ctx.weapon == Some(WeaponTargetMode::Grenade) && result.iDamage > 0 && result.iHP > 0 {
                    state.get_npc_mut(*id)?.break_armor(now);
                }
                npc_attack_results.push(result);
            }
            _ => unreachable!(),
        }
    }

    // One connected swing advances the combo once, even if it hit three targets.
    if let (EntityID::Player(id), Some(WeaponTargetMode::Melee)) = (attacker_id, ctx.weapon) {
        if pc_attack_results.iter().chain(&npc_attack_results).any(|hit| hit.iDamage > 0) {
            let player = state.get_player_mut(id)?;
            player.melee_hits = (player.melee_hits + 1) % 4;
        }
    }

    let pc_count = pc_attack_results.len();
    let npc_count = npc_attack_results.len();
    if pc_count == 0 && npc_count == 0 {
        return Ok(());
    }

    if ctx.char_targets {
        let EntityID::Player(pc_id) = attacker_id else { unreachable!() };
        let count = pc_count + npc_count;
        let mut response = PacketBuilder::new(P_FE2CL_PC_ATTACK_CHARs_SUCC).with(&sP_FE2CL_PC_ATTACK_CHARs_SUCC {
            iBatteryW: state.get_player(pc_id)?.get_weapon_boosts() as i32, iTargetCnt: count as i32,
        });
        let mut broadcast = PacketBuilder::new(P_FE2CL_PC_ATTACK_CHARs).with(&sP_FE2CL_PC_ATTACK_CHARs {
            iPC_ID: pc_id, iTargetCnt: count as i32,
        });
        for result in pc_attack_results.iter().chain(npc_attack_results.iter()) {
            response.push(result); broadcast.push(result);
        }
        if let Some(client) = attacker_client { client.send_payload(response.build()?); }
        let broadcast = broadcast.build()?;
        state.entity_map.for_each_around(attacker_id, |client| client.send_payload(broadcast.clone()));
        return Ok(());
    }

    let battery_w = if let EntityID::Player(pc_id) = attacker_id {
        Some(state.get_player(pc_id).unwrap().get_weapon_boosts() as i32)
    } else {
        None
    };

    // PC targets
    let pc_bcast = if pc_count > 0 {
        // attacker response (PC attackers only)
        if let (EntityID::Player(_), Some(bw), Some(client)) =
            (attacker_id, battery_w, attacker_client.as_mut())
        {
            let mut resp = PacketBuilder::new(P_FE2CL_PC_ATTACK_CHARs_SUCC).with(
                &sP_FE2CL_PC_ATTACK_CHARs_SUCC {
                    iBatteryW: bw,
                    iTargetCnt: pc_count as i32,
                },
            );

            for r in &pc_attack_results {
                resp.push(r);
            }

            if let Some(resp) = log_if_failed(resp.build()) {
                client.send_payload(resp)
            }
        }

        // broadcast
        let mut bcast = match attacker_id {
            EntityID::Player(pc_id) => {
                PacketBuilder::new(P_FE2CL_PC_ATTACK_CHARs).with(&sP_FE2CL_PC_ATTACK_CHARs {
                    iPC_ID: pc_id,
                    iTargetCnt: pc_count as i32,
                })
            }
            EntityID::NPC(npc_id) => {
                PacketBuilder::new(P_FE2CL_NPC_ATTACK_PCs).with(&sP_FE2CL_NPC_ATTACK_PCs {
                    iNPC_ID: npc_id,
                    iPCCnt: pc_count as i32,
                })
            }
            _ => unreachable!(),
        };

        for r in &pc_attack_results {
            bcast.push(r);
        }

        Some(bcast.build()?)
    } else {
        None
    };

    // NPC targets
    let npc_bcast = if npc_count > 0 {
        if let (EntityID::Player(pc_id), Some((bullet_id, bullet))) = (attacker_id, ctx.projectile)
        {
            // A detonating projectile uses one packet for both the shooter and
            // the onlookers. The client's rocket-hit packet doesn't render
            // properly, so grenade-hit is used for both kinds, same as
            // OpenFusion.
            let mut pkt = PacketBuilder::new(P_FE2CL_PC_GRENADE_STYLE_HIT).with(
                &sP_FE2CL_PC_GRENADE_STYLE_HIT {
                    iPC_ID: pc_id,
                    iBulletID: bullet_id,
                    Bullet: bullet,
                    iTargetCnt: npc_count as i32,
                },
            );
            for r in &npc_attack_results {
                pkt.push(r);
            }
            let pkt = pkt.build()?;
            if let Some(client) = attacker_client.as_mut() {
                client.send_payload(pkt.clone());
            }
            Some(pkt)
        } else {
            // attacker response (PC attackers only)
            if let (EntityID::Player(_), Some(bw), Some(client)) =
                (attacker_id, battery_w, attacker_client.as_mut())
            {
                let mut resp = PacketBuilder::new(P_FE2CL_PC_ATTACK_NPCs_SUCC).with(
                    &sP_FE2CL_PC_ATTACK_NPCs_SUCC {
                        iBatteryW: bw,
                        iNPCCnt: npc_count as i32,
                    },
                );

                for r in &npc_attack_results {
                    resp.push(r);
                }

                if let Some(resp) = log_if_failed(resp.build()) {
                    client.send_payload(resp);
                }
            }

            // broadcast
            let mut bcast = match attacker_id {
                EntityID::Player(pc_id) => {
                    PacketBuilder::new(P_FE2CL_PC_ATTACK_NPCs).with(&sP_FE2CL_PC_ATTACK_NPCs {
                        iPC_ID: pc_id,
                        iNPCCnt: npc_count as i32,
                    })
                }
                EntityID::NPC(npc_id) => {
                    PacketBuilder::new(P_FE2CL_NPC_ATTACK_CHARs).with(&sP_FE2CL_NPC_ATTACK_CHARs {
                        iNPC_ID: npc_id,
                        iTargetCnt: npc_count as i32,
                    })
                }
                _ => unreachable!(),
            };

            for r in &npc_attack_results {
                bcast.push(r);
            }

            Some(bcast.build()?)
        }
    } else {
        None
    };

    state.entity_map.for_each_around(attacker_id, |c| {
        if let Some(pkt) = &pc_bcast {
            c.send_payload(pkt.clone());
        }
        if let Some(pkt) = &npc_bcast {
            c.send_payload(pkt.clone());
        }
    });

    Ok(())
}

pub fn do_skill(
    caster_id: EntityID,
    target_ids: &[EntityID],
    skill: &'static Skill,
    level: usize,
    state: &mut ShardServerState,
) -> FFResult<Vec<SkillResult>> {
    if level > SKILL_LEVEL_MAX {
        return Err(FFError::build(
            Severity::Warning,
            format!("Skill level {} is above max of {}", level, SKILL_LEVEL_MAX),
        ));
    }

    let caster = state.get_combatant(caster_id)?;

    log(
        Severity::Debug,
        &format!(
            "{} used skill {:?} on targets {:?}",
            caster, skill.skill_type, target_ids
        ),
    );

    // Unstable Power shares Recall's packed self-move result but picks a landing
    // inside the caster's current instance instead of consulting a saved beacon.
    const UNSTABLE_POWER: i16 = 287;
    const SKYFALL: i16 = 288;
    const SKYFALL_HEIGHT_CM: i32 = 15_000;
    let player = caster.as_any().downcast_ref::<Player>();
    let recall = player.and_then(|player| {
        let power = player.active_nano_skill_id();
        if skill.skill_type == SkillType::Recall && matches!(power, Some(UNSTABLE_POWER | SKYFALL)) {
            let instance = player.get_instance_id();
            crate::tabledata::tdata_get().unstable_destination(player.get_position(), instance.map_num)
                .map(|mut point| {
                    if power == Some(SKYFALL) {
                        point.z += SKYFALL_HEIGHT_CM;
                    }
                    (instance, point)
                })
        } else {
            player.get_recall_point().map(|p| (p.instance_id,p.position))
        }
    });

    if matches!(skill.skill_type, SkillType::Recall | SkillType::RecallGroup) && recall.is_none() {
        return Err(FFError::build(Severity::Warning, "No registered Recall Point in this instance".into()));
    }

    let skill_cast = SkillCast {
        skill,
        level,
        caster: CasterInfo {
            id: caster_id,
            char_type: caster.get_char_type(),
            level: caster.get_level(),
            max_hp: caster.get_max_hp(),
            damage_scale: player.and_then(Player::outgoing_damage_scale),
            recall,
        },
    };

    let mut skill_results = Vec::new();
    let mut warps = Vec::new();
    for target_id in target_ids {
        let target = match state.get_combatant_mut(*target_id) {
            Ok(target) => target,
            Err(e) => {
                log_error(e);
                continue;
            }
        };

        if matches!(caster_id, EntityID::NPC(_)) && target.hidden_from_mobs() {
            continue;
        }
        // Group resurrection is the one skill that's supposed to hit a dead
        // target. (Plain Phoenix is a buff that revives its holder later.)
        let revives = matches!(skill.skill_type, SkillType::PhoenixGroup);
        if target.is_dead() && !revives {
            log(
                Severity::Warning,
                &format!(
                    "{:?} tried to use skill {:?} on dead target {:?}",
                    caster_id, skill.skill_type, target_id
                ),
            );
            continue;
        }

        match handle_skill_cast(target, &skill_cast) {
            Ok((skill_result, warp)) => {
                if let Some(skill_result) = skill_result {
                    skill_results.push(skill_result);
                }
                if let Some(warp) = warp {
                    warps.push(warp);
                }
            }
            Err(e) => log_error(e),
        }
    }

    for warp in warps {
        let player = state.get_player_mut(warp.player_id)?;
        let pos = warp.position;
        player.set_position(pos);
        player.set_instance_id(warp.instance_id);
        let chunk = player.get_chunk_coords();
        let client = player.get_client();
        let id = EntityID::Player(warp.player_id);
        state.entity_map.update(id, Some(chunk), true);
        // Other members receive their Move trailer in the group broadcast.
        if id == caster_id {
            if let Some(client) = client {
                client.send_packet(P_FE2CL_REP_PC_GOTO_SUCC, &sP_FE2CL_REP_PC_GOTO_SUCC {
                    iX: pos.x,
                    iY: pos.y,
                    iZ: pos.z,
                });
            }
        }
    }

    // Apply caster healing after releasing the target borrow and serialize
    // actual capped healing and caster HP for each accepted Leech result.
    for result in &mut skill_results {
        if let SkillResult::Leech(leech) = result {
            if let Ok(caster) = state.get_combatant_mut(caster_id) {
                let amount = leech.heal.iHealHP;
                leech.heal.iHealHP = caster.heal(amount);
                leech.heal.iHP = caster.get_hp();
            }
        }
    }

    Ok(skill_results)
}

/// Applies a single skill's buff to one combatant, outside of the nano skill
/// pipeline. Used by gumballs, E.G.G.s and anything else that hands out a
/// timed effect without a caster/target relationship.
pub fn apply_skill_buff(
    target: &mut dyn Combatant,
    skill: &'static Skill,
    level: usize,
    buff_type: BuffType,
    buff_id_override: Option<BuffID>,
    source: Option<EntityID>,
) -> FFResult<BuffID> {
    let buff_id = buff_id_override
        .or_else(|| skill.get_buff_id())
        .ok_or_else(|| {
            FFError::build(
                Severity::Warning,
                format!("Skill type {:?} has no associated buff", skill.skill_type),
            )
        })?;
    let buff = skill.make_buff_instance_forced(buff_type, level)?;
    target.apply_buff(buff_id, buff, source);
    Ok(buff_id)
}

/// Random inputs to one damage roll, split out so tests can pin them.
#[derive(Debug, Clone, Copy)]
struct DamageRolls {
    /// Variance in whole percent, 0..40 (OpenFusion `Rand::rand(40)`).
    variance: i32,
    crit: bool,
}

impl DamageRolls {
    fn roll(crit_chance: Option<f32>) -> Self {
        let mut rng = rand::thread_rng();
        Self {
            variance: rng.gen_range(0..40),
            crit: crit_chance.is_some_and(|chance| rng.gen::<f32>() < chance),
        }
    }
}

/// OpenFusion base damage with player weapon bonuses applied after defense.
fn calculate_damage(
    attack: &BasicAttack,
    defense: i32,
    defense_style: Option<CombatStyle>,
    difficulty: i16,
    rolls: DamageRolls,
) -> (i32, bool) {
    let BasicAttack {
        power: attack,
        crit_multiplier,
        rocket_bonus,
        attack_style,
        charged,
        ..
    } = attack;

    // base damage + variability
    if attack + defense == 0 {
        // divide-by-0 check
        return (0, false);
    }
    let mut damage = attack * attack / (attack + defense);
    damage = std::cmp::max(
        10 + attack / 10,
        damage - (defense - attack / 6) * difficulty as i32 / 100,
    );
    damage = damage * (rolls.variance + 80) / 100;

    // rock-paper-scissors
    let rps = do_rps(attack_style, &defense_style);
    match rps {
        RpsResult::Win => {
            damage = damage * 5 / 4;
        }
        RpsResult::Lose => {
            damage = damage * 4 / 5;
        }
        RpsResult::Draw => {}
    };

    // boost
    if *charged {
        damage = damage * 5 / 4;
    }

    // Scale damage after defense and the level floor, not the attack stat.
    if *rocket_bonus > 0.0 {
        damage += (f64::from(damage) * rocket_bonus) as i32;
    }
    if rolls.crit {
        damage *= crit_multiplier;
    }

    (damage, rolls.crit)
}

/// `difficulty` overrides the default level term (the target's level).
fn handle_basic_attack(
    from: EntityID,
    to: &mut dyn Combatant,
    attack: &BasicAttack,
    difficulty: Option<i16>,
    damage_scale: Option<DamageScale>,
) -> sAttackResult {
    let defense = to.get_defense();
    let defense_style = to.get_style();
    let difficulty = difficulty.unwrap_or_else(|| to.get_level());
    let rolls = DamageRolls::roll(attack.crit_chance);
    let (damage, crit) = calculate_damage(attack, defense, defense_style, difficulty, rolls);
    let dealt = deal_damage(from, to, damage, damage_scale);

    let mut hit_flag = HF_BIT_NORMAL as i8;
    if crit {
        hit_flag |= HF_BIT_CRITICAL as i8;
    }

    sAttackResult {
        eCT: to.get_char_type() as i32,
        iID: match to.get_id() {
            EntityID::Player(id) => id,
            EntityID::NPC(id) => id,
            _ => unreachable!(),
        },
        bProtected: unused!(),
        iDamage: dealt,
        iHP: to.get_hp(),
        iHitFlag: hit_flag,
    }
}

fn deal_damage(from: EntityID, to: &mut dyn Combatant, damage: i32, scale: Option<DamageScale>) -> i32 {
    let adjusted = match (scale, to.get_id()) {
        (Some(scale), EntityID::NPC(_)) => scale.apply(damage),
        _ => damage,
    };
    to.take_damage(adjusted, Some(from))
}

fn handle_skill_cast(
    to: &mut dyn Combatant,
    cast: &SkillCast,
) -> FFResult<(Option<SkillResult>, Option<RecallWarp>)> {
    if cast.skill.passive {
        return Err(FFError::build(
            Severity::Warning,
            format!(
                "Passive skill {:?} was cast, should not happen",
                cast.skill.skill_type
            ),
        ));
    }

    let from = cast.caster.id;
    let level = cast.level;
    let value_a = cast.skill.values_a[level];
    let target_id = entity_id_to_raw(to.get_id());
    let target_ct = to.get_char_type() as i32;

    let result = match cast.skill.skill_type {
        // Abilities::handleSkillDamage scales in double precision before
        // truncating. Using f32 changes several real Nano hits by one HP.
        SkillType::Damage
        | SkillType::CorruptionAttack
        | SkillType::CorruptionAttackWin
        | SkillType::CorruptionAttackLose => {
            let scaling = if cast.caster.char_type == CharType::Player {
                f64::from(cast.caster.max_hp.max(to.get_max_hp())) / 1000.0
            } else {
                f64::from(cast.caster.max_hp) / 1500.0
            };
            let damage = (f64::from(value_a) * scaling) as i32;
            let dealt = deal_damage(from, to, damage, cast.caster.damage_scale);

            (
                Some(SkillResult::Damage(sSkillResult_Damage {
                    eCT: target_ct,
                    iID: target_id,
                    bProtected: (dealt <= 0) as i32,
                    iDamage: dealt,
                    iHP: to.get_hp(),
                })),
                None,
            )
        }

        SkillType::HealHP | SkillType::ReturnHomeHeal => {
            let scaling = f64::from(to.get_max_hp()) / 1000.0;
            let heal = (f64::from(value_a) * scaling) as i32;
            let healed = to.heal(heal);

            (
                Some(SkillResult::HealHP(sSkillResult_Heal_HP {
                    eCT: target_ct,
                    iID: target_id,
                    iHealHP: healed,
                    iHP: to.get_hp(),
                })),
                None,
            )
        }

        // Crowd control. Freedom blocks all of it.
        SkillType::KnockDown | SkillType::Sleep | SkillType::Snare | SkillType::Stun => {
            // zero damage, but enough to take aggro
            to.take_damage(0, Some(from));

            let blocked = to.has_buff(BuffID::Freedom, None) || to.has_buff(BuffID::Invulnerable, None);
            let mut duration_ms = 0;
            if !blocked {
                if let Some(buff_id) = cast.skill.get_buff_id() {
                    let buff = cast.skill.make_buff_instance(BuffType::Nano, level)?;
                    duration_ms = cast.skill.durations[level].map_or(0, |d| d.as_millis() as i32);
                    to.apply_buff(buff_id, buff, Some(from));
                }
            }

            (
                Some(SkillResult::DamageAndDebuff(sSkillResult_Damage_N_Debuff {
                    eCT: target_ct,
                    iID: target_id,
                    bProtected: blocked as i32,
                    // the client renders the debuff duration in this field
                    // rather than an actual damage number
                    iDamage: duration_ms / 1000,
                    iHP: to.get_hp(),
                    iStamina: get_nano_stamina(to),
                    bNanoDeactive: unused!(),
                    iConditionBitFlag: to.get_condition_bit_flag(),
                })),
                None,
            )
        }

        // Type 30 has a 36-byte heal+damage trailer, not Damage's 20 bytes.
        SkillType::BloodSucking => {
            let heal = value_a;
            let dealt = deal_damage(from, to, heal * 2, cast.caster.damage_scale);
            (Some(SkillResult::Leech(SkillResultLeech {
                heal: sSkillResult_Heal_HP { eCT: cast.caster.char_type as i32,
                    iID: entity_id_to_raw(from), iHealHP: heal, iHP: 0 },
                damage: sSkillResult_Damage { eCT: target_ct, iID: target_id,
                    bProtected: (dealt <= 0) as i32, iDamage: dealt, iHP: to.get_hp() },
            })), None)
        }

        // Battery drain only means anything against players.
        SkillType::BatteryDrain => {
            let Some(player) = to.as_any_mut().downcast_mut::<crate::entity::Player>() else {
                return Ok((None, None));
            };

            let scaling = (18 + cast.caster.level as i32) as f32 / 36.0;
            let blocked = player.has_buff(BuffID::ProtectBattery, None);
            let (drain_w, drain_n) = if blocked {
                (0, 0)
            } else {
                let boosts = player.get_weapon_boosts();
                let potions = player.get_nano_potions();
                let drain_w = ((value_a as f32 * scaling) as u32).min(boosts);
                let drain_n = ((cast.skill.values_b[level].unwrap_or(0) as f32 * scaling) as u32)
                    .min(potions);
                player.set_weapon_boosts(boosts - drain_w);
                player.set_nano_potions(potions - drain_n);
                (drain_w, drain_n)
            };

            let stamina = player.get_active_nano().map_or(0, |n| n.get_stamina());
            (
                Some(SkillResult::BatteryDrain(sSkillResult_BatteryDrain {
                    eCT: target_ct,
                    iID: target_id,
                    bProtected: blocked as i32,
                    iDrainW: drain_w as i32,
                    iBatteryW: player.get_weapon_boosts() as i32,
                    iDrainN: drain_n as i32,
                    iBatteryN: player.get_nano_potions() as i32,
                    iStamina: stamina,
                    bNanoDeactive: (stamina <= 0) as i32,
                    iConditionBitFlag: player.get_condition_bit_flag(),
                })),
                None,
            )
        }

        // Group recall: everyone gets sent to the caster's recall point.
        SkillType::Recall | SkillType::RecallGroup => {
            let Some((instance_id, pos)) = cast.caster.recall else {
                return Ok((None, None));
            };

            let EntityID::Player(player_id) = to.get_id() else {
                return Ok((None, None));
            };
            let movement = (to.get_id() != from).then_some(SkillResult::Move(sSkillResult_Move {
                eCT: target_ct,
                iID: target_id,
                iMapNum: instance_id.map_num as i32,
                iMoveX: pos.x,
                iMoveY: pos.y,
                iMoveZ: pos.z,
            }));
            (movement, Some(RecallWarp { player_id, instance_id, position: pos }))
        }

        SkillType::PhoenixGroup => {
            // A real cast authorizes the later HereByPhoenixGroup request.
            // The authorization is one-shot and cannot be forged by the client.
            if !to.is_dead() { return Ok((None, None)); }
            let authorization = BuffInstance::new(BuffType::GroupNano, 0, None, None,
                Some(Duration::from_secs(10)));
            to.apply_buff(BuffID::Phoenix, authorization, Some(from));
            (
                Some(SkillResult::Resurrect(sSkillResult_Resurrect {
                    eCT: target_ct,
                    iID: target_id,
                    iRegenHP: to.get_max_hp() / 2,
                })),
                None,
            )
        }

        SkillType::HealStamina => {
            let healed = heal_nano_stamina(to, value_a as i16);
            (
                Some(SkillResult::HealStamina(sSkillResult_Heal_Stamina {
                    eCT: target_ct,
                    iID: target_id,
                    iHealNanoStamina: healed,
                    Nano: get_nano_proto(to),
                })),
                None,
            )
        }

        // Trade HP for nano stamina.
        SkillType::StaminaSelf => {
            let hp_cost = (to.get_max_hp() * value_a) / 1000;
            let taken = to.take_damage(hp_cost, None);
            let healed =
                heal_nano_stamina(to, cast.skill.values_b[level].unwrap_or(value_a) as i16);
            (
                Some(SkillResult::StaminaSelf(sSkillResult_Stamina_Self {
                    eCT: target_ct,
                    iID: target_id,
                    iReduceHP: taken,
                    iHP: to.get_hp(),
                    iHealNanoStamina: healed,
                    Nano: get_nano_proto(to),
                })),
                None,
            )
        }

        // These powers move the caster through the client movement controller.
        SkillType::RetroRocketSelf | SkillType::Dash => (None, None),

        other => {
            // everything else is a plain (de)buff: set the condition flag and
            // let the client apply its own effect
            let Some(buff_id) = cast.skill.get_buff_id() else {
                return Err(FFError::build(
                    Severity::Warning,
                    format!("Skill type {:?} is not implemented", other),
                ));
            };

            let applied = if to.has_buff(BuffID::Invulnerable, None) && is_debuff(other) {
                false
            } else {
                let buff_type = if to.get_id() == from {
                    BuffType::Nano
                } else {
                    BuffType::GroupNano
                };
                let buff = cast.skill.make_buff_instance(buff_type, level)?;
                let added = to.apply_buff(buff_id, buff, Some(from));
                if added && buff_id == BuffID::BoundingBall {
                    // Drain wakes the mob and takes aggro on application.
                    to.take_damage(0, Some(from));
                }
                true
            };

            (
                Some(SkillResult::Buff(sSkillResult_Buff {
                    eCT: target_ct,
                    iID: target_id,
                    bProtected: !applied as i32,
                    iConditionBitFlag: to.get_condition_bit_flag(),
                })),
                None,
            )
        }
    };

    Ok(result)
}

/// True for skill types that hurt the target, which Invulnerable blocks.
fn is_debuff(skill_type: SkillType) -> bool {
    matches!(
        skill_type,
        SkillType::Snare
            | SkillType::Sleep
            | SkillType::Stun
            | SkillType::KnockDown
            | SkillType::KnockBack
            | SkillType::InfectionDamage
            | SkillType::WeaponSlow
            | SkillType::BoundingBall
    )
}

fn entity_id_to_raw(id: EntityID) -> i32 {
    match id {
        EntityID::Player(id) | EntityID::NPC(id) | EntityID::Slider(id) | EntityID::Egg(id) => id,
    }
}

fn get_nano_stamina(target: &dyn Combatant) -> i16 {
    target
        .as_any()
        .downcast_ref::<crate::entity::Player>()
        .and_then(|p| p.get_active_nano())
        .map_or(0, |n| n.get_stamina())
}

fn get_nano_proto(target: &dyn Combatant) -> sNano {
    target
        .as_any()
        .downcast_ref::<crate::entity::Player>()
        .and_then(|p| p.get_active_nano())
        .into_proto()
}

fn heal_nano_stamina(target: &mut dyn Combatant, amount: i16) -> i16 {
    let Some(player) = target.as_any_mut().downcast_mut::<crate::entity::Player>() else {
        return 0;
    };
    let Some(nano) = player.get_active_nano_mut() else {
        return 0;
    };
    let before = nano.get_stamina();
    nano.set_stamina(before + amount);
    nano.get_stamina() - before
}

enum RpsResult {
    Win,
    Lose,
    Draw,
}
fn do_rps(us: &Option<CombatStyle>, them: &Option<CombatStyle>) -> RpsResult {
    if us.is_none() || them.is_none() {
        return RpsResult::Draw;
    }

    let us = us.as_ref().unwrap();
    let them = them.as_ref().unwrap();
    match us {
        CombatStyle::Adaptium => match them {
            CombatStyle::Blastons => RpsResult::Win,
            CombatStyle::Cosmix => RpsResult::Lose,
            _ => RpsResult::Draw,
        },

        CombatStyle::Blastons => match them {
            CombatStyle::Cosmix => RpsResult::Win,
            CombatStyle::Adaptium => RpsResult::Lose,
            _ => RpsResult::Draw,
        },

        CombatStyle::Cosmix => match them {
            CombatStyle::Adaptium => RpsResult::Win,
            CombatStyle::Blastons => RpsResult::Lose,
            _ => RpsResult::Draw,
        },
    }
}

#[cfg(test)]
#[path = "skills_damage_tests.rs"]
mod damage_tests;

#[cfg(test)]
#[path = "skills_cc_tests.rs"]
mod cc_tests;

#[cfg(test)]
#[path = "skills_buff_tests.rs"]
mod buff_tests;
