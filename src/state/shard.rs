use std::{
    collections::{HashMap, HashSet},
    time::SystemTime,
};

use uuid::Uuid;

use crate::{
    ai,
    chunk::{EntityMap, InstanceID, TickMode},
    config::config_get,
    defines::*,
    entity::{Combatant, Egg, Entity, EntityID, Group, Player, Slider, NPC},
    enums::{BuffID, ItemLocation, ItemType},
    error::{log, log_if_failed, FFError, FFResult, Severity},
    helpers,
    item::Item,
    net::{
        packet::{PacketID::*, *},
        LoginData,
    },
    racing::RaceState,
    skills::BuffEffect,
    tabledata::tdata_get,
    trade::TradeContext,
};

pub struct ShardServerState {
    pub shard_id: Option<i32>,
    pub login_server_conn_id: Option<Uuid>,
    pub login_data: HashMap<i64, LoginData>,
    pub entity_map: EntityMap,
    pub buyback_lists: HashMap<i32, Vec<Item>>,
    pub ongoing_trades: HashMap<Uuid, TradeContext>,
    pub groups: HashMap<Uuid, Group>,
    pub player_uid_to_id: HashMap<i64, i32>,
    pub pending_entering_uids: HashSet<i64>,
    pub pending_buff_effects: Vec<BuffEffect>,
    /// Infected Zone races currently being run, keyed by player ID.
    pub ongoing_races: HashMap<i32, RaceState>,
}
impl Default for ShardServerState {
    fn default() -> Self {
        let mut state = Self {
            login_server_conn_id: None,
            shard_id: None,
            login_data: HashMap::new(),
            entity_map: EntityMap::default(),
            buyback_lists: HashMap::new(),
            ongoing_trades: HashMap::new(),
            groups: HashMap::new(),
            player_uid_to_id: HashMap::new(),
            pending_entering_uids: HashSet::new(),
            pending_buff_effects: Vec::new(),
            ongoing_races: HashMap::new(),
        };

        let num_channels = config_get().shard.num_channels.get();
        if num_channels == 0 || num_channels > MAX_NUM_CHANNELS as u8 {
            panic!("Invalid number of channels {}", num_channels);
        }

        for channel_num in 1..=num_channels {
            for mut npc in tdata_get().make_all_npcs(&mut state.entity_map, channel_num) {
                if let Some(path) = npc.authored_path.clone()
                    .or_else(|| tdata_get().get_npc_path(npc.ty))
                {
                    npc.authored_path = Some(path.clone());
                    npc.path = Some(path);
                }

                let (ai, tick_mode) = ai::make_for_npc(&npc, false);
                npc.ai = ai;

                let chunk_pos = npc.get_chunk_coords();
                let entity_map = &mut state.entity_map;
                let id = entity_map.track(Box::new(npc), tick_mode);
                entity_map.update(id, Some(chunk_pos), false);
            }

            for egg in tdata_get().make_eggs(&mut state.entity_map, channel_num) {
                let chunk_pos = egg.get_chunk_coords();
                let entity_map = &mut state.entity_map;
                let id = entity_map.track(Box::new(egg), TickMode::Always);
                entity_map.update(id, Some(chunk_pos), false);
            }

            // spawn sliders uniformly across the circuit
            let mut slider_circuit = tdata_get().get_slider_path();
            let num_sliders = config_get().shard.num_sliders.get();
            let slider_gap_size = slider_circuit.get_total_length() / num_sliders as u32;
            let mut pos = slider_circuit.get_points()[0].pos;
            let mut dist_to_next = 0;
            let mut sliders_spawned = 0;
            loop {
                if dist_to_next > 0 {
                    let target_pos = slider_circuit.get_target_pos();
                    let dist_to_target = target_pos.distance_to(&pos);
                    if dist_to_target <= dist_to_next {
                        // next point is closer than the distance to the next slider,
                        // so we advance to the next point and continue
                        pos = target_pos;
                        dist_to_next -= dist_to_target;
                        slider_circuit.advance();
                    } else {
                        // next point is farther than the distance to the next slider,
                        // so we interpolate the position and prime a slider spawn
                        let (new_pos, _) = pos.interpolate(&target_pos, dist_to_next as f32);
                        pos = new_pos;
                        dist_to_next = 0;
                    }
                    continue;
                }

                // spawn slider here
                let instance_id = InstanceID {
                    channel_num,
                    map_num: ID_OVERWORLD,
                    instance_num: None,
                };
                let entity_map = &mut state.entity_map;
                let slider = Slider::new(
                    entity_map.gen_next_slider_id(),
                    pos,
                    0,
                    Some(slider_circuit.clone()),
                    instance_id,
                );
                sliders_spawned += 1;
                let chunk_pos = slider.get_chunk_coords();
                let id = entity_map.track(Box::new(slider), TickMode::Always);
                entity_map.update(id, Some(chunk_pos), false);
                dist_to_next = slider_gap_size;
                if sliders_spawned as usize == num_sliders {
                    break;
                }
            }
            log(
                Severity::Debug,
                &format!("Spawned {} sliders", sliders_spawned),
            );
        }
        crate::server::shard::editor::restore(&mut state);
        state
    }
}
impl ShardServerState {
    pub fn get_npc(&self, npc_id: i32) -> FFResult<&NPC> {
        let id = EntityID::NPC(npc_id);
        self.entity_map.get_entity(id).ok_or(FFError::build(
            Severity::Warning,
            format!("NPC with ID {} doesn't exist", npc_id),
        ))
    }

