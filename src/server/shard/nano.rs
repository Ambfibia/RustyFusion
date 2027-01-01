use crate::{
    defines::*,
    entity::{Combatant, Entity, EntityID, Player},
    enums::*,
    error::*,
    item::Item,
    net::{
        packet::{PacketID::*, *},
        ClientMap, FFClient,
    },
    state::ShardServerState,
    tabledata::tdata_get,
};

/// 0104 calls the response identity `iMapNum`, but Retrobution stores it
/// directly in iRXCom and compares it to the selected NPC's network ID.
pub fn recall_register(pkt: Packet, client: &FFClient, state: &mut ShardServerState) -> FFResult<()> {
    // PacketReader accepts a prefix; this transaction must reject trailing data too.
    if pkt.read_bytes().len() != 4 + size_of::<sP_CL2FE_REQ_REGIST_RXCOM>() {
        client.send_packet(P_FE2CL_REP_REGIST_RXCOM_FAIL, &sP_FE2CL_REP_REGIST_RXCOM_FAIL { iErrorCode: 1 });
        return Err(FFError::build(Severity::Warning, "Malformed Recall registration".into()));
    }
    let request = *pkt.get::<sP_CL2FE_REQ_REGIST_RXCOM>()?;
    (|| {
        let pc_id = client.get_player_id()?;
        state.entity_map.validate_proximity(
            &[EntityID::Player(pc_id), EntityID::NPC(request.iNPCID)], RANGE_INTERACT,
        )?;
        let player = state.get_player(pc_id)?;
        let npc = state.get_npc(request.iNPCID)?;
        let carries_recall = (0..SIZEOF_NANO_CARRY_SLOT as usize)
            .filter_map(|slot| player.get_equipped_nano_id(slot))
            .filter_map(|id| player.get_nano(id)?.get_skill())
            .any(|skill| matches!(skill.skill_type, SkillType::Recall | SkillType::RecallGroup));
        if !carries_recall || player.is_dead() || player.instance_id.map_num == ID_OVERWORLD || npc.is_dead()
            || !npc.interactable || tdata_get().get_npc_stats(npc.ty)?.service_category != 17 {
            return Err(FFError::build(Severity::Warning, "Unavailable Recall Point".into()));
        }
        let pos = npc.get_position();
        let npc_id = npc.id;
        state.get_player_mut(pc_id)?.register_recall_point(npc_id, pos);
        client.send_packet(P_FE2CL_REP_REGIST_RXCOM, &sP_FE2CL_REP_REGIST_RXCOM {
            iMapNum: npc_id, iX: pos.x, iY: pos.y, iZ: pos.z,
        });
        Ok(())
    })().catch_fail(|| {
        client.send_packet(P_FE2CL_REP_REGIST_RXCOM_FAIL, &sP_FE2CL_REP_REGIST_RXCOM_FAIL { iErrorCode: 1 });
    })
}

/// Staff may use nano station actions anywhere; everyone else must stand at one.
fn at_nano_station(state: &ShardServerState, player: &Player) -> bool {
    player.perms as u32 <= CN_ACCOUNT_LEVEL__DEVELOPER
        || !state
            .entity_map
            .find_npcs(|npc| {
                npc.ty == TYPE_NANO_MACHINE
                    && npc.get_position().distance_to(&player.get_position()) <= RANGE_INTERACT
                    && npc.instance_id == player.instance_id
            })
            .is_empty()
}

pub fn nano_preset(pkt: Packet, client: &FFClient, state: &mut ShardServerState) -> FFResult<()> {
    (|| {
        if pkt.read_bytes().len() != 4 + size_of::<NanoPresetRequest>() {
            return Err(FFError::build(
                Severity::Warning,
                "Malformed Nano preset".into(),
            ));
        }
        let request = pkt.get::<NanoPresetRequest>()?;
        let pc_id = client.get_player_id()?;
        let player = state.get_player_mut(pc_id)?;
        let previous_slot = player.get_active_nano_slot();
        let remaining = player.use_nano_summoner(request.inventory_slot as usize, request.nanos)?;
        let active = player.get_active_nano_slot();
        let reply = NanoPresetReply {
            inventory_slot: request.inventory_slot,
            remaining: remaining.into_proto(),
            nanos: player.nano_data.as_slots().map(i32::from),
            active_slot: active.map_or(i32::from(NANO_SLOT_NONE), |slot| slot as i32),
        };
        client.send_packet(P_FE2CL_REP_NANO_PRESET_SUCC, &reply);
        if previous_slot != active {
            let flags = player.get_condition_bit_flag();
            broadcast_recall(pc_id, flags, state);
        }
        Ok(())
    })()
    .catch_fail(|| {
        client.send_packet(
            P_FE2CL_REP_NANO_PRESET_FAIL,
            &sP_FE2CL_REP_PC_ITEM_USE_FAIL { iErrorCode: 1 },
        );
    })
}

