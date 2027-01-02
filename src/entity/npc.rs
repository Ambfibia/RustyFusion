use std::{
    collections::HashSet,
    fmt::{Display, Formatter},
    time::{Duration, Instant},
};

use uuid::Uuid;

use crate::{
    chunk::{ChunkCoords, InstanceID},
    defines::{NPC_RUN_DISTANCE, RANGE_INTERACT},
    entity::{Combatant, Entity, EntityID},
    enums::{BuffID, BuffType, CharType, CombatStyle, CombatantTeam, MoveStyle},
    error::FFResult,
    helpers,
    net::{
        packet::{
            sNPCAppearanceData, sNPCGroupMemberInfo, sP_FE2CL_CHAR_TIME_BUFF_TIME_OUT,
            sP_FE2CL_NPC_ENTER, sP_FE2CL_NPC_EXIT, sP_FE2CL_NPC_MOVE, PacketID::*,
        },
        FFClient,
    },
    path::Path,
    scripting::scripting_get,
    skills::{BuffContainer, BuffInstance},
    state::ShardServerState,
    tabledata::tdata_get,
    util::{self, clamp_max, clamp_min},
    Position,
};

#[derive(Debug, Clone)]
pub struct NPC {
    pub id: i32,
    pub authored_id:Option<i32>,
    pub private_owner:Option<i32>,
    pub private_actor:Option<usize>,
    pub ty: i32,
    pub hidden: bool,
    pub map_icon: bool,
    pub interactable: bool,
    pub scale: f32,
    pub spawn_position: Position,
    /// Leash anchor for the current encounter (OpenFusion Mob::roamX/Y/Z).
    pub combat_origin: Option<Position>,
    position: Position,
    rotation: i32,
    hp: i32,
    pub team: CombatantTeam,
    pub target_id: Option<EntityID>,
    pub last_attacked_by: Option<EntityID>,
    pub(crate) died_at: Option<Instant>,
    pub invulnerable: bool,
    pub retreating: bool,
    pub instance_id: InstanceID,
    pub tight_follow: Option<(EntityID, Position)>,
    pub path: Option<Path>,
    /// TableData route retained while combat temporarily owns `path`.
    pub authored_path: Option<Path>,
    pub group_id: Option<Uuid>,
    pub loose_follow: Option<EntityID>,
    pub mission_escort: Option<crate::escort::Escort>,
    pub interacting_pcs: HashSet<i32>,
    pub summoned: bool,
    pub ai: Option<String>,
    /// Corruption attack being wound up, if any (OpenFusion `skillStyle >= 0`).
    pub corruption: Option<PendingCorruption>,
    pub eruption: Option<(i16, Position, i32)>,
    // 0104 has no condition bit for Armor Break. All attackers share the NPC's timer.
    armor_broken_until: Option<Instant>,
    buffs: BuffContainer,
}

/// A corruption attack between its READY broadcast and its HIT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingCorruption {
    pub skill_id: i16,
    pub style: CombatStyle,
    pub target_pc_id: i32,
}
impl NPC {
    pub fn ordinary_visible(&self,player:&super::Player)->bool{
        if self.private_owner.is_some_and(|owner|owner!=player.get_player_id()){return false;}
        if self.private_owner.is_some(){return !self.hidden;}
        player.npc_visibility.get(&self.authored_id.unwrap_or(self.id)).copied().unwrap_or(!self.hidden)
    }
    /// The NPC table's `m_iPower`, with no flat bonus. OpenFusion's
    /// `Combat::npcAttackPc` hits players with exactly this value.
    pub fn get_table_power(&self) -> i32 {
        tdata_get().get_npc_stats(self.ty).unwrap().power
    }

    pub fn new(
        id: i32,
        ty: i32,
        position: Position,
        angle: i32,
        instance_id: InstanceID,
    ) -> FFResult<Self> {
        let stats = tdata_get().get_npc_stats(ty)?;
        Ok(Self {
            id,
            authored_id:None,
            private_owner:None,
            private_actor:None,
            ty,
            hidden: false,
            map_icon: true,
            interactable: true,
            scale: 1.,
            spawn_position: position,
            combat_origin: None,
            position,
            rotation: angle % 360,
            hp: stats.max_hp as i32,
            team: stats.team,
            target_id: None,
            last_attacked_by: None,
            died_at: None,
            invulnerable: false,
            retreating: false,
            instance_id,
            tight_follow: None,
            path: None,
            authored_path: None,
            group_id: None,
            loose_follow: None,
            mission_escort: None,
            interacting_pcs: HashSet::new(),
            summoned: false,
            ai: None,
            corruption: None,
            eruption: None,
            armor_broken_until: None,
            buffs: BuffContainer::default(),
        })
    }

