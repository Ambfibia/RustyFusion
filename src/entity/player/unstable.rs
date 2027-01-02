use super::*;
use crate::{enums::SkillType, skills::Skill};
use rand::Rng;

const INTERVAL: Duration = Duration::from_secs(10);

/// Keep the current roll across a quick dismiss/resummon, but never save it to
/// the Nano book. Only a summoned Nano with the matching tune can use it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Phase {
    power: i16,
    until: Instant,
    update: UnstableNanoUpdate,
}

/// HP is private to the player using Wild Odds. Convert damage to the shared
/// HP units once, after defense, bonuses and critical hits. The mob keeps one
/// health pool even if two players see different maximum HP.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DamageScale {
    damage: i32,
    health: i32,
}

impl DamageScale {
    pub(crate) fn apply(self, amount: i32) -> i32 {
        if amount <= 0 {
            return 0;
        }
        let scaled = (i64::from(amount) * i64::from(self.damage) + i64::from(self.health / 2))
            / i64::from(self.health);
        scaled.clamp(1, i64::from(i32::MAX)) as i32
    }
}

impl Player {
    pub(crate) fn unstable_update(&self) -> Option<UnstableNanoUpdate> {
        let mut phase = self.nano_data.unstable?;
        let nano = self.get_active_nano()?;
        if nano.selected_skill != Some(phase.power) {
            return None;
        }
        // The Converter can change the permanent style during Wild Odds.
        if phase.update.form == i32::from(nano.get_id()) {
            phase.update.style = nano.style().ok()? as i32;
        }
        Some(phase.update)
    }

    pub(crate) fn active_nano_skill_id(&self) -> Option<i16> {
        self.unstable_update()
            .map(|roll| roll.skill as i16)
            .or_else(|| self.get_active_nano()?.selected_skill)
    }

