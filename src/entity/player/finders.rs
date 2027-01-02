use super::*;
use crate::{
    chunk::MAP_SQUARE_SIZE,
    entity::{Egg, EggPrize},
};
use rand::{seq::IteratorRandom, Rng};

const COOLDOWN: Duration = Duration::from_secs(20);

/// Private eggs use the global shiny ID allocator but never enter the shared
/// chunk registry. Only their owner can resolve the ID for a pickup.
#[derive(Debug, Clone)]
struct Site {
    egg: Egg,
    confirmed: bool,
    proposed: Instant,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Finders {
    visible: bool,
    ready_at: Option<Instant>,
    site: Option<Site>,
    rejected: Vec<Position>,
    retry_at: Option<Instant>,
}

fn square(position: Position) -> (i32, i32) {
    (
        position.x.div_euclid(MAP_SQUARE_SIZE),
        position.y.div_euclid(MAP_SQUARE_SIZE),
    )
}

impl Player {
    pub(crate) fn has_treasure_detector(&self) -> bool {
        self.has_buff(BuffID::MiniMapTreasure, Some(BuffType::Nano))
            && matches!(self.active_nano_skill_id(), Some(26 | 74 | 248))
    }

    pub(crate) fn sees_white_eggs(&self) -> bool {
        // The Nano detector condition is shared with skills 26, 74 and 248.
        // The only egg granting this condition is type 68 (skill 40).
        self.has_buff(BuffID::MiniMapTreasure, Some(BuffType::Shiny))
            || (self.has_buff(BuffID::MiniMapTreasure, Some(BuffType::Nano))
                && self.active_nano_skill_id() == Some(40))
    }

    pub(super) fn clear_finders_site(&mut self) {
        if let Some(site) = self.finders.site.take() {
            if let Some(client) = self.get_client() {
                site.egg.send_exit(&client);
            }
        }
        self.finders.rejected.clear();
        self.finders.retry_at = None;
    }

    pub(super) fn cool_down_finders(&mut self, now: Instant) {
        self.clear_finders_site();
        if self.finders.ready_at.is_none_or(|ready| ready <= now) {
            self.finders.ready_at = Some(now + COOLDOWN);
        }
    }

    fn site_in_square(&self, egg: &Egg) -> bool {
        self.instance_id == egg.get_instance_id()
            && square(self.position) == square(egg.get_position())
    }

    fn next_finders_site(&self) -> Option<Position> {
        let current = square(self.position);
        let candidates = tdata_get()
            .landing_samples(self.get_mapnum())
            .iter()
            .copied()
            .filter(|&p| {
                square(p) == current
                    && p != Position::default()
                    && !self.finders.rejected.contains(&p)
            });
        // Try random ground near the player before settling for a landing
        // outside compass range on a sparsely sampled square.
        let mut rng = rand::thread_rng();
        let close = candidates
            .clone()
            .filter(|p| {
                let distance = self.position.distance_to_weighted(p, (1., 1., 0.));
                (250..=15_000).contains(&distance)
            })
            .choose(&mut rng);
        if close.is_some() || self.finders.rejected.len() < 3 {
            return close;
        }
        candidates.choose(&mut rng)
    }

    fn refresh_white_eggs(state: &mut ShardServerState, pc_id: i32, active: bool) {
        let Some(client) = state.get_player(pc_id).unwrap().get_client() else {
            return;
        };
        // A stationary player can reveal authored eggs without changing chunk.
        for id in state.entity_map.get_around_entity(EntityID::Player(pc_id)) {
            let EntityID::Egg(id) = id else { continue };
            let Ok(egg) = state.get_egg(id) else { continue };
            if egg.get_type() != WHITE_COCO_EGG {
                continue;
            }
            if active {
                egg.send_enter(&client);
            } else {
                egg.send_exit(&client);
            }
        }
    }

    // Some authored squares have no teleport landings, or every landing
    // has acquired a roof. Try the player's elevation nearby, still within
    // this square and subject to the same dry-ground check and Z tolerance.
    fn nearby_finders_site(&self) -> Position {
        let mut rng = rand::thread_rng();
        let nearby = |value: i32, rng: &mut rand::rngs::ThreadRng| {
            let start = value.div_euclid(MAP_SQUARE_SIZE) * MAP_SQUARE_SIZE;
            rng.gen_range(
                (value - 4500).max(start)..=(value + 4500).min(start + MAP_SQUARE_SIZE - 1),
            )
        };
        Position::new(
            nearby(self.position.x, &mut rng),
            nearby(self.position.y, &mut rng),
            self.position.z,
        )
    }

