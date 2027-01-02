use super::*;
use crate::{enums::TransportationType, tabledata::TripData};

// Keep this order in the owner's active mask and in the saved miss counters.
#[derive(Debug, Copy, Clone)]
pub(crate) enum TravelService {
    Scamper,
    Skyway,
    Woosh,
}

impl TravelService {
    pub(crate) fn for_trip(trip: &TripData) -> FFResult<Self> {
        match trip.transportation_type {
            // Woosh uses the Warp protocol and registration table, just like SCAMPER.
            TransportationType::Warp if (973..=976).contains(&trip.npc_id) => Ok(Self::Woosh),
            TransportationType::Warp => Ok(Self::Scamper),
            TransportationType::Wyvern => Ok(Self::Skyway),
            _ => Err(FFError::build(
                Severity::Warning,
                "Unsupported trip type".into(),
            )),
        }
    }

    fn voucher(self) -> i16 {
        185 + self as i16
    }

    pub(crate) fn for_voucher(id: i16) -> Option<Self> {
        [Self::Scamper, Self::Skyway, Self::Woosh]
            .into_iter()
            .find(|s| s.voucher() == id)
    }

    fn bit(self) -> u8 {
        1 << (self as u8)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TravelVouchers {
    active: u8,
    misses: [u8; 3],
}

impl TravelVouchers {
    pub(crate) fn active(&self) -> u8 {
        self.active
    }

    // One INTEGER, explicitly ordered independently of the host's byte order.
    pub(crate) fn saved(&self) -> i32 {
        let [scamper, skyway, woosh] = self.misses;
        i32::from_le_bytes([self.active, scamper, skyway, woosh])
    }

    pub(crate) fn restore(&mut self, saved: i32) -> FFResult<()> {
        let [active, scamper, skyway, woosh] = saved.to_le_bytes();
        let misses = [scamper, skyway, woosh];
        if active > 7 || misses.iter().any(|&count| count > 19) {
            return Err(FFError::build(
                Severity::Warning,
                "Invalid saved travel vouchers".into(),
            ));
        }
        *self = Self { active, misses };
        Ok(())
    }

    pub(crate) fn fare(&self, service: TravelService, price: u32) -> u32 {
        if self.active & service.bit() == 0 {
            return price;
        }
        // Round the final price down to whole Taros, including on Turbo trips.
        (u64::from(price) * 4 / 5) as u32
    }
}

impl Player {
    pub(crate) fn send_travel_vouchers(
        &self,
        client: &FFClient,
        slot: i32,
        remaining: Option<Item>,
    ) {
        client.send_packet(
            P_FE2CL_TRAVEL_VOUCHERS,
            &TravelVoucherUpdate {
                active: i32::from(self.travel_vouchers.active),
                slot,
                remaining: remaining.into_proto(),
            },
        );
    }

    pub(crate) fn activate_voucher(
        &mut self,
        client: &FFClient,
        slot: usize,
        service: TravelService,
    ) -> FFResult<()> {
        // The Skyway fare is locked at boarding and charged only on arrival.
        if self.skyway_ride.is_some() || self.travel_vouchers.active & service.bit() != 0 {
            return Err(FFError::build(
                Severity::Warning,
                "Voucher cannot be activated".into(),
            ));
        }
        let remaining = self.consume_general_item(slot, service.voucher())?;
        self.travel_vouchers.active |= service.bit();
        self.send_travel_vouchers(client, slot as i32, remaining);
        Ok(())
    }

    pub(crate) fn complete_trip(&mut self, service: TravelService) {
        if self.travel_vouchers.active & service.bit() != 0 {
            self.travel_vouchers.active &= !service.bit();
            if let Some(client) = &self.client {
                self.send_travel_vouchers(client, -1, None);
            }
        }
        // A failed reward must never turn a completed trip into a failed departure.
        log_if_failed(self.roll_voucher(service, util::rand_range_inclusive(1, 20)));
    }

    fn roll_voucher(&mut self, service: TravelService, roll: u8) -> FFResult<()> {
        let Some(empty) = self.inventory.main.iter().position(Option::is_none) else {
            return Ok(());
        };
        let misses = &mut self.travel_vouchers.misses[service as usize];
        if roll > *misses + 1 {
            *misses += 1;
            return Ok(());
        }
        let mut item = Item::new(ItemType::General, service.voucher());
        let limit = item.get_stats()?.max_stack_size;
        let slot = self
            .inventory
            .main
            .iter()
            .position(|entry| {
                entry.is_some_and(|mut owned| {
                    let count = owned.quantity;
                    owned.quantity = 1;
                    owned == item && count < limit
                })
            })
            .unwrap_or(empty);
        item.quantity = self.inventory.main[slot].map_or(1, |owned| owned.quantity + 1);
        self.set_item(ItemLocation::Inven, slot, Some(item))?;
        self.travel_vouchers.misses[service as usize] = 0;
        if let Some(client) = &self.client {
            let packet = PacketBuilder::new(P_FE2CL_REP_REWARD_ITEM)
                .with(&sP_FE2CL_REP_REWARD_ITEM {
                    m_iCandy: self.get_taros() as i32,
                    m_iFusionMatter: self.get_fusion_matter() as i32,
                    m_iBatteryN: self.get_nano_potions() as i32,
                    m_iBatteryW: self.get_weapon_boosts() as i32,
                    iItemCnt: 1,
                    iFatigue: 100,
                    iFatigue_Level: 1,
                    iNPC_TypeID: 0,
                    iTaskID: 0,
                })
                .with(&sItemReward {
                    sItem: Some(item).into_proto(),
                    eIL: ItemLocation::Inven as i32,
                    iSlotNum: slot as i32,
                })
                .build()?;
            client.send_payload(packet);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TravelService::*;

    #[test]
    fn voucher_odds_rise_independently_and_reset_only_on_delivery() {
        crate::tabledata::tdata_init().unwrap();
        let mut player = Player::new(1, 0);
        for n in 1..=19 {
            player.roll_voucher(Scamper, n + 1).unwrap();
            assert_eq!(player.travel_vouchers.misses, [n, 0, 0]);
        }
        player.roll_voucher(Skyway, 2).unwrap();
        player.roll_voucher(Woosh, 1).unwrap();
        assert_eq!(player.travel_vouchers.misses, [19, 1, 0]);
        assert_eq!(
            player.inventory.main[0],
            Some(Item::new(ItemType::General, 187))
        );
        player.inventory.main[1..].fill(Some(Item::new(ItemType::General, 185)));
        player.roll_voucher(Scamper, 20).unwrap();
        assert_eq!(player.travel_vouchers.misses, [19, 1, 0]);
        player.inventory.main[1] = None;
        player.roll_voucher(Scamper, 20).unwrap();
        assert_eq!(player.travel_vouchers.misses, [0, 1, 0]);
        assert_eq!(player.inventory.main[2].unwrap().quantity, 2);
        player.roll_voucher(Skyway, 2).unwrap();
        assert_eq!(
            player.inventory.main[1],
            Some(Item::new(ItemType::General, 186))
        );
        assert_eq!(player.travel_vouchers.misses, [0, 0, 0]);
    }

    #[test]
    fn vouchers_stack_to_five_then_use_the_next_slot() {
        crate::tabledata::tdata_init().unwrap();
        let mut player = Player::new(1, 0);
        for (i, service) in [Scamper, Skyway, Woosh].into_iter().enumerate() {
            for _ in 0..6 {
                player.roll_voucher(service, 1).unwrap();
            }
            let first = player.inventory.main[i * 2].unwrap();
            assert_eq!(first.id, service.voucher());
            assert_eq!(first.quantity, 5);
            assert_eq!(
                player.inventory.main[i * 2 + 1],
                Some(Item::new(ItemType::General, service.voucher()))
            );
        }
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn voucher_migration_and_relogin_preserve_inventory_and_counters() {
        use crate::database::{open_test_sqlite, DbImpl};
        use deadpool_sqlite::rusqlite::Connection;
        crate::tabledata::tdata_init().unwrap();
        std::fs::create_dir_all("target/travel-vouchers").unwrap();
        let path = format!("target/travel-vouchers/{}.db", uuid::Uuid::new_v4());
        let db = open_test_sqlite(&path).await;
        let account = db.create_account("vouchers", "test").await.unwrap();
        let mut player = Player::new(2, 0);
        player.first_name = "Traveler".into();
        db.init_player(account.id, &player).await.unwrap();
        drop(db);
        Connection::open(&path)
            .unwrap()
            .execute("ALTER TABLE Players DROP COLUMN TravelVouchers", [])
            .unwrap();
        let db = open_test_sqlite(&path).await;
        let mut player = db.load_player(account.id, 2).await.unwrap().unwrap();
        assert_eq!(player.travel_vouchers.saved(), 0);
        player.travel_vouchers = TravelVouchers {
            active: 3,
            misses: [5, 9, 19],
        };
        player.roll_voucher(Woosh, 20).unwrap();
        db.save_player(&player).await.unwrap();
        drop(db);
        let db = open_test_sqlite(&path).await;
        let roster = db.load_players(account.id).await.unwrap();
        assert_eq!(roster[0].travel_vouchers, player.travel_vouchers);
        let restored = db.load_player(account.id, 2).await.unwrap().unwrap();
        assert_eq!(restored.travel_vouchers, player.travel_vouchers);
        assert_eq!(
            restored.inventory.main[0],
            Some(Item::new(ItemType::General, 187))
        );
        drop(db);
        // The SQLite pool can release worker handles asynchronously on Windows.
        for attempt in 0..50 {
            match std::fs::remove_file(&path) {
                Ok(()) => break,
                Err(e) if attempt < 49 && e.raw_os_error() == Some(32) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("Failed to remove {path}: {e}"),
            }
        }
    }
}