    pub fn clear_buffs(&mut self) {
        self.buffs.clear();
        self.armor_broken_until = None;
    }

    pub(crate) fn break_armor(&mut self, now: Instant) {
        const ARMOR_BREAK_DURATION: Duration = Duration::from_secs(5);
        self.armor_broken_until = Some(now + ARMOR_BREAK_DURATION);
    }

    pub(crate) fn armor_broken(&self, now: Instant) -> bool {
        self.armor_broken_until.is_some_and(|until| now < until)
    }

    pub fn acquire_target(&mut self, target: EntityID) {
        if self.target_id.is_none() {
            self.combat_origin = Some(self.position);
        }
        self.target_id = Some(target);
    }

    pub fn move_towards(&mut self, position: Position, speed: Option<i32>) -> bool {
        let stats = tdata_get().get_npc_stats(self.ty).unwrap();

        let own_pos = self.get_position();
        let following_distance = stats.radius;
        let (target_pos, too_close) = position.interpolate(&own_pos, following_distance as f32);

        if too_close {
            return false;
        }

        let speed = speed.unwrap_or_else(|| {
            let dist = own_pos.distance_to(&target_pos);
            if dist > NPC_RUN_DISTANCE {
                stats.run_speed
            } else {
                stats.walk_speed
            }
        });

        let mut path = Path::new_single(target_pos, speed);
        path.start();
        self.path = Some(path);
        true
    }

    pub fn set_path(&mut self, path: Path) {
        self.path = Some(path);
    }

    pub fn set_follow(&mut self, entity_id: EntityID) {
        self.loose_follow = Some(entity_id);
    }

    pub fn get_group_member_info(&self) -> sNPCGroupMemberInfo {
        sNPCGroupMemberInfo {
            iNPC_ID: self.id,
            iNPC_Type: self.ty,
            iHP: self.hp,
            iMapType: unused!(),
            iMapNum: self.instance_id.map_num as i32,
            iX: self.position.x,
            iY: self.position.y,
            iZ: self.position.z,
        }
    }

