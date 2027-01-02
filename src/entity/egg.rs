use std::{any::Any, fmt::Display, time::SystemTime};

use crate::{
    chunk::{ChunkCoords, InstanceID},
    defines::WHITE_COCO_EGG,
    entity::{Entity, EntityID},
    net::{
        packet::{
            sP_FE2CL_SHINY_ENTER, sP_FE2CL_SHINY_EXIT, sP_FE2CL_SHINY_NEW, sShinyAppearanceData,
            PacketID::*,
        },
        FFClient,
    },
    state::ShardServerState,
    Position,
};

use super::Combatant;
use rand::Rng;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EggPrize {
    Taros(u32),
    FusionMatter,
    NanoPotions,
    WeaponBoosts,
    Booster(i16),
}

impl EggPrize {
    fn roll() -> Self {
        let mut rng = rand::thread_rng();
        Self::from_roll(rng.gen_range(0..100), &mut rng)
    }

    fn from_roll(roll: u8, rng: &mut impl Rng) -> Self {
        match roll {
            0..=19 => Self::Taros(rng.gen_range(100..=500)),
            20..=34 => Self::FusionMatter,
            35..=59 => Self::NanoPotions,
            60..=84 => Self::WeaponBoosts,
            85..=94 => Self::Booster(rng.gen_range(168..=170)),
            _ => Self::Booster(171),
        }
    }
}

#[test]
fn finders_prize_weights_and_item_ranges() {
    let mut totals = [0; 6];
    let mut rng = rand::thread_rng();
    for roll in 0..100 {
        let index = match EggPrize::from_roll(roll, &mut rng) {
            EggPrize::Taros(100..=500) => 0,
            EggPrize::FusionMatter => 1,
            EggPrize::NanoPotions => 2,
            EggPrize::WeaponBoosts => 3,
            EggPrize::Booster(168..=170) => 4,
            EggPrize::Booster(171) => 5,
            other => panic!("Unrecognized Finders Keepers prize {other:?}"),
        };
        totals[index] += 1;
    }
    assert_eq!(totals, [20, 15, 25, 25, 10, 5]);
}

#[derive(Debug, Clone)]
pub struct Egg {
    id: i32,
    ty: i32,
    position: Position,
    instance_id: InstanceID,
    respawn_time: Option<SystemTime>,
    summoned: bool,
    // Keep the draw across refused pickups, e.g. when a booster cannot fit.
    pub(crate) prize: Option<EggPrize>,
}
impl Egg {
    pub fn new(
        id: i32,
        ty: i32,
        position: Position,
        instance_id: InstanceID,
        summoned: bool,
    ) -> Self {
        Self {
            id,
            ty,
            position,
            instance_id,
            respawn_time: None,
            summoned,
            prize: (ty == WHITE_COCO_EGG).then(EggPrize::roll),
        }
    }

    pub fn is_live(&self) -> bool {
        self.respawn_time.is_none()
    }

    pub fn is_summoned(&self) -> bool {
        self.summoned
    }

    pub fn get_type(&self) -> i32 {
        self.ty
    }

    pub fn get_instance_id(&self) -> InstanceID {
        self.instance_id
    }

    /// Takes the E.G.G. out of the world until `respawn_time`. Summoned eggs
    /// never come back, so they get marked for cleanup by the caller instead.
    pub fn pick_up(&mut self, respawn_time: SystemTime) {
        self.respawn_time = Some(respawn_time);
    }

    fn appearance(&self) -> sShinyAppearanceData {
        sShinyAppearanceData {
            iShiny_ID: self.id,
            iShinyType: self.ty,
            iMapNum: self.instance_id.map_num as i32,
            iX: self.position.x,
            iY: self.position.y,
            iZ: self.position.z,
        }
    }

    pub(super) fn send_finders_site(&self, client: &FFClient) {
        client.send_packet(
            P_FE2CL_FINDERS_SITE,
            &sP_FE2CL_SHINY_NEW {
                ShinyAppearanceData: self.appearance(),
            },
        );
    }

    pub(super) fn send_private_spawn(&self, client: &FFClient) {
        client.send_packet(
            P_FE2CL_SHINY_NEW,
            &sP_FE2CL_SHINY_NEW {
                ShinyAppearanceData: self.appearance(),
            },
        );
    }
}
impl Display for Egg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Egg({})", self.id)
    }
}
impl Entity for Egg {
    fn visible_to(&self, observer: &dyn Entity) -> bool {
        self.ty != WHITE_COCO_EGG
            || observer
                .as_any()
                .downcast_ref::<super::Player>()
                .is_some_and(|player| player.sees_white_eggs())
    }

    fn get_id(&self) -> EntityID {
        EntityID::Egg(self.id)
    }

    fn get_client(&self) -> Option<FFClient> {
        None
    }

    fn get_position(&self) -> Position {
        self.position
    }

    fn get_rotation(&self) -> i32 {
        0
    }

    fn get_speed(&self, _running: bool) -> i32 {
        0
    }

    fn get_chunk_coords(&self) -> ChunkCoords {
        ChunkCoords::from_pos_inst(self.position, self.instance_id)
    }

    fn set_position(&mut self, pos: Position) {
        self.position = pos;
    }

    fn set_rotation(&mut self, _rot: i32) {}

    fn send_enter(&self, client: &FFClient) {
        let pkt = sP_FE2CL_SHINY_ENTER {
            ShinyAppearanceData: self.appearance(),
        };
        client.send_packet(P_FE2CL_SHINY_ENTER, &pkt);
    }

    fn send_exit(&self, client: &FFClient) {
        let pkt = sP_FE2CL_SHINY_EXIT { iShinyID: self.id };
        client.send_packet(P_FE2CL_SHINY_EXIT, &pkt);
    }

    fn cleanup(self: Box<Self>, _state: &mut ShardServerState) {}

    fn as_combatant(&self) -> Option<&dyn Combatant> {
        None
    }

    fn as_combatant_mut(&mut self) -> Option<&mut dyn Combatant> {
        None
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}
impl Egg {
    pub fn tick(state: &mut ShardServerState, time: &SystemTime, egg_id: i32) {
        let egg = state.get_egg_mut(egg_id).unwrap();
        if let Some(respawn_time) = egg.respawn_time {
            if time >= &respawn_time {
                egg.respawn_time = None;
                egg.prize = (egg.ty == WHITE_COCO_EGG).then(EggPrize::roll);
                let chunk_coords = egg.get_chunk_coords();
                state
                    .entity_map
                    .update(EntityID::Egg(egg_id), Some(chunk_coords), true);
            }
        }
    }
}
