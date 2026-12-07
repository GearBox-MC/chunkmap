//! The server half (the integrated server in single player, or a dedicated server): summarises
//! the chunks round each player with the mod for their map (the surface, or a cave layer the
//! client asks for), keeps the claimed / force-loaded chunk list in the world folder with each
//! claim's owner, holds force-loaded chunks as the world's forced chunks through the typed
//! `chunk.set_forced` call (never a command), releasing only the ones it forced itself, and runs
//! the map's "explore" task: loading / generating chunks round a point for the map, and locating
//! structures there.
//!
//! Every request is checked here, not trusted from the client: the dimension is the one the
//! player is in, a player changes only their own claims (operators any), quotas are per player,
//! claim requests are rate-limited, and an explore is capped in size with a per-player cooldown.
//! The rules themselves are in [`crate::policy`].

use crate::colors::{self, FxMap, FxSet};
use crate::net::{
    self, ClaimRequest, ClaimSync, DeathPoint, ExploreRequest, ExploreStatus, StructureList, TeleportAllowed, TeleportRequest, TileBatch, TileData,
    ViewMode,
};
use crate::policy::{self, Actor, ChunkKey, Claims, ExploreGate, ExploreRefusal, Limits, RateLimit};
use mod_api::*;
use std::collections::{BTreeSet, VecDeque};
use std::sync::Mutex;

const CLAIMS_FILE: &str = "claims.txt";
/// Chunks summarised per player per pass (surface, cave layer), and passes run every this many ticks.
const CHUNKS_PER_PASS: usize = 24;
const CAVE_CHUNKS_PER_PASS: usize = 4;
const PASS_EVERY: u64 = 2;
/// A changed chunk is summarised again at most this often (ticks).
const DIRTY_DELAY: u64 = 20;
/// The explore task's chunk area: a square of (2r + 1)² chunks loaded at a time.
const EXPLORE_AREA_R: i32 = 3;
/// How long an explore area may take to load before what loaded is taken (ticks).
const EXPLORE_AREA_TIMEOUT: u64 = 600;
/// Structure searches per tick while exploring.
/// One locate search every this many ticks: a search may build structure starts (a village's
/// jigsaw), and a hook that runs past the game's 100 ms budget stops the mod.
const STRUCTURE_SEARCH_EVERY: u64 = 2;
/// Chunks of a loaded explore area summarised per tick (surface, cave layer).
const EXPLORE_SLICE: usize = 12;
const EXPLORE_SLICE_CAVE: usize = 3;
/// Spacing of the structure search origins, in chunks. Each search looks in the origin's own
/// placement cell only (radius 0): every vanilla structure set spaces its cells 20 chunks or
/// more apart, so a 16-chunk grid reaches every cell, and one search builds at most one start
/// (a wider search builds up to 9, which can run past the hook's 100 ms budget).
const STRUCTURE_GRID: i32 = 16;

/// Claim requests one player may have waiting for the next tick; more are dropped.
const MAX_QUEUED_REQUESTS: usize = 16;

#[derive(Default)]
struct PlayerMap {
    dim: String,
    view: ViewMode,
    sent: FxSet<(i32, i32)>,
    /// Claims must be sent (hello, a dimension change, a change of claims).
    sync_claims: bool,
    refused: u8,
    /// The teleport permission last sent to the client.
    tp_sent: Option<bool>,
    /// The block state indexes whose names this client has been sent.
    known_states: FxSet<u16>,
}

struct Explore {
    dim: String,
    view: ViewMode,
    /// The square explored, in chunks (inclusive).
    bounds: (i32, i32, i32, i32),
    /// Area centres left, nearest first.
    centers: VecDeque<(i32, i32)>,
    /// The area held now and the tick it was asked for.
    current: Option<((i32, i32), u64)>,
    /// Chunks of the loaded area still to summarise, a slice a tick.
    slice: Vec<(i32, i32)>,
    done: i32,
    total: i32,
    searches: VecDeque<(String, [i32; 3])>,
    found: BTreeSet<(String, i32, i32)>,
    unsent: Vec<(String, i32, i32)>,
    status_tick: u64,
}

#[derive(Default)]
struct State {
    loaded: bool,
    /// The claims, their owners and the mod's tickets.
    claims: Claims,
    /// The single-player host was given the claims saved without an owner.
    host_checked: bool,
    /// Tickets the mod could not add or release yet (their level isn't open): tried again later.
    forced_pending: bool,
    rate: RateLimit,
    explore_gate: ExploreGate,
    players: FxMap<u128, PlayerMap>,
    hellos: Vec<u128>,
    requests: Vec<(u128, ClaimRequest)>,
    views: Vec<(u128, ViewMode)>,
    explore_requests: Vec<(u128, ExploreRequest)>,
    explores: FxMap<u128, Explore>,
    deaths: Vec<(u128, DeathPoint)>,
    teleports: Vec<(u128, TeleportRequest)>,
    /// (dim, chunk) → the tick it changed.
    dirty: FxMap<(String, i32, i32), u64>,
    map_colors: FxMap<BlockState, u8>,
    /// The block states the map has met this session, by index (what tiles name).
    state_ix: FxMap<BlockState, u16>,
    state_list: Vec<BlockState>,
    tick: u64,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut g = STATE.lock().unwrap();
    f(g.get_or_insert_with(State::default))
}

pub fn on_hello(uuid: u128) {
    with(|s| s.hellos.push(uuid));
}

pub fn on_claim_request(uuid: u128, req: ClaimRequest) {
    with(|s| {
        if s.requests.iter().filter(|(u, _)| *u == uuid).count() < MAX_QUEUED_REQUESTS {
            s.requests.push((uuid, req));
        }
    });
}

pub fn on_view(uuid: u128, view: ViewMode) {
    with(|s| s.views.push((uuid, view)));
}

