use std::time::{Duration, Instant};

use crate::{
    defines::*,
    enums::*,
    error::{log_if_failed, FFResult},
    net::packet::*,
    skills::Skill,
    tabledata::tdata_get,
    util::clamp,
};

#[derive(Debug, Clone)]
pub struct Nano {
    id: i16,
    pub selected_skill: Option<i16>,
    pub(crate) style_override: Option<CombatStyle>,
    stamina: i16,
    last_regen: Option<Instant>,
    last_wear: Option<Instant>,
    /// Transient cast lock belongs to the Nano, so switching it cannot reset it.
    skill_ready_at: Option<Instant>,
}
impl Nano {
    pub fn new(id: i16) -> Self {
        Self {
            id,
            selected_skill: None,
            style_override: None,
            stamina: NANO_STAMINA_MAX,
            last_regen: None,
            last_wear: None,
            skill_ready_at: None,
        }
    }

    pub fn get_id(&self) -> i16 {
        self.id
    }

    pub fn skill_is_ready(&self) -> bool {
        self.skill_ready_at.is_none_or(|ready| Instant::now() >= ready)
    }

    pub fn start_skill_cooldown(&mut self, duration: Duration) {
        self.skill_ready_at = Instant::now().checked_add(duration);
    }

    pub fn get_stamina(&self) -> i16 {
        self.stamina
    }

    pub fn set_stamina(&mut self, stamina: i16) {
        self.stamina = clamp(stamina, 0, NANO_STAMINA_MAX);
    }

    pub fn tune(&mut self, skill: Option<i16>) {
        self.selected_skill = skill;
    }

    pub fn get_stats(&self) -> FFResult<&NanoStats> {
        tdata_get().get_nano_stats(self.id)
    }

    pub fn style(&self) -> FFResult<CombatStyle> {
        Ok(self.style_override.unwrap_or(self.get_stats()?.style))
    }

    /// Only the Nano book and world appearance encode an override. Combat and party
    /// updates keep the plain 0104 stamina value (0..150).
    pub fn presentation_entry(&self) -> sNano {
        let mut entry: sNano = Some(self).into_proto();
        if let Some(style) = self.style_override {
            entry.iStamina |= (style as i16 + 1) << 8;
        }
        entry
    }

    pub fn get_skill(&self) -> Option<&'static Skill> {
        self.selected_skill
            .and_then(|id| log_if_failed(tdata_get().get_skill(id)))
    }

    pub fn tick_regen(&mut self) -> bool {
        const STAMINA_REGEN_INTERVAL: Duration = Duration::from_secs(2);
        const STAMINA_REGEN_HEAL: i16 = 1;

        if self.stamina == NANO_STAMINA_MAX {
            return false;
        }

        let now = Instant::now();
        if self
            .last_regen
            .is_some_and(|last| now - last < STAMINA_REGEN_INTERVAL)
        {
            return false;
        }

        let new_stamina = self.stamina + STAMINA_REGEN_HEAL;
        self.set_stamina(new_stamina);
        self.last_regen = Some(now);
        true
    }

    pub fn tick_wear(&mut self, level: usize, active_skill: Option<&Skill>) -> bool {
        const STAMINA_WEAR_INTERVAL: Duration = Duration::from_secs(2);
        const STAMINA_WEAR_BASE_RATE: f32 = 1.0;
        const STAMINA_WEAR_PASSIVE_FACTOR: f32 = 0.2;

        let now = Instant::now();
        if self
            .last_wear
            .is_some_and(|last| now - last < STAMINA_WEAR_INTERVAL)
        {
            return false;
        }

        let mut wear_rate = STAMINA_WEAR_BASE_RATE;
        if let Some(skill) = log_if_none!(active_skill) {
            if skill.passive {
                let skill_wear_rate = skill.costs[level];
                wear_rate += STAMINA_WEAR_PASSIVE_FACTOR * skill_wear_rate as f32;
            }
        }

        let cost = wear_rate as i16;
        let new_stamina = self.stamina - cost;
        self.set_stamina(new_stamina);
        self.last_wear = Some(now);
        true
    }
}
impl FromProto<sNano> for Option<Nano> {
    fn from_proto(value: sNano) -> Self {
        if value.iID == 0 {
            return None;
        }

        let skill = match value.iSkillID {
            0 => None,
            id => Some(id),
        };

        let nano = Nano {
            id: value.iID,
            selected_skill: skill,
            style_override: None,
            stamina: value.iStamina,
            last_regen: None,
            last_wear: None,
            skill_ready_at: None,
        };
        Some(nano)
    }
}
impl FromProto<Option<&Nano>> for sNano {
    fn from_proto(value: Option<&Nano>) -> Self {
        match value {
            Some(nano) => Self {
                iID: nano.id,
                iSkillID: nano.selected_skill.unwrap_or(0),
                iStamina: nano.stamina,
            },
            None => sNano {
                iID: 0,
                iSkillID: 0,
                iStamina: 0,
            },
        }
    }
}

#[derive(Debug)]
pub struct NanoStats {
    pub style: CombatStyle,
    /// Tune numbers the client may request for this nano (`m_iTuneNumber` of
    /// the rows selected by `m_iTune`).
    pub tunes: [i16; SIZEOF_NANO_SKILLS],
    /// Skill IDs those tunes grant, in the same order.
    pub skills: [i16; SIZEOF_NANO_SKILLS],
}

#[derive(Debug)]
pub struct NanoTuning {
    pub fusion_matter_cost: u32,
    pub req_item_id: i16,
    pub req_item_quantity: u16,
    pub skill_id: i16,
}