    pub(crate) fn tick_finders(state: &mut ShardServerState, pc_id: i32, now: Instant) {
        let player = state.get_player(pc_id).unwrap();
        let active = player.sees_white_eggs();
        if !active && !player.finders.visible {
            return;
        }
        let player_id = EntityID::Player(pc_id);
        if active != player.finders.visible {
            let player = state.get_player_mut(pc_id).unwrap();
            player.finders.visible = active;
            // Explicit removal starts the timer immediately. The next shard
            // tick must not rearm it, even if a previous delay just elapsed.
            if !active && player.finders.ready_at.is_none() {
                player.cool_down_finders(now);
            }
            Self::refresh_white_eggs(state, pc_id, active);
        }
        if !active {
            return;
        }
        let player = state.get_player(pc_id).unwrap();
        if player.is_dead() || state.entity_map.get_entity_chunk(player_id).is_none() {
            state.get_player_mut(pc_id).unwrap().clear_finders_site();
            return;
        }
        if player.finders.ready_at.is_some_and(|ready| now < ready)
            || player.finders.retry_at.is_some_and(|ready| now < ready)
        {
            return;
        }
        if let Some(site) = &player.finders.site {
            if player.site_in_square(&site.egg)
                && (site.confirmed || now.duration_since(site.proposed) < Duration::from_secs(10))
            {
                return;
            }
            state.get_player_mut(pc_id).unwrap().clear_finders_site();
        }
        let player = state.get_player_mut(pc_id).unwrap();
        player.finders.ready_at = None;
        let Some(client) = player.get_client() else {
            return;
        };
        let point = player.next_finders_site().unwrap_or_else(|| {
            // Bound traffic and memory if the player is in a fully enclosed room.
            if player.finders.rejected.len() >= 12 {
                player.finders.rejected.clear();
                player.finders.retry_at = Some(now + Duration::from_secs(5));
            }
            player.nearby_finders_site()
        });
        let instance = player.instance_id;
        let id = state.entity_map.gen_next_egg_id();
        let egg = Egg::new(id, WHITE_COCO_EGG, point, instance, true);
        egg.send_finders_site(&client);
        state.get_player_mut(pc_id).unwrap().finders.site = Some(Site {
            egg,
            confirmed: false,
            proposed: now,
        });
    }

    pub(crate) fn confirm_finders_floor(&mut self, reply: FindersFloor) {
        let Some(site) = &self.finders.site else {
            return;
        };
        // Stale replies can cross a dismissal or a map transition.
        if site.confirmed
            || site.egg.get_id() != EntityID::Egg(reply.id)
            || !self.site_in_square(&site.egg)
            || self.is_dead()
            || !self.sees_white_eggs()
        {
            return;
        }
        let mut point = site.egg.get_position();
        if reply.z == i32::MIN || reply.z.abs_diff(point.z) > 200 {
            self.finders.rejected.push(point);
            self.finders.site = None;
            return;
        }
        point.z = reply.z;
        let site = self.finders.site.as_mut().unwrap();
        site.egg.set_position(point);
        site.confirmed = true;
        if let Some(client) = &self.client {
            site.egg.send_private_spawn(client);
        }
    }

    pub(crate) fn private_egg(&self, id: i32) -> Option<&Egg> {
        let site = self.finders.site.as_ref()?;
        (site.confirmed && site.egg.get_id() == EntityID::Egg(id) && self.site_in_square(&site.egg))
            .then_some(&site.egg)
    }