pub fn on_explore(uuid: u128, req: ExploreRequest) {
    // Only a player's latest request waits.
    with(|s| {
        s.explore_requests.retain(|(u, _)| *u != uuid);
        s.explore_requests.push((uuid, req));
    });
}

pub fn on_teleport(uuid: u128, req: TeleportRequest) {
    with(|s| s.teleports.push((uuid, req)));
}

/// Teleporting to waypoints needs the permission of /tp: level 2 (cheats on in single player).
const TP_PERMISSION: u8 = 2;

fn may_teleport(host: &dyn ServerHost, player: PlayerRef) -> bool {
    player.permission_level(host).is_some_and(|l| l >= TP_PERMISSION)
}

/// Operators (permission level 2 or more; the single-player host with cheats on has 4) may change
/// anyone's claims and skip the explore cooldown.
const OP_PERMISSION: u8 = 2;

fn actor(host: &dyn ServerHost, uuid: u128) -> Actor {
    let op = host.player(uuid).and_then(|p| p.permission_level(host)).is_some_and(|l| l >= OP_PERMISSION);
    Actor { uuid, op }
}

/// A level the server has open, found by its dimension id in the server's own list of levels.
fn open_level(host: &dyn ServerHost, dim: &str) -> Option<LevelRef> {
    host.levels().list_levels().into_iter().find(|l| l.dimension().id(host).as_deref() == Some(dim))
}

pub fn on_block_changed(dim: &str, pos: [i32; 3]) {
    let mut g = STATE.lock().unwrap();
    let Some(s) = g.as_mut() else { return };
    if s.players.is_empty() {
        return;
    }
    let key = (dim.to_owned(), pos[0] >> 4, pos[2] >> 4);
    let tick = s.tick;
    s.dirty.entry(key).or_insert(tick);
}

pub fn on_player_died(host: &mut dyn ServerHost, uuid: u128) {
    let Some(player) = host.player(uuid) else { return };
    let Some(pos) = player.entity().position(&*host) else { return };
    let dim = player.dimension(&*host).map(|d| d.to_string()).unwrap_or_default();
    let point = DeathPoint { dim, x: pos[0].floor() as i32, y: pos[1].floor() as i32, z: pos[2].floor() as i32 };
    with(|s| s.deaths.push((uuid, point)));
}

pub fn on_logged_out(host: &mut dyn ServerHost, uuid: u128) {
    with(|s| {
        s.players.remove(&uuid);
        s.explores.remove(&uuid); // its chunk areas end with the player
        let tick = s.tick;
        s.explore_gate.ended(uuid, tick);
        s.rate.forget(uuid);
    });
    // The mod's tickets stay (the game saves them); claims are saved.
    save_claims(host);
}

pub fn on_stopping(host: &mut dyn ServerHost) {
    save_claims(host);
    *STATE.lock().unwrap() = None;
}

// ---- persistence ----

fn load_claims(host: &dyn ServerHost, s: &mut State) {
    s.loaded = true;
    s.claims = Claims::default();
    let Ok(path) = ConfigPath::new(CLAIMS_FILE) else { return };
    let Ok(bytes) = host.world_data_files().read(&path) else { return };
    s.claims = Claims::parse(&String::from_utf8_lossy(&bytes));
    let n: usize = s.claims.map.values().map(|m| m.len()).sum();
    let ownerless: usize = s.claims.map.values().flat_map(|m| m.values()).filter(|c| c.owner.is_none()).count();
    log::info!("chunkmap: loaded {n} claimed chunks from the world folder ({ownerless} without an owner)");
}

fn save_claims(host: &mut dyn ServerHost) {
    let text = {
        let g = STATE.lock().unwrap();
        let Some(s) = g.as_ref() else { return };
        if !s.loaded {
            return;
        }
        s.claims.to_text()
    };
    if let Ok(path) = ConfigPath::new(CLAIMS_FILE) {
        if let Err(e) = host.world_data_files().write(&path, text.as_bytes()) {
            log::warn!("chunkmap: saving claims failed: {e:?}");
        }
    }
}

// ---- force-loading ----
//
// Force-loaded chunks are held as the world's forced chunks with the typed call
// `chunk.set_forced` (`ServerLevel.setChunkForced`, what `/forceload` does) on a level the server
// resolves itself from its own list of open levels: no command and no client text. Such a chunk
// keeps its level open and ticking whichever dimension the player is in, and the game saves the
// set with each level.
//
// The set is shared with `/forceload`, so the mod remembers which chunks it forced itself
// (`ticket` lines of the claims file) and only ever releases those: a chunk an admin forced first
// is never taken over, and stays forced when its claim goes.
//
// (The SDK's own ticket controllers, `chunk.set_mod_forced`, would keep the two apart, but in
// this build a wasm mod can't register one: the guest refuses the controller the host returns.)

/// At world start: forget mod tickets an admin removed meanwhile (`/forceload remove`), in the
/// levels open now, so the claims force them again.
fn reconcile_forced(host: &mut dyn ServerHost) {
    let tickets: Vec<ChunkKey> = with(|s| s.claims.tickets.iter().cloned().collect());
    let mut gone = Vec::new();
    for key in tickets {
        let Some(level) = open_level(&*host, &key.0) else { continue };
        let Some(chunk) = level.chunk_ref(&*host, [key.1, key.2]) else { continue };
        if chunk.forced(&*host) == Some(false) {
            gone.push(key);
        }
    }
    if !gone.is_empty() {
        log::info!("chunkmap: {} of the mod's forced chunks were released meanwhile", gone.len());
        with(|s| gone.iter().for_each(|k| s.claims.released(k)));
    }
}