    pub(crate) fn active_nano_skill(&self) -> Option<&'static Skill> {
        let id = self.active_nano_skill_id()?;
        tdata_get().get_skill(id).ok()
    }

    pub(super) fn active_nano_style(&self) -> Option<CombatStyle> {
        if let Some(roll) = self.unstable_update() {
            return CombatStyle::try_from(roll.style).ok();
        }
        self.get_active_nano()?.style().ok()
    }

    pub(crate) fn outgoing_damage_scale(&self) -> Option<DamageScale> {
        let roll = self.unstable_update()?;
        Some(DamageScale {
            damage: roll.player_damage,
            health: roll.enemy_hp,
        })
    }

    pub(super) fn incoming_damage(&self, amount: i32) -> i32 {
        let Some(roll) = self.unstable_update() else {
            return amount;
        };
        DamageScale {
            damage: roll.enemy_damage,
            health: roll.player_hp,
        }
        .apply(amount)
    }

    /// Only peers see the borrowed identity. Keep the low stamina byte intact.
    pub(crate) fn visible_nano(&self) -> sNano {
        let Some(nano) = self.get_active_nano() else {
            return sNano::default();
        };
        if let Some(roll) = self.unstable_update() {
            return sNano {
                iID: roll.form as i16,
                iSkillID: roll.skill as i16,
                iStamina: nano.get_stamina() | ((roll.style as i16 + 1) << 8),
            };
        }
        nano.presentation_entry()
    }

    pub(crate) fn active_nano_update(&self, buff_applied: bool) -> sP_FE2CL_NANO_ACTIVE {
        sP_FE2CL_NANO_ACTIVE {
            iPC_ID: self.get_player_id(),
            Nano: self.visible_nano(),
            iConditionBitFlag: self.get_condition_bit_flag(),
            eCSTB___Add: buff_applied as i32,
        }
    }

    pub(crate) fn send_unstable_state(&self, client: &FFClient) {
        if let Some(update) = self.unstable_update() {
            client.send_packet(P_FE2CL_UNSTABLE_NANO, &update);
        }
    }

    pub(super) fn roll_unstable(&mut self, now: Instant) {
        let Some(nano) = self.get_active_nano() else {
            return;
        };
        let Some(power) = nano.selected_skill else {
            return;
        };
        if self
            .nano_data
            .unstable
            .is_some_and(|p| p.power == power && p.until > now)
        {
            return;
        }
        let Some(skill) = nano.get_skill() else {
            return;
        };
        let mut rng = rand::thread_rng();
        let update = match skill.skill_type {
            SkillType::Shapeshift => {
                let Some((form, skill)) = tdata_get().random_nano_power(nano.get_id()) else {
                    return;
                };
                UnstableNanoUpdate {
                    form: i32::from(form),
                    skill: i32::from(skill),
                    style: rng.gen_range(0..SIZEOF_NANO_STYLE) as i32,
                    player_hp: 100,
                    player_damage: 100,
                    enemy_hp: 100,
                    enemy_damage: 100,
                }
            }
            SkillType::WildOdds => UnstableNanoUpdate {
                form: i32::from(nano.get_id()),
                skill: i32::from(power),
                style: nano.style().unwrap() as i32,
                player_hp: rng.gen_range(10..=200),
                player_damage: rng.gen_range(10..=200),
                enemy_hp: rng.gen_range(10..=200),
                enemy_damage: rng.gen_range(10..=200),
            },
            _ => return,
        };
        self.nano_data.unstable = Some(Phase {
            power,
            until: now + INTERVAL,
            update,
        });
    }

    pub(crate) fn tick_unstable(state: &mut ShardServerState, pc_id: i32, now: Instant) {
        let player = state.get_player_mut(pc_id).unwrap();
        let Some(phase) = player.nano_data.unstable else {
            return;
        };
        if now < phase.until || player.unstable_update().is_none() {
            return;
        }
        player.remove_nano_passive();
        // Anchor consecutive rolls to the deadline, so tick jitter does not
        // accumulate. Skip missed rolls after a prolonged pause (e.g. death).
        let scheduled = if now < phase.until + INTERVAL {
            phase.until
        } else {
            now
        };
        player.roll_unstable(scheduled);
        let applied = player.apply_nano_passive();
        if let Some(client) = player.get_client() {
            player.send_unstable_state(&client);
        }
        // Wild Odds changes only this player's numbers.
        if phase.update.skill == i32::from(phase.power) {
            return;
        }
        let packet = player.active_nano_update(applied);
        state
            .entity_map
            .for_each_around(EntityID::Player(pc_id), |peer| {
                peer.send_packet(P_FE2CL_NANO_ACTIVE, &packet);
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chunk::TickMode, entity::NPC, skills, tabledata::tdata_init};

    fn blue(power: i16) -> Player {
        tdata_init().unwrap();
        let mut player = Player::new(1, 0);
        player.set_player_id(1);
        player.set_hp(500);
        player.unlock_nano(69).unwrap();
        player.tune_nano(69, Some(power)).unwrap();
        player.change_nano(0, Some(69)).unwrap();
        player.activate_nano(0).unwrap();
        player
    }

    #[test]
    fn wild_odds_scales_both_directions_without_rescaling_shared_hp_on_switch() {
        let mut player = blue(290);
        let roll = &mut player.nano_data.unstable.as_mut().unwrap().update;
        roll.player_damage = 10;
        roll.enemy_hp = 200;
        roll.enemy_damage = 200;
        roll.player_hp = 10;
        let target = EntityID::NPC(10);
        assert_eq!(player.take_damage(5, Some(target)), 100);
        assert_eq!(player.take_damage(5, None), 5); // noncombat HP cost
        let pos = player.get_position();
        let mut state = ShardServerState::default();
        state.entity_map = crate::chunk::EntityMap::default();
        let mob = NPC::new(10, 59, pos, 0, player.instance_id).unwrap();
        state.entity_map.track(Box::new(mob), TickMode::Always);
        state.entity_map.track(Box::new(player), TickMode::Always);
        let hit = |state: &mut ShardServerState| {
            skills::do_skill(
                EntityID::Player(1),
                &[target],
                tdata_get().get_skill(19).unwrap(),
                0,
                state,
            )
            .unwrap();
        };
        hit(&mut state);
        assert_eq!(state.get_npc(10).unwrap().get_hp(), 340); // 200 * 10 / 200
        let pc = state.get_player_mut(1).unwrap();
        let previous = pc.unstable_update();
        pc.deactivate_nano();
        assert_eq!(pc.get_hp(), 395);
        assert_eq!(pc.take_damage(5, Some(target)), 5);
        hit(&mut state);
        assert_eq!(state.get_npc(10).unwrap().get_hp(), 140);
        let pc = state.get_player_mut(1).unwrap();
        pc.activate_nano(0).unwrap();
        assert_eq!(pc.unstable_update(), previous);
        assert_eq!(pc.get_hp(), 390);
    }

    #[test]
    fn shapeshift_drops_borrowed_passive_and_keeps_cooldown_and_deadline() {
        let mut player = blue(289);
        player.deactivate_nano();
        let phase = player.nano_data.unstable.as_mut().unwrap();
        phase.update.form = 3;
        phase.update.skill = 8; // group run
        phase.update.style = CombatStyle::Cosmix as i32;
        let deadline = phase.until;
        player.activate_nano(0).unwrap();
        assert_eq!(Combatant::get_style(&player), Some(CombatStyle::Cosmix));
        assert!(player.has_buff(BuffID::UpMoveSpeed, Some(BuffType::Nano)));
        player
            .get_active_nano_mut()
            .unwrap()
            .start_skill_cooldown(INTERVAL);
        let mut state = ShardServerState::default();
        state.entity_map = crate::chunk::EntityMap::default();
        state.entity_map.track(Box::new(player), TickMode::Always);
        Player::tick_unstable(&mut state, 1, deadline + Duration::from_millis(100));
        let player = state.get_player_mut(1).unwrap();
        assert_eq!(
            player.nano_data.unstable.unwrap().until,
            deadline + INTERVAL
        );
        assert!(!player.get_active_nano().unwrap().skill_is_ready());
        assert_eq!(player.get_active_nano().unwrap().selected_skill, Some(289));
        let active = player.active_nano_skill().unwrap();
        assert_eq!(
            player.has_buff(BuffID::UpMoveSpeed, Some(BuffType::Nano)),
            active.passive && active.get_buff_id() == Some(BuffID::UpMoveSpeed)
        );
        player.change_nano(0, None).unwrap();
        assert!(player.unstable_update().is_none());
        assert_eq!(player.get_condition_bit_flag(), 0);
    }
}
