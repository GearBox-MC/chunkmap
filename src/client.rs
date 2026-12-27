//! The client half: explored-chunk store (per world and dimension, saved in the game's
//! `horizon-mod-data/chunkmap/`), the minimap, the full-screen map, waypoints and the claim UI.

use crate::blockcolor::{self, Colors};
use crate::colors::{self, FxMap, FxSet};
use crate::config::{self, Config};
use crate::net::{
    self, ClaimRequest, ClaimSync, DeathPoint, ExploreRequest, ExploreStatus, Hello, StructureList, TeleportAllowed, TeleportRequest, TileBatch,
    TileData, ViewMode,
};
use crate::{container, journal, MOD_ID};
use mod_api::*;
use std::sync::Mutex;

pub const KEY_MAP: &str = "open_map";
pub const KEY_TOGGLE: &str = "toggle_minimap";
pub const KEY_ZOOM_IN: &str = "zoom_in";
pub const KEY_ZOOM_OUT: &str = "zoom_out";
pub const KEY_WAYPOINT: &str = "add_waypoint";
pub const KEY_CAVE: &str = "cave_mode";
pub const KEY_CAVE_UP: &str = "cave_up";
pub const KEY_CAVE_DOWN: &str = "cave_down";
pub const KEY_CAVE_RESET: &str = "cave_reset";
/// A manual cave start moves by this many blocks a press.
const CAVE_STEP: i32 = 4;

/// The HUD atlas slot every client mod shares (`ClientHost::mod_image`), 1024 × 1024.
const IMAGE_SPRITE: &str = "horizon/modimage";
const IMAGE_MAX: u32 = 1024;
/// The minimap image's side in pixels.
const MINI_RES: u32 = 256;
/// Minimap zoom steps: blocks across the minimap.
const MINI_ZOOM: [f64; 6] = [24.0, 48.0, 96.0, 192.0, 384.0, 768.0];
/// Map zoom steps: GUI pixels per block.
const MAP_ZOOM: [f32; 10] = [0.0625, 0.125, 0.25, 0.5, 1.0, 2.0, 3.0, 4.0, 6.0, 8.0];
const MAP_ZOOM_DEFAULT: usize = 5;

const CLAIM_TINT: u32 = 0x4DA6FF;
const FORCE_TINT: u32 = 0xFF8C3A;
const UNKNOWN: u32 = 0xFF26_2626;
const MAP_BG: u32 = 0xFF1E_1E1E;
const WAYPOINT_COLORS: [u32; 12] = [
    0xE84A4A, 0xF29230, 0xF2D43A, 0x7FD34E, 0x2E9E4F, 0x4FD6E0, 0x2A8C9A, 0x4F6FE8, 0x9A4FD6, 0xE85FB8,
    0xF2F2F2, 0x9E9E9E,
];
/// The first format: 32 × 32 chunks a file (`r.X.Z.bin`), ~1.5 MB; still read, and migrated.
const REGION_MAGIC: &[u8; 4] = b"CMR1";
/// A map region of 8 × 8 chunks, unpacked. Regions are stored 16 to a file (see `container`).
pub(crate) const TILE_MAGIC: &[u8; 4] = b"CMR2";
/// The same, packed: each tile's six byte planes, run-length coded (PackBits) as one stream.
pub(crate) const PACKED_MAGIC: &[u8; 4] = b"CMR3";
const REGION_SHIFT: i32 = 3;
const REGION_SIDE: i32 = 1 << REGION_SHIFT;
/// Time a tick may spend reading or writing map files (ms).
const FILE_BUDGET_MS: u64 = 3;
/// While playing, one changed region is packed (in memory) every so many ticks.
const PACK_EVERY: u64 = 5;
/// While playing, the packed regions go into one journal segment every so many ticks: each write
/// costs the game's fsync (~18 ms) on the render thread whatever its size.
const JOURNAL_EVERY: u64 = 1200;
/// After a failed write, the time (ticks) before map files are written again.
const RETRY_AFTER: u64 = 1200;
/// In a screen that doesn't pause the game, one map file is written every so many ticks
/// (one a tick while paused).
const SCREEN_SAVE_EVERY: u64 = 10;
/// Leaving the world, no further map file is written after this time (ms); the rest stays in the
/// journal. The game stops a mod whose hook takes 100 ms of CPU time.
const LEAVE_BUDGET_MS: u64 = 40;
/// The game allows a mod 4096 files and folders. From this many on, the region files of older
/// versions are moved into containers during play too, one container every `ROOM_EVERY` ticks.
const NEARLY_FULL: usize = 3900;
const ROOM_EVERY: u64 = 40;
pub(crate) const TILE_BYTES: usize = 256 * 6;
/// Time a tick may spend working out block colours and colouring received tiles (ms).
const COLOR_BUDGET_MS: u64 = 4;

pub struct Tile {
    rgb: [u32; 256],
    height: [i16; 256],
    depth: [u8; 256],
    shaded: [u32; 256],
}

impl Tile {
    fn from_bytes(data: &[u8]) -> Option<Box<Tile>> {
        if data.len() != TILE_BYTES {
            return None;
        }
        let mut t = Box::new(Tile { rgb: [0; 256], height: [0; 256], depth: [0; 256], shaded: [0; 256] });
        for i in 0..256 {
            let o = i * 6;
            t.rgb[i] = ((data[o] as u32) << 16) | ((data[o + 1] as u32) << 8) | data[o + 2] as u32;
            t.height[i] = i16::from_le_bytes([data[o + 3], data[o + 4]]);
            t.depth[i] = data[o + 5];
        }
        Some(t)
    }
    fn to_bytes(&self, out: &mut Vec<u8>) {
        for i in 0..256 {
            let c = self.rgb[i];
            let h = self.height[i].to_le_bytes();
            out.extend_from_slice(&[(c >> 16) as u8, (c >> 8) as u8, c as u8, h[0], h[1], self.depth[i]]);
        }
    }
}

#[derive(Clone, Debug)]
pub struct Waypoint {
    name: String,
    dim: String,
    pos: [i32; 3],
    color: u32,
    hidden: bool,
    death: bool,
    beam: bool,
}

#[derive(Clone, Copy, PartialEq)]
struct Drag {
    button: i32,
    shift: bool,
    start: [f32; 2],
    start_chunk: (i32, i32),
    cur_chunk: (i32, i32),
    moved: bool,
}

struct Dialog {
    name: String,
    color: usize,
    pos: [i32; 3],
    /// The waypoint edited, or none for a new one.
    edit: Option<usize>,
    hidden: bool,
    beam: bool,
}

impl Dialog {
    fn new(color: usize, pos: [i32; 3]) -> Self {
        Self { name: String::new(), color, pos, edit: None, hidden: false, beam: true }
    }
}

#[derive(Clone, Copy)]
struct MapRender {
    cx: f64,
    cz: f64,
    scale: f32,
    w: f32,
    h: f32,
    iw: u32,
    ih: u32,
}

struct MapState {
    cx: f64,
    cz: f64,
    zoom: usize,
    view: [f32; 2],
    mouse: [f32; 2],
    rendered: Option<MapRender>,
    wanted: bool,
    claim_mode: bool,
    grid: bool,
    list: bool,
    drag: Option<Drag>,
    dialog: Option<Dialog>,
    close: bool,
    list_scroll: usize,
    /// The tiles version the image was drawn from.
    tiles_v: u64,
}

impl Default for MapState {
    fn default() -> Self {
        Self {
            cx: 0.0,
            cz: 0.0,
            zoom: MAP_ZOOM_DEFAULT,
            view: [480.0, 270.0],
            mouse: [0.0, 0.0],
            rendered: None,
            wanted: true,
            claim_mode: false,
            grid: false,
            list: false,
            drag: None,
            dialog: None,
            close: false,
            list_scroll: 0,
            tiles_v: 0,
        }
    }
}