/// Brings the world's forced chunks in line with the force-loaded claims: forces the missing ones
/// (unless something else holds them already) and releases the mod's own ones no longer wanted,
/// in the levels the server has open (others wait).
fn apply_forced(host: &mut dyn ServerHost) {
    let (add, release) = with(|s| s.claims.plan_forced());
    if add.is_empty() && release.is_empty() {
        with(|s| s.forced_pending = false);
        return;
    }
    let mut pending = false;
    let mut changed: BTreeSet<String> = BTreeSet::new();
    for (key, force) in add.iter().map(|k| (k, true)).chain(release.iter().map(|k| (k, false))) {
        let (dim, x, z) = key;
        let Some(level) = open_level(&*host, dim) else {
            pending = true;
            continue;
        };
        let Some(chunk) = level.chunk_ref(&*host, [*x, *z]) else {
            log::warn!("chunkmap: chunk {x} {z} of {dim} is outside the world");
            if !force {
                with(|s| s.claims.released(key));
            }
            continue;
        };
        let was = chunk.forced(&*host);
        if force {
            if was == Some(true) {
                // Forced by someone else (`/forceload`): it is loaded, and not the mod's to hold.
                // Looked at again later, in case they release it.
                pending = true;
                continue;
            }
            let ok = chunk.set_forced(host, true);
            log::info!("chunkmap: force-load chunk {x} {z} of {dim}: {ok}");
            if ok {
                with(|s| s.claims.added(key.clone()));
            } else {
                pending = true;
            }
        } else {
            let ok = was == Some(false) || chunk.set_forced(host, false);
            log::info!("chunkmap: release chunk {x} {z} of {dim}: {ok}");
            if ok {
                with(|s| s.claims.released(key));
            } else {
                pending = true;
            }
        }
        changed.insert(dim.clone());
    }
    with(|s| s.forced_pending = pending);
    let any = !changed.is_empty();
    for dim in changed {
        let n = open_level(&*host, &dim).and_then(|l| l.forced_chunks(&*host)).map(|v| v.len());
        log::info!("chunkmap: {dim} holds {} forced chunks", n.map_or("?".to_owned(), |n| n.to_string()));
    }
    if any {
        save_claims(host);
    }
}

// ---- claims ----

fn claim_sync(s: &State, viewer: u128, dim: &str, refused: u8) -> ClaimSync {
    let cfg = crate::config::get();
    let (own_claimed, own_forced) = s.claims.counts(viewer);
    let mut sync = ClaimSync {
        dim: dim.to_owned(),
        total_claimed: own_claimed as i32,
        total_forced: own_forced as i32,
        max_claims: cfg.max_claims as i32,
        max_force: cfg.max_force as i32,
        refused,
        ..Default::default()
    };
    if let Some(m) = s.claims.map.get(dim) {
        for (&(x, z), c) in m {
            // A list holds at most 4096 numbers: 2048 chunks of each kind for one dimension.
            if sync.claimed.len() < 4096 {
                sync.claimed.extend([x, z]);
            }
            if c.forced && sync.forced.len() < 4096 {
                sync.forced.extend([x, z]);
            }
            if c.owner != Some(viewer) && sync.foreign.len() < 4096 {
                sync.foreign.extend([x, z]);
            }
        }
    }
    sync
}

/// In single player, the claims saved without an owner (by 0.1.0) go to the world's host: the
/// first player on an integrated server (the owner joins it before anyone else can).
fn adopt_for_host(host: &mut dyn ServerHost) {
    if with(|s| s.host_checked) {
        return;
    }
    if !matches!(host.dist(), Dist::Client) {
        // A dedicated server has no host: ownerless claims stay so, for operators to manage.
        with(|s| s.host_checked = true);
        return;
    }
    let Some(owner) = host.players().server_players().first().map(|p| p.uuid()) else { return };
    let n = with(|s| {
        s.host_checked = true;
        s.claims.adopt_ownerless(owner)
    });
    if n > 0 {
        log::info!("chunkmap: {n} claims without an owner given to the single-player host ({owner:032x})");
        save_claims(host);
    }
}

// ---- the tick ----