pub fn nano_convert(pkt: Packet, client: &FFClient, state: &mut ShardServerState) -> FFResult<()> {
    (|| {
        if pkt.read_bytes().len() != 4 + size_of::<NanoConvertRequest>() {
            return Err(FFError::build(Severity::Warning, "Malformed Nano conversion".into()));
        }
        let request = pkt.get::<NanoConvertRequest>()?;
        let pc_id = client.get_player_id()?;
        let player = state.get_player_mut(pc_id)?;
        let remaining = player.convert_nano(
            request.inventory_slot as usize,
            request.nano_id,
            CombatStyle::try_from(request.style)?,
        )?;
        client.send_packet(
            P_FE2CL_REP_NANO_CONVERT_SUCC,
            &NanoConvertReply {
                inventory_slot: request.inventory_slot,
                remaining: remaining.into_proto(),
                nano_id: request.nano_id,
                style: request.style,
            },
        );
        let update = active_nano_update(player, false);
        state.entity_map.for_each_around(EntityID::Player(pc_id), |peer| {
            peer.send_packet(P_FE2CL_NANO_ACTIVE, &update);
        });
        Ok(())
    })()
    .catch_fail(|| {
        client.send_packet(
            P_FE2CL_REP_NANO_CONVERT_FAIL,
            &sP_FE2CL_REP_PC_ITEM_USE_FAIL { iErrorCode: 1 },
        );
    })
}

pub fn nano_equip(pkt: Packet, clients: &ClientMap, state: &mut ShardServerState) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_NANO_EQUIP = pkt.get()?;

    let player = state.get_player(pc_id)?;
    if !at_nano_station(state, player) {
        return Err(FFError::build(
            Severity::Warning,
            format!("{} tried to equip a nano without a nano station", player),
        ));
    }

    let player = state.get_player_mut(pc_id)?;
    player.change_nano(pkt.iNanoSlotNum as usize, Some(pkt.iNanoID))?;

    let deactivate = player.get_active_nano_slot() == Some(pkt.iNanoSlotNum as usize);
    let resp = sP_FE2CL_REP_NANO_EQUIP_SUCC {
        iNanoID: pkt.iNanoID,
        iNanoSlotNum: pkt.iNanoSlotNum,
        bNanoDeactive: if deactivate { 1 } else { 0 },
    };

    if deactivate {
        player.deactivate_nano();
        let bcast = sP_FE2CL_NANO_ACTIVE {
            iPC_ID: pc_id,
            Nano: None.into_proto(),
            iConditionBitFlag: player.get_condition_bit_flag(),
            eCSTB___Add: 0,
        };

        state
            .entity_map
            .for_each_around(EntityID::Player(pc_id), |c| {
                c.send_packet(P_FE2CL_NANO_ACTIVE, &bcast);
            });
    }

    client.send_packet(P_FE2CL_REP_NANO_EQUIP_SUCC, &resp);
    Ok(())
}

pub fn nano_unequip(
    pkt: Packet,
    clients: &ClientMap,
    state: &mut ShardServerState,
) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_NANO_UNEQUIP = pkt.get()?;

    let player = state.get_player_mut(pc_id)?;
    player.change_nano(pkt.iNanoSlotNum as usize, None)?;

    let deactivate = player.get_active_nano_slot() == Some(pkt.iNanoSlotNum as usize);
    let resp = sP_FE2CL_REP_NANO_UNEQUIP_SUCC {
        iNanoSlotNum: pkt.iNanoSlotNum,
        bNanoDeactive: if deactivate { 1 } else { 0 },
    };

    if deactivate {
        player.deactivate_nano();
        let bcast = sP_FE2CL_NANO_ACTIVE {
            iPC_ID: pc_id,
            Nano: None.into_proto(),
            iConditionBitFlag: player.get_condition_bit_flag(),
            eCSTB___Add: 0,
        };

        state
            .entity_map
            .for_each_around(EntityID::Player(pc_id), |c| {
                c.send_packet(P_FE2CL_NANO_ACTIVE, &bcast);
            });
    }

    client.send_packet(P_FE2CL_REP_NANO_UNEQUIP_SUCC, &resp);
    Ok(())
}

fn active_nano_update(player: &Player, buff_applied: bool) -> sP_FE2CL_NANO_ACTIVE {
    sP_FE2CL_NANO_ACTIVE {
        iPC_ID: player.get_player_id(),
        Nano: player.get_active_nano().map(|n| n.presentation_entry()).unwrap_or_default(),
        iConditionBitFlag: player.get_condition_bit_flag(),
        eCSTB___Add: buff_applied as i32,
    }
}

