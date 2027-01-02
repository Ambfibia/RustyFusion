//! Network identities of permanent spawns. Every channel shares one entity
//! registry, including NPCs on different maps. Never size a range from the
//! current table length or the number of enabled channels.
use crate::defines::{CN_MAX_COUNT_NPC_GROUP_MEMBER, MAX_NUM_CHANNELS};

const KEYS: u32 = 1_000_000;
pub(crate) const MEMBERS: u32 = CN_MAX_COUNT_NPC_GROUP_MEMBER;
const EDITOR_BASE: u32 = (2 + MEMBERS) * KEYS;
const CHANNEL_WIDTH: u32 = EDITOR_BASE + MEMBERS * KEYS;
pub(crate) const FIRST_TRANSIENT: u32 = CHANNEL_WIDTH * MAX_NUM_CHANNELS as u32 + 1;
const _: () = assert!(FIRST_TRANSIENT <= i32::MAX as u32);

/// Zero-based address on one channel. The leader owns slot 0.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SpawnId(u32);

impl SpawnId {
    pub(crate) fn npc(key: u32) -> Option<Self> {
        (key < KEYS).then_some(Self(key))
    }

    pub(crate) fn mob(key: u32) -> Option<Self> {
        (key < KEYS).then(|| Self(KEYS + key))
    }

    pub(crate) fn group(key: u32) -> Option<Self> {
        (key < KEYS).then(|| Self(2 * KEYS + key * MEMBERS))
    }

    pub(crate) fn editor(key: u32) -> Option<Self> {
        (key < KEYS).then(|| Self(EDITOR_BASE + key * MEMBERS))
    }

    pub(crate) fn network(self, channel: u8, member: u32) -> i32 {
        assert!((1..=MAX_NUM_CHANNELS).contains(&usize::from(channel)));
        assert!(member < MEMBERS);
        ((u32::from(channel) - 1) * CHANNEL_WIDTH + self.0 + member + 1) as i32
    }
}