    pub fn get_name(&self) -> &'static str {
        tdata_get().get_npc_name(self.ty).unwrap()
    }

    fn get_appearance_data(&self) -> sNPCAppearanceData {
        sNPCAppearanceData {
            iNPC_ID: self.id,
            iNPCType: self.ty,
            iHP: self.get_hp(),
            iConditionBitFlag: self.get_condition_bit_flag(),
            iX: self.position.x,
            iY: self.position.y,
            iZ: self.position.z,
            iAngle: self.rotation,
            iBarkerType: unused!(),
        }
    }

    pub(crate) fn send_settings(&self, client: &FFClient, hidden: bool) {
        self.send_view_settings(client, hidden, false);
    }

    fn send_view_settings(&self, client: &FFClient, hidden: bool, scenery: bool) {
        let flags = i32::from(hidden)
            | (i32::from(self.map_icon && !scenery) << 1)
            | (i32::from(!self.interactable || scenery) << 2)
            // Same-instance escorts may also be non-interactive. Distinguish them
            // from projections that cannot block movement or be targeted at all.
            | (i32::from(scenery) << 3)
            // Temporary placements inherit their summoner's altitude, even in mid-jump.
            | (i32::from(self.summoned && !scenery) << 4);
        client.send_packet(P_FE2CL_NPC_EDITOR_SETTINGS, &crate::net::packet::NpcEditorSettings {
            id: self.id, flags, scale: self.scale,
        });
    }

    pub fn tick_movement_along_path(npc_id: i32, path: &mut Path, state: &mut ShardServerState) {
        let npc = state.get_npc(npc_id).unwrap();
        let stats = tdata_get().get_npc_stats(npc.ty).unwrap();
        let authored_walk = !path.run && npc.authored_path.as_ref().is_some_and(|authored|
            authored.get_points() == path.get_points())
            && npc.target_id.is_none() && !npc.retreating && npc.mission_escort.is_none();
        let mut speed = path.get_speed();
        // Civilian route timing must agree with the table's walking velocity.
        // Selecting Walk alone still made ghostduck travel at 300 instead of
        // 100, Numbuh 2020 at 300 instead of 200, and traffic at 900 instead
        // of 800. Keep slower authored legs and routes without a walk speed.
        // Combat patrols and escort paths retain their authored velocities.
        if authored_walk && !npc.can_fight() && stats.walk_speed > 0 {
            speed = speed.min(stats.walk_speed);
        }
        if state.get_npc(npc_id).unwrap().has_buff(BuffID::DnMoveSpeed, None) {
            speed /= 2;
        }
        let npc_eid = EntityID::NPC(npc_id);
        let old_pos = state.get_npc(npc_id).unwrap().position;
        let mut new_pos = old_pos;
        if path.tick_at_speed(&mut new_pos, speed) {
            // update angle, position, and chunks
            let npc = state.get_npc_mut(npc_id).unwrap();
            npc.set_position(new_pos);

            let new_angle = old_pos.angle_to(&new_pos) as i32;
            npc.set_rotation(util::angle_to_rotation(new_angle));

            let chunk_pos = npc.get_chunk_coords();
            state.entity_map.update(npc_eid, Some(chunk_pos), true);

            // broadcast movement
            let npc = state.get_npc(npc_id).unwrap(); // re-borrow
            // Some stationary mission givers have both movement speeds set
            // to zero. A short catch-up step still needs the walking clip.
            let walk_speed = if stats.walk_speed == 0
                && npc.mission_escort.as_ref().is_some_and(|escort| escort.follows)
            {
                300
            } else {
                stats.walk_speed
            };
            let move_style = if path.run || !authored_walk && speed > walk_speed {
                MoveStyle::Run
            } else {
                MoveStyle::Walk
            };

            let pkt = sP_FE2CL_NPC_MOVE {
                iNPC_ID: npc.id,
                iToX: npc.position.x,
                iToY: npc.position.y,
                iToZ: npc.position.z,
                iSpeed: speed,
                iMoveStyle: move_style as i16,
            };

            state
                .entity_map
                .for_each_npc_viewer(npc_eid, |c| c.send_packet(P_FE2CL_NPC_MOVE, &pkt));
        }
    }

    fn can_fight(&self) -> bool {
        if self.hidden||self.private_owner.is_some() { return false; }
        if self.mission_escort.as_ref().is_some_and(|escort| escort.fights) {
            return true;
        }
        // A route only makes a civilian move; it must not turn an AI-less
        // friendly NPC into a combatant (or a target for nearby mobs).
        // Check table stats first because the AI is taken out during tick.
        let stats = tdata_get().get_npc_stats(self.ty).unwrap();
        if stats.ai_type == 11 || (stats.ai_type == 0 && stats.team != CombatantTeam::Mob) {
            return false;
        }

        if self.path.is_some() {
            // Some patrolling mobs have AI type 0 but are still combatants.
            return true;
        }

        if self.ai.is_some() {
            return true;
        }

        stats.ai_type != 0
    }

    pub fn tick(state: &mut ShardServerState, npc_id: i32) {
        let npc_eid = EntityID::NPC(npc_id);

        // update interacting player list (no-alloc)
        let mut interacting_pc_ids =
            std::mem::take(&mut state.get_npc_mut(npc_id).unwrap().interacting_pcs);
        interacting_pc_ids.retain(|pc_id| {
            let pc_eid = EntityID::Player(*pc_id);
            state
                .entity_map
                .validate_proximity(&[npc_eid, pc_eid], RANGE_INTERACT)
                .is_ok()
        });
        state.get_npc_mut(npc_id).unwrap().interacting_pcs = interacting_pc_ids;

        // tick buffs
        let mut pending_buff_effects = std::mem::take(&mut state.pending_buff_effects);
        let npc = state.get_npc_mut(npc_id).unwrap();
        let buffs_updated = !npc.buffs.tick(npc_eid, &mut pending_buff_effects).is_empty();
        state.pending_buff_effects = pending_buff_effects;

        if buffs_updated {
            let npc = state.get_npc(npc_id).unwrap();
            let bcast = sP_FE2CL_CHAR_TIME_BUFF_TIME_OUT {
                eCT: CharType::NPC as i32,
                iID: npc_id,
                iConditionBitFlag: npc.buffs.get_bit_flags(),
            };

            state.entity_map.for_each_around(npc_eid, |c| {
                c.send_packet(P_FE2CL_CHAR_TIME_BUFF_TIME_OUT, &bcast)
            });
        }

        if crate::escort::tick(state, npc_id) {
            return;
        }
        if crate::mission_stage::tick_actor(state,npc_id){return;}

        // tick AI; we don't tick AI while PCs are interacting with the NPC
        let npc = state.get_npc(npc_id).unwrap(); // re-borrow
        if !npc.hidden && npc.ai.is_some() && npc.interacting_pcs.is_empty() {
            let scripting = scripting_get();
            scripting.lock().tick_npc(npc_id, state);
        }

        // tick path (after AI, so movements from Lua take effect immediately)
        let npc = state.get_npc_mut(npc_id).unwrap(); // re-borrow
        if let Some(mut path) = npc.path.take() {
            if !npc.is_dead() {
                if !path.is_done() {
                    NPC::tick_movement_along_path(npc_id, &mut path, state);
                }

                if !path.is_done() {
                    state.get_npc_mut(npc_id).unwrap().path = Some(path);
                }
            }
        }
    }
}
impl Display for NPC {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (id {}, type {})", self.get_name(), self.id, self.ty)
    }
}
impl Entity for NPC {
    fn get_id(&self) -> EntityID {
        EntityID::NPC(self.id)
    }