pub fn nano_active(pkt: Packet, clients: &ClientMap, state: &mut ShardServerState) -> FFResult<()> {
    let client = clients.get_sender();
    let pc_id = client.get_player_id()?;
    let pkt: &sP_CL2FE_REQ_NANO_ACTIVE = pkt.get()?;

    let player = state.get_player_mut(pc_id)?;
    let buff_applied = if pkt.iNanoSlotNum == NANO_SLOT_NONE {
        player.deactivate_nano();
        false
    } else {
        if player.is_dead() || player.skyway_ride.is_some() || player.vehicle_speed.is_some() {
            return Err(FFError::build(Severity::Warning, "Nano activation is not available".to_owned()));
        }
        player.activate_nano(pkt.iNanoSlotNum as usize)?
    };

    let resp = sP_FE2CL_REP_NANO_ACTIVE_SUCC {
        iActiveNanoSlotNum: pkt.iNanoSlotNum,
        eCSTB___Add: buff_applied as i32,
    };

    let bcast = active_nano_update(player, buff_applied);

    state
        .entity_map
        .for_each_around(EntityID::Player(pc_id), |c| {
            c.send_packet(P_FE2CL_NANO_ACTIVE, &bcast);
        });

    client.send_packet(P_FE2CL_REP_NANO_ACTIVE_SUCC, &resp);
    Ok(())
}

/// A server-side recall must update the owner's slot and the visible companion
/// before announcing the action that caused it.
pub(super) fn notify_recall(
    client: &FFClient,
    pc_id: i32,
    condition_bit_flag: i32,
    state: &mut ShardServerState,
) {
    client.send_packet(
        P_FE2CL_REP_NANO_ACTIVE_SUCC,
        &sP_FE2CL_REP_NANO_ACTIVE_SUCC {
            iActiveNanoSlotNum: NANO_SLOT_NONE,
            eCSTB___Add: 0,
        },
    );
    broadcast_recall(pc_id, condition_bit_flag, state);
}

fn broadcast_recall(pc_id: i32, condition_bit_flag: i32, state: &mut ShardServerState) {
    let bcast = sP_FE2CL_NANO_ACTIVE {
        iPC_ID: pc_id,
        Nano: None.into_proto(),
        iConditionBitFlag: condition_bit_flag,
        eCSTB___Add: 0,
    };
    state
        .entity_map
        .for_each_around(EntityID::Player(pc_id), |c| {
            c.send_packet(P_FE2CL_NANO_ACTIVE, &bcast);
        });
}

pub fn charge_nano_stamina(client: &FFClient, state: &mut ShardServerState) -> FFResult<()> {
    let pc_id = client.get_player_id()?;
    let player = state.get_player_mut(pc_id)?;
    let available_potions = player.get_nano_potions();
    if available_potions == 0 {
        return Err(FFError::build(
            Severity::Warning,
            format!(
                "{} tried to charge nano stamina without any potions",
                player
            ),
        ));
    }

    let Some(active_nano) = player.get_active_nano_mut() else {
        return Err(FFError::build(
            Severity::Warning,
            format!(
                "{} tried to charge nano stamina without an active nano",
                player
            ),
        ));
    };

    let nano_id = active_nano.get_id();
    let current_stamina = active_nano.get_stamina();
    let depleted_stamina = (NANO_STAMINA_MAX - current_stamina) as u32;
    if depleted_stamina == 0 {
        return Ok(()); // nothing to do
    }

    let potions_to_use = depleted_stamina.min(available_potions);

    // heal nano
    let new_stamina = current_stamina + potions_to_use as i16;
    active_nano.set_stamina(new_stamina);

    // consume from player
    let player = state.get_player_mut(pc_id)?; // reborrow
    let new_available_potions = player.set_nano_potions(available_potions - potions_to_use);

    let resp = sP_FE2CL_REP_CHARGE_NANO_STAMINA {
        iBatteryN: new_available_potions as i32,
        iNanoID: nano_id,
        iNanoStamina: new_stamina,
    };

    client.send_packet(P_FE2CL_REP_CHARGE_NANO_STAMINA, &resp);
    Ok(())
}