    pub fn get_npc_mut(&mut self, npc_id: i32) -> FFResult<&mut NPC> {
        let id = EntityID::NPC(npc_id);
        self.entity_map.get_entity_mut(id).ok_or(FFError::build(
            Severity::Warning,
            format!("NPC with ID {} doesn't exist", npc_id),
        ))
    }

    pub fn get_player(&self, pc_id: i32) -> FFResult<&Player> {
        let id = EntityID::Player(pc_id);
        self.entity_map.get_entity(id).ok_or(FFError::build(
            Severity::Warning,
            format!("Player with ID {} doesn't exist", pc_id),
        ))
    }

    pub fn get_player_mut(&mut self, pc_id: i32) -> FFResult<&mut Player> {
        let id = EntityID::Player(pc_id);
        self.entity_map.get_entity_mut(id).ok_or(FFError::build(
            Severity::Warning,
            format!("Player with ID {} doesn't exist", pc_id),
        ))
    }

    pub fn get_player_by_uid(&self, pc_uid: i64) -> Option<&Player> {
        self.player_uid_to_id
            .get(&pc_uid)
            .and_then(|pc_id| self.get_player(*pc_id).ok())
    }

    pub fn get_slider(&self, slider_id: i32) -> FFResult<&Slider> {
        let id = EntityID::Slider(slider_id);
        self.entity_map.get_entity(id).ok_or(FFError::build(
            Severity::Warning,
            format!("Slider with ID {} doesn't exist", slider_id),
        ))
    }

    pub fn get_slider_mut(&mut self, slider_id: i32) -> FFResult<&mut Slider> {
        let id = EntityID::Slider(slider_id);
        self.entity_map.get_entity_mut(id).ok_or(FFError::build(
            Severity::Warning,
            format!("Slider with ID {} doesn't exist", slider_id),
        ))
    }

    pub fn get_egg(&self, egg_id: i32) -> FFResult<&Egg> {
        let id = EntityID::Egg(egg_id);
        self.entity_map.get_entity(id).ok_or(FFError::build(
            Severity::Warning,
            format!("Egg with ID {} doesn't exist", egg_id),
        ))
    }

    pub fn get_egg_mut(&mut self, egg_id: i32) -> FFResult<&mut Egg> {
        let id = EntityID::Egg(egg_id);
        self.entity_map.get_entity_mut(id).ok_or(FFError::build(
            Severity::Warning,
            format!("Egg with ID {} doesn't exist", egg_id),
        ))
    }

    pub fn get_entity(&self, id: EntityID) -> FFResult<&dyn Entity> {
        self.entity_map.get_entity_raw(id).ok_or(FFError::build(
            Severity::Warning,
            format!("Entity with ID {:?} doesn't exist", id),
        ))
    }

    pub fn get_entity_mut(&mut self, id: EntityID) -> FFResult<&mut dyn Entity> {
        self.entity_map.get_entity_raw_mut(id).ok_or(FFError::build(
            Severity::Warning,
            format!("Entity with ID {:?} doesn't exist", id),
        ))
    }

    pub fn get_combatant(&self, id: EntityID) -> FFResult<&dyn Combatant> {
        let entity = self.entity_map.get_entity_raw(id).ok_or(FFError::build(
            Severity::Warning,
            format!("Entity with ID {:?} doesn't exist", id),
        ))?;

        entity.as_combatant().ok_or(FFError::build(
            Severity::Warning,
            format!("Entity with ID {:?} isn't a combatant", id),
        ))
    }