    fn get_client(&self) -> Option<FFClient> {
        None
    }

    fn get_position(&self) -> Position {
        self.position
    }

    fn get_rotation(&self) -> i32 {
        self.rotation
    }

    fn get_speed(&self, running: bool) -> i32 {
        let stats = tdata_get().get_npc_stats(self.ty).unwrap();
        let base_speed = if running {
            stats.run_speed
        } else {
            stats.walk_speed
        };

        let buffed_speed = self.buffs.get_buff_value(BuffID::UpMoveSpeed).unwrap_or(0);
        let speed = (base_speed + buffed_speed).max(0);
        if self.has_buff(BuffID::DnMoveSpeed, None) { speed / 2 } else { speed }
    }

    fn get_chunk_coords(&self) -> ChunkCoords {
        ChunkCoords::from_pos_inst(self.position, self.instance_id)
    }

    fn set_position(&mut self, pos: Position) {
        self.position = pos;
    }

    fn set_rotation(&mut self, rotation: i32) {
        self.rotation = rotation.rem_euclid(360);
    }

    fn send_enter(&self, client: &FFClient) {
        let pkt = sP_FE2CL_NPC_ENTER {
            NPCAppearanceData: self.get_appearance_data(),
        };
        client.send_packet(P_FE2CL_NPC_ENTER, &pkt);
        self.send_settings(client, self.hidden);
    }

    fn visible_to(&self, observer: &dyn Entity) -> bool {
        let Some(player)=observer.as_any().downcast_ref::<super::Player>()else{return !self.hidden&&self.private_owner.is_none();};
        if self.private_owner.is_some_and(|owner|owner!=player.get_player_id()){return false;}
        self.ordinary_visible(player)||(!player.user_view&&player.perms<=crate::defines::CN_ACCOUNT_LEVEL__GM as i16&&self.private_owner.is_none())
    }
    fn send_enter_for(&self, client: &FFClient, observer: &dyn Entity) {
        let Some(player) = observer.as_any().downcast_ref::<super::Player>() else {
            return self.send_enter(client);
        };
        let pkt = sP_FE2CL_NPC_ENTER {
            NPCAppearanceData: self.get_appearance_data(),
        };
        client.send_packet(P_FE2CL_NPC_ENTER, &pkt);
        self.send_view_settings(client, !self.ordinary_visible(player), self.instance_id != player.instance_id);
    }

    fn send_exit(&self, client: &FFClient) {
        let pkt = sP_FE2CL_NPC_EXIT { iNPC_ID: self.id };
        client.send_packet(P_FE2CL_NPC_EXIT, &pkt);
    }

    fn cleanup(self: Box<Self>, state: &mut ShardServerState) {
        // cleanup group
        if let Some(group_id) = self.group_id {
            helpers::remove_group_member(self.get_id(), group_id, state).unwrap();
        }

        // cleanup coroutine
        let scripting = scripting_get();
        scripting.lock().remove_npc(self.id);
    }

    fn as_combatant(&self) -> Option<&dyn Combatant> {
        if !self.can_fight() {
            return None;
        }
        Some(self)
    }

    fn as_combatant_mut(&mut self) -> Option<&mut dyn Combatant> {
        if !self.can_fight() {
            return None;
        }
        Some(self)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}
impl Combatant for NPC {
    fn get_condition_bit_flag(&self) -> i32 {
        self.buffs.get_bit_flags()
    }

    fn get_group_id(&self) -> Option<Uuid> {
        self.group_id
    }

