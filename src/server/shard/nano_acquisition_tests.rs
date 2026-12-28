use std::collections::{HashMap, HashSet};

use crate::{
    chunk::{EntityMap, TickMode},
    entity::{Combatant, Player},
    net::{
        packet::{Packet, PacketID::*, *},
        ClientMap, ClientMessage, ClientMetadata, ClientType, FFClient,
    },
    server::shard::gm::gm_pc_give_nano,
    state::ShardServerState,
    tabledata::{tdata_get, tdata_init},
};

fn fixture() -> (
    ShardServerState,
    HashMap<usize, FFClient>,
    tokio::sync::mpsc::UnboundedReceiver<ClientMessage>,
) {
    tdata_init().unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let client = FFClient::new(
        tx,
        ClientMetadata::new(
            "127.0.0.1:39003".parse().unwrap(),
            Some(ClientType::GameClient {
                account_id: 1,
                serial_key: 1,
                pc_id: Some(1),
            }),
        ),
    );
    let mut player = Player::new(1, 0);
    player.set_player_id(1);
    player.perms = 30;
    player.set_level(5).unwrap();
    player.set_fusion_matter(123);
    player.set_client(client.clone());
    let mut state = ShardServerState {
        shard_id: None,
        login_server_conn_id: None,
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
    state.entity_map.track(Box::new(player), TickMode::Always);
    (state, HashMap::from([(1, client)]), rx)
}

#[test]
fn gm_nano_is_ownership_not_level_and_repeat_is_unchanged() {
    let (mut state, clients, mut rx) = fixture();
    let request = || {
        Packet::new(
            P_CL2FE_REQ_PC_GIVE_NANO,
            &sP_CL2FE_REQ_PC_GIVE_NANO { iNanoID: 46 },
        )
        .unwrap()
    };
    gm_pc_give_nano(request(), &ClientMap::new(1, &clients), &mut state).unwrap();
    let player = state.get_player(1).unwrap();
    assert_eq!(player.get_level(), 5);
    assert_eq!(player.get_fusion_matter(), 123);
    assert!(player.get_nano(46).is_some());
    let ClientMessage::SendPacket(reply) = rx.try_recv().unwrap() else {
        panic!("missing reply")
    };
    assert_eq!(reply.id(), P_FE2CL_REP_PC_NANO_CREATE_SUCC);
    assert_eq!(
        {
            reply
                .get::<sP_FE2CL_REP_PC_NANO_CREATE_SUCC>()
                .unwrap()
                .iPC_Level
        },
        5
    );
    assert!(gm_pc_give_nano(request(), &ClientMap::new(1, &clients), &mut state).is_err());
    assert_eq!(state.get_player(1).unwrap().get_level(), 5);
    assert_eq!(state.get_player(1).unwrap().get_fusion_matter(), 123);
    let ClientMessage::SendPacket(reply) = rx.try_recv().unwrap() else {
        panic!("missing reply")
    };
    assert_eq!(reply.id(), P_FE2CL_REP_PC_NANO_CREATE_FAIL);
    assert_eq!(
        {
            reply
                .get::<sP_FE2CL_REP_PC_NANO_CREATE_FAIL>()
                .unwrap()
                .iErrorCode
        },
        2
    );
}

#[test]
fn gm_nano_50_obeys_loaded_content_without_progression() {
    let (mut state, clients, mut rx) = fixture();
    let known = tdata_get().get_nano_stats(50).is_ok();
    let request = Packet::new(
        P_CL2FE_REQ_PC_GIVE_NANO,
        &sP_CL2FE_REQ_PC_GIVE_NANO { iNanoID: 50 },
    )
    .unwrap();
    assert_eq!(
        gm_pc_give_nano(request, &ClientMap::new(1, &clients), &mut state).is_ok(),
        known
    );
    let player = state.get_player(1).unwrap();
    assert_eq!(player.get_level(), 5);
    assert_eq!(player.get_fusion_matter(), 123);
    assert_eq!(player.get_nano(50).is_some(), known);
    let ClientMessage::SendPacket(reply) = rx.try_recv().unwrap() else {
        panic!("missing reply")
    };
    assert_eq!(
        reply.id(),
        if known {
            P_FE2CL_REP_PC_NANO_CREATE_SUCC
        } else {
            P_FE2CL_REP_PC_NANO_CREATE_FAIL
        }
    );
    if !known {
        assert_eq!(
            {
                reply
                    .get::<sP_FE2CL_REP_PC_NANO_CREATE_FAIL>()
                    .unwrap()
                    .iErrorCode
            },
            1
        );
    }
}

fn prepare_task(state: &mut ShardServerState, task_id: i32, level: i16, fm: u32) {
    use crate::entity::{Entity, NPC};
    use crate::mission::Task;
    let def = tdata_get().get_task_definition(task_id).unwrap();
    let player = state.get_player_mut(1).unwrap();
    player.set_level(level).unwrap();
    // Avoid invoking auto-start while constructing a completion fixture.
    let mut task: Task = def.into();
    // A final escort leg must still own its living companion at reward time.
    let escort = def.obj_escort_npc_type.map(|ty| {
        if let Some(map) = def.prereq_map_num {
            player.instance_id.map_num = map;
        }
        let npc = NPC::new(99002, ty, player.get_position(), 0, player.instance_id).unwrap();
        task.escort_npc_id = Some(npc.id);
        npc
    });
    for count in task.remaining_enemy_defeats.values_mut() {
        *count = 0;
    }
    assert!(player.mission_journal.start_task(task, level).unwrap());
    player.set_fusion_matter(fm);
    for (&id, &count) in &def.obj_qitems {
        player.set_quest_item_count(id, count).unwrap();
    }
    if let Some(npc) = escort {
        let id = npc.id;
        let chunk = npc.get_chunk_coords();
        let key = state.entity_map.track(Box::new(npc), TickMode::Never);
        state.entity_map.update(key, Some(chunk), false);
        crate::escort::start(state, id, 1, task_id);
    }
}

fn end_task(
    state: &mut ShardServerState,
    clients: &HashMap<usize, FFClient>,
    task_id: i32,
) -> crate::error::FFResult<()> {
    use crate::{chunk::ChunkCoords, entity::{Entity, EntityID, NPC}};
    let npc_id = if let Some(kind) = tdata_get().get_task_definition(task_id)?.obj_npc_type {
        let player = state.get_player(1)?;
        let at = player.get_position();
        let instance = player.get_instance_id();
        let npc = NPC::new(99001, kind, at, 0, instance)?;
        state.entity_map.track(Box::new(npc), TickMode::Never);
        state.entity_map.update(EntityID::NPC(99001), Some(ChunkCoords::from_pos_inst(at, instance)), false);
        99001
    } else { 0 };
    super::mission::task_end(
        Packet::new(
            P_CL2FE_REQ_PC_TASK_END,
            &sP_CL2FE_REQ_PC_TASK_END {
                iTaskNum: task_id,
                iNPC_ID: npc_id,
                iBox1Choice: 0,
                iBox2Choice: 0,
                iEscortNPC_ID: 0,
            },
        )
        .unwrap(),
        &ClientMap::new(1, clients),
        state,
    )
}

#[test]
fn growth_banks_excess_fm_until_each_nano_is_earned() {
    use crate::defines::{CN_ACCOUNT_LEVEL__USER, PC_FUSIONMATTER_MAX};

    for (level, task, cost, balance) in [
        (4, 1142, 2510, 2510),
        (4, 1142, 2510, 3000),
        (4, 1142, 2510, 5940),
        (4, 1142, 2510, 7000),
        (5, 833, 3780, 330000),
    ] {
        let (mut state, clients, _rx) = fixture();
        let player = state.get_player_mut(1).unwrap();
        player.perms = CN_ACCOUNT_LEVEL__USER as i16;
        player.set_future_done();
        player.unlock_nano(level).unwrap();
        player.instance_id.map_num = tdata_get()
            .get_task_definition(task)
            .unwrap()
            .prereq_map_num
            .unwrap();
        prepare_task(&mut state, task, level, balance);
        end_task(&mut state, &clients, task).unwrap();
        let player = state.get_player(1).unwrap();
        assert_eq!(player.get_level(), level + 1);
        assert!(player.get_nano(level + 1).is_some());
        assert_eq!(player.get_fusion_matter(), balance - cost);
        let next = tdata_get().get_player_stats(level + 1).unwrap();
        assert_eq!(
            player.mission_journal.has_nano_mission(),
            balance - cost >= next.req_fm_nano_create
        );
    }

    let (mut state, _, _rx) = fixture();
    let player = state.get_player_mut(1).unwrap();
    player.perms = CN_ACCOUNT_LEVEL__USER as i16;
    player.set_level(35).unwrap();
    assert_eq!(player.set_fusion_matter(u32::MAX), PC_FUSIONMATTER_MAX);
    player.set_level(36).unwrap();
    assert_eq!(
        player.set_fusion_matter(u32::MAX),
        tdata_get().get_player_stats(36).unwrap().fm_limit
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn full_meter_still_pays_world_missions_and_survives_relogin() {
    use crate::database::{open_test_sqlite, DbImpl};
    use crate::defines::CN_ACCOUNT_LEVEL__USER;

    let (mut state, clients, mut rx) = fixture();
    let player = state.get_player_mut(1).unwrap();
    player.perms = CN_ACCOUNT_LEVEL__USER as i16;
    player.set_level(4).unwrap();
    player.set_future_done();
    player.unlock_nano(4).unwrap();
    player.set_fusion_matter(2509);
    assert!(!player.mission_journal.has_nano_mission());
    player.set_fusion_matter(2510);
    assert_eq!(player.mission_journal.get_current_task_ids(), [1135]);

    // The final talk with NPC 704 pays 300 FM while the Nano slot is occupied.
    prepare_task(&mut state, 677, 4, 5940);
    end_task(&mut state, &clients, 677).unwrap();
    let player = state.get_player(1).unwrap();
    assert_eq!(player.get_fusion_matter(), 6240);
    assert!(player.mission_journal.is_mission_completed(7).unwrap());
    assert_eq!(player.mission_journal.get_current_task_ids(), [1135]);
    let packets: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|m| match m {
            ClientMessage::SendPacket(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(
        packets
            .iter()
            .filter(|p| p.id() == P_FE2CL_REP_PC_TASK_START_SUCC)
            .count(),
        1
    );
    assert!(packets
        .iter()
        .filter(|p| p.id() == P_FE2CL_REP_REWARD_ITEM)
        .any(|p| p.get::<sP_FE2CL_REP_REWARD_ITEM>().unwrap().m_iFusionMatter == 6240));

    let path = format!("target/nano-growth-{}.db", uuid::Uuid::new_v4());
    let db = open_test_sqlite(&path).await;
    let account = db
        .create_account("nano_growth", "unused-test-hash")
        .await
        .unwrap();
    db.init_player(account.id, player).await.unwrap();
    db.save_player(player).await.unwrap();
    drop(db);
    let db = open_test_sqlite(&path).await;
    let mut loaded = db.load_player(account.id, 1).await.unwrap().unwrap();
    assert_eq!(loaded.get_fusion_matter(), 6240);
    assert_eq!(loaded.mission_journal.get_current_task_ids(), [1135]);
    assert!(loaded.mission_journal.is_mission_completed(7).unwrap());

    // Resume at the last objective of the saved growth mission on its own map.
    let (mut next, clients, _rx) = fixture();
    loaded.set_player_id(1);
    loaded.set_client(clients[&1].clone());
    loaded.perms = CN_ACCOUNT_LEVEL__USER as i16;
    loaded.mission_journal.remove_task(1135).unwrap();
    loaded.instance_id.map_num = 49;
    let balance = loaded.get_fusion_matter();
    *next.get_player_mut(1).unwrap() = loaded;
    prepare_task(&mut next, 1142, 4, balance);
    end_task(&mut next, &clients, 1142).unwrap();
    db.save_player(next.get_player(1).unwrap()).await.unwrap();
    let advanced = db.load_player(account.id, 1).await.unwrap().unwrap();
    assert_eq!(advanced.get_level(), 5);
    assert!(advanced.get_nano(5).is_some());
    assert_eq!(advanced.get_fusion_matter(), 3730);
    assert!(!advanced.mission_journal.has_nano_mission());
    drop(db);
    // SQLite releases its worker handles asynchronously on Windows.
    for attempt in 0..50 {
        match std::fs::remove_file(&path) {
            Ok(()) => break,
            Err(e) if attempt < 49 && e.raw_os_error() == Some(32) => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(e) => panic!("Failed to remove {path}: {e}"),
        }
    }
}

#[test]
fn growth_cost_and_level_are_once_even_when_nano_was_given_by_gm() {
    for already_owned in [false, true] {
        let (mut state, clients, _) = fixture();
        let cost = tdata_get().get_player_stats(5).unwrap().req_fm_nano_create;
        prepare_task(&mut state, 833, 5, cost + 17);
        if already_owned {
            state
                .get_player_mut(1)
                .unwrap()
                .unlock_nano(6)
                .unwrap()
                .tune(Some(7));
        }
        end_task(&mut state, &clients, 833).unwrap();
        let player = state.get_player(1).unwrap();
        assert_eq!(player.get_level(), 6);
        assert_eq!(player.get_fusion_matter(), 17);
        assert!(player.get_nano(6).is_some());
        if already_owned {
            assert_eq!(player.get_nano(6).unwrap().selected_skill, Some(7));
        }
        assert!(player.mission_journal.is_mission_completed(538).unwrap());
        assert!(end_task(&mut state, &clients, 833).is_err());
        let player = state.get_player_mut(1).unwrap();
        assert_eq!(player.get_level(), 6);
        assert_eq!(player.get_fusion_matter(), 17);
        player.set_fusion_matter(cost + 17);
        assert!(!player
            .mission_journal
            .get_current_tasks()
            .iter()
            .any(|t| t.get_task_def().mission_id == 538));
    }
}

#[test]
fn insufficient_growth_fm_retains_task_items_and_reward() {
    let (mut state, clients, _) = fixture();
    prepare_task(&mut state, 833, 5, 1);
    assert!(end_task(&mut state, &clients, 833).is_err());
    let player = state.get_player(1).unwrap();
    assert_eq!((player.get_level(), player.get_fusion_matter()), (5, 1));
    assert!(player.get_nano(6).is_none());
    assert!(!player.mission_journal.is_mission_completed(538).unwrap());
    assert!(!player.mission_journal.get_current_tasks()[0].completed);
}

#[test]
fn growth_with_surplus_fm_starts_the_next_tier_not_the_completed_mission() {
    let (mut state, clients, _) = fixture();
    let cost = tdata_get().get_player_stats(5).unwrap().req_fm_nano_create;
    let next = tdata_get().get_player_stats(6).unwrap();
    prepare_task(&mut state, 833, 5, cost + next.req_fm_nano_create);
    end_task(&mut state, &clients, 833).unwrap();
    let player = state.get_player(1).unwrap();
    assert_eq!(player.get_level(), 6);
    assert_eq!(player.get_fusion_matter(), next.req_fm_nano_create);
    let tasks = player.mission_journal.get_current_tasks();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].get_task_id(), next.nano_quest_task_id.unwrap());
    assert_ne!(tasks[0].get_task_def().mission_id, 538);
}

#[test]
fn non_growth_nano_keeps_level_and_fm_and_respects_level_requirement() {
    for level in [27, 28] {
        let (mut state, clients, _) = fixture();
        prepare_task(&mut state, 5237, level, 123);
        assert_eq!(end_task(&mut state, &clients, 5237).is_ok(), level == 28);
        let player = state.get_player(1).unwrap();
        assert_eq!(
            (player.get_level(), player.get_fusion_matter()),
            (level, 123)
        );
        assert_eq!(player.get_nano(38).is_some(), level == 28);
        assert_eq!(
            player.mission_journal.is_mission_completed(843).unwrap(),
            level == 28
        );
    }
}

#[test]
fn non_growth_quest_rewards_preserve_fm_for_each_extra_nano() {
    for (task, nano, level) in [(5215, 39, 36), (5232, 37, 18), (5237, 38, 28), (5242, 40, 36)] {
        let (mut state, clients, _) = fixture();
        prepare_task(&mut state, task, level, 123);
        end_task(&mut state, &clients, task).unwrap();
        let player = state.get_player(1).unwrap();
        assert!(player.get_nano(nano).is_some(), "task {task} did not award Nano {nano}");
        assert_eq!((player.get_level(), player.get_fusion_matter()), (level, 123), "Nano {nano}");
    }
}

#[test]
fn unknown_nano_cannot_mutate_ownership() {
    let (mut state, _, _) = fixture();
    let player = state.get_player_mut(1).unwrap();
    assert!(player.unlock_nano(i16::MAX).is_err());
    assert!(player.get_nano(i16::MAX).is_none());
}

#[test]
fn completed_growth_mission_does_not_restart_on_fm() {
    let (mut state, _, mut rx) = fixture();
    let player = state.get_player_mut(1).unwrap();
    let stats = tdata_get().get_player_stats(5).unwrap();
    let task = tdata_get()
        .get_task_definition(stats.nano_quest_task_id.unwrap())
        .unwrap();
    player
        .mission_journal
        .set_mission_completed(task.mission_id)
        .unwrap();
    player.set_fusion_matter(stats.req_fm_nano_create + 1);
    assert!(!player.mission_journal.has_nano_mission());
    assert!(
        rx.try_recv().is_err(),
        "must not advertise a rejected start"
    );
    assert!(!player.mission_journal.start_task(task.into(), 5).unwrap());
}

#[test]
fn nano_step_requires_items_and_repeated_end_does_not_consume_again() {
    let (mut state, clients, _) = fixture();
    prepare_task(&mut state, 832, 5, 123);
    state
        .get_player_mut(1)
        .unwrap()
        .set_quest_item_count(222, 0)
        .unwrap();
    assert!(end_task(&mut state, &clients, 832).is_err());
    assert!(
        !state
            .get_player(1)
            .unwrap()
            .mission_journal
            .get_current_tasks()[0]
            .completed
    );
    state
        .get_player_mut(1)
        .unwrap()
        .set_quest_item_count(222, 1)
        .unwrap();
    end_task(&mut state, &clients, 832).unwrap();
    assert_eq!(state.get_player(1).unwrap().get_quest_item_count(222), 0);
    // Reacquiring an item after completing the step must not let a duplicate
    // TASK_END consume it or issue the step's reward again.
    state
        .get_player_mut(1)
        .unwrap()
        .set_quest_item_count(222, 1)
        .unwrap();
    assert!(end_task(&mut state, &clients, 832).is_err());
    let player = state.get_player(1).unwrap();
    assert_eq!(player.get_quest_item_count(222), 1);
    assert_eq!((player.get_level(), player.get_fusion_matter()), (5, 123));
    assert!(player.get_nano(6).is_none());
}

#[test]
fn repeated_active_nano_start_does_not_replace_progress() {
    let (mut state, clients, mut rx) = fixture();
    prepare_task(&mut state, 832, 5, 123);
    let request = Packet::new(
        P_CL2FE_REQ_PC_TASK_START,
        &sP_CL2FE_REQ_PC_TASK_START {
            iTaskNum: 832,
            iNPC_ID: 0,
            iEscortNPC_ID: 0,
        },
    )
    .unwrap();
    super::mission::task_start(request, clients.get(&1).unwrap(), &mut state).unwrap();
    let player = state.get_player(1).unwrap();
    assert_eq!(player.get_quest_item_count(222), 1);
    assert_eq!(player.mission_journal.get_current_tasks().len(), 1);
    assert_eq!((player.get_level(), player.get_fusion_matter()), (5, 123));
    assert!(rx.try_recv().is_err());
}

// Use production placements, actual warp/load and mission packets, and the same
// kill-credit counters as the combat reward handler. Movement and combat are
// simulated so this test exercises the mission gates independently of damage.
#[test]
fn optional_nano_routes_reach_rewards_through_placed_objectives() {
    use crate::entity::{Entity, EntityID};
    use std::time::SystemTime;

    fn actors(state: &ShardServerState, ty: i32) -> Vec<i32> {
        let player = state.get_player(1).unwrap();
        let mut ids = state.entity_map.find_npcs(|npc| {
            npc.instance_id == player.instance_id && npc.ty == ty
                && npc.visible_to(player) && !npc.is_dead()
        });
        // Fuse's Lair has return portals at both ends. Check the arrival one.
        ids.sort_by_key(|&id| {
            state.get_npc(id).unwrap().get_position().distance_to(&player.get_position())
        });
        assert!(!ids.is_empty(), "missing NPC {ty} on map {}", player.get_mapnum());
        ids
    }

    fn approach(state: &mut ShardServerState, ty: i32) -> i32 {
        let id = actors(state, ty)[0];
        let pos = state.get_npc(id).unwrap().get_position();
        let player = state.get_player_mut(1).unwrap();
        player.set_position(pos);
        let chunk = player.get_chunk_coords();
        state.entity_map.update(EntityID::Player(1), Some(chunk), false);
        id
    }

    let tables = tdata_init().unwrap();
    for (mission, level, nano, tunes) in [
        (842, 18, 37, [213, 214, 215]),
        (843, 28, 38, [216, 217, 218]),
        (844, 36, 40, [219, 220, 221]),
    ] {
        let (mut state, clients, _rx) = fixture();
        let connections = ClientMap::new(1, &clients);
        for npc in tables.make_all_npcs(&mut state.entity_map, 1) {
            if !matches!(npc.ty, 719 | 720 | 729 | 730 | 3036 | 3315..=3354)
                && !(npc.instance_id.map_num == 151 && npc.ty == 55)
            {
                continue;
            }
            let chunk = npc.get_chunk_coords();
            let id = state.entity_map.track(Box::new(npc), TickMode::Never);
            state.entity_map.update(id, Some(chunk), false);
        }
        let mut task = tables.get_mission_definition(mission).unwrap().first_task_id;
        let first = tables.get_task_definition(task).unwrap();
        assert_eq!(first.prereq_level, Some(level));
        let player = state.get_player_mut(1).unwrap();
        player.set_level(level).unwrap();
        for &prerequisite in &first.prereq_completed_mission_ids {
            player.mission_journal.set_mission_completed(prerequisite).unwrap();
        }
        let mut visited = HashSet::new();
        loop {
            assert!(visited.insert(task), "cycle at task {task}");
            let def = tables.get_task_definition(task).unwrap();
            assert_eq!(def.mission_id, mission);
            assert!(!def.is_growth_nano_mission());
            let giver = def.prereq_npc_type.map_or(0, |ty| approach(&mut state, ty));
            let escort = def.obj_escort_npc_type.map_or(0, |ty| actors(&state, ty)[0]);
            let start = Packet::new(P_CL2FE_REQ_PC_TASK_START, &sP_CL2FE_REQ_PC_TASK_START {
                iTaskNum: task, iNPC_ID: giver, iEscortNPC_ID: escort,
            }).unwrap();
            super::mission::task_start(start, &clients[&1], &mut state).unwrap();

            let warp = match task {
                5222 => 311, 5226 => 312, 5228 => 313, 5230 => 314, 5232 => 315,
                5235 => 317, 5238 => 319, _ => 0,
            };
            if warp != 0 {
                let portal = tables.get_warp_data(warp).unwrap();
                let id = approach(&mut state, portal.npc_type);
                let cross = Packet::new(P_CL2FE_REQ_PC_WARP_USE_NPC, &sP_CL2FE_REQ_PC_WARP_USE_NPC {
                    iNPC_ID: id, iWarpID: warp, eIL1: 4, iItemSlot1: 0, eIL2: 4, iItemSlot2: 0,
                }).unwrap();
                super::transport::warp_use_npc(cross, &connections, &mut state).unwrap();
                let loaded = Packet::new(P_CL2FE_REQ_PC_LOADING_COMPLETE,
                    &sP_CL2FE_REQ_PC_LOADING_COMPLETE { iPC_ID: 1 }).unwrap();
                super::pc::pc_loading_complete(loaded, &connections, &mut state).unwrap();
                Player::tick(&mut state, 1, &SystemTime::now());
                let player = state.get_player(1).unwrap();
                assert_eq!(player.get_mapnum(), portal.map_num);
                // These three transitions deliberately use InstanceLeft to enter
                // the next room while preserving the mission and Nano reward.
                if matches!(warp, 312..=314) {
                    assert!(player.mission_journal.get_current_tasks()[0].failed);
                    task = def.fail_task_id.unwrap();
                    continue;
                }
            }
            let target = def.obj_npc_type.map_or(0, |ty| {
                if warp == 0 {
                    return approach(&mut state, ty);
                }
                let id = actors(&state, ty)[0];
                let pos = state.get_npc(id).unwrap().get_position();
                let range = tables.get_npc_stats(ty).unwrap().sight_range;
                assert!(pos.distance_to(&state.get_player(1).unwrap().get_position()) < range);
                id
            });
            for (&ty, &needed) in &def.obj_enemies {
                let ids = actors(&state, ty);
                assert!(ids.len() >= needed, "task {task} needs {needed} of {ty}");
                for &id in ids.iter().take(needed) {
                    assert_eq!(state.get_npc(id).unwrap().get_team(), crate::enums::CombatantTeam::Mob);
                    let journal = &mut state.get_player_mut(1).unwrap().mission_journal;
                    assert!(journal.mark_enemy_defeated(ty).1);
                }
            }
            let end = Packet::new(P_CL2FE_REQ_PC_TASK_END, &sP_CL2FE_REQ_PC_TASK_END {
                iTaskNum: task, iNPC_ID: target, iEscortNPC_ID: escort, iBox1Choice: 0, iBox2Choice: 0,
            }).unwrap();
            super::mission::task_end(end, &connections, &mut state).unwrap();
            let Some(next) = def.succ_task_id else { break };
            assert!(state.get_player(1).unwrap().get_nano(nano).is_none());
            task = next;
        }
        let player = state.get_player(1).unwrap();
        assert!(player.mission_journal.is_mission_completed(mission).unwrap());
        assert_eq!((player.get_level(), player.get_fusion_matter()), (level, 123));
        assert_eq!(player.get_nano(nano).unwrap().get_stats().unwrap().tunes, tunes);
        for tune in tunes {
            let skill = tables.get_nano_tuning(tune).unwrap().skill_id;
            tables.get_skill(skill).unwrap();
        }
        let request = Packet::new(P_CL2FE_REQ_NANO_TUNE, &sP_CL2FE_REQ_NANO_TUNE {
            iNanoID: nano, iTuneID: tunes[0], aiNeedItemSlotNum: [-1; 10],
        }).unwrap();
        super::nano::nano_tune(request, &clients[&1], &mut state).unwrap();
        let player = state.get_player(1).unwrap();
        assert!(player.get_nano(nano).unwrap().get_skill().is_some());
        assert_eq!(player.get_fusion_matter(), 123);
    }
}