    pub fn get_combatant_mut(&mut self, id: EntityID) -> FFResult<&mut dyn Combatant> {
        let entity = self
            .entity_map
            .get_entity_raw_mut(id)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("Entity with ID {:?} doesn't exist", id),
            ))?;

        entity.as_combatant_mut().ok_or(FFError::build(
            Severity::Warning,
            format!("Entity with ID {:?} isn't a combatant", id),
        ))
    }

    /// A client cancelling its trade already closed its own window. Return the
    /// peer notification so server-initiated cancellation can notify both sides.
    pub(crate) fn cancel_trade(
        &mut self,
        pc_id: i32,
    ) -> FFResult<sP_FE2CL_REP_PC_TRADE_CONFIRM_CANCEL> {
        let trade_id = self.get_player_mut(pc_id)?.trade_id.take().ok_or_else(|| {
            FFError::build(Severity::Warning, format!("Player {pc_id} is not trading"))
        })?;
        // A settlement already writing to the database has consumed the context.
        // Clearing the ID invalidates its snapshot; the writer sends both aborts.
        let trade = self.ongoing_trades.remove(&trade_id).ok_or_else(|| {
            FFError::build(Severity::Info, "Trade already settling or expired".to_owned())
        })?;
        let resp = sP_FE2CL_REP_PC_TRADE_CONFIRM_CANCEL {
            iID_Request: pc_id,
            iID_From: trade.get_id_from(),
            iID_To: trade.get_id_to(),
        };
        if let Ok(peer) = self.get_player_mut(trade.get_other_id(pc_id)?) {
            if peer.trade_id == Some(trade_id) {
                peer.trade_id = None;
                if let Some(client) = peer.get_client() {
                    client.send_packet(P_FE2CL_REP_PC_TRADE_CONFIRM_CANCEL, &resp);
                }
            }
        }
        Ok(resp)
    }

    pub fn check_for_expired_vehicles(&mut self, time: SystemTime) {
        log(Severity::Debug, "Checking for expired vehicles");
        let pc_ids: Vec<i32> = self.entity_map.get_player_ids().collect();
        for pc_id in pc_ids {
            log_if_failed(self.expire_player_vehicles(pc_id, time));
        }
    }

    fn expire_player_vehicles(&mut self, pc_id: i32, time: SystemTime) -> FFResult<()> {
        let player = self.get_player(pc_id)?;
        // Occupied slots are locked during trade. Scanning them is read-only.
        let expired = player.find_items_any(|item| {
            item.ty == ItemType::Vehicle && item.get_expiry_time().is_some_and(|end| time > end)
        });
        if expired.is_empty() {
            return Ok(());
        }
        let client = player.get_client();
        if player.trade_id.is_some() {
            let cancel = log_if_failed(self.cancel_trade(pc_id));
            if let (Some(client), Some(cancel)) = (&client, cancel) {
                client.send_packet(P_FE2CL_REP_PC_TRADE_CONFIRM_CANCEL, &cancel);
            }
        }

        let player = self.get_player_mut(pc_id)?;
        let equipped = expired.contains(&(ItemLocation::Equip, EQUIP_SLOT_VEHICLE as usize));
        for (location, slot_num) in expired {
            player.get_item_mut(location, slot_num)?.take();
            if let Some(client) = &client {
                let pkt = PacketBuilder::new(P_FE2CL_PC_DELETE_TIME_LIMIT_ITEM)
                    .with(&sP_FE2CL_PC_DELETE_TIME_LIMIT_ITEM { iItemListCount: 1 })
                    .with(&sTimeLimitItemDeleteInfo2CL {
                        eIL: location as i32,
                        iSlotNum: slot_num as i32,
                    })
                    .build()?;
                client.send_payload(pkt);
            }
        }
        if equipped {
            if player.vehicle_speed.take().is_some() {
                if let Some(client) = client {
                    let pkt = sP_FE2CL_PC_VEHICLE_OFF_SUCC::default();
                    client.send_packet(P_FE2CL_PC_VEHICLE_OFF_SUCC, &pkt);
                }
                helpers::broadcast_state(pc_id, player.get_state_bit_flag(), self);
            }
            let change = sP_FE2CL_PC_EQUIP_CHANGE {
                iPC_ID: pc_id,
                iEquipSlotNum: EQUIP_SLOT_VEHICLE as i32,
                EquipSlotItem: sItemBase::default(),
            };
            self.entity_map.for_each_around(EntityID::Player(pc_id), |client| {
                client.send_packet(P_FE2CL_PC_EQUIP_CHANGE, &change);
            });
        }
        Ok(())
    }

    pub fn tick_garbage_collection(&mut self) {
        let mut removed_entities = self.entity_map.garbage_collect_instances();
        removed_entities.extend(self.entity_map.garbage_collect_entities());

        let total_removed = removed_entities.len();
        for entity in removed_entities {
            entity.cleanup(self);
        }

        if total_removed > 0 {
            log(
                Severity::Debug,
                &format!("Garbage collected {} entities", total_removed),
            );
        }
    }

    pub fn tick_groups(&mut self) {
        for group in self.groups.values() {
            let (pc_group_data, npc_group_data) = group.get_member_data(self);
            for recipient in &pc_group_data {
                let Some(client) = self.entity_map.get_entity_raw(EntityID::Player(recipient.iPC_ID))
                    .and_then(|entity| entity.get_client()) else { continue };
                let mut pkt = PacketBuilder::new(P_FE2CL_PC_GROUP_MEMBER_INFO).with(
                    &sP_FE2CL_PC_GROUP_MEMBER_INFO {
                        iID: recipient.iPC_ID,
                        iMemberPCCnt: pc_group_data.len() as i32,
                        iMemberNPCCnt: npc_group_data.len() as i32,
                    },
                );
                for pc_data in &pc_group_data {
                    pkt.push(pc_data);
                }
                for npc_data in &npc_group_data {
                    pkt.push(npc_data);
                }
                if let Some(pkt) = log_if_failed(pkt.build()) {
                    client.send_payload(pkt);
                }
            }
        }
    }

    pub fn tick_entities(&mut self, time: SystemTime) {
        crate::skills::refresh_group_auras(self);
        let eids: Vec<EntityID> = self.entity_map.get_tickable_ids().collect();
        for eid in eids {
            self.tick_entity(eid, &time);
        }

        // Process all buff effects that were generated during this tick
        let buff_effects = std::mem::take(&mut self.pending_buff_effects);
        for buff_effect in buff_effects {
            match buff_effect {
                BuffEffect::Infection { target: EntityID::Player(pc_id) } => {
                    log_if_failed(crate::infection::tick(pc_id, self));
                }
                BuffEffect::Infection { .. } => {}
                BuffEffect::HealEntity { target, permille_max_hp } => {
                    let EntityID::Player(pc_id) = target else { continue; };
                    let Some(player) = log_if_failed(self.get_player_mut(pc_id)) else { continue; };
                    if player.is_dead() { continue; }
                    let healed = player.heal(player.get_max_hp() * permille_max_hp / 1000);
                    if healed == 0 { continue; }
                    let tick = sP_FE2CL_CHAR_TIME_BUFF_TIME_TICK {
                        eCT: player.get_char_type() as i32,
                        iID: pc_id,
                        iTB_ID: BuffID::Heal as i16,
                    };
                    let result = sSkillResult_Heal_HP {
                        eCT: tick.eCT, iID: pc_id, iHealHP: healed, iHP: player.get_hp(),
                    };
                    if let Some(pkt) = log_if_failed(
                        PacketBuilder::new(P_FE2CL_CHAR_TIME_BUFF_TIME_TICK)
                            .with(&tick).with(&result).build(),
                    ) {
                        self.entity_map.for_each_around(target, |c| c.send_payload(pkt.clone()));
                    }
                }
                BuffEffect::DamageEntity {
                    target,
                    source,
                    damage,
                } => {
                    if let Some(combatant) = log_if_failed(self.get_combatant_mut(target)) {
                        combatant.take_damage(damage, source);
                    }
                }
                BuffEffect::DrainEntity {
                    target,
                    source,
                    percent_max_hp,
                } => {
                    if let Some(combatant) = log_if_failed(self.get_combatant_mut(target)) {
                        // OpenFusion Buffs::tickDrain truncates each tick before
                        // combining the two ticks into one damage packet.
                        let damage = combatant.get_max_hp() / 100 * percent_max_hp;
                        let dealt = combatant.take_damage(damage, source);
                        let tick_pkt = sP_FE2CL_CHAR_TIME_BUFF_TIME_TICK {
                            eCT: combatant.get_char_type() as i32,
                            iID: match target {
                                EntityID::Player(id)
                                | EntityID::NPC(id)
                                | EntityID::Slider(id)
                                | EntityID::Egg(id) => id,
                            },
                            iTB_ID: BuffID::BoundingBall as i16,
                        };
                        let damage_result = sSkillResult_Damage {
                            eCT: tick_pkt.eCT,
                            iID: tick_pkt.iID,
                            bProtected: (dealt <= 0) as i32,
                            iDamage: dealt,
                            iHP: combatant.get_hp(),
                        };
                        if let Some(pkt) = log_if_failed(
                            PacketBuilder::new(P_FE2CL_CHAR_TIME_BUFF_TIME_TICK)
                                .with(&tick_pkt)
                                .with(&damage_result)
                                .build(),
                        ) {
                            self.entity_map.for_each_around(target, |c| {
                                c.send_payload(pkt.clone());
                            });
                        }
                    }
                }
            }
        }
    }

    fn tick_entity(&mut self, id: EntityID, time: &SystemTime) {
        match id {
            EntityID::Egg(egg_id) => Egg::tick(self, time, egg_id),
            EntityID::Slider(slider_id) => Slider::tick(self, slider_id),
            EntityID::NPC(npc_id) => NPC::tick(self, npc_id),
            EntityID::Player(pc_id) => Player::tick(self, pc_id, time),
        }
    }
}