impl MapState {
    fn scale(&self) -> f32 {
        MAP_ZOOM[self.zoom]
    }
    /// The world block position under GUI point `p`.
    fn world_at(&self, p: [f32; 2]) -> (f64, f64) {
        let s = self.scale() as f64;
        (
            self.cx + (p[0] as f64 - self.view[0] as f64 / 2.0) / s,
            self.cz + (p[1] as f64 - self.view[1] as f64 / 2.0) / s,
        )
    }
    fn screen_at(&self, wx: f64, wz: f64) -> [f32; 2] {
        let s = self.scale() as f64;
        [
            ((wx - self.cx) * s + self.view[0] as f64 / 2.0) as f32,
            ((wz - self.cz) * s + self.view[1] as f64 / 2.0) as f32,
        ]
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Dot {
    Hostile,
    Passive,
    Player,
}

#[derive(Clone, Copy, PartialEq, Default)]
struct MiniKey {
    x: i64,
    z: i64,
    yaw: i32,
    zoom: usize,
    round: bool,
    rotate: bool,
    claims: bool,
    tiles: u64,
    claims_v: u64,
    layer: u64,
}

/// The kinds of map file, in the order they are read: the first to have a tile wins.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Format {
    /// `p.X.Z.bin`: 4 × 4 regions (32 × 32 chunks).
    Container,
    /// `t.X.Z.bin`: a region (8 × 8 chunks), in a file of its own or already in memory.
    Region,
    /// `r.X.Z.bin`: the first format (32 × 32 chunks).
    Old,
}

/// How writing a container file went.
#[derive(PartialEq)]
enum Wrote {
    Yes,
    /// Nothing was waiting.
    Nothing,
    /// Everything still waits.
    Failed,
}

#[derive(Default)]
struct State {
    world_key: Option<String>,
    dim: String,
    tiles: FxMap<(i32, i32), Box<Tile>>,
    dirty_regions: FxSet<(i32, i32)>,
    tiles_version: u64,
    claimed: FxSet<(i32, i32)>,
    forced: FxSet<(i32, i32)>,
    /// Claimed chunks that are another player's (or nobody's): only an operator may change them.
    foreign: FxSet<(i32, i32)>,
    totals: (i32, i32),
    limits: (i32, i32),
    claims_v: u64,
    notice: Option<(String, u64)>,
    waypoints: Vec<Waypoint>,
    waypoints_dirty: bool,
    hello_sent: bool,
    pending: Vec<ClaimRequest>,
    minimap_on: Option<bool>,
    mini_zoom: Option<usize>,
    pos: [f64; 3],
    yaw: f32,
    have_player: bool,
    biome: String,
    coords: String,
    dots: Vec<(f64, f64, Dot)>,
    mini_key: MiniKey,
    mini_ready: bool,
    image_owner: u8,
    map: MapState,
    map_open: bool,
    tick: u64,
    lang: FxMap<&'static str, String>,
    received: u64,
    /// (file x, file z, path, format).
    load_queue: Vec<(i32, i32, String, Format)>,
    /// Regions of the containers read, by path, until `load_some` gets to them.
    loaded: FxMap<String, Vec<u8>>,
    /// Chunks the server sent this session: newer than any file.
    from_server: FxSet<(i32, i32)>,
    /// Old-format files whose tiles were moved to the new files: emptied only once every new
    /// file holding their tiles is written, and never after a failed write.
    migration: crate::migrate::Migration,
    /// Region files packed and waiting to be written (path → bytes), oldest first: what a
    /// dimension or layer left behind is written over the next seconds, not all at once.
    pending_files: FxMap<String, Vec<u8>>,
    pending_order: std::collections::VecDeque<String>,
    /// Those of `pending_files` whose newest bytes are in no journal segment yet.
    unjournaled: FxSet<String>,
    /// The journal segments on disk, and the tick the last one was written.
    segments: Vec<u32>,
    journal_tick: u64,
    /// Region files of their own still on disk, in any world, to move into containers, and how
    /// many files and folders there were in all; looked for once a session.
    scanned: bool,
    scan_pages: Vec<(String, Option<String>)>,
    scan_calls: usize,
    scan_retries: usize,
    scan_missed: usize,
    scan_peak_ms: u64,
    loose: Vec<String>,
    entries: usize,
    /// No map file is written before this tick (the last write failed).
    blocked_until: u64,
    /// The slowest client tick lately (ms), for the log.
    slowest: u64,
    /// The map layer shown (the surface or a cave layer) and the last one the server was told.
    view: ViewMode,
    view_sent: Option<ViewMode>,
    layer_v: u64,
    /// 0 off, 1 auto, 2 on.
    cave_mode: Option<u8>,
    /// A cave start the player chose, or none to follow the player.
    cave_manual: Option<i32>,
    underground: bool,
    under_votes: i32,
    /// The dimension type: (has ceiling, has skylight, min y, height).
    dim_info: Option<(bool, bool, i32, i32)>,
    explore: Option<ExploreStatus>,
    explore_tick: u64,
    explore_pending: Vec<ExploreRequest>,
    /// Teleports to send; whether the server allows them (cheats / operator).
    tp_pending: Vec<TeleportRequest>,
    tp_allowed: bool,
    /// dim → (structure id, x, z).
    structures: FxMap<String, Vec<(String, i32, i32)>>,
    structures_dirty: bool,
    lang_dyn: FxMap<String, String>,
    /// Block state names by the server's index, and the states they name here.
    state_names: FxMap<u16, String>,
    state_res: FxMap<u16, Option<BlockState>>,
    /// Tiles received and not yet coloured (their states' colours are worked out a few a tick).
    incoming: std::collections::VecDeque<TileBatch>,
    /// Time spent colouring lately (ms), and the slowest tick of it.
    color_ms: u64,
    color_slowest: u64,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// Block colours, kept across worlds (cleared when the resources reload).
static COLORS: Mutex<Option<Colors>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut g = STATE.lock().unwrap();
    f(g.get_or_insert_with(State::default))
}

// ---- translations ----

fn tr(host: &dyn ClientHost, s: &mut State, key: &'static str) -> String {
    if let Some(v) = s.lang.get(key) {
        return v.clone();
    }
    let v = host.text_string(&Text::translate(key, vec![])).unwrap_or_else(|_| key.to_owned());
    s.lang.insert(key, v.clone());
    v
}

/// A structure's name: our translation, else its id's path in words.
fn structure_name(host: &dyn ClientHost, s: &mut State, id: &str) -> String {
    if let Some(v) = s.lang_dyn.get(id) {
        return v.clone();
    }
    let key = format!("chunkmap.structure.{}", id.replace(':', "."));
    let v = host
        .text_string(&Text::translate(&key, vec![]))
        .ok()
        .filter(|t| *t != key)
        .unwrap_or_else(|| {
            let path = id.rsplit([':', '/']).next().unwrap_or(id);
            path.split('_')
                .map(|w| {
                    let mut c = w.chars();
                    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join(" ")
        });
    s.lang_dyn.insert(id.to_owned(), v.clone());
    v
}

fn fmt(template: &str, args: &[&str]) -> String {
    let mut out = String::new();
    let mut rest = template;
    let mut i = 0;
    while let Some(p) = rest.find("%s") {
        out.push_str(&rest[..p]);
        out.push_str(args.get(i).copied().unwrap_or(""));
        i += 1;
        rest = &rest[p + 2..];
    }
    out.push_str(rest);
    out
}

// ---- payload handlers ----

pub fn on_tiles(mut batch: TileBatch) {
    with(|s| {
        for (ix, name) in batch.state_ids.iter().zip(std::mem::take(&mut batch.state_names)) {
            let ix = *ix as u16;
            if s.state_names.get(&ix) != Some(&name) {
                s.state_res.remove(&ix);
                s.state_names.insert(ix, name);
            }
        }
        if batch.dim != s.dim || batch.layer != s.view.layer_key() {
            return;
        }
        s.incoming.push_back(batch);
    });
}

/// Colours the tiles received, as far as the time allows: works out the colours of the block
/// states they use (a few a tick: each reads and decodes a texture), then each tile's columns.
fn color_incoming(host: &dyn ClientHost, s: &mut State) {
    if s.incoming.is_empty() {
        return;
    }
    let mut g = COLORS.lock().unwrap();
    let colors = g.get_or_insert_with(Colors::default);
    colors.check_reload(host);
    let t0 = host.millis();
    let before = s.received;
    'batches: while let Some(batch) = s.incoming.front() {
        if batch.dim != s.dim || batch.layer != s.view.layer_key() {
            s.incoming.pop_front();
            continue;
        }
        // The states this batch uses, coloured first.
        let mut seen: FxSet<u16> = FxSet::default();
        for t in &batch.tiles {
            for c in t.data.chunks_exact(6) {
                let ix = u16::from_le_bytes([c[0], c[1]]);
                if ix == net::NO_STATE || !seen.insert(ix) {
                    continue;
                }
                let state = *s.state_res.entry(ix).or_insert_with(|| {
                    let st = s.state_names.get(&ix).and_then(|n| host.block_state_id(n));
                    if st.is_none() {
                        log::warn!("chunkmap: unknown block state #{ix} {:?}", s.state_names.get(&ix));
                    }
                    st
                });
                if let Some(st) = state {
                    if colors.get(st).is_none() {
                        if host.millis() - t0 >= COLOR_BUDGET_MS {
                            break 'batches;
                        }
                        let name = s.state_names.get(&ix).map(String::as_str).unwrap_or("");
                        colors.compute(host, st, name);
                    }
                }
            }
        }
        let Some(batch) = s.incoming.pop_front() else { break };
        let cave = cave_shade(&s.view);
        for t in &batch.tiles {
            let Some(tile) = color_tile(t, colors, &s.state_res) else { continue };
            s.from_server.insert((t.x, t.z));
            // Unchanged (the server resends what is round the player): nothing to save.
            let same = s.tiles.get(&(t.x, t.z)).is_some_and(|old| {
                old.rgb == tile.rgb && old.height == tile.height && old.depth == tile.depth
            });
            if same {
                continue;
            }
            s.tiles.insert((t.x, t.z), tile);
            shade_tile(&mut s.tiles, (t.x, t.z), cave);
            shade_tile(&mut s.tiles, (t.x, t.z + 1), cave);
            s.dirty_regions.insert((t.x >> REGION_SHIFT, t.z >> REGION_SHIFT));
            s.received += 1;
        }
        if host.millis() - t0 >= COLOR_BUDGET_MS {
            break;
        }
    }
    if s.received != before {
        s.tiles_version += 1;
    }
    let ms = host.millis() - t0;
    s.color_ms += ms;
    s.color_slowest = s.color_slowest.max(ms);
}

/// A received tile in colours: each column's state coloured from the resources, tinted with
/// the column's biome colours.
fn color_tile(t: &TileData, colors: &Colors, res: &FxMap<u16, Option<BlockState>>) -> Option<Box<Tile>> {
    if t.data.len() != TILE_BYTES {
        return None;
    }
    let mut tile = Box::new(Tile { rgb: [0; 256], height: [0; 256], depth: [0; 256], shaded: [0; 256] });
    for i in 0..256 {
        let c = &t.data[i * 6..i * 6 + 6];
        let ix = u16::from_le_bytes([c[0], c[1]]);
        tile.height[i] = i16::from_le_bytes([c[3], c[4]]);
        tile.depth[i] = c[5];
        if ix == net::NO_STATE {
            continue;
        }
        let tint = |n: usize| t.tints.get(c[2] as usize * 3 + n).copied().unwrap_or(0) as u32;
        let color = res.get(&ix).copied().flatten().and_then(|st| colors.get(st)).unwrap_or(blockcolor::MISSING);
        tile.rgb[i] = blockcolor::apply_tint(color, tint(0), tint(1), tint(2));
    }
    Some(tile)
}

pub fn on_claims(sync: ClaimSync) {
    with(|s| {
        if sync.dim != s.dim && !s.dim.is_empty() {
            // Still useful for the totals.
            s.totals = (sync.total_claimed, sync.total_forced);
            s.limits = (sync.max_claims, sync.max_force);
            return;
        }
        s.claimed = sync.claimed.chunks_exact(2).map(|p| (p[0], p[1])).collect();
        s.forced = sync.forced.chunks_exact(2).map(|p| (p[0], p[1])).collect();
        s.foreign = sync.foreign.chunks_exact(2).map(|p| (p[0], p[1])).collect();
        s.totals = (sync.total_claimed, sync.total_forced);
        s.limits = (sync.max_claims, sync.max_force);
        s.claims_v += 1;
        s.map.wanted = true;
        let key = match sync.refused {
            crate::policy::REFUSED_CLAIM_LIMIT => Some("chunkmap.notice.claim_limit"),
            crate::policy::REFUSED_FORCE_LIMIT => Some("chunkmap.notice.force_limit"),
            crate::policy::REFUSED_UNAVAILABLE => Some("chunkmap.notice.unavailable"),
            crate::policy::REFUSED_NOT_OWNER => Some("chunkmap.notice.not_owner"),
            crate::policy::REFUSED_RATE => Some("chunkmap.notice.too_fast"),
            crate::policy::REFUSED_DIMENSION => Some("chunkmap.notice.wrong_dimension"),
            _ => None,
        };
        if let Some(k) = key {
            s.notice = Some((k.to_owned(), s.tick + 80));
        }
    });
}

pub fn on_tp_allowed(v: TeleportAllowed) {
    with(|s| s.tp_allowed = v.allowed);
}

/// Asks the server to teleport the player to waypoint `i`, and closes the map.
fn teleport_to(s: &mut State, i: usize) {
    if !s.tp_allowed || i >= s.waypoints.len() {
        return;
    }
    let w = &s.waypoints[i];
    s.tp_pending.push(TeleportRequest { dim: w.dim.clone(), x: w.pos[0], y: w.pos[1], z: w.pos[2] });
    s.map.dialog = None;
    s.map.close = true;
}

pub fn on_death(point: DeathPoint) {
    if !config::get().death_waypoint {
        return;
    }
    with(|s| {
        s.waypoints.retain(|w| !w.death);
        s.waypoints.push(Waypoint {
            name: String::new(),
            dim: point.dim,
            pos: [point.x, point.y, point.z],
            color: 0xFF5555,
            hidden: false,
            death: true,
            beam: true,
        });
        s.waypoints_dirty = true;
    });
}

pub fn on_explore_status(st: ExploreStatus) {
    with(|s| {
        s.explore_tick = s.tick;
        s.explore = Some(st);
    });
}

pub fn on_structures(list: StructureList) {
    with(|s| {
        let v = s.structures.entry(list.dim).or_default();
        for (id, p) in list.ids.into_iter().zip(list.pos.chunks_exact(2)) {
            if !v.iter().any(|(i, x, z)| *i == id && *x == p[0] && *z == p[1]) {
                v.push((id, p[0], p[1]));
            }
        }
        s.structures_dirty = true;
    });
}

// ---- tiles ----

/// The cave shading of a layer: its start and depth.
fn cave_shade(view: &ViewMode) -> Option<(i32, i32)> {
    (view.cave != 0).then_some((view.start, view.depth))
}

fn shade_tile(tiles: &mut FxMap<(i32, i32), Box<Tile>>, key: (i32, i32), cave: Option<(i32, i32)>) {
    let north_row: Option<[i16; 16]> = tiles.get(&(key.0, key.1 - 1)).map(|n| {
        let mut row = [0i16; 16];
        for x in 0..16 {
            row[x] = if n.rgb[15 * 16 + x] == 0 { i16::MIN } else { n.height[15 * 16 + x] };
        }
        row
    });
    let Some(t) = tiles.get_mut(&key) else { return };
    for z in 0..16 {
        for x in 0..16 {
            let i = z * 16 + x;
            let north = if z > 0 {
                Some(t.height[i - 16]).filter(|_| t.rgb[i - 16] != 0)
            } else {
                north_row.and_then(|r| Some(r[x]).filter(|h| *h != i16::MIN))
            };
            let checker = ((key.0 * 16 + x as i32) + (key.1 * 16 + z as i32)) & 1 == 1;
            t.shaded[i] = colors::shade(t.rgb[i], t.height[i], north, t.depth[i], checker, cave);
        }
    }
}

/// Colour lookups with the last tile kept (neighbouring pixels share tiles).
struct Sampler<'a> {
    tiles: &'a FxMap<(i32, i32), Box<Tile>>,
    last: Option<((i32, i32), Option<&'a Tile>)>,
}

impl<'a> Sampler<'a> {
    fn new(tiles: &'a FxMap<(i32, i32), Box<Tile>>) -> Self {
        Self { tiles, last: None }
    }
    fn at(&mut self, bx: i32, bz: i32) -> u32 {
        let key = (bx >> 4, bz >> 4);
        let tile = match self.last {
            Some((k, t)) if k == key => t,
            _ => {
                let t = self.tiles.get(&key).map(|b| &**b);
                self.last = Some((key, t));
                t
            }
        };
        tile.map_or(0, |t| t.shaded[((bz & 15) * 16 + (bx & 15)) as usize])
    }
}

fn sanitize(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if out.is_empty() { "_".to_owned() } else { out }
}

/// The folder of a dimension's map layer: the surface's, or a cave layer's under `caves/`.
fn dim_dir(world: &str, dim: &str, layer: &str) -> String {
    if layer.is_empty() {
        format!("worlds/{}/{}", world, sanitize(dim))
    } else {
        format!("worlds/{}/{}/caves/{}", world, sanitize(dim), sanitize(layer))
    }
}

fn region_path(dir: &str, rx: i32, rz: i32) -> String {
    format!("{dir}/{}", container::region_name(rx, rz))
}

/// One changed region of the layer shown, packed (CMR3).
fn pack_dirty(s: &State, rx: i32, rz: i32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(6 + 64 * (TILE_BYTES + 1));
    bytes.extend_from_slice(TILE_MAGIC);
    bytes.extend_from_slice(&[0, 0]);
    let mut count: u16 = 0;
    for lz in 0..REGION_SIDE {
        for lx in 0..REGION_SIDE {
            if let Some(t) = s.tiles.get(&(rx * REGION_SIDE + lx, rz * REGION_SIDE + lz)) {
                bytes.push((lz * REGION_SIDE + lx) as u8);
                t.to_bytes(&mut bytes);
                count += 1;
            }
        }
    }
    bytes[4..6].copy_from_slice(&count.to_le_bytes());
    pack_region(&bytes)
}

/// Packs one changed region of the layer shown into the write queue (no file is written).
fn queue_region(s: &mut State, dir: &str, (rx, rz): (i32, i32)) {
    s.dirty_regions.remove(&(rx, rz));
    let path = region_path(dir, rx, rz);
    let mut bytes = pack_dirty(s, rx, rz);
    if let Some(older) = s.pending_files.get(&path) {
        bytes = container::merge(bytes, older);
    }
    s.unjournaled.insert(path.clone());
    if s.pending_files.insert(path.clone(), bytes).is_none() {
        s.pending_order.push_back(path);
    }
}

/// Packs up to `max` changed regions of the layer shown: all of them before leaving a dimension
/// or layer.
fn queue_dirty(s: &mut State, max: usize) {
    let Some(world) = s.world_key.clone() else { return };
    if s.dim.is_empty() {
        return;
    }
    let dir = dim_dir(&world, &s.dim, &s.view.layer_key());
    let regions: Vec<(i32, i32)> = s.dirty_regions.iter().take(max).copied().collect();
    for region in regions {
        queue_region(s, &dir, region);
    }
}

/// Saves the map during play. While the player moves about, only one journal segment a minute is
/// written; the map files wait for a moment a hitch can't be seen (`quiet`).
fn save_some(host: &dyn ClientHost, s: &mut State, quiet: bool) {
    if !s.scanned {
        scan_page(host, s);
        // Saving and journaling still run as normal during long scans.
    }
    if !quiet && s.entries >= NEARLY_FULL && s.tick % ROOM_EVERY == 0 {
        move_loose(host, s);
        return;
    }
    if s.tick % PACK_EVERY == 0 {
        queue_dirty(s, 1);
    }
    if quiet && s.tick >= s.blocked_until {
        if host.is_paused() || s.tick % SCREEN_SAVE_EVERY == 0 {
            // The region files of older versions first: that makes room when the limit is reached.
            let wrote = match move_loose(host, s) {
                Wrote::Nothing => write_pending(host, s),
                wrote => wrote,
            };
            if wrote == Wrote::Failed {
                s.blocked_until = s.tick + RETRY_AFTER;
            }
            finish_saving(host, s, false);
        }
        return;
    }
    if s.unjournaled.is_empty() {
        // The minute counts from the first change.
        s.journal_tick = s.tick;
    } else if s.tick - s.journal_tick >= JOURNAL_EVERY {
        write_journal(host, s);
    }
}

/// Saves everything on leaving the world: in the journal, with one write, then in the map files
/// while the time lasts.
fn save_all(host: &dyn ClientHost, s: &mut State) {
    let t0 = host.millis();
    queue_dirty(s, usize::MAX);
    write_journal(host, s);
    while host.millis() - t0 < LEAVE_BUDGET_MS && write_pending(host, s) == Wrote::Yes {}
    if !s.unjournaled.is_empty() {
        log::warn!("chunkmap: {} map regions could not be saved", s.unjournaled.len());
    }
    finish_saving(host, s, true);
}

/// Writes the container of the region that waited longest, with all that waits for it.
fn write_pending(host: &dyn ClientHost, s: &mut State) -> Wrote {
    let Some(path) = s.pending_order.front() else { return Wrote::Nothing };
    let Some(path) = container::container_path(path) else {
        // Not a region file's path: only a damaged journal could hold one.
        let path = s.pending_order.pop_front().unwrap_or_default();
        s.pending_files.remove(&path);
        s.unjournaled.remove(&path);
        return Wrote::Yes;
    };
    write_container(host, s, &path)
}

/// Moves the next region files of older versions into their container, from any world.
fn move_loose(host: &dyn ClientHost, s: &mut State) -> Wrote {
    if !s.scanned { return Wrote::Nothing; }
    let Some(path) = s.loose.pop() else { return Wrote::Nothing };
    let Some(target) = container::container_path(&path) else { return Wrote::Yes };
    let wrote = write_container(host, s, &target);
    if wrote == Wrote::Yes {
        let before = s.loose.len();
        s.loose.retain(|p| container::container_path(p).as_ref() != Some(&target));
        s.entries = s.entries.saturating_sub(before - s.loose.len());
        if s.loose.is_empty() {
            log::info!("chunkmap: the map region files are moved into containers");
        }
    } else {
        // Not again this session: what the player explores comes first.
        s.loose.clear();
    }
    wrote
}

/// Horizon Infinity: keep the original migration rules but visit one page per tick.
/// A large collection of other worlds must not consume the current hook budget.
fn scan_page(host: &dyn ClientHost, s: &mut State) {
    const PAGE: usize = 16;
    if s.scan_calls == 0 {
        s.scan_pages.push(("worlds".into(), None));
    }
    let start = host.millis();
    if let Some((folder, after)) = s.scan_pages.pop() {
        s.scan_calls += 1;
        match ConfigPath::new(&folder).and_then(|path| host.data_files().list(&path, after.as_deref(), PAGE as _)) {
            Err(ConfigFileError::NotFound) => { s.scan_retries = 0; }
            Err(err) => {
                if s.scan_retries < 2 {
                    s.scan_retries += 1;
                    s.scan_pages.push((folder, after));
                } else {
                    s.scan_missed += 1;
                    s.scan_retries = 0;
                    log::warn!("chunkmap: incomplete folder scan after retries: {err:?}");
                }
            }
            Ok(page) => {
                s.scan_retries = 0;
                if let Some(last) = page.last() {
                    // An API page can be short. An empty page means the directory is done.
                    s.scan_pages.push((folder.clone(), Some(last.name.clone())));
                }
                s.entries += page.len();
                for e in &page {
                    let path = format!("{folder}/{}", e.name);
                    if e.stat.kind == ConfigEntryKind::Folder {
                        s.scan_pages.push((path, None));
                    } else if container::parse("t", &e.name).is_some() {
                        s.loose.push(path);
                    } else if container::parse("r", &e.name).is_some() && e.stat.len <= 6 {
                        if let Ok(path) = ConfigPath::new(&path) {
                            if host.data_files().delete(&path).is_ok() {
                                s.entries -= 1;
                            }
                        }
                    }
                }
            }
        }
    }
    s.scan_peak_ms = s.scan_peak_ms.max((host.millis() - start) as u64);
    if s.scan_pages.is_empty() {
        s.scanned = true;
        if s.scan_missed > 0 {
            log::warn!("chunkmap: folder scan incomplete: {} pages skipped", s.scan_missed);
            return;
        }
        log::info!("chunkmap: folder scan ready: {} entries, {} pages, longest {} ms, {} loose files left",
            s.entries, s.scan_calls, s.scan_peak_ms, s.loose.len());
    }
}

/// Writes a container file: what it holds, the region files of older versions that belong in it
/// (deleted then) and the regions waiting to be saved. If it fails, all of them stay as they are.
fn write_container(host: &dyn ClientHost, s: &mut State, target: &str) -> Wrote {
    let files = host.data_files();
    let failed = |e: &ConfigFileError| {
        log::warn!("chunkmap: saving {target} failed: {e}");
        Wrote::Failed
    };
    let file = match ConfigPath::new(target) {
        Ok(file) => file,
        Err(e) => return failed(&e),
    };
    let mut held: FxMap<String, Vec<u8>> = FxMap::default();
    match files.read(&file) {
        Ok(bytes) => match journal::decode(&bytes) {
            Some(regions) => held.extend(regions),
            None => log::warn!("chunkmap: {target} is damaged: written anew"),
        },
        Err(ConfigFileError::NotFound) => {}
        Err(e) => return failed(&e),
    }
    let mut regions = Vec::new();
    let mut waiting = Vec::new();
    let mut loose = Vec::new();
    for path in container::region_paths(target) {
        let name = path.rsplit('/').next().unwrap_or_default().to_owned();
        let mut bytes = s.pending_files.get(&path).cloned();
        if bytes.is_some() {
            waiting.push(path.clone());
        }
        if let Some(older) = held.remove(&name) {
            bytes = Some(match bytes {
                Some(newer) => container::merge(newer, &older),
                None => older,
            });
        }
        if let Ok(own) = ConfigPath::new(&path) {
            match files.read(&own) {
                Ok(older) => {
                    bytes = Some(match bytes {
                        Some(newer) => container::merge(newer, &older),
                        None => older.clone(),
                    });
                    loose.push((own, older));
                }
                Err(ConfigFileError::NotFound) => {}
                Err(e) => return failed(&e),
            }
        }
        if let Some(bytes) = bytes {
            regions.push((name, bytes));
        }
    }
    let data = journal::encode(regions.iter().map(|(n, b)| (n.as_str(), b.as_slice())));
    let mut wrote = files.write(&file, &data);
    if matches!(wrote, Err(ConfigFileError::TooLarge)) && !loose.is_empty() {
        // At the game's limit of files there is no room for one more: take two of the files it
        // replaces away first, and put them back if that doesn't help.
        let first = &loose[..loose.len().min(2)];
        for (path, _) in first {
            let _ = files.delete(path);
        }
        wrote = files.write(&file, &data);
        if wrote.is_err() {
            for (path, bytes) in first {
                if let Err(e) = files.write(path, bytes) {
                    log::warn!("chunkmap: putting {} back failed: {e}", path.as_str());
                }
            }
        }
    }
    if let Err(e) = wrote {
        for path in &waiting {
            s.migration.wrote(path, false);
        }
        return failed(&e);
    }
    for (path, _) in &loose {
        match files.delete(path) {
            Ok(()) | Err(ConfigFileError::NotFound) => {}
            // Harmless: the container's copy is read first.
            Err(e) => log::warn!("chunkmap: deleting {} failed: {e}", path.as_str()),
        }
    }
    for path in &waiting {
        s.pending_files.remove(path);
        s.unjournaled.remove(path);
        s.migration.wrote(path, true);
    }
    s.pending_order.retain(|p| !waiting.contains(p));
    Wrote::Yes
}

/// Once no region waits for its file: the journal and the migrated old files are done with.
fn finish_saving(host: &dyn ClientHost, s: &mut State, all: bool) {
    if !s.pending_order.is_empty() {
        return;
    }
    if let Some(world) = s.world_key.clone() {
        for n in std::mem::take(&mut s.segments) {
            let path = ConfigPath::new(&format!("worlds/{world}/{}", journal::segment_name(n)));
            if let Err(e) = path.and_then(|p| host.data_files().delete(&p)) {
                // Harmless: its regions are older than their files, so it is skipped when read.
                log::warn!("chunkmap: deleting journal segment {n} failed: {e:?}");
            }
        }
    }
    retire_legacy(host, s, all);
}

/// Writes the regions changed since the last segment into a new one, with one write.
fn write_journal(host: &dyn ClientHost, s: &mut State) -> bool {
    s.journal_tick = s.tick;
    if s.unjournaled.is_empty() {
        return true;
    }
    let Some(world) = s.world_key.clone() else { return false };
    let t0 = host.millis();
    let data = journal::encode(
        s.unjournaled.iter().filter_map(|p| Some((p.as_str(), s.pending_files.get(p)?.as_slice()))),
    );
    let n = s.segments.iter().max().map_or(0, |n| n + 1);
    let path = ConfigPath::new(&format!("worlds/{world}/{}", journal::segment_name(n)));
    let write = || path.as_ref().map_err(Clone::clone).and_then(|p| host.data_files().write(p, &data));
    let mut wrote = write();
    // At the game's limit of files: moving older region files into a container makes room.
    while matches!(wrote, Err(ConfigFileError::TooLarge))
        && host.millis() - t0 < LEAVE_BUDGET_MS
        && move_loose(host, s) == Wrote::Yes
    {
        wrote = write();
    }
    if let Err(e) = wrote {
        log::warn!("chunkmap: writing journal segment {n} failed: {e:?}");
        return false;
    }
    log::info!(
        "chunkmap: {} map regions saved to journal segment {n} ({} bytes) in {} ms",
        s.unjournaled.len(),
        data.len(),
        host.millis() - t0
    );
    s.segments.push(n);
    s.unjournaled.clear();
    true
}

/// Reads back what the last visit left in the journal: those regions wait for their files again.
fn load_journal(host: &dyn ClientHost, s: &mut State) {
    let Some(world) = s.world_key.clone() else { return };
    let base = format!("worlds/{world}");
    let Ok(folder) = ConfigPath::new(&base) else { return };
    let files = host.data_files();
    let mut found = Vec::new();
    let mut after: Option<String> = None;
    while let Ok(page) = files.list(&folder, after.as_deref(), 256) {
        let Some(last) = page.last() else { break };
        after = Some(last.name.clone());
        found.extend(page.iter().filter_map(|e| Some((journal::segment_number(&e.name)?, e.stat.modified_millis))));
    }
    // Oldest first: a later segment's regions replace an earlier one's.
    found.sort_unstable();
    let inside = format!("{base}/");
    for (n, written) in found {
        s.segments.push(n);
        let path = ConfigPath::new(&format!("{base}/{}", journal::segment_name(n)));
        let Some(entries) = path.and_then(|p| files.read(&p)).ok().and_then(|b| journal::decode(&b)) else {
            log::warn!("chunkmap: journal segment {n} can't be read: skipped");
            continue;
        };
        for (path, bytes) in entries {
            let Some(file) = container::container_path(&path).and_then(|p| ConfigPath::new(&p).ok()) else {
                continue;
            };
            // A container written after the segment took all that waited then.
            let newer = files.stat(&file).ok().flatten().is_some_and(|f| f.modified_millis > written);
            if newer || !path.starts_with(&inside) {
                continue;
            }
            if s.pending_files.insert(path.clone(), bytes).is_none() {
                s.pending_order.push_back(path);
            }
        }
    }
    if !s.segments.is_empty() {
        log::info!(
            "chunkmap: {} map regions read back from {} journal segments",
            s.pending_order.len(),
            s.segments.len()
        );
    }
}

/// Deletes the old-format files whose tiles are all written to new files now. Only after every region write succeeded: after a failed one, the old files stay
/// as they are and migrate again on the next visit.
fn retire_legacy(host: &dyn ClientHost, s: &mut State, all: bool) {
    if s.load_queue.iter().any(|q| q.3 == Format::Old) || s.migration.failed() {
        return;
    }
    let mut ready = s.migration.take_ready();
    if !all && ready.len() > 1 {
        // One file a tick while playing; the rest wait their turn.
        for old in ready.drain(1..) {
            s.migration.retry(old);
        }
    }
    for old in ready {
        let Ok(path) = ConfigPath::new(&old) else { continue };
        match host.data_files().delete(&path) {
            Ok(()) => log::info!("chunkmap: migrated {old}"),
            Err(e) => {
                log::warn!("chunkmap: deleting {old} failed: {e:?}");
                if !all {
                    s.migration.retry(old);
                }
            }
        }
    }
}

/// A CMR2 region (magic, count, then index + 1536 tile bytes each) packed: CMR3, count, the
/// indexes, then every tile's bytes split into six planes of 256 (r, g, b, height lo, height hi,
/// depth), the whole stream PackBits-coded. Map tiles have long runs (water, heights, depths).
pub(crate) fn pack_region(raw: &[u8]) -> Vec<u8> {
    let count = u16::from_le_bytes([raw[4], raw[5]]) as usize;
    let mut idx = Vec::with_capacity(count);
    let mut planes = Vec::with_capacity(count * TILE_BYTES);
    for t in 0..count {
        let o = 6 + t * (1 + TILE_BYTES);
        idx.push(raw[o]);
        let tile = &raw[o + 1..o + 1 + TILE_BYTES];
        for k in 0..6 {
            planes.extend((0..256).map(|i| tile[i * 6 + k]));
        }
    }
    let mut out = Vec::with_capacity(planes.len() / 2 + 64);
    out.extend_from_slice(PACKED_MAGIC);
    out.extend_from_slice(&raw[4..6]);
    out.extend_from_slice(&idx);
    // PackBits: a header n; 0..=127: n + 1 literal bytes follow; 129..=255: the next byte 257 - n times.
    let mut i = 0;
    while i < planes.len() {
        let mut run = 1;
        while i + run < planes.len() && run < 128 && planes[i + run] == planes[i] {
            run += 1;
        }
        if run >= 3 {
            out.push((257 - run) as u8);
            out.push(planes[i]);
            i += run;
            continue;
        }
        let start = i;
        let mut n = 0;
        while i < planes.len() && n < 128 {
            if i + 2 < planes.len() && planes[i] == planes[i + 1] && planes[i] == planes[i + 2] {
                break;
            }
            i += 1;
            n += 1;
        }
        out.push((n - 1) as u8);
        out.extend_from_slice(&planes[start..start + n]);
    }
    out
}

/// The CMR2 bytes of a packed region, or none when it is damaged.
pub(crate) fn unpack_region(packed: &[u8]) -> Option<Vec<u8>> {
    let count = u16::from_le_bytes([*packed.get(4)?, *packed.get(5)?]) as usize;
    let idx = packed.get(6..6 + count)?;
    let want = count * TILE_BYTES;
    let mut planes = Vec::with_capacity(want);
    let mut i = 6 + count;
    while planes.len() < want {
        let n = *packed.get(i)? as usize;
        i += 1;
        if n <= 127 {
            planes.extend_from_slice(packed.get(i..i + n + 1)?);
            i += n + 1;
        } else if n >= 129 {
            let b = *packed.get(i)?;
            i += 1;
            planes.extend(std::iter::repeat_n(b, 257 - n));
        }
    }
    if planes.len() != want {
        return None;
    }
    let mut raw = Vec::with_capacity(6 + count * (1 + TILE_BYTES));
    raw.extend_from_slice(TILE_MAGIC);
    raw.extend_from_slice(&packed[4..6]);
    for t in 0..count {
        raw.push(idx[t]);
        let p = &planes[t * TILE_BYTES..(t + 1) * TILE_BYTES];
        for c in 0..256 {
            for k in 0..6 {
                raw.push(p[k * 256 + c]);
            }
        }
    }
    Some(raw)
}

/// Starts loading the explored regions of the current dimension: lists them; `load_some` reads
/// them over the next ticks, nearest first, new-format files before old ones.
fn load_regions(host: &dyn ClientHost, s: &mut State) {
    s.tiles.clear();
    s.dirty_regions.clear();
    s.load_queue.clear();
    s.loaded.clear();
    s.from_server.clear();
    let Some(world) = s.world_key.clone() else { return };
    let dir = dim_dir(&world, &s.dim, &s.view.layer_key());
    let Ok(folder) = ConfigPath::new(&dir) else { return };
    let files = host.data_files();
    let mut after: Option<String> = None;
    loop {
        let Ok(page) = files.list(&folder, after.as_deref(), 256) else { break };
        if page.is_empty() {
            break;
        }
        after = page.last().map(|e| e.name.clone());
        for entry in page {
            // A migrated old file that could only be emptied is 6 bytes.
            let kinds = [("p", Format::Container), ("t", Format::Region), ("r", Format::Old)];
            for (kind, format) in kinds {
                if let Some((x, z)) = container::parse(kind, &entry.name) {
                    if format != Format::Old || entry.stat.len > 6 {
                        s.load_queue.push((x, z, format!("{dir}/{}", entry.name), format));
                    }
                }
            }
        }
    }
    // Regions still waiting to be written are read from memory.
    let prefix = format!("{dir}/");
    for path in &s.pending_order {
        let Some((rx, rz)) = path.strip_prefix(&prefix).and_then(|n| container::parse("t", n)) else { continue };
        if !s.load_queue.iter().any(|q| &q.2 == path) {
            s.load_queue.push((rx, rz, path.clone(), Format::Region));
        }
    }
    // Popped from the end: each format in turn, nearest first (in its own file size).
    let (px, pz) = (s.pos[0] as i32 >> 4, s.pos[2] as i32 >> 4);
    s.load_queue.sort_by_key(|(x, z, _, format)| {
        let shift = if *format == Format::Region { REGION_SHIFT } else { 5 };
        let d = (x - (px >> shift)).abs().max((z - (pz >> shift)).abs());
        std::cmp::Reverse((*format, d))
    });
}

/// Reads queued region files while the tick's file budget lasts (at least one).
fn load_some(host: &dyn ClientHost, s: &mut State) {
    let t0 = host.millis();
    let mut first = true;
    while first || host.millis() - t0 < FILE_BUDGET_MS {
        first = false;
        let Some((rx, rz, path_s, format)) = s.load_queue.pop() else { return };
        if format == Format::Container {
            // Its regions come next, one by one.
            let Ok(path) = ConfigPath::new(&path_s) else { continue };
            let Some(regions) = host.data_files().read(&path).ok().and_then(|b| journal::decode(&b)) else {
                log::warn!("chunkmap: {path_s} can't be read");
                continue;
            };
            let dir = path_s.rsplit_once('/').map_or("", |d| d.0);
            for (name, bytes) in regions {
                let Some((x, z)) = container::parse("t", &name) else { continue };
                let path = format!("{dir}/{name}");
                s.load_queue.push((x, z, path.clone(), Format::Region));
                s.loaded.insert(path, bytes);
            }
            continue;
        }
        let old = format == Format::Old;
        let loaded = s.loaded.remove(&path_s);
        let bytes = match (s.pending_files.get(&path_s), loaded) {
            (Some(newer), Some(older)) => container::merge(newer.clone(), &older),
            (Some(b), None) => b.clone(),
            (None, Some(b)) => b,
            (None, None) => {
                let Ok(path) = ConfigPath::new(&path_s) else { continue };
                let Ok(bytes) = host.data_files().read(&path) else { continue };
                bytes
            }
        };
        let bytes = if !old && bytes.len() >= 4 && &bytes[..4] == PACKED_MAGIC {
            match unpack_region(&bytes) {
                Some(b) => b,
                None => continue,
            }
        } else {
            bytes
        };
        let magic: &[u8; 4] = if old { REGION_MAGIC } else { TILE_MAGIC };
        if bytes.len() < 6 || &bytes[..4] != magic {
            continue;
        }
        let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
        let idx_len = if old { 2 } else { 1 };
        let mut o = 6;
        let mut added = Vec::new();
        let mut superseded = Vec::new();
        for _ in 0..count {
            if o + idx_len + TILE_BYTES > bytes.len() {
                break;
            }
            let key = if old {
                let idx = u16::from_le_bytes([bytes[o], bytes[o + 1]]) as i32;
                (rx * 32 + (idx & 31), rz * 32 + (idx >> 5))
            } else {
                let idx = bytes[o] as i32;
                (rx * REGION_SIDE + (idx % REGION_SIDE), rz * REGION_SIDE + (idx / REGION_SIDE))
            };
            // A chunk the server sent this session is newer than any file; a new-format file
            // is newer than an old one (loaded first, so the old one only fills gaps).
            if s.from_server.contains(&key) {
                if old {
                    // Its newer tile is still to be written: the old file waits for that too.
                    superseded.push(key);
                }
            } else if !s.tiles.contains_key(&key) {
                if let Some(t) = Tile::from_bytes(&bytes[o + idx_len..o + idx_len + TILE_BYTES]) {
                    s.tiles.insert(key, t);
                    added.push(key);
                }
            }
            o += idx_len + TILE_BYTES;
        }
        if old && count > 0 {
            // Move its tiles to the new files: every 8 × 8 region it covers is saved again, and
            // the old file is emptied only once all of those writes succeeded.
            let mut targets = Vec::new();
            if let Some(world) = s.world_key.clone() {
                let dir = dim_dir(&world, &s.dim, &s.view.layer_key());
                for k in added.iter().chain(&superseded) {
                    let r = (k.0 >> REGION_SHIFT, k.1 >> REGION_SHIFT);
                    s.dirty_regions.insert(r);
                    targets.push(region_path(&dir, r.0, r.1));
                }
                s.migration.add_legacy(path_s, targets);
            }
        }
        let cave = cave_shade(&s.view);
        for k in &added {
            shade_tile(&mut s.tiles, *k, cave);
            shade_tile(&mut s.tiles, (k.0, k.1 + 1), cave);
        }
        s.tiles_version += 1;
    }
}

fn save_waypoints(host: &dyn ClientHost, s: &mut State) {
    let Some(world) = s.world_key.clone() else { return };
    let mut text = String::from("# chunkmap waypoints: dim x y z color hidden death beam name\n");
    for w in &s.waypoints {
        text.push_str(&format!(
            "{}\t{}\t{}\t{}\t{:06X}\t{}\t{}\t{}\t{}\n",
            w.dim,
            w.pos[0],
            w.pos[1],
            w.pos[2],
            w.color,
            u8::from(w.hidden),
            u8::from(w.death),
            u8::from(w.beam),
            w.name.replace(['\t', '\n'], " ")
        ));
    }
    if let Ok(path) = ConfigPath::new(&format!("worlds/{world}/waypoints.txt")) {
        if let Err(e) = host.data_files().write(&path, text.as_bytes()) {
            log::warn!("chunkmap: saving waypoints failed: {e:?}");
        }
    }
    s.waypoints_dirty = false;
}

fn load_waypoints(host: &dyn ClientHost, s: &mut State) {
    s.waypoints.clear();
    let Some(world) = s.world_key.clone() else { return };
    let Ok(path) = ConfigPath::new(&format!("worlds/{world}/waypoints.txt")) else { return };
    let Ok(bytes) = host.data_files().read(&path) else { return };
    for line in String::from_utf8_lossy(&bytes).lines() {
        if line.starts_with('#') {
            continue;
        }
        // 9 fields (with the beam flag), or the 8 of the first version.
        let p: Vec<&str> = line.split('\t').collect();
        if p.len() < 8 {
            continue;
        }
        let (beam, name) = if p.len() >= 9 { (p[7] != "0", p[8..].join(" ")) } else { (true, p[7].to_owned()) };
        let (Ok(x), Ok(y), Ok(z)) = (p[1].parse(), p[2].parse(), p[3].parse()) else { continue };
        s.waypoints.push(Waypoint {
            dim: p[0].to_owned(),
            pos: [x, y, z],
            color: u32::from_str_radix(p[4], 16).unwrap_or(0xFFFFFF),
            hidden: p[5] == "1",
            death: p[6] == "1",
            beam,
            name,
        });
    }
    log::info!("chunkmap: loaded {} waypoints", s.waypoints.len());
}

// ---- lifecycle ----

pub fn logging_in() {
    *STATE.lock().unwrap() = Some(State::default());
}

pub fn logging_out(host: &mut dyn ClientHost) {
    let mut g = STATE.lock().unwrap();
    if let Some(s) = g.as_mut() {
        let t0 = host.millis();
        // The short ones first: the map may take the time there is.
        save_waypoints(&*host, s);
        if s.structures_dirty {
            save_structures(&*host, s);
        }
        let n = s.pending_order.len() + s.dirty_regions.len();
        save_all(&*host, s);
        log::info!(
            "chunkmap: saved {n} map regions on leaving in {} ms ({} left in the journal)",
            host.millis() - t0,
            s.pending_order.len()
        );
    }
    *g = None;
}

fn waypoint_name(host: &dyn ClientHost, s: &mut State, w: &Waypoint) -> String {
    if w.death && w.name.is_empty() { tr(host, s, "chunkmap.waypoint.death") } else { w.name.clone() }
}

fn save_structures(host: &dyn ClientHost, s: &mut State) {
    s.structures_dirty = false;
    let Some(world) = s.world_key.clone() else { return };
    let mut text = String::from("# chunkmap structures found: dim id x z\n");
    for (dim, list) in &s.structures {
        for (id, x, z) in list {
            text.push_str(&format!("{dim}\t{id}\t{x}\t{z}\n"));
        }
    }
    if let Ok(path) = ConfigPath::new(&format!("worlds/{world}/structures.txt")) {
        if let Err(e) = host.data_files().write(&path, text.as_bytes()) {
            log::warn!("chunkmap: saving structures failed: {e:?}");
        }
    }
}

fn load_structures(host: &dyn ClientHost, s: &mut State) {
    s.structures.clear();
    let Some(world) = s.world_key.clone() else { return };
    let Ok(path) = ConfigPath::new(&format!("worlds/{world}/structures.txt")) else { return };
    let Ok(bytes) = host.data_files().read(&path) else { return };
    for line in String::from_utf8_lossy(&bytes).lines() {
        let p: Vec<&str> = line.split('\t').collect();
        if line.starts_with('#') || p.len() != 4 {
            continue;
        }
        let (Ok(x), Ok(z)) = (p[2].parse(), p[3].parse()) else { continue };
        s.structures.entry(p[0].to_owned()).or_default().push((p[1].to_owned(), x, z));
    }
}

// ---- the tick ----

pub fn tick(host: &mut dyn ClientHost) {
    let cfg = config::get();
    let mut g = STATE.lock().unwrap();
    let s = g.get_or_insert_with(State::default);
    s.tick += 1;
    if s.tick % 200 == 0 {
        s.lang.clear(); // the language may have changed
    }
    if s.minimap_on.is_none() {
        s.minimap_on = Some(cfg.minimap);
    }
    if s.mini_zoom.is_none() {
        s.mini_zoom = Some(cfg.zoom);
    }
    if s.cave_mode.is_none() {
        s.cave_mode = Some(cfg.cave_mode);
    }

    // The world key: the save folder in single player, the address on a server.
    if s.world_key.is_none() {
        if let Some(server) = host.client_session().client_server() {
            let key = match (&server.save_folder, &server.address) {
                (Some(folder), _) => format!("sp_{}", sanitize(folder)),
                (None, Some(addr)) => format!("mp_{}", sanitize(addr)),
                _ => "unknown".to_owned(),
            };
            log::info!("chunkmap: map data folder worlds/{key}");
            s.world_key = Some(key);
            load_waypoints(&*host, s);
            load_structures(&*host, s);
            load_journal(&*host, s);
        }
    }

    // The player.
    let player = host.local_player();
    s.have_player = false;
    if let Some(player) = player {
        if let Some(pos) = player.entity().position(&*host) {
            s.pos = pos;
            s.have_player = true;
        }
        s.yaw = host.camera().map(|c| c.yaw).or_else(|| player.entity().rotation(&*host).map(|r| r[0])).unwrap_or(0.0);
        let dim = player
            .dimension(&*host)
            .map(|d| d.to_string())
            .unwrap_or_else(|| host.dimension().to_owned());
        if dim != s.dim && s.world_key.is_some() {
            queue_dirty(s, usize::MAX);
            s.dim = dim;
            s.claimed.clear();
            s.forced.clear();
            s.foreign.clear();
            s.dim_info = None;
            s.cave_manual = None;
            s.underground = false;
            s.under_votes = 0;
            s.view = wanted_view(s, &cfg);
            s.layer_v += 1;
            load_regions(&*host, s);
            s.map.wanted = true;
            s.hello_sent = false; // ask again: the server resends what is round us
            s.view_sent = None;
        }
        // The dimension type: a ceiling (the Nether's kind) makes auto cave mode stay on.
        if s.dim_info.is_none() {
            s.dim_info = player.level(&*host).and_then(|l| l.dimension_type(&*host)).map(|t| {
                log::info!(
                    "chunkmap: dimension {} ({}): ceiling {}, skylight {}, y {} + {}",
                    s.dim,
                    t.id,
                    t.has_ceiling,
                    t.has_skylight,
                    t.min_y,
                    t.height
                );
                (t.has_ceiling, t.has_skylight, t.min_y, t.height)
            });
        }
        // Underground: little sky light at the head, as cave maps turn on under a roof.
        if s.tick % 10 == 0 && s.have_player {
            let head = [s.pos[0].floor() as i32, (s.pos[1] + 1.6).floor() as i32, s.pos[2].floor() as i32];
            let sky = s.dim_info.is_some_and(|d| d.1);
            let under = if sky {
                player.level(&*host).and_then(|l| l.brightness(&*host, LightLayer::Sky, head)).map(|l| l < 8)
            } else {
                Some(false)
            };
            if let Some(u) = under {
                if u != s.underground {
                    s.under_votes += 1;
                    if s.under_votes >= 2 {
                        s.underground = u;
                        s.under_votes = 0;
                    }
                } else {
                    s.under_votes = 0;
                }
            }
        }
    }
    if !s.have_player || s.world_key.is_none() {
        return;
    }

    // Hello, and queued claim requests.
    if !s.hello_sent {
        if let Some(token) = net::HELLO.get() {
            match token.send(host, &Hello { version: 1 }) {
                Ok(_) => s.hello_sent = true,
                Err(e) => {
                    if s.tick % 200 == 0 {
                        log::warn!("chunkmap: hello not sent: {e:?}");
                    }
                }
            }
        }
    }
    if let Some(token) = net::CLAIM.get() {
        for req in std::mem::take(&mut s.pending) {
            if let Err(e) = token.send(host, &req) {
                log::warn!("chunkmap: claim request not sent: {e:?}");
            }
        }
    }

    // Keys.
    let ctrl = host.modifiers().bits & 2 != 0;
    s.map_open = host.mod_screen() == Some(MOD_ID);
    while host.consume_click(MOD_ID, KEY_TOGGLE) {
        let on = !s.minimap_on.unwrap_or(true);
        s.minimap_on = Some(on);
    }
    while host.consume_click(MOD_ID, KEY_MAP) {
        if !ctrl && !s.map_open && host.mod_screen_open(MOD_ID) {
            s.map_open = true;
            open_map_state(s);
        }
    }
    while host.consume_click(MOD_ID, KEY_WAYPOINT) {
        if !s.map_open && host.mod_screen_open(MOD_ID) {
            s.map_open = true;
            open_map_state(s);
            let pos = [s.pos[0].floor() as i32, s.pos[1].floor() as i32, s.pos[2].floor() as i32];
            s.map.dialog = Some(Dialog::new(s.waypoints.len() % WAYPOINT_COLORS.len(), pos));
        }
    }
    while host.consume_click(MOD_ID, KEY_CAVE) {
        cycle_cave(s);
    }
    while host.consume_click(MOD_ID, KEY_CAVE_UP) {
        move_cave(s, &cfg, CAVE_STEP);
    }
    while host.consume_click(MOD_ID, KEY_CAVE_DOWN) {
        move_cave(s, &cfg, -CAVE_STEP);
    }
    while host.consume_click(MOD_ID, KEY_CAVE_RESET) {
        s.cave_manual = None;
    }
    while host.consume_click(MOD_ID, KEY_ZOOM_IN) {
        let z = s.mini_zoom.unwrap_or(2);
        s.mini_zoom = Some(z.saturating_sub(1));
    }
    while host.consume_click(MOD_ID, KEY_ZOOM_OUT) {
        let z = s.mini_zoom.unwrap_or(2);
        s.mini_zoom = Some((z + 1).min(MINI_ZOOM.len() - 1));
    }
    if s.map.close {
        s.map.close = false;
        host.mod_screen_close(MOD_ID);
        close_map_state(s);
    }

    // The map layer: switch the tiles over when it changes, and tell the server.
    let want = wanted_view(s, &cfg);
    if want != s.view {
        queue_dirty(s, usize::MAX);
        log::info!("chunkmap: map layer {:?} -> {:?}", s.view, want);
        s.view = want;
        s.layer_v += 1;
        load_regions(&*host, s);
        s.map.wanted = true;
    }
    if s.hello_sent && s.view_sent.as_ref() != Some(&s.view) {
        if let Some(token) = net::VIEW.get() {
            if token.send(host, &s.view).is_ok() {
                s.view_sent = Some(s.view.clone());
            }
        }
    }
    if let Some(token) = net::TELEPORT.get() {
        for req in std::mem::take(&mut s.tp_pending) {
            if let Err(e) = token.send(host, &req) {
                log::warn!("chunkmap: teleport request not sent: {e:?}");
            }
        }
    }
    if let Some(token) = net::EXPLORE.get() {
        for req in std::mem::take(&mut s.explore_pending) {
            if let Err(e) = token.send(host, &req) {
                log::warn!("chunkmap: explore request not sent: {e:?}");
            }
        }
    }

    // Info lines (twice a second).
    if s.tick % 10 == 0 {
        let p = s.pos;
        s.coords = format!("{} {} {}", p[0].floor() as i64, p[1].floor() as i64, p[2].floor() as i64);
        s.biome = host
            .local_player()
            .and_then(|pl| pl.level(&*host))
            .and_then(|level| level.client_biome(&*host, [p[0].floor() as i32, p[1].floor() as i32, p[2].floor() as i32]))
            .map(|id| {
                let key = format!("biome.{}", id.replace(':', "."));
                host.text_string(&Text::translate(&key, vec![])).unwrap_or(id)
            })
            .unwrap_or_default();
    }

    // Entities for the minimap (5 times a second).
    if s.tick % 4 == 0 && (cfg.show_hostile || cfg.show_passive || cfg.show_players) {
        s.dots.clear();
        let r = MINI_ZOOM[s.mini_zoom.unwrap_or(2)] * 0.75;
        let me = host.local_player().map(|p| p.entity());
        let p = s.pos;
        let (min, max) = ([p[0] - r, p[1] - 48.0, p[2] - r], [p[0] + r, p[1] + 48.0, p[2] + r]);
        let own = host.local_player().and_then(|pl| pl.level(&*host));
        let mut found = own.and_then(|level| level.entities_in(&*host, min, max));
        if found.as_ref().is_none_or(|l| l.len() <= 1) {
            if let Some(level) = host.level(&s.dim) {
                if let Some(l) = level.entities_in(&*host, min, max) {
                    found = Some(l);
                }
            }
        }

        {
            if let Some(list) = found {
                for e in list.into_iter().take(256) {
                    if Some(e) == me {
                        continue;
                    }
                    let Some(ep) = e.position(&*host) else { continue };
                    let id = e.kind(&*host).map(|k| k.id(&*host)).unwrap_or_default();
                    let dot = if id == "minecraft:player" {
                        Dot::Player
                    } else {
                        // The mob category is a server-side read; on the client, tell living
                        // mobs by their health and hostiles by type.
                        match e.classification(&*host) {
                            Some(MobCategory::Monster) => Dot::Hostile,
                            Some(MobCategory::Misc) => continue,
                            Some(_) => Dot::Passive,
                            None => {
                                if !is_mob(&id) {
                                    continue;
                                }
                                if is_hostile(&id) { Dot::Hostile } else { Dot::Passive }
                            }
                        }
                    };
                    let shown = match dot {
                        Dot::Player => cfg.show_players,
                        Dot::Hostile => cfg.show_hostile,
                        Dot::Passive => cfg.show_passive,
                    };
                    if shown {
                        s.dots.push((ep[0], ep[2], dot));
                    }
                }
            }
        }
    }

    // Colour what the server sent.
    let tc = host.millis();
    color_incoming(&*host, s);

    // The shared image: the map's while the map is open, else the minimap's.
    let t0 = host.millis();
    if s.map_open {
        // New tiles arrived: draw again, at most twice a second.
        if s.map.tiles_v != s.tiles_version && s.tick % 10 == 0 {
            s.map.wanted = true;
        }
        if (s.map.wanted || s.map.rendered.is_none()) && s.tick % 2 == 0 {
            render_map(host, s);
        }
    } else if s.minimap_on.unwrap_or(true) {
        render_minimap(host, s, &cfg);
    }
    let t1 = host.millis();

    // Save now and then. Behind another screen than the map, or paused, nobody sees a hitch.
    let quiet = host.is_paused() || (!s.map_open && host.current_screen().is_some());
    if !s.load_queue.is_empty() {
        load_some(&*host, s);
    } else {
        save_some(&*host, s, quiet);
    }
    if s.structures_dirty && s.tick % 100 == 0 {
        save_structures(&*host, s);
    }
    let t2 = host.millis();
    if !quiet {
        s.slowest = s.slowest.max(t2 - tc);
    }
    if t2 - tc > 10 && !quiet {
        log::warn!(
            "chunkmap: slow client tick: colours {} ms, image {} ms, files {} ms ({} chunks, {} files queued)",
            t0 - tc,
            t1 - t0,
            t2 - t1,
            s.tiles.len(),
            s.load_queue.len()
        );
    }
    if s.tick % 200 == 0 {
        let (computed, missing) =
            COLORS.lock().unwrap().as_ref().map_or((0, 0), |c| (c.computed, c.missing));
        log::info!(
            "chunkmap: slowest client tick of the last 10 s: {} ms ({} chunks, {} regions to save); colouring {} ms in all, slowest {} ms, {} block colours ({} missing), {} batches waiting",
            s.slowest,
            s.tiles.len(),
            s.dirty_regions.len() + s.pending_order.len(),
            s.color_ms,
            s.color_slowest,
            computed,
            missing,
            s.incoming.len()
        );
        s.slowest = 0;
        s.color_ms = 0;
        s.color_slowest = 0;
    }
    if s.waypoints_dirty {
        save_waypoints(&*host, s);
    }
}

/// Whether a type is a mob (not an item, projectile, vehicle, display or decoration).
fn is_mob(id: &str) -> bool {
    const NOT_MOBS: &[&str] = &[
        "item", "experience_orb", "arrow", "spectral_arrow", "trident", "snowball", "egg", "ender_pearl",
        "eye_of_ender", "fireball", "small_fireball", "dragon_fireball", "wither_skull", "shulker_bullet",
        "llama_spit", "splash_potion", "lingering_potion", "potion", "experience_bottle", "firework_rocket",
        "fishing_bobber", "falling_block", "tnt", "armor_stand", "item_frame", "glow_item_frame", "painting",
        "leash_knot", "marker", "interaction", "block_display", "item_display", "text_display",
        "area_effect_cloud", "evoker_fangs", "lightning_bolt", "end_crystal", "wind_charge",
        "breeze_wind_charge", "ominous_item_spawner", "cushion",
    ];
    let name = id.split_once(':').map_or(id, |(_, n)| n);
    !(NOT_MOBS.contains(&name) || name.ends_with("minecart") || name.ends_with("boat") || name.ends_with("raft"))
}

/// Vanilla's monsters (`MobCategory.MONSTER`) and the other mobs that attack on sight.
fn is_hostile(id: &str) -> bool {
    const HOSTILE: &[&str] = &[
        "zombie", "zombie_villager", "husk", "drowned", "skeleton", "stray", "bogged", "wither_skeleton",
        "creeper", "spider", "cave_spider", "witch", "slime", "magma_cube", "blaze", "ghast", "phantom",
        "pillager", "vindicator", "evoker", "illusioner", "ravager", "vex", "guardian", "elder_guardian",
        "shulker", "silverfish", "endermite", "enderman", "piglin_brute", "hoglin", "zoglin", "warden",
        "breeze", "creaking", "wither", "ender_dragon", "giant", "zombified_piglin", "piglin",
    ];
    id.strip_prefix("minecraft:").is_some_and(|n| HOSTILE.contains(&n))
}

/// The follow-the-player cave start: the player's feet plus the offset, rounded up to the top of
/// an 8-block step (so a layer's tiles are kept while the player moves a little).
fn follow_start(y: f64, offset: i32, current: Option<i32>) -> i32 {
    let raw = y.floor() as i32 + offset;
    if let Some(c) = current {
        if raw >= c - 9 && raw <= c + 1 {
            return c;
        }
    }
    raw.div_euclid(8) * 8 + 7
}

/// Whether a cave layer is shown now, and which.
fn cave_active(s: &State) -> bool {
    match s.cave_mode.unwrap_or(1) {
        0 => false,
        2 => true,
        _ => s.dim_info.is_some_and(|d| d.0) || s.underground,
    }
}

fn wanted_view(s: &State, cfg: &Config) -> ViewMode {
    if !cave_active(s) {
        return ViewMode::default();
    }
    let current = (s.view.cave != 0 && s.cave_manual.is_none()).then_some(s.view.start);
    let mut start = s.cave_manual.unwrap_or_else(|| follow_start(s.pos[1], cfg.cave_offset, current));
    if let Some((_, _, min_y, height)) = s.dim_info {
        start = start.clamp(min_y, min_y + height - 1);
    }
    ViewMode { cave: 1, start, depth: cfg.cave_depth }
}

fn cycle_cave(s: &mut State) {
    let m = (s.cave_mode.unwrap_or(1) + 1) % 3;
    s.cave_mode = Some(m);
    let key = ["chunkmap.notice.cave_off", "chunkmap.notice.cave_auto", "chunkmap.notice.cave_on"][m as usize];
    s.notice = Some((key.to_owned(), s.tick + 60));
}

/// Raises or lowers the cave start (from where it is now), turning cave mode on if it was off.
fn move_cave(s: &mut State, cfg: &Config, by: i32) {
    let now = if s.view.cave != 0 { s.view.start } else { follow_start(s.pos[1], cfg.cave_offset, None) };
    s.cave_manual = Some(now + by);
    if !cave_active(s) {
        s.cave_mode = Some(2);
    }
}

fn open_map_state(s: &mut State) {
    s.map.cx = s.pos[0];
    s.map.cz = s.pos[2];
    s.map.wanted = true;
    s.map.rendered = None;
    s.map.drag = None;
    s.map.dialog = None;
    s.map.close = false;
}

// ---- minimap ----

fn mini_key(s: &State, cfg: &Config) -> MiniKey {
    let zoom = s.mini_zoom.unwrap_or(2);
    let bpp = MINI_ZOOM[zoom] / MINI_RES as f64;
    let step = (bpp * 0.5).max(0.125);
    MiniKey {
        x: (s.pos[0] / step).floor() as i64,
        z: (s.pos[2] / step).floor() as i64,
        yaw: if cfg.rotate { (s.yaw * 2.0).round() as i32 } else { 0 },
        zoom,
        round: cfg.round,
        rotate: cfg.rotate,
        claims: cfg.minimap_claims,
        tiles: s.tiles_version,
        claims_v: s.claims_v,
        layer: s.layer_v,
    }
}

fn render_minimap(host: &mut dyn ClientHost, s: &mut State, cfg: &Config) {
    let key = mini_key(s, cfg);
    if s.image_owner == 1 && s.mini_ready && key == s.mini_key {
        return;
    }
    let res = MINI_RES as usize;
    let d = MINI_ZOOM[key.zoom];
    let bpp = d / res as f64;
    let (px, pz) = (s.pos[0], s.pos[2]);
    let yaw = (s.yaw as f64).to_radians();
    let (fx, fz) = (-yaw.sin(), yaw.cos()); // forward
    let (rx, rz) = (-yaw.cos(), -yaw.sin()); // right
    let half = res as f64 / 2.0;
    let r2 = half * half;
    let mut img = vec![0u8; res * res * 4];
    let mut sampler = Sampler::new(&s.tiles);
    let mut last_ck = (i32::MIN, i32::MIN);
    let mut last_claim = 0u8;
    for y in 0..res {
        let sy = y as f64 + 0.5 - half;
        for x in 0..res {
            let sx = x as f64 + 0.5 - half;
            if cfg.round && sx * sx + sy * sy > r2 {
                continue;
            }
            let (ox, oz) = if cfg.rotate {
                ((rx * sx - fx * sy) * bpp, (rz * sx - fz * sy) * bpp)
            } else {
                (sx * bpp, sy * bpp)
            };
            let wx = (px + ox).floor() as i32;
            let wz = (pz + oz).floor() as i32;
            let mut c = sampler.at(wx, wz);
            if c == 0 {
                c = UNKNOWN;
            } else if cfg.minimap_claims && !s.claimed.is_empty() {
                let ck = (wx >> 4, wz >> 4);
                if ck != last_ck {
                    last_ck = ck;
                    last_claim = if s.claimed.contains(&ck) { 1 + u8::from(s.forced.contains(&ck)) } else { 0 };
                }
                if last_claim > 0 {
                    let forced = last_claim == 2;
                    let tint = if forced { FORCE_TINT } else { CLAIM_TINT };
                    let stripe = forced && ((x + y) / 6) % 2 == 0;
                    c = 0xFF00_0000 | colors::mix(c & 0xFF_FFFF, tint, if stripe { 0.5 } else { 0.3 });
                }
            }
            let o = (y * res + x) * 4;
            img[o] = (c >> 16) as u8;
            img[o + 1] = (c >> 8) as u8;
            img[o + 2] = c as u8;
            img[o + 3] = 0xFF;
        }
    }
    drop(sampler);
    if host.mod_image(MINI_RES, MINI_RES, &img) {
        s.image_owner = 1;
        s.mini_ready = true;
        s.mini_key = key;
    }
}

fn minimap_rect(size: f32, screen: [f32; 2], position: u8) -> [f32; 4] {
    let m = 5.0;
    let x = if position == 1 || position == 3 { m } else { screen[0] - size - m };
    let y = if position >= 2 { screen[1] - size - m - 24.0 } else { m };
    [x, y, size, size]
}

/// A filled triangle as a quad with a repeated corner.
fn tri(draw: &mut dyn DrawContext, a: [f32; 2], b: [f32; 2], c: [f32; 2], argb: u32) {
    draw.quad([a, b, c, c], argb);
}

fn diamond(draw: &mut dyn DrawContext, c: [f32; 2], r: f32, argb: u32) {
    draw.quad([[c[0], c[1] - r], [c[0] + r, c[1]], [c[0], c[1] + r], [c[0] - r, c[1]]], argb);
}

/// The player arrow at `c` pointing along screen direction `dir` (unit).
fn arrow(draw: &mut dyn DrawContext, c: [f32; 2], dir: [f32; 2], size: f32) {
    let (fx, fy) = (dir[0], dir[1]);
    let (rx, ry) = (-fy, fx);
    let tip = [c[0] + fx * size, c[1] + fy * size];
    let back_l = [c[0] - fx * size * 0.7 - rx * size * 0.7, c[1] - fy * size * 0.7 - ry * size * 0.7];
    let back_r = [c[0] - fx * size * 0.7 + rx * size * 0.7, c[1] - fy * size * 0.7 + ry * size * 0.7];
    let notch = [c[0] - fx * size * 0.25, c[1] - fy * size * 0.25];
    // Outline, then the white arrow.
    let o = 1.0;
    let tip_o = [tip[0] + fx * o * 1.5, tip[1] + fy * o * 1.5];
    let bl_o = [back_l[0] - fx * o - rx * o, back_l[1] - fy * o - ry * o];
    let br_o = [back_r[0] - fx * o + rx * o, back_r[1] - fy * o + ry * o];
    let notch_o = [notch[0] - fx * o, notch[1] - fy * o];
    tri(draw, tip_o, bl_o, notch_o, 0xFF00_0000);
    tri(draw, tip_o, notch_o, br_o, 0xFF00_0000);
    tri(draw, tip, back_l, notch, 0xFFFF_FFFF);
    tri(draw, tip, notch, back_r, 0xFFDD_DDDD);
}

fn ring(draw: &mut dyn DrawContext, c: [f32; 2], r: f32, w: f32, argb: u32) {
    let outer = r + w;
    let mut y = -outer;
    while y < outer {
        let yc = y + 0.5;
        let ox = (outer * outer - yc * yc).max(0.0).sqrt();
        let ix = if yc.abs() < r { (r * r - yc * yc).sqrt() } else { 0.0 };
        if ix > 0.0 {
            draw.fill([c[0] - ox, c[1] + y, ox - ix, 1.0], argb);
            draw.fill([c[0] + ix, c[1] + y, ox - ix, 1.0], argb);
        } else {
            draw.fill([c[0] - ox, c[1] + y, ox * 2.0, 1.0], argb);
        }
        y += 1.0;
    }
}

pub fn draw_hud(host: &dyn ClientHost, event: &mut GuiRenderPostEvent<'_>) {
    if event.gui_hidden {
        return;
    }
    let cfg = config::get();
    let mut g = STATE.lock().unwrap();
    let Some(s) = g.as_mut() else { return };
    if !s.have_player || s.map_open {
        return;
    }
    // A screen over the world (inventory, containers, menus) owns the screen space, and
    // recipe viewers lay their panels out there: stay hidden. Chat keeps the map.
    if host.observed_screen_id().is_some_and(|id| id.id != "chat") {
        return;
    }
    let draw = &mut *event.batch;
    let screen = draw.size();
    if cfg.labels {
        draw_waypoint_labels(host, s, draw, &cfg, screen);
    }
    if !s.minimap_on.unwrap_or(true) || !s.mini_ready || s.image_owner != 1 {
        return;
    }
    let [mx, my, size, _] = minimap_rect(cfg.size, screen, cfg.position);
    let c = [mx + size / 2.0, my + size / 2.0];
    let half = size / 2.0;
    let round = s.mini_key.round;
    let rotate = s.mini_key.rotate;
    // Frame.
    if round {
        ring(draw, c, half, 2.0, 0xFF1A_1A1A);
        ring(draw, c, half + 2.0, 1.0, 0xFF5A_5A5A);
    } else {
        draw.fill([mx - 3.0, my - 3.0, size + 6.0, size + 6.0], 0xFF5A_5A5A);
        draw.fill([mx - 2.0, my - 2.0, size + 4.0, size + 4.0], 0xFF1A_1A1A);
    }
    draw.sprite(IMAGE_SPRITE, [0.0, 0.0, MINI_RES as f32, MINI_RES as f32], [mx, my, size, size], None);

    let d = MINI_ZOOM[s.mini_key.zoom];
    let scale = size as f64 / d; // GUI px per block
    let yaw = (s.yaw as f64).to_radians();
    let (fx, fz) = (-yaw.sin(), yaw.cos());
    let (rx, rz) = (-yaw.cos(), -yaw.sin());
    // World offset → minimap offset (GUI px).
    let to_screen = |dx: f64, dz: f64| -> [f32; 2] {
        if rotate {
            let sx = dx * rx + dz * rz;
            let sy = -(dx * fx + dz * fz);
            [(sx * scale) as f32, (sy * scale) as f32]
        } else {
            [(dx * scale) as f32, (dz * scale) as f32]
        }
    };
    let inside = |o: [f32; 2], margin: f32| -> bool {
        if round {
            o[0] * o[0] + o[1] * o[1] <= (half - margin) * (half - margin)
        } else {
            o[0].abs() <= half - margin && o[1].abs() <= half - margin
        }
    };
    let clamp_edge = |o: [f32; 2], margin: f32| -> [f32; 2] {
        if round {
            let l = (o[0] * o[0] + o[1] * o[1]).sqrt();
            let m = half - margin;
            if l > m { [o[0] / l * m, o[1] / l * m] } else { o }
        } else {
            let m = half - margin;
            [o[0].clamp(-m, m), o[1].clamp(-m, m)]
        }
    };
    // Entities.
    for &(ex, ez, dot) in &s.dots {
        let o = to_screen(ex - s.pos[0], ez - s.pos[2]);
        if !inside(o, 2.0) {
            continue;
        }
        let (col, r) = match dot {
            Dot::Hostile => (0xFFFF_3030, 1.0),
            Dot::Passive => (0xFFE8_E8E8, 1.0),
            Dot::Player => (0xFF40_A0FF, 1.5),
        };
        draw.fill([c[0] + o[0] - r - 0.5, c[1] + o[1] - r - 0.5, r * 2.0 + 1.0, r * 2.0 + 1.0], 0xFF00_0000);
        draw.fill([c[0] + o[0] - r, c[1] + o[1] - r, r * 2.0, r * 2.0], col);
    }
    // Waypoints (at the edge when farther).
    for w in s.waypoints.iter().filter(|w| !w.hidden && w.dim == s.dim) {
        let o = to_screen(w.pos[0] as f64 + 0.5 - s.pos[0], w.pos[2] as f64 + 0.5 - s.pos[2]);
        let o = clamp_edge(o, 3.0);
        diamond(draw, [c[0] + o[0], c[1] + o[1]], 3.5, 0xFF00_0000);
        diamond(draw, [c[0] + o[0], c[1] + o[1]], 2.5, 0xFF00_0000 | w.color);
    }
    // The player.
    let dir = if rotate { [0.0, -1.0] } else { [fx as f32, fz as f32] };
    arrow(draw, c, dir, (size / 22.0).clamp(3.5, 6.0));
    // Compass letters.
    if cfg.compass {
        let letters = [("N", 0.0f64, -1.0f64), ("E", 1.0, 0.0), ("S", 0.0, 1.0), ("W", -1.0, 0.0)];
        for (l, dx, dz) in letters {
            let o = to_screen(dx, dz);
            let len = (o[0] * o[0] + o[1] * o[1]).sqrt().max(0.001);
            let m = half - 1.0;
            let p = if round {
                [o[0] / len * m, o[1] / len * m]
            } else {
                let k = m / (o[0].abs().max(o[1].abs()) / len * 1.0).max(0.001) / len;
                [o[0] * k, o[1] * k]
            };
            let tw = draw.text_width(l);
            let at = [c[0] + p[0] - tw / 2.0, c[1] + p[1] - 4.0];
            let col = if l == "N" { 0xFFFF_5555 } else { 0xFFFF_FFFF };
            draw.text(l, at, col, true);
        }
    }
    // Lines under it.
    let mut lines: Vec<String> = Vec::new();
    if cfg.show_coords {
        lines.push(s.coords.clone());
    }
    if cfg.show_biome && !s.biome.is_empty() {
        lines.push(s.biome.clone());
    }
    if let Some(l) = cave_line(host, s) {
        lines.push(l);
    }
    let mut y = my + size + 4.0;
    for line in &lines {
        let tw = draw.text_width(line);
        let x = c[0] - tw / 2.0;
        draw.fill([x - 2.0, y - 1.0, tw + 4.0, 10.0], 0x8000_0000);
        draw.text(line, [x, y], 0xFFFF_FFFF, true);
        y += 10.0;
    }
    if let Some((key, until)) = s.notice.clone() {
        if s.tick < until {
            let t = tr(host, s, notice_key(&key));
            let tw = draw.text_width(&t);
            draw.text(&t, [screen[0] / 2.0 - tw / 2.0, screen[1] / 2.0 + 20.0], notice_color(&key), true);
        }
    }
}

fn notice_key(key: &str) -> &'static str {
    const KEYS: [&str; 9] = [
        "chunkmap.notice.claim_limit",
        "chunkmap.notice.force_limit",
        "chunkmap.notice.unavailable",
        "chunkmap.notice.not_owner",
        "chunkmap.notice.too_fast",
        "chunkmap.notice.wrong_dimension",
        "chunkmap.notice.cave_off",
        "chunkmap.notice.cave_auto",
        "chunkmap.notice.cave_on",
    ];
    KEYS.into_iter().find(|k| *k == key).unwrap_or(KEYS[0])
}

fn notice_color(key: &str) -> u32 {
    if key.contains("cave") { 0xFFFF_FFFF } else { 0xFFFF_6060 }
}

/// The cave layer's line: "Cave Y 71" (and "(set)" when chosen by hand), or none on the surface.
fn cave_line(host: &dyn ClientHost, s: &mut State) -> Option<String> {
    if s.view.cave == 0 {
        return None;
    }
    let key = if s.cave_manual.is_some() { "chunkmap.cave.line_manual" } else { "chunkmap.cave.line" };
    Some(fmt(&tr(host, s, key), &[&s.view.start.to_string()]))
}

fn draw_waypoint_labels(host: &dyn ClientHost, s: &mut State, draw: &mut dyn DrawContext, cfg: &Config, screen: [f32; 2]) {
    let wps: Vec<Waypoint> = s.waypoints.iter().filter(|w| !w.hidden && w.dim == s.dim).cloned().collect();
    for w in wps {
        let dx = w.pos[0] as f64 + 0.5 - s.pos[0];
        let dy = w.pos[1] as f64 - s.pos[1];
        let dz = w.pos[2] as f64 + 0.5 - s.pos[2];
        let dist = (dx * dx + dy * dy + dz * dz).sqrt();
        if cfg.waypoint_max_distance > 0.0 && dist > cfg.waypoint_max_distance {
            continue;
        }
        // Far waypoints are pulled in along the view ray so they project (the far plane).
        let k = if dist > 128.0 { 128.0 / dist } else { 1.0 };
        let at = [s.pos[0] + dx * k, s.pos[1] + 1.6 + (dy + 1.2) * k, s.pos[2] + dz * k];
        let Some(p) = host.project(at) else { continue };
        let x = (p[0] + 1.0) / 2.0 * screen[0];
        let y = (1.0 - p[1]) / 2.0 * screen[1];
        if !(0.0..=screen[0]).contains(&x) || !(0.0..=screen[1]).contains(&y) {
            continue;
        }
        diamond(draw, [x, y], 5.0, 0xFF00_0000);
        diamond(draw, [x, y], 4.0, 0xFF00_0000 | w.color);
        let name = waypoint_name(host, s, &w);
        let label = format!("{name} ({}m)", dist.round() as i64);
        let tw = draw.text_width(&label);
        draw.fill([x - tw / 2.0 - 2.0, y - 17.0, tw + 4.0, 10.0], 0x6000_0000);
        draw.text(&label, [x - tw / 2.0, y - 16.0], 0xFF00_0000 | w.color, true);
    }
}

pub fn draw_beams(host: &dyn ClientHost, event: &mut SubmitCustomGeometryEvent<'_>) {
    let cfg = config::get();
    if !cfg.beams {
        return;
    }
    let _ = host;
    let g = STATE.lock().unwrap();
    let Some(s) = g.as_ref() else { return };
    let mut quads = Vec::new();
    for w in s.waypoints.iter().filter(|w| !w.hidden && w.beam && w.dim == s.dim) {
        let (x, z) = (w.pos[0] as f64 + 0.5, w.pos[2] as f64 + 0.5);
        let d = ((x - s.pos[0]).powi(2) + (z - s.pos[2]).powi(2)).sqrt();
        if cfg.waypoint_max_distance > 0.0 && d > cfg.waypoint_max_distance.min(512.0) {
            continue;
        }
        let (y0, y1) = (w.pos[1] as f64, w.pos[1] as f64 + 256.0);
        let r = 0.18;
        let col = 0x7000_0000 | w.color;
        for (ax, az, bx, bz) in [(-r, -r, r, r), (-r, r, r, -r)] {
            quads.push(WorldQuad::new(
                [[x + ax, y0, z + az], [x + bx, y0, z + bz], [x + bx, y1, z + bz], [x + ax, y1, z + az]],
                col,
                WorldDepth::Tested,
            ));
            quads.push(WorldQuad::new(
                [[x + ax, y1, z + az], [x + bx, y1, z + bz], [x + bx, y0, z + bz], [x + ax, y0, z + az]],
                col,
                WorldDepth::Tested,
            ));
        }
        if quads.len() > 512 {
            break;
        }
    }
    if !quads.is_empty() {
        let _ = event.draw.quads(&quads);
    }
}

// ---- the full-screen map ----

fn render_map(host: &mut dyn ClientHost, s: &mut State) {
    let m = &s.map;
    let [w, h] = m.view;
    if w < 8.0 || h < 8.0 {
        return;
    }
    // One image pixel a GUI pixel: a block covers whole GUI pixels from zoom 1 on, and zoomed
    // out a finer image would only resample the same blocks (and cost 4x the time).
    let r = (1.0f32).min(IMAGE_MAX as f32 / w).min(IMAGE_MAX as f32 / h);
    let iw = ((w * r).floor() as u32).clamp(1, IMAGE_MAX);
    let ih = ((h * r).floor() as u32).clamp(1, IMAGE_MAX);
    let scale = m.scale();
    let bpp = (w as f64 / iw as f64) / scale as f64; // blocks per image pixel
    let x0 = m.cx - (w as f64 / 2.0) / scale as f64;
    let z0 = m.cz - (h as f64 / 2.0) / scale as f64;
    let mut img = vec![0u8; (iw * ih * 4) as usize];
    let mut sampler = Sampler::new(&s.tiles);
    let stripe_w = ((4.0 * r) as u32).max(2);
    let mut last_ck = (i32::MIN, i32::MIN);
    let mut last_claim = 0u8;
    for py in 0..ih {
        let wz = (z0 + (py as f64 + 0.5) * bpp).floor() as i32;
        for px in 0..iw {
            let wx = (x0 + (px as f64 + 0.5) * bpp).floor() as i32;
            let c = sampler.at(wx, wz);
            if c == 0 {
                continue;
            }
            let ck = (wx >> 4, wz >> 4);
            let mut c = c & 0xFF_FFFF;
            // Claim lookups once per chunk run, not per pixel.
            if ck != last_ck {
                last_ck = ck;
                last_claim = if s.claimed.contains(&ck) { 1 + u8::from(s.forced.contains(&ck)) } else { 0 };
            }
            if last_claim > 0 {
                let forced = last_claim == 2;
                let tint = if forced { FORCE_TINT } else { CLAIM_TINT };
                let stripe = forced && ((px + py) / stripe_w) % 2 == 0;
                c = colors::mix(c, tint, if stripe { 0.55 } else { 0.32 });
            }
            let o = ((py * iw + px) * 4) as usize;
            img[o] = (c >> 16) as u8;
            img[o + 1] = (c >> 8) as u8;
            img[o + 2] = c as u8;
            img[o + 3] = 0xFF;
        }
    }
    drop(sampler);
    if host.mod_image(iw, ih, &img) {
        s.image_owner = 2;
        s.mini_ready = false;
        s.map.rendered = Some(MapRender { cx: m.cx, cz: m.cz, scale, w, h, iw, ih });
        s.map.wanted = false;
        s.map.tiles_v = s.tiles_version;
    }
}

struct Button {
    rect: [f32; 4],
    label: &'static str,
    active: bool,
}

const B_CAVE: u8 = 5;
const B_CAVE_DOWN: u8 = 6;
const B_CAVE_Y: u8 = 7;
const B_CAVE_UP: u8 = 8;
const B_EXPLORE: u8 = 9;

fn exploring(s: &State) -> bool {
    s.explore.as_ref().is_some_and(|e| e.state == net::EXPLORE_RUNNING)
}

fn buttons(s: &State) -> Vec<(u8, Button)> {
    let mut y = 6.0;
    let mut out = Vec::new();
    let cave_label = match s.cave_mode.unwrap_or(1) {
        0 => "chunkmap.map.cave_off",
        2 => "chunkmap.map.cave_on",
        _ => "chunkmap.map.cave_auto",
    };
    for (id, label, active) in [
        (0u8, "chunkmap.map.claim_mode", s.map.claim_mode),
        (1, "chunkmap.map.waypoints", s.map.list),
        (2, "chunkmap.map.grid", s.map.grid),
        (3, "chunkmap.map.center", false),
        (4, "chunkmap.map.add_waypoint", false),
        (B_CAVE, cave_label, s.view.cave != 0),
    ] {
        out.push((id, Button { rect: [6.0, y, 92.0, 16.0], label, active }));
        y += 19.0;
    }
    // [-] [Y 71] [+]: the cave start; the middle one goes back to following the player.
    out.push((B_CAVE_DOWN, Button { rect: [6.0, y, 18.0, 16.0], label: "-", active: false }));
    out.push((B_CAVE_Y, Button { rect: [26.0, y, 52.0, 16.0], label: "", active: s.cave_manual.is_some() }));
    out.push((B_CAVE_UP, Button { rect: [80.0, y, 18.0, 16.0], label: "+", active: false }));
    y += 19.0;
    let explore = if exploring(s) { "chunkmap.map.explore_cancel" } else { "chunkmap.map.explore" };
    out.push((B_EXPLORE, Button { rect: [6.0, y, 92.0, 16.0], label: explore, active: exploring(s) }));
    out
}

/// The explore request for what the map shows: its centre, out to the farther edge.
fn explore_request(s: &State) -> ExploreRequest {
    let (cx, cz) = ((s.map.cx.floor() as i32) >> 4, (s.map.cz.floor() as i32) >> 4);
    let half = (s.map.view[0].max(s.map.view[1]) / 2.0) / s.map.scale() / 16.0;
    let radius = (half.ceil() as i32).clamp(1, config::get().explore_max_radius);
    ExploreRequest { action: net::EXPLORE_START, cx, cz, radius }
}

/// The waypoint drawn under GUI point `p` on the map (of this dimension), if any.
fn waypoint_at(s: &State, p: [f32; 2]) -> Option<usize> {
    let mut best = None;
    let mut best_d = 7.0f32;
    for i in visible_waypoints(s) {
        let w = &s.waypoints[i];
        if w.hidden {
            continue;
        }
        let q = s.map.screen_at(w.pos[0] as f64 + 0.5, w.pos[2] as f64 + 0.5);
        let d = (q[0] - p[0]).abs().max((q[1] - p[1]).abs());
        if d < best_d {
            best_d = d;
            best = Some(i);
        }
    }
    best
}

fn edit_dialog(s: &mut State, i: usize) {
    let w = &s.waypoints[i];
    let color = WAYPOINT_COLORS.iter().position(|c| *c == w.color).unwrap_or(0);
    let name = if w.death && w.name.is_empty() { String::new() } else { w.name.clone() };
    s.map.dialog = Some(Dialog { name, color, pos: w.pos, edit: Some(i), hidden: w.hidden, beam: w.beam });
}

fn hit(r: [f32; 4], p: [f32; 2]) -> bool {
    p[0] >= r[0] && p[0] < r[0] + r[2] && p[1] >= r[1] && p[1] < r[1] + r[3]
}

fn panel(draw: &mut dyn DrawContext, r: [f32; 4], bg: u32) {
    draw.fill([r[0] - 1.0, r[1] - 1.0, r[2] + 2.0, r[3] + 2.0], 0xFF00_0000);
    draw.fill(r, bg);
    draw.fill([r[0], r[1], r[2], 1.0], 0x40FF_FFFF);
}

fn list_rect(view: [f32; 2]) -> [f32; 4] {
    let w = 170.0f32.min(view[0] * 0.4);
    [view[0] - w - 6.0, 22.0, w, view[1] - 60.0]
}

fn dialog_rect(view: [f32; 2]) -> [f32; 4] {
    let (w, h) = (220.0, 134.0);
    [(view[0] - w) / 2.0, (view[1] - h) / 2.0, w, h]
}

/// The dialog's two check boxes: shown, beam.
fn dialog_toggles(r: [f32; 4]) -> ([f32; 4], [f32; 4]) {
    ([r[0] + 6.0, r[1] + 72.0, 100.0, 12.0], [r[0] + 112.0, r[1] + 72.0, 100.0, 12.0])
}

/// The list's rows: this dimension's waypoints, then the other dimensions'.
fn list_waypoints(s: &State) -> Vec<usize> {
    let mut rows = visible_waypoints(s);
    rows.extend((0..s.waypoints.len()).filter(|&i| s.waypoints[i].dim != s.dim));
    rows
}

/// A short name of a dimension for the list: its path ("the_nether").
fn short_dim(dim: &str) -> &str {
    dim.rsplit(':').next().unwrap_or(dim)
}

fn visible_waypoints(s: &State) -> Vec<usize> {
    (0..s.waypoints.len()).filter(|&i| s.waypoints[i].dim == s.dim).collect()
}

pub fn draw_map(host: &dyn ClientHost, event: &mut ScreenRenderPostEvent<'_>) {
    if host.mod_screen() != Some(MOD_ID) {
        return;
    }
    let mut g = STATE.lock().unwrap();
    let Some(s) = g.as_mut() else { return };
    let draw = &mut *event.draw;
    let view = draw.size();
    if s.map.view != view {
        s.map.view = view;
        s.map.wanted = true;
    }
    s.map.mouse = event.screen.mouse;
    let mouse = s.map.mouse;
    draw.fill([0.0, 0.0, view[0], view[1]], MAP_BG);

    // Terrain image, placed for the current pan and zoom.
    if let (Some(r), 2) = (s.map.rendered, s.image_owner) {
        let scale = s.map.scale();
        let k = scale / r.scale;
        let left = s.map.screen_at(r.cx - (r.w as f64 / 2.0) / r.scale as f64, r.cz - (r.h as f64 / 2.0) / r.scale as f64);
        if (s.map.cx - r.cx).abs() > 1e-6 || (s.map.cz - r.cz).abs() > 1e-6 || k != 1.0 {
            s.map.wanted = true;
        }
        let _ = draw.push_clip([0.0, 0.0, view[0], view[1]]);
        draw.sprite(IMAGE_SPRITE, [0.0, 0.0, r.iw as f32, r.ih as f32], [left[0], left[1], r.w * k, r.h * k], None);
        let _ = draw.pop_clip();
    }
    let scale = s.map.scale();
    let (wx0, wz0) = s.map.world_at([0.0, 0.0]);
    let (wx1, wz1) = s.map.world_at(view);
    let (cx0, cz0, cx1, cz1) = (
        (wx0.floor() as i32) >> 4,
        (wz0.floor() as i32) >> 4,
        (wx1.floor() as i32) >> 4,
        (wz1.floor() as i32) >> 4,
    );

    // Chunk grid.
    if s.map.grid && scale * 16.0 >= 6.0 && (cx1 - cx0) < 400 {
        for cx in cx0..=cx1 + 1 {
            let p = s.map.screen_at((cx * 16) as f64, 0.0);
            draw.fill([p[0], 0.0, 1.0, view[1]], 0x30FF_FFFF);
        }
        for cz in cz0..=cz1 + 1 {
            let p = s.map.screen_at(0.0, (cz * 16) as f64);
            draw.fill([0.0, p[1], view[0], 1.0], 0x30FF_FFFF);
        }
    }

    // Claim borders.
    let cs = scale * 16.0;
    for &(x, z) in s.claimed.iter() {
        if x < cx0 - 1 || x > cx1 + 1 || z < cz0 - 1 || z > cz1 + 1 {
            continue;
        }
        let p = s.map.screen_at((x * 16) as f64, (z * 16) as f64);
        let forced = s.forced.contains(&(x, z));
        let col = match (s.foreign.contains(&(x, z)), forced) {
            (false, true) => 0xE0FF_8C3A,
            (false, false) => 0xE04D_A6FF,
            // Another player's: muted.
            (true, true) => 0xE0B0_7A50,
            (true, false) => 0xE0A0_A0A0,
        };
        if !s.claimed.contains(&(x, z - 1)) {
            draw.fill([p[0], p[1], cs, 1.0], col);
        }
        if !s.claimed.contains(&(x, z + 1)) {
            draw.fill([p[0], p[1] + cs - 1.0, cs, 1.0], col);
        }
        if !s.claimed.contains(&(x - 1, z)) {
            draw.fill([p[0], p[1], 1.0, cs], col);
        }
        if !s.claimed.contains(&(x + 1, z)) {
            draw.fill([p[0] + cs - 1.0, p[1], 1.0, cs], col);
        }
    }

    // The selection while claiming.
    if let Some(d) = s.map.drag.filter(|_| s.map.claim_mode) {
        let (ax, az) = (d.start_chunk.0.min(d.cur_chunk.0), d.start_chunk.1.min(d.cur_chunk.1));
        let (bx, bz) = (d.start_chunk.0.max(d.cur_chunk.0), d.start_chunk.1.max(d.cur_chunk.1));
        let p0 = s.map.screen_at((ax * 16) as f64, (az * 16) as f64);
        let p1 = s.map.screen_at(((bx + 1) * 16) as f64, ((bz + 1) * 16) as f64);
        let col = match (d.button, d.shift) {
            (0, false) => 0x4055_FF55,
            (0, true) => 0x50FF_8C3A,
            (_, false) => 0x40FF_4040,
            (_, true) => 0x40FF_FF40,
        };
        draw.fill([p0[0], p0[1], p1[0] - p0[0], p1[1] - p0[1]], col);
        let edge = col | 0xFF00_0000;
        draw.fill([p0[0], p0[1], p1[0] - p0[0], 1.0], edge);
        draw.fill([p0[0], p1[1] - 1.0, p1[0] - p0[0], 1.0], edge);
        draw.fill([p0[0], p0[1], 1.0, p1[1] - p0[1]], edge);
        draw.fill([p1[0] - 1.0, p0[1], 1.0, p1[1] - p0[1]], edge);
    }

    // Structures found by exploring.
    if config::get().show_structures {
        let list = s.structures.get(&s.dim).cloned().unwrap_or_default();
        for (id, x, z) in list {
            let p = s.map.screen_at(x as f64 + 8.0, z as f64 + 8.0);
            if p[0] < -40.0 || p[1] < -20.0 || p[0] > view[0] + 40.0 || p[1] > view[1] + 20.0 {
                continue;
            }
            let col = structure_color(&id);
            draw.fill([p[0] - 4.0, p[1] - 4.0, 8.0, 8.0], 0xFF00_0000);
            draw.fill([p[0] - 3.0, p[1] - 3.0, 6.0, 6.0], col);
            let near = (mouse[0] - p[0]).abs() < 6.0 && (mouse[1] - p[1]).abs() < 6.0;
            if scale >= 0.25 || near {
                let name = structure_name(host, s, &id);
                let tw = draw.text_width(&name);
                draw.fill([p[0] - tw / 2.0 - 1.0, p[1] + 5.0, tw + 2.0, 9.0], 0x9000_0000);
                draw.text(&name, [p[0] - tw / 2.0, p[1] + 6.0], col, false);
            }
        }
    }

    // Waypoints.
    for i in visible_waypoints(s) {
        let w = s.waypoints[i].clone();
        if w.hidden {
            continue;
        }
        let p = s.map.screen_at(w.pos[0] as f64 + 0.5, w.pos[2] as f64 + 0.5);
        if p[0] < -20.0 || p[1] < -20.0 || p[0] > view[0] + 20.0 || p[1] > view[1] + 20.0 {
            continue;
        }
        diamond(draw, p, 5.0, 0xFF00_0000);
        diamond(draw, p, 4.0, 0xFF00_0000 | w.color);
        let name = waypoint_name(host, s, &w);
        let tw = draw.text_width(&name);
        draw.text(&name, [p[0] - tw / 2.0, p[1] + 6.0], 0xFF00_0000 | w.color, true);
    }
    // Other players and the player.
    for &(ex, ez, dot) in &s.dots {
        if dot == Dot::Player {
            let p = s.map.screen_at(ex, ez);
            draw.fill([p[0] - 2.5, p[1] - 2.5, 5.0, 5.0], 0xFF00_0000);
            draw.fill([p[0] - 2.0, p[1] - 2.0, 4.0, 4.0], 0xFF40_A0FF);
        }
    }
    let yaw = (s.yaw as f64).to_radians();
    let pp = s.map.screen_at(s.pos[0], s.pos[2]);
    arrow(draw, pp, [(-yaw.sin()) as f32, yaw.cos() as f32], 6.0);

    // Sidebar.
    let mut hover_any = false;
    for (_, b) in buttons(s) {
        let hover = hit(b.rect, mouse) && s.map.dialog.is_none();
        hover_any |= hover;
        let bg = if b.active { 0xE02E_6A9E } else if hover { 0xE050_5050 } else { 0xD020_2020 };
        panel(draw, b.rect, bg);
        let t = match b.label {
            "-" | "+" => b.label.to_owned(),
            "" => {
                if s.view.cave != 0 {
                    format!("Y {}", s.view.start)
                } else {
                    tr(host, s, "chunkmap.map.cave_y_surface")
                }
            }
            key => tr(host, s, key),
        };
        let tw = draw.text_width(&t);
        draw.text(&t, [b.rect[0] + (b.rect[2] - tw) / 2.0, b.rect[1] + 4.0], 0xFFFF_FFFF, true);
    }

    // Claims counter (top right).
    {
        let t = fmt(
            &tr(host, s, "chunkmap.map.claims"),
            &[
                &s.totals.0.to_string(),
                &s.limits.0.to_string(),
                &s.totals.1.to_string(),
                &s.limits.1.to_string(),
            ],
        );
        let tw = draw.text_width(&t);
        let r = [view[0] - tw - 12.0, 4.0, tw + 8.0, 13.0];
        panel(draw, r, 0xC020_2020);
        draw.text(&t, [r[0] + 4.0, r[1] + 3.0], 0xFFFF_FFFF, true);
        // The dimension and layer shown.
        let mut d = s.dim.clone();
        if let Some(l) = cave_line(host, s) {
            d.push_str("  ");
            d.push_str(&l);
        }
        let dw = draw.text_width(&d);
        if !s.map.list {
            draw.text(&d, [view[0] - dw - 8.0, 20.0], 0xFFCC_CCCC, true);
        }
    }

    // Explore progress.
    if let Some(e) = s.explore.clone() {
        let running = e.state == net::EXPLORE_RUNNING;
        if running || s.tick < s.explore_tick + 120 {
            let key = match e.state {
                net::EXPLORE_RUNNING => "chunkmap.explore.progress",
                net::EXPLORE_DONE => "chunkmap.explore.done",
                net::EXPLORE_REFUSED if e.wait > 0 => "chunkmap.explore.cooldown",
                net::EXPLORE_REFUSED => "chunkmap.explore.busy",
                _ => "chunkmap.explore.cancelled",
            };
            let t = if e.state == net::EXPLORE_REFUSED {
                fmt(&tr(host, s, key), &[&e.wait.to_string()])
            } else {
                fmt(&tr(host, s, key), &[&e.done.to_string(), &e.total.to_string(), &e.structures.to_string()])
            };
            let tw = draw.text_width(&t).max(120.0);
            let r = [view[0] / 2.0 - tw / 2.0 - 6.0, 36.0, tw + 12.0, 22.0];
            panel(draw, r, 0xE018_1818);
            draw.text(&t, [r[0] + 6.0, r[1] + 3.0], 0xFFFF_FFFF, true);
            let bar = [r[0] + 6.0, r[1] + 14.0, r[2] - 12.0, 4.0];
            draw.fill(bar, 0xFF40_4040);
            let f = if e.total > 0 { e.done as f32 / e.total as f32 } else { 0.0 };
            draw.fill([bar[0], bar[1], bar[2] * f.clamp(0.0, 1.0), bar[3]], 0xFF55_CC55);
        }
    }

    // Waypoint list.
    if s.map.list {
        let r = list_rect(view);
        panel(draw, r, 0xE018_1818);
        let title = tr(host, s, "chunkmap.map.waypoints");
        draw.text(&title, [r[0] + 4.0, r[1] + 4.0], 0xFFFF_D24A, true);
        let rows = list_waypoints(s);
        if rows.is_empty() {
            let t = tr(host, s, "chunkmap.map.no_waypoints");
            draw.text(&t, [r[0] + 4.0, r[1] + 18.0], 0xFFAA_AAAA, false);
        }
        let mut y = r[1] + 16.0;
        for &i in rows.iter().skip(s.map.list_scroll) {
            if y + 12.0 > r[1] + r[3] {
                break;
            }
            let w = s.waypoints[i].clone();
            let row = [r[0] + 2.0, y, r[2] - 4.0, 12.0];
            if hit(row, mouse) {
                draw.fill(row, 0x30FF_FFFF);
            }
            draw.fill([row[0] + 2.0, y + 2.0, 8.0, 8.0], 0xFF00_0000 | w.color);
            let name = waypoint_name(host, s, &w);
            let label = if w.dim == s.dim {
                let dist = (((w.pos[0] as f64 - s.pos[0]).powi(2) + (w.pos[2] as f64 - s.pos[2]).powi(2)).sqrt()).round();
                format!("{name}  {}m", dist as i64)
            } else {
                format!("{name}  [{}]", short_dim(&w.dim))
            };
            let col = if w.hidden { 0xFF77_7777 } else { 0xFFFF_FFFF };
            let _ = draw.push_clip([row[0] + 12.0, y, row[2] - 66.0, 12.0]);
            draw.text(&label, [row[0] + 13.0, y + 2.0], col, false);
            let _ = draw.pop_clip();
            // [tp] [edit] [eye] [x]
            let [tp, edit, eye, del] = row_buttons(row);
            if s.tp_allowed {
                draw.fill(tp, if hit(tp, mouse) { 0xFF3A_8A5A } else { 0xFF2A_5A3A });
                draw.text("t", [tp[0] + 3.0, tp[1] + 1.0], 0xFFFF_FFFF, false);
            }
            draw.fill(edit, if hit(edit, mouse) { 0xFF30_6090 } else { 0xFF20_4060 });
            draw.fill(eye, if hit(eye, mouse) { 0xFF60_6060 } else { 0xFF40_4040 });
            draw.fill(del, if hit(del, mouse) { 0xFFA0_3030 } else { 0xFF60_2020 });
            draw.text("e", [edit[0] + 3.0, edit[1] + 1.0], 0xFFFF_FFFF, false);
            draw.text(if w.hidden { "-" } else { "o" }, [eye[0] + 3.0, eye[1] + 1.0], 0xFFFF_FFFF, false);
            draw.text("x", [del[0] + 3.0, del[1] + 1.0], 0xFFFF_FFFF, false);
            y += 13.0;
        }
    }

    // Bottom bar: the cursor's block, biome and the hints.
    {
        let (wx, wz) = s.map.world_at(mouse);
        let (bx, bz) = (wx.floor() as i32, wz.floor() as i32);
        let height = s.tiles.get(&(bx >> 4, bz >> 4)).and_then(|t| {
            let i = ((bz & 15) * 16 + (bx & 15)) as usize;
            (t.rgb[i] != 0).then_some(t.height[i])
        });
        let mut line = match height {
            Some(y) => format!("X {bx}  Y {y}  Z {bz}"),
            None => format!("X {bx}  Z {bz}"),
        };
        line.push_str(&format!("   [{}, {}]", bx >> 4, bz >> 4));
        if let Some(y) = height {
            if let Some(b) = host
                .local_player()
                .and_then(|p| p.level(host))
                .and_then(|l| l.client_biome(host, [bx, y as i32, bz]))
            {
                let key = format!("biome.{}", b.replace(':', "."));
                let name = host.text_string(&Text::translate(&key, vec![])).unwrap_or(b);
                line.push_str("   ");
                line.push_str(&name);
            }
        }
        let hint = tr(
            host,
            s,
            if s.map.claim_mode { "chunkmap.map.hint_claim" } else { "chunkmap.map.hint" },
        );
        draw.fill([0.0, view[1] - 24.0, view[0], 24.0], 0xC010_1010);
        draw.text(&line, [6.0, view[1] - 21.0], 0xFFFF_FFFF, true);
        draw.text(&hint, [6.0, view[1] - 11.0], 0xFFB0_B0B0, false);
        if s.map.claim_mode {
            let t = tr(host, s, "chunkmap.map.claim_mode_on");
            let tw = draw.text_width(&t);
            draw.text(&t, [view[0] / 2.0 - tw / 2.0, 6.0], 0xFF55_FF55, true);
        }
    }
    if let Some((key, until)) = s.notice.clone() {
        if s.tick < until {
            let t = tr(host, s, notice_key(&key));
            let tw = draw.text_width(&t);
            let cave = key.contains("cave");
            panel(draw, [view[0] / 2.0 - tw / 2.0 - 4.0, 20.0, tw + 8.0, 13.0], if cave { 0xE020_2020 } else { 0xE040_1010 });
            draw.text(&t, [view[0] / 2.0 - tw / 2.0, 23.0], if cave { 0xFFFF_FFFF } else { 0xFFFF_8080 }, true);
        }
    }

    // The new-waypoint dialog.
    if s.map.dialog.is_some() {
        draw.fill([0.0, 0.0, view[0], view[1]], 0x6000_0000);
        let r = dialog_rect(view);
        panel(draw, r, 0xF020_2020);
        let editing = s.map.dialog.as_ref().is_some_and(|d| d.edit.is_some());
        let title = tr(host, s, if editing { "chunkmap.dialog.edit_title" } else { "chunkmap.dialog.title" });
        let name_label = tr(host, s, "chunkmap.dialog.name");
        let save = tr(host, s, "chunkmap.dialog.save");
        let cancel = tr(host, s, "chunkmap.dialog.cancel");
        let delete = tr(host, s, "chunkmap.dialog.delete");
        let shown = tr(host, s, "chunkmap.dialog.visible");
        let beam = tr(host, s, "chunkmap.dialog.beam");
        let d = s.map.dialog.as_ref().unwrap();
        draw.text(&title, [r[0] + 6.0, r[1] + 5.0], 0xFFFF_D24A, true);
        let pos = format!("{} {} {}", d.pos[0], d.pos[1], d.pos[2]);
        let pw = draw.text_width(&pos);
        draw.text(&pos, [r[0] + r[2] - pw - 6.0, r[1] + 5.0], 0xFFAA_AAAA, false);
        draw.text(&name_label, [r[0] + 6.0, r[1] + 20.0], 0xFFDD_DDDD, false);
        let field = [r[0] + 6.0, r[1] + 30.0, r[2] - 12.0, 14.0];
        draw.fill(field, 0xFF00_0000);
        draw.fill([field[0], field[1], field[2], 1.0], 0xFFA0_A0A0);
        draw.fill([field[0], field[1] + field[3] - 1.0, field[2], 1.0], 0xFFA0_A0A0);
        let caret = if (s.tick / 10) % 2 == 0 { "_" } else { "" };
        draw.text(&format!("{}{caret}", d.name), [field[0] + 3.0, field[1] + 3.0], 0xFFFF_FFFF, false);
        // Colours.
        for (i, col) in WAYPOINT_COLORS.iter().enumerate() {
            let sw = [r[0] + 6.0 + i as f32 * 17.0, r[1] + 50.0, 14.0, 14.0];
            if i == d.color {
                draw.fill([sw[0] - 1.0, sw[1] - 1.0, sw[2] + 2.0, sw[3] + 2.0], 0xFFFF_FFFF);
            }
            draw.fill(sw, 0xFF00_0000 | col);
        }
        // Check boxes: shown, beam.
        let (tv, tb) = dialog_toggles(r);
        for (rect, label, on) in [(tv, &shown, !d.hidden), (tb, &beam, d.beam)] {
            let bx = [rect[0], rect[1], 10.0, 10.0];
            draw.fill(bx, 0xFFA0_A0A0);
            draw.fill([bx[0] + 1.0, bx[1] + 1.0, 8.0, 8.0], 0xFF10_1010);
            if on {
                draw.fill([bx[0] + 2.0, bx[1] + 2.0, 6.0, 6.0], 0xFF55_FF55);
            }
            draw.text(label, [rect[0] + 14.0, rect[1] + 1.0], if hit(rect, mouse) { 0xFFFF_FFA0 } else { 0xFFDD_DDDD }, false);
        }
        let [sb, db, cb] = dialog_buttons(r);
        panel(draw, sb, if hit(sb, mouse) { 0xFF3A_7A3A } else { 0xFF2A_5A2A });
        panel(draw, cb, if hit(cb, mouse) { 0xFF60_6060 } else { 0xFF40_4040 });
        let sw = draw.text_width(&save);
        let cw = draw.text_width(&cancel);
        draw.text(&save, [sb[0] + (sb[2] - sw) / 2.0, sb[1] + 3.0], 0xFFFF_FFFF, true);
        draw.text(&cancel, [cb[0] + (cb[2] - cw) / 2.0, cb[1] + 3.0], 0xFFFF_FFFF, true);
        if editing {
            panel(draw, db, if hit(db, mouse) { 0xFF9A_3A3A } else { 0xFF6A_2A2A });
            let dw = draw.text_width(&delete);
            draw.text(&delete, [db[0] + (db[2] - dw) / 2.0, db[1] + 3.0], 0xFFFF_FFFF, true);
            if s.tp_allowed {
                let tb = dialog_tp_button(r);
                panel(draw, tb, if hit(tb, mouse) { 0xFF3A_6A9A } else { 0xFF2A_4A6A });
                let t = tr(host, s, "chunkmap.dialog.teleport");
                let tw = draw.text_width(&t);
                draw.text(&t, [tb[0] + (tb[2] - tw) / 2.0, tb[1] + 3.0], 0xFFFF_FFFF, true);
            }
        }
    }
    let _ = hover_any;
}

/// Teleport (editing, with permission): above the bottom row.
fn dialog_tp_button(r: [f32; 4]) -> [f32; 4] {
    [r[0] + 6.0, r[1] + r[3] - 38.0, r[2] - 12.0, 14.0]
}

/// Save, delete (editing only) and cancel.
fn dialog_buttons(r: [f32; 4]) -> [[f32; 4]; 3] {
    let w = (r[2] - 24.0) / 3.0;
    let y = r[1] + r[3] - 20.0;
    [[r[0] + 6.0, y, w, 14.0], [r[0] + 12.0 + w, y, w, 14.0], [r[0] + 18.0 + 2.0 * w, y, w, 14.0]]
}

fn row_buttons(row: [f32; 4]) -> [[f32; 4]; 4] {
    let y = row[1] + 1.0;
    [
        [row[0] + row[2] - 52.0, y, 11.0, 10.0],
        [row[0] + row[2] - 39.0, y, 11.0, 10.0],
        [row[0] + row[2] - 26.0, y, 11.0, 10.0],
        [row[0] + row[2] - 13.0, y, 11.0, 10.0],
    ]
}

fn structure_color(id: &str) -> u32 {
    let n = id.rsplit([':', '/']).next().unwrap_or(id);
    if n.starts_with("village") {
        0xFFFF_D24A
    } else if n.contains("outpost") || n.contains("mansion") {
        0xFFB0_5A3A
    } else if n.contains("pyramid") || n.contains("temple") {
        0xFFE8_C878
    } else if n.contains("monument") || n.contains("shipwreck") || n.contains("ocean") {
        0xFF4A_C8FF
    } else if n.contains("ancient") || n.contains("stronghold") || n.contains("trial") {
        0xFFB0_80FF
    } else if n.contains("fortress") || n.contains("bastion") {
        0xFFFF_5A3A
    } else if n.contains("end") {
        0xFFE0_A0FF
    } else {
        0xFFFF_FFFF
    }
}

fn chunk_at(m: &MapState, p: [f32; 2]) -> (i32, i32) {
    let (wx, wz) = m.world_at(p);
    ((wx.floor() as i32) >> 4, (wz.floor() as i32) >> 4)
}

fn save_dialog(s: &mut State) {
    if let Some(d) = s.map.dialog.take() {
        let color = WAYPOINT_COLORS[d.color % WAYPOINT_COLORS.len()];
        if let Some(w) = d.edit.and_then(|i| s.waypoints.get_mut(i)) {
            // An emptied name keeps a death point's own name; another keeps its old one.
            if !d.name.trim().is_empty() || w.death {
                w.name = d.name.trim().to_owned();
            }
            w.color = color;
            w.hidden = d.hidden;
            w.beam = d.beam;
        } else {
            let name = if d.name.trim().is_empty() {
                format!("{} {} {}", d.pos[0], d.pos[1], d.pos[2])
            } else {
                d.name.trim().to_owned()
            };
            s.waypoints.push(Waypoint {
                name,
                dim: s.dim.clone(),
                pos: d.pos,
                color,
                hidden: d.hidden,
                death: false,
                beam: d.beam,
            });
        }
        s.waypoints_dirty = true;
    }
}

fn open_dialog_at(s: &mut State, bx: i32, bz: i32) {
    let y = s
        .tiles
        .get(&(bx >> 4, bz >> 4))
        .and_then(|t| {
            let i = ((bz & 15) * 16 + (bx & 15)) as usize;
            (t.rgb[i] != 0).then_some(t.height[i] as i32 + 1)
        })
        .unwrap_or(s.pos[1].floor() as i32);
    s.map.dialog = Some(Dialog::new(s.waypoints.len() % WAYPOINT_COLORS.len(), [bx, y, bz]));
}

pub fn mouse_pressed(host: &dyn ClientHost, event: &mut ScreenMouseButtonPressedPreEvent<'_>) -> Flow {
    if host.mod_screen() != Some(MOD_ID) {
        return Flow::Continue;
    }
    let mouse = event.screen.mouse;
    let shift = event.modifiers & 1 != 0;
    with(|s| {
        s.map.mouse = mouse;
        if let Some(d) = s.map.dialog.as_mut() {
            let r = dialog_rect(s.map.view);
            for i in 0..WAYPOINT_COLORS.len() {
                let sw = [r[0] + 6.0 + i as f32 * 17.0, r[1] + 50.0, 14.0, 14.0];
                if hit(sw, mouse) {
                    d.color = i;
                }
            }
            let (tv, tb) = dialog_toggles(r);
            if hit(tv, mouse) {
                d.hidden = !d.hidden;
            } else if hit(tb, mouse) {
                d.beam = !d.beam;
            }
            let [sb, db, cb] = dialog_buttons(r);
            let editing = d.edit;
            if let (Some(i), true) = (editing, s.tp_allowed && hit(dialog_tp_button(r), mouse)) {
                teleport_to(s, i);
            } else if hit(sb, mouse) {
                save_dialog(s);
            } else if hit(cb, mouse) {
                s.map.dialog = None;
            } else if hit(db, mouse) {
                if let Some(i) = s.map.dialog.take().and_then(|d| d.edit) {
                    if i < s.waypoints.len() {
                        s.waypoints.remove(i);
                        s.waypoints_dirty = true;
                    }
                }
            }
            return;
        }
        let cfg = config::get();
        for (id, b) in buttons(s) {
            if hit(b.rect, mouse) && event.button == 0 {
                match id {
                    0 => s.map.claim_mode = !s.map.claim_mode,
                    1 => s.map.list = !s.map.list,
                    2 => s.map.grid = !s.map.grid,
                    3 => {
                        s.map.cx = s.pos[0];
                        s.map.cz = s.pos[2];
                        s.map.wanted = true;
                    }
                    4 => {
                        let p = [s.pos[0].floor() as i32, s.pos[1].floor() as i32, s.pos[2].floor() as i32];
                        s.map.dialog = Some(Dialog::new(s.waypoints.len() % WAYPOINT_COLORS.len(), p));
                    }
                    B_CAVE => cycle_cave(s),
                    B_CAVE_DOWN => move_cave(s, &cfg, -CAVE_STEP),
                    B_CAVE_UP => move_cave(s, &cfg, CAVE_STEP),
                    B_CAVE_Y => s.cave_manual = None,
                    B_EXPLORE => {
                        if exploring(s) {
                            s.explore_pending.push(ExploreRequest { action: net::EXPLORE_CANCEL, ..Default::default() });
                        } else {
                            let req = explore_request(s);
                            s.explore = Some(ExploreStatus {
                                dim: s.dim.clone(),
                                state: net::EXPLORE_RUNNING,
                                done: 0,
                                total: (2 * req.radius + 1) * (2 * req.radius + 1),
                                structures: 0,
                                wait: 0,
                            });
                            s.explore_tick = s.tick;
                            s.explore_pending.push(req);
                        }
                    }
                    _ => {}
                }
                return;
            }
        }
        if s.map.list {
            let r = list_rect(s.map.view);
            if hit(r, mouse) {
                let rows = list_waypoints(s);
                let mut y = r[1] + 16.0;
                for &i in rows.iter().skip(s.map.list_scroll) {
                    let row = [r[0] + 2.0, y, r[2] - 4.0, 12.0];
                    if hit(row, mouse) {
                        let [tp, edit, eye, del] = row_buttons(row);
                        if s.tp_allowed && hit(tp, mouse) && event.button == 0 {
                            teleport_to(s, i);
                            return;
                        } else if hit(edit, mouse) || event.button == 1 {
                            edit_dialog(s, i);
                        } else if hit(del, mouse) {
                            s.waypoints.remove(i);
                        } else if hit(eye, mouse) {
                            s.waypoints[i].hidden = !s.waypoints[i].hidden;
                        } else if s.waypoints[i].dim == s.dim {
                            s.map.cx = s.waypoints[i].pos[0] as f64 + 0.5;
                            s.map.cz = s.waypoints[i].pos[2] as f64 + 0.5;
                            s.map.wanted = true;
                        }
                        s.waypoints_dirty = true;
                        break;
                    }
                    y += 13.0;
                }
                return;
            }
        }
        let c = chunk_at(&s.map, mouse);
        s.map.drag = Some(Drag { button: event.button, shift, start: mouse, start_chunk: c, cur_chunk: c, moved: false });
    });
    event.cancelled = true;
    Flow::Cancel
}

pub fn mouse_dragged(host: &dyn ClientHost, event: &mut ScreenMouseDraggedPreEvent<'_>) -> Flow {
    if host.mod_screen() != Some(MOD_ID) {
        return Flow::Continue;
    }
    let mouse = event.screen.mouse;
    let delta = event.delta;
    with(|s| {
        s.map.mouse = mouse;
        let Some(mut d) = s.map.drag else { return };
        if (mouse[0] - d.start[0]).abs() + (mouse[1] - d.start[1]).abs() > 3.0 {
            d.moved = true;
        }
        let pan = d.button == 2 || (d.button == 0 && !s.map.claim_mode);
        if pan {
            let sc = s.map.scale() as f64;
            s.map.cx -= delta[0] as f64 / sc;
            s.map.cz -= delta[1] as f64 / sc;
        } else {
            d.cur_chunk = chunk_at(&s.map, mouse);
        }
        s.map.drag = Some(d);
    });
    event.cancelled = true;
    Flow::Cancel
}

pub fn mouse_released(host: &dyn ClientHost, event: &mut ScreenMouseButtonReleasedPreEvent<'_>) -> Flow {
    if host.mod_screen() != Some(MOD_ID) {
        return Flow::Continue;
    }
    let mouse = event.screen.mouse;
    with(|s| {
        s.map.mouse = mouse;
        let Some(mut d) = s.map.drag.take() else { return };
        d.cur_chunk = chunk_at(&s.map, mouse);
        if s.map.claim_mode && (d.button == 0 || d.button == 1) {
            let (ax, az) = (d.start_chunk.0.min(d.cur_chunk.0), d.start_chunk.1.min(d.cur_chunk.1));
            let (bx, bz) = (d.start_chunk.0.max(d.cur_chunk.0), d.start_chunk.1.max(d.cur_chunk.1));
            let action = match (d.button, d.shift) {
                (0, false) => net::ACT_CLAIM,
                (0, true) => net::ACT_FORCE,
                (_, false) => net::ACT_UNCLAIM,
                (_, true) => net::ACT_UNFORCE,
            };
            let mut chunks = Vec::new();
            'o: for x in ax..=bx {
                for z in az..=bz {
                    if chunks.len() >= 4096 {
                        break 'o;
                    }
                    chunks.extend([x, z]);
                }
            }
            s.pending.push(ClaimRequest { action, dim: s.dim.clone(), chunks });
        } else if !s.map.claim_mode && d.button == 1 && !d.moved {
            // Right click: edit the waypoint under the cursor, or make one there.
            if let Some(i) = waypoint_at(s, mouse) {
                edit_dialog(s, i);
            } else {
                let (wx, wz) = s.map.world_at(mouse);
                open_dialog_at(s, wx.floor() as i32, wz.floor() as i32);
            }
        }
    });
    event.cancelled = true;
    Flow::Cancel
}

