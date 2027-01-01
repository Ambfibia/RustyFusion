use super::*;
use crate::{
    net::packet::sP_FE2CL_REP_PC_GOTO_SUCC,
    path::{Path as NpcPath, PathPoint},
};

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Route {
    pub(super) key: String,
    name: String,
    map: u32,
    cycle: bool,
    fast: bool,
    points: Vec<Position>,
}

impl Route {
    fn path(&self) -> FFResult<NpcPath> {
        if !(2..=80).contains(&self.points.len())
            || self.points.windows(2).any(|p| p[0] == p[1])
            || self
                .points
                .iter()
                .any(|p| !p.in_world_bounds() || p.z.abs_diff(0) > 1_000_000)
        {
            return Err(invalid("Invalid route coordinates or point count"));
        }
        let points = self
            .points
            .iter()
            .map(|&pos| PathPoint {
                pos,
                speed: if self.fast { 800 } else { 300 },
                stop_ticks: 0,
            })
            .collect();
        let mut path = NpcPath::new(points, self.cycle);
        path.run = self.fast;
        path.start();
        Ok(path)
    }
}

pub(super) fn resolve(changes: &Changes, key: &str, map: u32) -> FFResult<NpcPath> {
    if let Some(record) = changes.routes.get(key).filter(|r| r.map == map) {
        return record.path();
    }
    // The original paths.json NPC catalogue contains overworld routes.
    if map == ID_OVERWORLD {
        if let Some(id) = key.strip_prefix("npc:").and_then(|s| s.parse::<i32>().ok()) {
            if let Some(source) = tdata_get().npc_routes().get(&id) {
                let mut path = source.clone();
                path.start();
                return Ok(path);
            }
        }
    }
    Err(invalid("Unknown route on this map"))
}

pub(super) fn assigned_path(row: &Placement, changes: &Changes) -> FFResult<NpcPath> {
    let mut path = resolve(changes, &row.route, row.map)?;
    let first = path.get_points()[0].pos;
    // Moving a placement offsets its patrol, leaving other users of the route intact.
    let offset = Position::new(row.x - first.x, row.y - first.y, row.z - first.z);
    path.translate(offset);
    if path
        .get_points()
        .iter()
        .any(|p| !p.pos.in_world_bounds() || p.pos.z.abs_diff(0) > 1_000_000)
    {
        return Err(invalid("Route would leave the world"));
    }
    Ok(path)
}

pub(super) fn attach(npc: &mut NPC, row: &Placement, changes: &Changes) -> FFResult<()> {
    let path = assigned_path(row, changes)?;
    npc.authored_path = Some(path.clone());
    npc.path = Some(path);
    Ok(())
}

fn summary(key: &str, name: &str, path: &NpcPath) -> Value {
    let points = path.get_points();
    let first = points[0].pos;
    json!({
        "key": key, "name": name, "count": points.len(),
        "cycle": path.is_cyclic(), "fast": path.run,
        "x": first.x, "y": first.y, "z": first.z
    })
}

pub(super) fn execute(
    req: Request,
    client: &FFClient,
    state: &mut ShardServerState,
) -> FFResult<(Vec<Value>, bool)> {
    let pc = client.get_player_id()?;
    let player = state.get_player(pc)?;
    let map = player.get_instance_id().map_num;
    let changes = &state.entity_map.editor.changes;
    let mut rows = Vec::new();
    let mut record = req.route;
    match req.action.as_str() {
        "routes" => {
            for (key, route) in changes.routes.iter().filter(|(_, route)| route.map == map) {
                rows.push(summary(key, &route.name, &route.path()?));
            }
            if map == ID_OVERWORLD {
                for (id, path) in tdata_get().npc_routes() {
                    let key = format!("npc:{id}");
                    let name = changes
                        .route_names
                        .get(&key)
                        .cloned()
                        .unwrap_or_else(|| format!("#{id}"));
                    rows.push(summary(&key, &name, path));
                }
            }
        }
        "saveRoute" | "renameRoute" => {
            let name = record.name.trim().to_owned();
            if name.is_empty() || name.chars().count() > 40 || name.chars().any(char::is_control) {
                return Err(invalid("Invalid route name"));
            }
            let mut next = changes.clone();
            let key = if req.action == "saveRoute" {
                if record.map != map {
                    return Err(invalid("Map changed during recording"));
                }
                record.path()?;
                let key = format!("route:{}", uuid::Uuid::new_v4());
                record.key = key.clone();
                record.name = name;
                next.routes.insert(key.clone(), record);
                key
            } else {
                resolve(changes, &record.key, map)?;
                if let Some(route) = next.routes.get_mut(&record.key) {
                    route.name = name;
                } else {
                    next.route_names.insert(record.key.clone(), name);
                }
                record.key
            };
            state.entity_map.editor.save(next)?;
            rows.push(json!({"key": key}));
        }
        "playRoute" => {
            if player.is_dead()
                || player.get_skyway_ride().is_some()
                || player.vehicle_speed.is_some()
            {
                return Err(invalid("Route preview requires a living player on foot"));
            }
            let path = resolve(changes, &record.key, map)?;
            let first = path.get_points()[0].pos;
            if !first.in_world_bounds() {
                return Err(invalid("Destination is outside the world"));
            }
            for point in path.get_points() {
                rows.push(json!({
                    "x": point.pos.x, "y": point.pos.y, "z": point.pos.z,
                    "speed": point.speed, "stop": point.stop_ticks,
                }));
            }
            // GOTO keeps the current instance and has no loading acknowledgement.
            let id = EntityID::Player(pc);
            state.entity_map.update(id, None, true);
            let player = state.get_player_mut(pc)?;
            player.set_position(first);
            let chunk = player.get_chunk_coords();
            client.send_packet(
                P_FE2CL_REP_PC_GOTO_SUCC,
                &sP_FE2CL_REP_PC_GOTO_SUCC {
                    iX: first.x,
                    iY: first.y,
                    iZ: first.z,
                },
            );
            state.entity_map.update(id, Some(chunk), true);
            return Ok((rows, true));
        }
        _ => return Err(invalid("Unknown route action")),
    }
    Ok((rows, false))
}