pub fn tick(host: &mut dyn ServerHost) {
    let need_load = with(|s| {
        s.tick += 1;
        !s.loaded
    });
    if need_load {
        {
            let mut g = STATE.lock().unwrap();
            let s = g.get_or_insert_with(State::default);
            load_claims(&*host, s);
        }
        // The world opened: check the mod's forced chunks, and force what is missing.
        let levels: Vec<String> = host.levels().list_levels().into_iter().filter_map(|l| l.dimension().id(&*host)).collect();
        log::info!("chunkmap: open levels at start: {levels:?}");
        reconcile_forced(host);
        apply_forced(host);
    }

    // New map clients.
    let hellos: Vec<u128> = with(|s| std::mem::take(&mut s.hellos));
    for uuid in hellos {
        with(|s| {
            let p = s.players.entry(uuid).or_default();
            p.sent.clear();
            p.known_states.clear();
            p.sync_claims = true;
            p.tp_sent = None;
        });
        log::info!("chunkmap: map client joined ({uuid:032x})");
        adopt_for_host(host);
    }

    // Layer changes.
    let views: Vec<(u128, ViewMode)> = with(|s| std::mem::take(&mut s.views));
    for (uuid, view) in views {
        with(|s| {
            let p = s.players.entry(uuid).or_default();
            if p.view != view {
                log::info!("chunkmap: map layer {:?} ({uuid:032x})", view);
                p.view = view;
                p.sent.clear();
            }
        });
    }

    // Claim requests: the dimension is the one the server has the player in, the player and
    // their permission are the server's, and the rules are policy's.
    let requests: Vec<(u128, ClaimRequest)> = with(|s| std::mem::take(&mut s.requests));
    let claims_changed = !requests.is_empty();
    let cfg = crate::config::get();
    let limits = Limits { max_claims: cfg.max_claims, max_force: cfg.max_force };
    for (uuid, req) in requests {
        let Some(player) = host.player(uuid) else { continue };
        let Some(dim) = player.level(&*host).and_then(|l| l.dimension().id(&*host)) else { continue };
        let who = actor(&*host, uuid);
        let refused = with(|s| {
            let tick = s.tick;
            let refused = if req.dim != dim {
                // A map of another dimension: nothing there may be changed from here.
                policy::REFUSED_DIMENSION
            } else if !s.rate.allow(uuid, tick) {
                policy::REFUSED_RATE
            } else {
                s.claims.apply(who, req.action, &dim, &req.chunks, limits)
            };
            for p in s.players.values_mut() {
                p.sync_claims = true;
            }
            if let Some(p) = s.players.get_mut(&uuid) {
                if p.refused == 0 {
                    p.refused = refused;
                }
            }
            refused
        });
        if refused != policy::OK {
            let level = host.player(uuid).and_then(|p| p.permission_level(&*host));
            log::info!(
                "chunkmap: claim request {} in {dim} refused ({refused}) ({uuid:032x}, permission {level:?}, op {})",
                req.action,
                who.op
            );
        }
    }
    if claims_changed {
        save_claims(host);
        apply_forced(host);
    } else if with(|s| s.forced_pending) && with(|s| s.tick) % 100 == 0 {
        // Tickets of a level that wasn't open: try again now and then.
        apply_forced(host);
    }

    // Deaths.
    let deaths: Vec<(u128, DeathPoint)> = with(|s| std::mem::take(&mut s.deaths));
    for (uuid, point) in deaths {
        if let (Some(player), Some(token)) = (host.player(uuid), net::DEATH.get()) {
            let _ = token.send(host, player, &point);
        }
    }

    // Teleports to waypoints (checked again here: the button is only a hint).
    let teleports: Vec<(u128, TeleportRequest)> = with(|s| std::mem::take(&mut s.teleports));
    for (uuid, req) in teleports {
        let Some(player) = host.player(uuid) else { continue };
        if !may_teleport(&*host, player) {
            log::warn!("chunkmap: teleport refused, no permission ({uuid:032x})");
            continue;
        }
        let pos = [req.x as f64 + 0.5, req.y as f64, req.z as f64 + 0.5];
        let ok = player.entity().teleport_to_level(host, &req.dim, pos, None);
        log::info!("chunkmap: teleport to {} {:?}: {ok}", req.dim, pos);
    }

    // Tell each map client whether it may teleport, again when that changes (/op, LAN cheats).
    let tick = with(|s| s.tick);
    if tick % 20 == 0 {
        let uuids: Vec<(u128, Option<bool>)> = with(|s| s.players.iter().map(|(u, p)| (*u, p.tp_sent)).collect());
        for (uuid, sent) in uuids {
            let Some(player) = host.player(uuid) else { continue };
            let allowed = may_teleport(&*host, player);
            if sent != Some(allowed) {
                if let Some(token) = net::TP_ALLOWED.get() {
                    if token.send(host, player, &TeleportAllowed { allowed }).is_ok() {
                        with(|s| {
                            if let Some(p) = s.players.get_mut(&uuid) {
                                p.tp_sent = Some(allowed);
                            }
                        });
                    }
                }
            }
        }
    }

}

/// After a level's tick, with that level in place: the map work of the players in it (the
/// column reads only reach the level being ticked).
pub fn level_tick(host: &mut dyn ServerHost, level: LevelRef) {
    let Some(here) = level.dimension().id(&*host) else { return };
    explore_tick(host, &here);

    let tick = with(|s| s.tick);
    if tick % PASS_EVERY != 0 {
        return;
    }
    let uuids: Vec<u128> = with(|s| s.players.keys().copied().collect());
    for uuid in uuids {
        let Some(player) = host.player(uuid) else { continue };
        let Some(dim) = player.dimension(&*host).map(|d| d.to_string()) else { continue };
        if dim != here {
            continue;
        }
        let Some(pos) = player.entity().position(&*host) else { continue };
        let (pcx, pcz) = ((pos[0].floor() as i32) >> 4, (pos[2].floor() as i32) >> 4);
        // Dimension change: start over, and send that dimension's claims.
        let (sync, view) = with(|s| {
            let p = s.players.entry(uuid).or_default();
            if p.dim != dim {
                p.dim = dim.clone();
                p.sent.clear();
                p.sync_claims = true;
            }
            let view = p.view.clone();
            if p.sync_claims {
                p.sync_claims = false;
                let refused = std::mem::take(&mut p.refused);
                (Some(claim_sync(s, uuid, &dim, refused)), view)
            } else {
                (None, view)
            }
        });
        if let (Some(sync), Some(token)) = (sync, net::SYNC.get()) {
            let _ = token.send(host, player, &sync);
        }
        let radius = {
            let r = crate::config::get().scan_radius;
            if r > 0 { r } else { host.server_view_distance().unwrap_or(10).clamp(2, 32) }
        };
        let per_pass = if view.cave != 0 { CAVE_CHUNKS_PER_PASS } else { CHUNKS_PER_PASS };
        let picks = pick_chunks(uuid, &dim, pcx, pcz, radius, tick, per_pass);
        if picks.is_empty() {
            continue;
        }
        let bounds = player.level(&*host).and_then(|l| l.height(&*host)).unwrap_or((-64, 384));
        let tiles = summarise(host, &dim, &picks, &view, bounds);
        let done: Vec<(i32, i32)> = tiles.iter().map(|t| (t.x, t.z)).collect();
        with(|s| {
            if let Some(p) = s.players.get_mut(&uuid) {
                p.sent.extend(done.iter().copied());
            }
            for (x, z) in &done {
                s.dirty.remove(&(dim.clone(), *x, *z));
            }
        });
        send_tiles(host, uuid, player, &dim, &view, tiles);
    }
}