    pub(crate) fn collect_white_egg(&mut self, prize: EggPrize, now: Instant) -> FFResult<()> {
        if self.is_dead() || !self.sees_white_eggs() {
            return Err(FFError::build(
                Severity::Warning,
                "White egg requires Finders Keepers".into(),
            ));
        }
        match prize {
            EggPrize::Taros(amount) => {
                self.set_taros(self.get_taros().saturating_add(amount));
            }
            EggPrize::FusionMatter => {
                let needed = tdata_get().get_player_stats(self.level)?.req_fm_nano_create;
                self.set_fusion_matter(self.get_fusion_matter().saturating_add(needed / 100));
            }
            EggPrize::NanoPotions => {
                self.set_nano_potions(self.get_nano_potions() + 1000);
            }
            EggPrize::WeaponBoosts => {
                self.set_weapon_boosts(self.get_weapon_boosts() + 1000);
            }
            EggPrize::Booster(id) => {
                // Inventory planning rejects an unstackable reward before
                // removing the egg or starting a cooldown.
                crate::economy::give_items(self, &[Item::new(ItemType::General, id)])?;
            }
        }
        self.cool_down_finders(now);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finder() -> Player {
        crate::tabledata::tdata_init().unwrap();
        let mut player = Player::new(1, 0);
        player.set_player_id(1);
        player.unlock_nano(14).unwrap().tune(Some(40));
        player.change_nano(0, Some(14)).unwrap();
        assert!(player.activate_nano(0).unwrap());
        player
    }

    #[test]
    fn finders_old_detectors_cannot_collect_white_eggs() {
        let mut pc = finder();
        assert!(!pc.has_treasure_detector());
        pc.unlock_nano(9).unwrap().tune(Some(26));
        pc.change_nano(1, Some(9)).unwrap();
        assert!(pc.activate_nano(1).unwrap());
        assert!(pc.has_buff(BuffID::MiniMapTreasure, None));
        assert!(pc.has_treasure_detector());
        assert!(!pc.sees_white_eggs());
        assert!(pc
            .collect_white_egg(EggPrize::Taros(250), Instant::now())
            .is_err());
        assert!(pc.finders.ready_at.is_some());
    }

    #[test]
    fn finders_egg_remains_visible_when_a_detector_is_summoned_after_pickup() {
        use crate::skills::BuffUpdate;
        let mut pc = finder();
        pc.apply_buff(
            BuffID::MiniMapTreasure,
            BuffInstance::new(BuffType::Shiny, 1, None, None, Some(Duration::from_secs(60))),
            Some(EntityID::Egg(68)),
        );
        pc.unlock_nano(9).unwrap().tune(Some(26));
        pc.change_nano(1, Some(9)).unwrap();
        assert!(pc.activate_nano(1).unwrap());
        assert!(pc.sees_white_eggs() && pc.has_treasure_detector());
        let updates = pc.buffs.tick(pc.get_id(), &mut Vec::new());
        assert!(matches!(
            updates.as_slice(),
            [BuffUpdate::Added(BuffID::MiniMapTreasure, BuffType::Shiny, _)]
        ));
        pc.remove_buff(BuffID::MiniMapTreasure, Some(BuffType::Shiny));
        assert!(!pc.sees_white_eggs() && pc.has_treasure_detector());
        let updates = pc.buffs.tick(pc.get_id(), &mut Vec::new());
        assert!(matches!(
            updates.as_slice(),
            [BuffUpdate::Changed(BuffID::MiniMapTreasure, BuffType::Nano, _)]
        ));
        assert!(pc.finders.ready_at.is_some());
    }

    #[test]
    fn finders_source_expiry_and_reactivation_do_not_extend_the_delay() {
        let mut pc = finder();
        pc.apply_buff(
            BuffID::MiniMapTreasure,
            BuffInstance::new(BuffType::Shiny, 1, None, None, None),
            None,
        );
        pc.remove_buff(BuffID::MiniMapTreasure, Some(BuffType::Nano));
        assert_eq!(pc.finders.ready_at, None);
        let start = Instant::now();
        pc.remove_buff(BuffID::MiniMapTreasure, Some(BuffType::Shiny));
        let end = pc.finders.ready_at.unwrap();
        assert!(end >= start + COOLDOWN && end <= Instant::now() + COOLDOWN);
        pc.apply_buff(
            BuffID::MiniMapTreasure,
            BuffInstance::new(BuffType::Nano, 1, None, None, None),
            None,
        );
        pc.remove_buff(BuffID::MiniMapTreasure, None);
        assert_eq!(pc.finders.ready_at, Some(end));
        pc.cool_down_finders(end - Duration::from_millis(1));
        assert_eq!(pc.finders.ready_at, Some(end));
        pc.cool_down_finders(end);
        assert_eq!(pc.finders.ready_at, Some(end + COOLDOWN));
    }

    #[test]
    fn finders_prizes_follow_current_level_and_inventory_capacity() {
        let mut pc = finder();
        pc.set_level(2).unwrap();
        let now = Instant::now();
        pc.collect_white_egg(EggPrize::FusionMatter, now).unwrap();
        assert_eq!(pc.get_fusion_matter(), 7);
        pc.collect_white_egg(EggPrize::NanoPotions, now).unwrap();
        pc.collect_white_egg(EggPrize::WeaponBoosts, now).unwrap();
        assert_eq!(
            (pc.get_nano_potions(), pc.get_weapon_boosts()),
            (1000, 1000)
        );
        let mut pc = finder();
        pc.inventory
            .main
            .fill(Some(Item::new(ItemType::General, 1)));
        assert!(pc.collect_white_egg(EggPrize::Booster(171), now).is_err());
        assert_eq!(pc.finders.ready_at, None);
        for id in 168..=171 {
            pc.inventory.main[0] = Some(Item::new(ItemType::General, id));
            pc.collect_white_egg(EggPrize::Booster(id), now).unwrap();
            assert_eq!(pc.inventory.main[0].unwrap().quantity, 2);
        }
    }

    #[test]
    fn finders_sparse_square_proposals_preserve_boundaries() {
        let mut pc = finder();
        for x in [
            0,
            MAP_SQUARE_SIZE - 1,
            MAP_SQUARE_SIZE,
            crate::chunk::MAP_SIZE - 1,
        ] {
            pc.position = Position::new(x, x, -1234);
            for _ in 0..50 {
                let point = pc.nearby_finders_site();
                assert!(point.in_world_bounds());
                assert_eq!(square(point), square(pc.position));
                assert_eq!(point.z, pc.position.z);
            }
        }
    }
}