pub fn mouse_scrolled(host: &dyn ClientHost, event: &mut ScreenMouseScrolledPreEvent<'_>) -> Flow {
    if host.mod_screen() != Some(MOD_ID) {
        return Flow::Continue;
    }
    let mouse = event.screen.mouse;
    let dy = event.scroll[1];
    with(|s| {
        if s.map.list && hit(list_rect(s.map.view), mouse) {
            if dy < 0.0 {
                s.map.list_scroll += 1;
            } else {
                s.map.list_scroll = s.map.list_scroll.saturating_sub(1);
            }
            return;
        }
        let before = s.map.world_at(mouse);
        if dy > 0.0 && s.map.zoom + 1 < MAP_ZOOM.len() {
            s.map.zoom += 1;
        } else if dy < 0.0 && s.map.zoom > 0 {
            s.map.zoom -= 1;
        } else {
            return;
        }
        // Keep the block under the cursor where it is.
        let after = s.map.world_at(mouse);
        s.map.cx += before.0 - after.0;
        s.map.cz += before.1 - after.1;
        s.map.wanted = true;
    });
    event.cancelled = true;
    Flow::Cancel
}

pub fn key_pressed(host: &dyn ClientHost, event: &mut ScreenKeyPressedPreEvent<'_>) -> Flow {
    if host.mod_screen() != Some(MOD_ID) {
        return Flow::Continue;
    }
    let key = event.key;
    let mut cancel = false;
    with(|s| {
        if let Some(d) = s.map.dialog.as_mut() {
            cancel = true;
            match key {
                "key.keyboard.escape" => s.map.dialog = None,
                "key.keyboard.enter" | "key.keyboard.keypad.enter" => save_dialog(s),
                "key.keyboard.backspace" => {
                    d.name.pop();
                }
                "key.keyboard.tab" => d.color = (d.color + 1) % WAYPOINT_COLORS.len(),
                _ => {}
            }
            return;
        }
        let map_key = host.mod_key(MOD_ID, KEY_MAP).map(|(k, _)| k);
        if map_key.as_deref() == Some(key) {
            s.map.close = true;
            cancel = true;
            return;
        }
        let sc = s.map.scale() as f64;
        let cfg = config::get();
        let is = |k: &str| host.mod_key(MOD_ID, k).map(|(name, _)| name).as_deref() == Some(key);
        if is(KEY_CAVE) {
            cycle_cave(s);
        } else if is(KEY_CAVE_UP) {
            move_cave(s, &cfg, CAVE_STEP);
        } else if is(KEY_CAVE_DOWN) {
            move_cave(s, &cfg, -CAVE_STEP);
        } else if is(KEY_CAVE_RESET) {
            s.cave_manual = None;
        } else {
        match key {
            "key.keyboard.c" => s.map.claim_mode = !s.map.claim_mode,
            "key.keyboard.g" => s.map.grid = !s.map.grid,
            "key.keyboard.w" => s.map.list = !s.map.list,
            "key.keyboard.space" => {
                s.map.cx = s.pos[0];
                s.map.cz = s.pos[2];
            }
            "key.keyboard.left" => s.map.cx -= 40.0 / sc,
            "key.keyboard.right" => s.map.cx += 40.0 / sc,
            "key.keyboard.up" => s.map.cz -= 40.0 / sc,
            "key.keyboard.down" => s.map.cz += 40.0 / sc,
            "key.keyboard.equal" | "key.keyboard.keypad.add" => s.map.zoom = (s.map.zoom + 1).min(MAP_ZOOM.len() - 1),
            "key.keyboard.minus" | "key.keyboard.keypad.subtract" => s.map.zoom = s.map.zoom.saturating_sub(1),
            _ => return,
        }
        }
        s.map.wanted = true;
        cancel = true;
    });
    if cancel {
        event.cancelled = true;
        Flow::Cancel
    } else {
        Flow::Continue
    }
}

pub fn char_typed(host: &dyn ClientHost, event: &mut ScreenCharTypedPreEvent<'_>) -> Flow {
    if host.mod_screen() != Some(MOD_ID) {
        return Flow::Continue;
    }
    let c = event.c;
    let mut used = false;
    with(|s| {
        if let Some(d) = s.map.dialog.as_mut() {
            used = true;
            if !c.is_control() && d.name.chars().count() < 32 {
                d.name.push(c);
            }
        }
    });
    if used {
        event.cancelled = true;
        Flow::Cancel
    } else {
        Flow::Continue
    }
}

pub fn screen_closing(host: &dyn ClientHost) {
    if host.mod_screen() != Some(MOD_ID) {
        return;
    }
    // This can run inside our own tick (`mod_screen_close`), which holds the state: then the
    // tick does the same itself.
    if let Ok(mut g) = STATE.try_lock() {
        if let Some(s) = g.as_mut() {
            close_map_state(s);
        }
    }
}

fn close_map_state(s: &mut State) {
    s.map.drag = None;
    s.map.dialog = None;
    s.map_open = false;
    s.mini_ready = false;
}