fn send_tiles(host: &mut dyn ServerHost, uuid: u128, player: PlayerRef, dim: &str, view: &ViewMode, tiles: Vec<TileData>) {
    let Some(token) = net::TILES.get() else { return };
    let layer = view.layer_key();
    for part in tiles.chunks(12) {
        // The names of the states these tiles use that the client hasn't been told.
        let new: Vec<(u16, BlockState)> = with(|s| {
            let Some(p) = s.players.get(&uuid) else { return Vec::new() };
            let mut seen = FxSet::default();
            let mut out = Vec::new();
            for t in part {
                for c in t.data.chunks_exact(6) {
                    let ix = u16::from_le_bytes([c[0], c[1]]);
                    if ix != net::NO_STATE && !p.known_states.contains(&ix) && seen.insert(ix) {
                        if let Some(st) = s.state_list.get(ix as usize) {
                            out.push((ix, *st));
                        }
                    }
                }
            }
            out
        });
        let mut state_ids = Vec::with_capacity(new.len());
        let mut state_names = Vec::with_capacity(new.len());
        for (ix, st) in &new {
            if let Some(name) = host.block_state_string(*st) {
                state_ids.push(*ix as i32);
                state_names.push(name);
            }
        }
        let batch = TileBatch { dim: dim.to_owned(), layer: layer.clone(), tiles: part.to_vec(), state_ids, state_names };
        if let Err(e) = token.send(host, player, &batch) {
            log::warn!("chunkmap: tile send failed: {e:?}");
            break;
        }
        with(|s| {
            if let Some(p) = s.players.get_mut(&uuid) {
                p.known_states.extend(new.iter().map(|(ix, _)| *ix));
            }
        });
    }
}

/// The chunks to summarise next for a player, nearest first: never sent, or changed a while ago.
fn pick_chunks(uuid: u128, dim: &str, pcx: i32, pcz: i32, radius: i32, tick: u64, max: usize) -> Vec<(i32, i32)> {
    with(|s| {
        let Some(p) = s.players.get(&uuid) else { return Vec::new() };
        let mut out = Vec::new();
        'rings: for r in 0..=radius {
            for dx in -r..=r {
                for dz in -r..=r {
                    if dx.abs() != r && dz.abs() != r {
                        continue;
                    }
                    let key = (pcx + dx, pcz + dz);
                    let stale = s
                        .dirty
                        .get(&(dim.to_owned(), key.0, key.1))
                        .is_some_and(|&t| tick >= t + DIRTY_DELAY);
                    if !p.sent.contains(&key) || stale {
                        out.push(key);
                        if out.len() >= max {
                            break 'rings;
                        }
                    }
                }
            }
        }
        out
    })
}

// ---- summarising chunks ----

/// A warning at most every 5 seconds.
fn warn_sometimes(msg: &str) {
    static LAST: Mutex<u64> = Mutex::new(0);
    let tick = with(|s| s.tick);
    let mut last = LAST.lock().unwrap();
    if tick >= *last + 100 || tick < *last {
        *last = tick;
        log::warn!("{msg}");
    }
}

/// The map colour id (to tell water, and blocks the map doesn't draw) and the state index (what
/// the client colours) of each state of a read's palette.
fn palette_info(host: &dyn ServerHost, palette: &[BlockState]) -> Vec<(u8, u16)> {
    let mut g = STATE.lock().unwrap();
    let s = g.get_or_insert_with(State::default);
    palette
        .iter()
        .map(|st| {
            let mc = *s.map_colors.entry(*st).or_insert_with(|| host.block_states().map_color(*st).unwrap_or(0));
            let ix = match s.state_ix.get(st) {
                Some(ix) => *ix,
                None if s.state_list.len() < net::NO_STATE as usize => {
                    let ix = s.state_list.len() as u16;
                    s.state_list.push(*st);
                    s.state_ix.insert(*st, ix);
                    ix
                }
                None => net::NO_STATE,
            };
            (mc, ix)
        })
        .collect()
}

/// A tile being built: its columns and its palette of biome colours.
struct TileBuilder {
    data: Vec<u8>,
    tints: Vec<i32>,
}

impl TileBuilder {
    fn new() -> Self {
        // Every column starts unknown.
        let mut data = vec![0u8; 256 * 6];
        for c in data.chunks_exact_mut(6) {
            c[0] = 0xFF;
            c[1] = 0xFF;
        }
        TileBuilder { data, tints: Vec::new() }
    }

    /// Column `i`: block state `ix` drawn at `y`, with column `col`'s biome colours of `tints`.
    fn put(&mut self, i: usize, ix: u16, tints: &[u32], col: usize, y: i32, depth: u8) {
        let t = |n: usize| (tints.get(col * 3 + n).copied().unwrap_or(0) & 0xFF_FFFF) as i32;
        let triple = [t(0), t(1), t(2)];
        let ti = match self.tints.chunks_exact(3).position(|c| c == triple) {
            Some(k) => k,
            None if self.tints.len() / 3 < 255 => {
                self.tints.extend_from_slice(&triple);
                self.tints.len() / 3 - 1
            }
            None => 254,
        };
        self.raw(i, ix, ti as u8, y, depth);
    }

    /// Column `i` known with nothing to draw (the void, or no cave floor in reach).
    fn void(&mut self, i: usize, y: i32) {
        self.raw(i, net::NO_STATE, 0, y, colors::VOID_DEPTH);
    }

    fn raw(&mut self, i: usize, ix: u16, tint: u8, y: i32, depth: u8) {
        let o = i * 6;
        let ixb = ix.to_le_bytes();
        let hy = (y.clamp(-32768, 32767) as i16).to_le_bytes();
        self.data[o..o + 6].copy_from_slice(&[ixb[0], ixb[1], tint, hy[0], hy[1], depth]);
    }

    fn finish(self, x: i32, z: i32) -> TileData {
        TileData { x, z, data: self.data, tints: self.tints }
    }
}

fn chunk_columns(cx: i32, cz: i32, out: &mut Vec<(i32, i32)>) {
    for lz in 0..16 {
        for lx in 0..16 {
            out.push((cx * 16 + lx, cz * 16 + lz));
        }
    }
}