pub fn nano_tune(pkt: Packet, client: &FFClient, state: &mut ShardServerState) -> FFResult<()> {
    let pkt: &sP_CL2FE_REQ_NANO_TUNE = pkt.get()?;
    let pc_id = client.get_player_id()?;
    (|| {
        // The client sends the row's tune number; the tuning row names the
        // skill it grants (OpenFusion Nanos.cpp setNanoSkill).
        let tuning = tdata_get().get_nano_tuning(pkt.iTuneID)?;
        if !tdata_get()
            .get_nano_stats(pkt.iNanoID)?
            .tunes
            .contains(&pkt.iTuneID)
        {
            return Err(FFError::build(
                Severity::Warning,
                format!("Tune {} doesn't belong to nano {}", pkt.iTuneID, pkt.iNanoID),
            ));
        }
        let skill_id = tuning.skill_id;

        let player = state.get_player(pc_id)?;
        let current_skill = player
            .get_nano(pkt.iNanoID)
            .ok_or(FFError::build(
                Severity::Warning,
                format!("Player does not have nano {}", pkt.iNanoID),
            ))?
            .selected_skill;
        // also absorbs a repeated request, which would otherwise pay again
        if current_skill == Some(skill_id) {
            return Err(FFError::build(
                Severity::Warning,
                format!("Nano {} already has skill {}", pkt.iNanoID, skill_id),
            ));
        }
        // the first tuning is free; changing a skill is a nano station service
        let free = current_skill.is_none();
        if !free && !at_nano_station(state, player) {
            return Err(FFError::build(
                Severity::Warning,
                format!("{} tried to retune a nano without a nano station", player),
            ));
        }

        // check for + consume tuning items
        let mut item_slots = [-1; 10];
        let mut items = [None.into_proto(); 10];
        let mut quantity_left = tuning.req_item_quantity;

        let mut player_working = player.clone();
        if !free && player.perms as u32 > CN_ACCOUNT_LEVEL__DEVELOPER {
            for (i, slot_num) in pkt.aiNeedItemSlotNum.iter().enumerate() {
                if quantity_left == 0 {
                    break;
                }

                let slot = player_working.get_item_mut(ItemLocation::Inven, *slot_num as usize)?;
                if slot.is_some_and(|stack| {
                    stack.ty == ItemType::General && stack.id == tuning.req_item_id
                }) {
                    let removed = Item::split_items(slot, quantity_left);
                    quantity_left -= removed.unwrap().quantity;
                    item_slots[i] = *slot_num;
                    items[i] = (*slot).into_proto();
                }
            }

            if quantity_left != 0 {
                return Err(FFError::build(
                    Severity::Warning,
                    format!(
                        "Not enough items to tune nano ({} < {})",
                        tuning.req_item_quantity - quantity_left,
                        tuning.req_item_quantity
                    ),
                ));
            }

            // consume FM; the price follows the player's level, not the tune
            let fm_cost = tdata_get()
                .get_player_stats(player_working.get_level())?
                .req_fm_nano_tune;
            if player_working.get_fusion_matter() < fm_cost {
                return Err(FFError::build(
                    Severity::Warning,
                    format!(
                        "Not enough fusion matter to tune nano {} ({} < {})",
                        pkt.iNanoID,
                        player_working.get_fusion_matter(),
                        fm_cost
                    ),
                ));
            }
            player_working.set_fusion_matter(player_working.get_fusion_matter() - fm_cost);
        }

        // Recall a nano whose skill changes, or its old passive buff would
        // outlive it (OpenFusion unsummons it before retuning).
        let recalled = player_working
            .get_active_nano()
            .is_some_and(|nano| nano.get_id() == pkt.iNanoID);
        if recalled {
            player_working.deactivate_nano();
        }
        player_working.tune_nano(pkt.iNanoID, Some(skill_id))?;
        // First tuning completes acquisition even away from a station. Commit
        // skill and slot together without displacing or summoning a companion.
        let slots = player_working.nano_data.as_slots();
        let carry_slot = if free && !slots.contains(&pkt.iNanoID) {
            slots.iter().position(|&id| id == 0)
        } else {
            None
        };
        if let Some(slot) = carry_slot {
            player_working.change_nano(slot, Some(pkt.iNanoID))?;
        }
        let player = state.get_player_mut(pc_id)?;
        *player = player_working; // commit changes

        if recalled {
            notify_recall(client, pc_id, player.get_condition_bit_flag(), state);
        }

        let player = state.get_player(pc_id)?;
        let resp = sP_FE2CL_REP_NANO_TUNE_SUCC {
            iNanoID: pkt.iNanoID,
            iSkillID: skill_id,
            iPC_FusionMatter: player.get_fusion_matter() as i32,
            aiItemSlotNum: item_slots,
            aItem: items,
        };

        client.send_packet(P_FE2CL_REP_NANO_TUNE_SUCC, &resp);
        if let Some(slot) = carry_slot {
            client.send_packet(
                P_FE2CL_REP_NANO_EQUIP_SUCC,
                &sP_FE2CL_REP_NANO_EQUIP_SUCC {
                    iNanoID: pkt.iNanoID,
                    iNanoSlotNum: slot as i16,
                    bNanoDeactive: 0,
                },
            );
        }
        Ok(())
    })()
    .catch_fail(|| {
        let resp = sP_FE2CL_REP_NANO_TUNE_FAIL {
            iPC_ID: pc_id,
            iErrorCode: unused!(),
        };

        client.send_packet(P_FE2CL_REP_NANO_TUNE_FAIL, &resp);
    })
}