    fn get_level(&self) -> i16 {
        let stats = tdata_get().get_npc_stats(self.ty).unwrap();
        stats.level
    }

    fn get_hp(&self) -> i32 {
        self.hp
    }

    fn get_max_hp(&self) -> i32 {
        let stats = tdata_get().get_npc_stats(self.ty).unwrap();
        stats.max_hp as i32
    }

    fn get_style(&self) -> Option<CombatStyle> {
        let stats = tdata_get().get_npc_stats(self.ty).unwrap();
        Some(stats.style)
    }

    fn get_team(&self) -> CombatantTeam {
        let stats = tdata_get().get_npc_stats(self.ty).unwrap();
        stats.team
    }

    fn get_char_type(&self) -> CharType {
        match self.get_team() {
            CombatantTeam::Friendly => CharType::NPC,
            CombatantTeam::Mob => CharType::Mob,
            _ => CharType::Unknown,
        }
    }

    fn get_aggro_factor(&self) -> f32 {
        if self.invulnerable {
            0.0
        } else {
            1.0
        }
    }

    fn get_target(&self) -> Option<EntityID> {
        self.target_id
    }

    fn is_dead(&self) -> bool {
        self.get_hp() <= 0
    }

    fn has_buff(&self, buff_id: BuffID, buff_type: Option<BuffType>) -> bool {
        self.buffs.has_buff(buff_id, buff_type)
    }

    // Only NPC-vs-NPC fights (escorts, friendly fighters) use this. Mobs hitting
    // players use the bare table power; see `NPC::get_table_power`.
    fn get_single_power(&self) -> i32 {
        const NPC_BASE_POWER: i32 = 450;
        NPC_BASE_POWER + self.get_table_power()
    }

    fn get_multi_power(&self) -> i32 {
        self.get_single_power()
    }

    fn get_defense(&self) -> i32 {
        // OF's damage formula makes friendly NPCs wayyy too weak,
        // so we buff them here
        const FRIENDLY_DEFENSE_MULTIPLIER: f32 = 2.5;
        let stats = tdata_get().get_npc_stats(self.ty).unwrap();
        match stats.team {
            CombatantTeam::Friendly => (stats.defense as f32 * FRIENDLY_DEFENSE_MULTIPLIER) as i32,
            _ => stats.defense,
        }
    }

    fn take_damage(&mut self, damage: i32, source: Option<EntityID>) -> i32 {
        // a mob winding up a corruption attack can't be hurt
        // (OpenFusion Mob::takeDamage)
        if self.invulnerable || self.retreating || self.corruption.is_some() {
            return 0;
        }

        if let Some(source) = source {
            self.last_attacked_by = Some(source);
            if self.target_id.is_none() {
                self.acquire_target(source);
            }
        }

        // any hit wakes a sleeping NPC (OpenFusion Mob::takeDamage); a stun
        // runs its full course
        self.buffs.remove_buff(BuffID::Sleep, None);

        let init_hp = self.hp;
        self.hp = clamp_min(self.hp - damage, 0);
        if init_hp > 0 && self.hp == 0 {
            self.died_at = Some(Instant::now());
        }
        init_hp - self.hp
    }

    fn heal(&mut self, amount: i32) -> i32 {
        let init_hp = self.hp;
        // never past max HP (OpenFusion CombatNPC::heal)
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
        self.buffs.remove_buff(buff_id, buff_type)
    }

    fn reset(&mut self) {
        self.last_attacked_by = None;
        self.died_at = None;
        self.target_id = None;
        self.combat_origin = None;
        self.retreating = false;
        self.hp = self.get_max_hp();
        // retreat and respawn drop every debuff and any windup
        // (OpenFusion clearDebuff)
        self.clear_buffs();
        self.corruption = None;
        self.eruption = None;
        if let Some(path) = &self.authored_path {
            self.path = Some(path.clone());
        }
    }
}

#[cfg(test)]
mod hidden_tests {
    use super::*;
    #[test]
    fn hidden_mob_cannot_fight(){
        crate::tabledata::tdata_init().unwrap();let ty=(1..4000).find(|&id|crate::tabledata::tdata_get().get_npc_stats(id).is_ok_and(|s|s.team==CombatantTeam::Mob)).unwrap();
        let mut npc=NPC::new(991,ty,crate::Position::default(),0,crate::chunk::InstanceID::default()).unwrap();npc.hidden=true;assert!(!npc.can_fight());
    }
}