/// Summarises each loaded chunk of `chunks` for the map layer `view`. `bounds` is the level's
/// (min y, height).
fn summarise(
    host: &mut dyn ServerHost,
    dim: &str,
    chunks: &[(i32, i32)],
    view: &ViewMode,
    bounds: (i32, i32),
) -> Vec<TileData> {
    if view.cave != 0 {
        chunks.iter().filter_map(|&(cx, cz)| summarise_cave(host, dim, cx, cz, view, bounds)).collect()
    } else {
        summarise_surface(host, dim, chunks)
    }
}

/// The top block of every column (the surface map), in one read for all the chunks.
fn summarise_surface(host: &mut dyn ServerHost, dim: &str, chunks: &[(i32, i32)]) -> Vec<TileData> {
    let mut cols = Vec::with_capacity(chunks.len() * 256);
    for &(cx, cz) in chunks {
        chunk_columns(cx, cz, &mut cols);
    }
    const BELOW: u32 = 3;
    let read = match host.read_columns(dim, &cols, Heightmap::WorldSurface, (BELOW, 0)) {
        Ok(r) => r,
        Err(e) => {
            warn_sometimes(&format!("chunkmap: column read refused: {e}"));
            return Vec::new();
        }
    };
    let floors = host.surface_heights(dim, &cols, Heightmap::OceanFloor).unwrap_or_default();
    let pc = palette_info(&*host, &read.palette);
    let mut out = Vec::new();
    for (ci, &(cx, cz)) in chunks.iter().enumerate() {
        let base_i = ci * 256;
        if read.bases[base_i..base_i + 256].iter().all(|b| b.is_none()) {
            continue; // not loaded yet
        }
        let mut tile = TileBuilder::new();
        for i in 0..256 {
            let col = base_i + i;
            let Some(h) = read.bases[col] else { continue };
            let blocks = &read.blocks[col * BELOW as usize..(col + 1) * BELOW as usize];
            // From the top down, the first block with a map colour.
            let mut found = None;
            for k in (0..BELOW as usize).rev() {
                let (mc, ix) = pc[blocks[k] as usize];
                if mc != colors::MC_NONE {
                    found = Some((mc, ix, h - (BELOW as i32 - k as i32)));
                    break;
                }
            }
            let Some((mc, ix, y)) = found else {
                // Loaded, and nothing to draw: the void (the End's islands' edges), drawn black.
                tile.void(i, h);
                continue;
            };
            let depth = if mc == colors::MC_WATER {
                floors.get(col).copied().flatten().map_or(1, |f| (h - f).clamp(1, 254) as u8)
            } else {
                0
            };
            tile.put(i, ix, &read.tints, col, y, depth);
        }
        out.push(tile.finish(cx, cz));
    }
    out
}

/// A cave layer, as Xaero's minimap and JourneyMap draw caves: from `view.start` down (through
/// the rock the start may be in, then the air under it) to the first block under air, at most
/// `view.depth` blocks down. Nothing found is drawn black (solid rock, or no floor in reach).
fn summarise_cave(
    host: &mut dyn ServerHost,
    dim: &str,
    cx: i32,
    cz: i32,
    view: &ViewMode,
    bounds: (i32, i32),
) -> Option<TileData> {
    let (min_y, height) = bounds;
    let start = view.start.clamp(min_y, min_y + height - 1);
    let lo = (start - view.depth).max(min_y);
    let mut cols = Vec::with_capacity(256);
    chunk_columns(cx, cz, &mut cols);
    let heights = match host.surface_heights(dim, &cols, Heightmap::WorldSurface) {
        Ok(h) => h,
        Err(e) => {
            warn_sometimes(&format!("chunkmap: cave height read refused: {e}"));
            return None;
        }
    };
    let hmax = heights.iter().flatten().copied().max()?; // none loaded
    let mut tile = TileBuilder::new();
    if hmax <= lo {
        // Every column's top is under the layer: no floor in reach.
        for (i, h) in heights.iter().enumerate() {
            if h.is_some() {
                tile.void(i, lo);
            }
        }
        return Some(tile.finish(cx, cz));
    }
    let below = (hmax - lo).clamp(1, height);
    let read = match host.read_columns(dim, &cols, Heightmap::WorldSurface, (below as u32, 0)) {
        Ok(r) => r,
        Err(e) => {
            warn_sometimes(&format!("chunkmap: cave column read refused ({below} below): {e}"));
            return None;
        }
    };
    let pc = palette_info(&*host, &read.palette);
    let below_u = below as usize;
    for i in 0..256 {
        let Some(h) = read.bases[i] else { continue };
        let blocks = &read.blocks[i * below_u..(i + 1) * below_u];
        let base = h - below; // the y of blocks[0]
        let at = |y: i32| -> (u8, u16) {
            if y >= h || y < base { (colors::MC_NONE, net::NO_STATE) } else { pc[blocks[(y - base) as usize] as usize] }
        };
        let mc_at = |y: i32| at(y).0;
        let mut y = start;
        // Through the rock the start is in (the ceiling), then down the air to the floor.
        while y >= lo && mc_at(y) != colors::MC_NONE {
            y -= 1;
        }
        while y >= lo && mc_at(y) == colors::MC_NONE {
            y -= 1;
        }
        if y < lo {
            tile.void(i, lo);
            continue;
        }
        let (mc, ix) = at(y);
        let depth = if mc == colors::MC_WATER {
            let mut d = 0;
            let mut w = y;
            while w >= lo && mc_at(w) == colors::MC_WATER && d < 254 {
                d += 1;
                w -= 1;
            }
            d.max(1) as u8
        } else {
            0
        };
        tile.put(i, ix, &read.tints, i, y, depth);
    }
    Some(tile.finish(cx, cz))
}

// ---- exploring ----

fn send_explore_status(host: &mut dyn ServerHost, uuid: u128, status: ExploreStatus) {
    if let (Some(player), Some(token)) = (host.player(uuid), net::EXPLORE_STATUS.get()) {
        let _ = token.send(host, player, &status);
    }
}

fn start_explore(host: &mut dyn ServerHost, uuid: u128, req: &ExploreRequest) {
    let Some(player) = host.player(uuid) else { return };
    let Some(dim) = player.dimension(&*host).map(|d| d.to_string()) else { return };
    let cfg = crate::config::get();
    // At most 33 × 33 chunks, whatever the client or the config asks for.
    let r = policy::explore_radius(req.radius, cfg.explore_max_radius);
    let bounds = (req.cx - r, req.cz - r, req.cx + r, req.cz + r);
    // Area centres on a grid over the square, nearest the centre first.
    let step = EXPLORE_AREA_R * 2 + 1;
    let mut centers = Vec::new();
    let mut x = bounds.0 + EXPLORE_AREA_R;
    loop {
        let mut z = bounds.1 + EXPLORE_AREA_R;
        loop {
            centers.push((x.min(bounds.2 - EXPLORE_AREA_R.min(r)), z.min(bounds.3 - EXPLORE_AREA_R.min(r))));
            if z + EXPLORE_AREA_R >= bounds.3 {
                break;
            }
            z += step;
        }
        if x + EXPLORE_AREA_R >= bounds.2 {
            break;
        }
        x += step;
    }
    centers.sort_by_key(|&(x, z)| (x - req.cx).abs().max((z - req.cz).abs()));
    centers.dedup();
    let total = (2 * r + 1) * (2 * r + 1);
    // Structure searches on a coarser grid (the game's locate search: no chunk is generated).
    let mut searches = VecDeque::new();
    let mut origins = Vec::new();
    let mut ox = bounds.0;
    while ox <= bounds.2 + STRUCTURE_GRID / 2 {
        let mut oz = bounds.1;
        while oz <= bounds.3 + STRUCTURE_GRID / 2 {
            origins.push((ox.min(bounds.2), oz.min(bounds.3)));
            oz += STRUCTURE_GRID;
        }
        ox += STRUCTURE_GRID;
    }
    origins.sort_by_key(|&(x, z)| (x - req.cx).abs().max((z - req.cz).abs()));
    for (ox, oz) in origins {
        for id in &cfg.explore_structures {
            searches.push_back((id.clone(), [ox * 16 + 8, 64, oz * 16 + 8]));
        }
    }
    let view = with(|s| s.players.get(&uuid).map(|p| p.view.clone()).unwrap_or_default());
    log::info!(
        "chunkmap: exploring {total} chunks of {dim} round chunk {} {} ({} areas, {} structure searches)",
        req.cx,
        req.cz,
        centers.len(),
        searches.len()
    );
    with(|s| {
        s.explores.insert(
            uuid,
            Explore {
                dim,
                view,
                bounds,
                centers: centers.into(),
                current: None,
                slice: Vec::new(),
                done: 0,
                total,
                searches,
                found: BTreeSet::new(),
                unsent: Vec::new(),
                status_tick: 0,
            },
        )
    });
}

fn stop_explore(host: &mut dyn ServerHost, uuid: u128, state: u8) {
    let job = with(|s| {
        let tick = s.tick;
        s.explore_gate.ended(uuid, tick);
        s.explores.remove(&uuid)
    });
    if let Some(player) = host.player(uuid) {
        let _ = player.set_chunk_areas(host, &[]);
    }
    if let Some(job) = job {
        log::info!("chunkmap: explore {} ({} of {} chunks, {} structures)", if state == net::EXPLORE_DONE { "done" } else { "cancelled" }, job.done, job.total, job.found.len());
        send_explore_status(
            host,
            uuid,
            ExploreStatus { dim: job.dim, state, done: job.done, total: job.total, structures: job.found.len() as i32, wait: 0 },
        );
    }
}

fn explore_tick(host: &mut dyn ServerHost, here_level: &str) {
    // Requests are taken in the level of the player who asked.
    let reqs: Vec<(u128, ExploreRequest)> = with(|s| std::mem::take(&mut s.explore_requests));
    let mut later = Vec::new();
    for (uuid, req) in reqs {
        let in_here = host
            .player(uuid)
            .and_then(|p| p.dimension(&*host).map(|d| d.to_string()))
            .is_some_and(|d| d == here_level);
        if !in_here {
            later.push((uuid, req));
            continue;
        }
        if req.action != net::EXPLORE_START {
            if with(|s| s.explores.contains_key(&uuid)) {
                stop_explore(host, uuid, net::EXPLORE_CANCELLED);
            }
            continue;
        }
        // One request in flight per player, and a cooldown after it (operators skip that).
        let who = actor(&*host, uuid);
        let cooldown = crate::config::get().explore_cooldown_secs as u64 * 20;
        let check = with(|s| s.explore_gate.check(who, s.tick, cooldown));
        match check {
            Ok(()) => {
                start_explore(host, uuid, &req);
                if with(|s| s.explores.contains_key(&uuid)) {
                    with(|s| s.explore_gate.started(uuid));
                }
            }
            Err(why) => {
                let wait = match why {
                    ExploreRefusal::Busy => 0,
                    ExploreRefusal::Cooldown(ticks) => ticks.div_ceil(20) as i32,
                };
                log::info!("chunkmap: explore refused: {why:?} ({uuid:032x})");
                let dim = here_level.to_owned();
                send_explore_status(
                    host,
                    uuid,
                    ExploreStatus { dim, state: net::EXPLORE_REFUSED, done: 0, total: 0, structures: 0, wait },
                );
            }
        }
    }
    if !later.is_empty() {
        with(|s| s.explore_requests.extend(later));
    }
    let tick = with(|s| s.tick);
    let uuids: Vec<u128> =
        with(|s| s.explores.iter().filter(|(_, j)| j.dim == here_level).map(|(u, _)| *u).collect());
    for uuid in uuids {
        let Some(player) = host.player(uuid) else {
            with(|s| {
                let tick = s.tick;
                s.explore_gate.ended(uuid, tick);
                s.explores.remove(&uuid)
            });
            continue;
        };
        let here = player.dimension(&*host).map(|d| d.to_string()).unwrap_or_default();
        let Some(level) = player.level(&*host) else { continue };
        let (dim, view, current, bounds) = with(|s| {
            let j = &s.explores[&uuid];
            (j.dim.clone(), j.view.clone(), j.current, j.bounds)
        });
        if here != dim {
            stop_explore(host, uuid, net::EXPLORE_CANCELLED);
            continue;
        }

        // Structures: a few locate searches a tick.
        if tick % STRUCTURE_SEARCH_EVERY == 0 {
            let Some((id, origin)) = with(|s| s.explores.get_mut(&uuid).and_then(|j| j.searches.pop_front())) else {
                break;
            };
            if let Some(found) = level.find_nearest_structure(&*host, &id, StructureSearch::new(origin, 0)) {
                let (fx, fz) = (found.position[0], found.position[2]);
                let (cx, cz) = (fx >> 4, fz >> 4);
                if cx >= bounds.0 && cx <= bounds.2 && cz >= bounds.1 && cz <= bounds.3 {
                    with(|s| {
                        if let Some(j) = s.explores.get_mut(&uuid) {
                            let key = (found.structure.clone(), fx, fz);
                            if j.found.insert(key.clone()) {
                                j.unsent.push(key);
                            }
                        }
                    });
                }
            }
        }

        // Chunks: one area loaded at a time; once all its chunks are in, summarise and move on.
        match current {
            None => {
                let next = with(|s| s.explores.get_mut(&uuid).and_then(|j| j.centers.pop_front()));
                if let Some(c) = next {
                    let area = ChunkArea::new(level, ChunkPos::new(c.0, c.1), EXPLORE_AREA_R as u32, ChunkAreaMode::Loaded);
                    if let Err(e) = player.set_chunk_areas(host, &[area]) {
                        log::warn!("chunkmap: explore area refused: {e:?}");
                    }
                    with(|s| {
                        if let Some(j) = s.explores.get_mut(&uuid) {
                            j.current = Some((c, tick));
                        }
                    });
                }
            }
            Some(_) if with(|s| s.explores.get(&uuid).is_some_and(|j| !j.slice.is_empty())) => {
                let per = if view.cave != 0 { EXPLORE_SLICE_CAVE } else { EXPLORE_SLICE };
                let (part, last) = with(|s| {
                    let j = s.explores.get_mut(&uuid).unwrap();
                    let n = per.min(j.slice.len());
                    let part: Vec<(i32, i32)> = j.slice.drain(..n).collect();
                    (part, j.slice.is_empty())
                });
                let lb = level.height(&*host).unwrap_or((-64, 384));
                let tiles = summarise(host, &dim, &part, &view, lb);
                send_tiles(host, uuid, player, &dim, &view, tiles);
                with(|s| {
                    if let Some(j) = s.explores.get_mut(&uuid) {
                        j.done = (j.done + part.len() as i32).min(j.total);
                        if last {
                            j.current = None;
                        }
                    }
                });
            }
            Some((c, asked)) if tick % 5 == 0 => {
                let mut chunks = Vec::new();
                for x in (c.0 - EXPLORE_AREA_R).max(bounds.0)..=(c.0 + EXPLORE_AREA_R).min(bounds.2) {
                    for z in (c.1 - EXPLORE_AREA_R).max(bounds.1)..=(c.1 + EXPLORE_AREA_R).min(bounds.3) {
                        chunks.push((x, z));
                    }
                }
                // Already done by an earlier area (the last row and column overlap).
                let mut cols = Vec::with_capacity(chunks.len() * 256);
                for &(x, z) in &chunks {
                    cols.push((x * 16 + 8, z * 16 + 8));
                }
                let loaded = host.surface_heights(&dim, &cols, Heightmap::WorldSurface).unwrap_or_default();
                let ready = loaded.iter().filter(|h| h.is_some()).count();
                if ready == chunks.len() || tick >= asked + EXPLORE_AREA_TIMEOUT {
                    if ready < chunks.len() {
                        log::info!("chunkmap: explore area {c:?}: {ready} of {} chunks loaded in time", chunks.len());
                    }
                    // Summarised a slice a tick from the next tick on, the area held meanwhile.
                    with(|s| {
                        if let Some(j) = s.explores.get_mut(&uuid) {
                            j.slice = chunks;
                        }
                    });
                }
            }
            _ => {}
        }

        // Structures found, the progress, and the end.
        let (unsent, finished, status) = with(|s| {
            let j = s.explores.get_mut(&uuid).unwrap();
            let unsent = std::mem::take(&mut j.unsent);
            let finished =
                j.centers.is_empty() && j.current.is_none() && j.slice.is_empty() && j.searches.is_empty();
            let status = if tick >= j.status_tick + 10 {
                j.status_tick = tick;
                Some(ExploreStatus {
                    dim: j.dim.clone(),
                    state: net::EXPLORE_RUNNING,
                    done: j.done,
                    total: j.total,
                    structures: j.found.len() as i32,
                    wait: 0,
                })
            } else {
                None
            };
            (unsent, finished, status)
        });
        if !unsent.is_empty() {
            if let Some(token) = net::STRUCTURES.get() {
                let list = StructureList {
                    dim: dim.clone(),
                    ids: unsent.iter().map(|u| u.0.clone()).collect(),
                    pos: unsent.iter().flat_map(|u| [u.1, u.2]).collect(),
                };
                let _ = token.send(host, player, &list);
            }
        }
        if finished {
            stop_explore(host, uuid, net::EXPLORE_DONE);
        } else if let Some(st) = status {
            send_explore_status(host, uuid, st);
        }
    }
}
