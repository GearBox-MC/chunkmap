//! The payloads between the client and the (integrated) server.

use mod_api::*;
use std::sync::OnceLock;

/// Client → server: the client has the mod and wants map data and its claims.
#[derive(PayloadCodec, Clone, Copy, Default)]
pub struct Hello {
    pub version: u8,
}

/// One chunk's summarised columns: 256 × [state lo, state hi, tint, height lo, height hi, water
/// depth], `x + z * 16` order. The state is an index into the server's list of block states
/// ([`TileBatch::state_names`]), [`NO_STATE`] for none: unknown, or with depth
/// [`VOID_DEPTH`](crate::colors::VOID_DEPTH) known with nothing to draw. The tint indexes `tints`.
/// Height is the y of the drawn block. The client colours the states from its own resources.
#[derive(PayloadCodec, Clone, Default)]
pub struct TileData {
    pub x: i32,
    pub z: i32,
    pub data: Vec<u8>,
    /// The chunk's biome colours as the game gives them: 0xRRGGBB grass, foliage, water, a
    /// triple per tint index.
    pub tints: Vec<i32>,
}

pub const NO_STATE: u16 = 0xFFFF;

/// Server → client: summarised chunks of `dim`, of map layer `layer` ("" for the surface, else
/// a cave layer's key, see [`ViewMode::layer_key`]), and the block states they use that this
/// client hasn't been told yet: their indexes and names (as `/setblock` writes them).
#[derive(PayloadCodec, Clone, Default)]
pub struct TileBatch {
    pub dim: String,
    pub layer: String,
    pub tiles: Vec<TileData>,
    pub state_ids: Vec<i32>,
    pub state_names: Vec<String>,
}

/// Client → server: which layer the client's map shows. `cave` 0: the surface; 1: a cave layer
/// scanned down from `start` for `depth` blocks.
#[derive(PayloadCodec, Clone, Default, PartialEq, Eq, Debug)]
pub struct ViewMode {
    pub cave: u8,
    pub start: i32,
    pub depth: i32,
}

impl ViewMode {
    pub fn layer_key(&self) -> String {
        if self.cave == 0 { String::new() } else { format!("c{}_{}", self.start, self.depth) }
    }
}

pub const EXPLORE_START: u8 = 0;
pub const EXPLORE_CANCEL: u8 = 1;

/// Client → server: generate / load the chunks within `radius` chunks of chunk (`cx`, `cz`) of
/// the player's level and send them (`EXPLORE_START`), or stop (`EXPLORE_CANCEL`).
#[derive(PayloadCodec, Clone, Default)]
pub struct ExploreRequest {
    pub action: u8,
    pub cx: i32,
    pub cz: i32,
    pub radius: i32,
}

pub const EXPLORE_RUNNING: u8 = 1;
pub const EXPLORE_DONE: u8 = 2;
pub const EXPLORE_CANCELLED: u8 = 3;
/// The server refused the request: one is still running (`wait` 0), or the cooldown has `wait`
/// seconds left.
pub const EXPLORE_REFUSED: u8 = 4;

/// Server → client: the explore task's progress (chunks done of total) and structures found.
#[derive(PayloadCodec, Clone, Default)]
pub struct ExploreStatus {
    pub dim: String,
    pub state: u8,
    pub done: i32,
    pub total: i32,
    pub structures: i32,
    /// With [`EXPLORE_REFUSED`]: seconds until the next request is taken (0: one is running).
    pub wait: i32,
}

/// Server → client: structure starts found in `dim`: ids, and x, z block pairs.
#[derive(PayloadCodec, Clone, Default)]
pub struct StructureList {
    pub dim: String,
    pub ids: Vec<String>,
    pub pos: Vec<i32>,
}

pub use crate::policy::{ACT_CLAIM, ACT_FORCE, ACT_UNCLAIM, ACT_UNFORCE};

/// Client → server: claim / unclaim / force-load / unforce the chunks (x, z pairs, flattened).
#[derive(PayloadCodec, Clone, Default)]
pub struct ClaimRequest {
    pub action: u8,
    pub dim: String,
    pub chunks: Vec<i32>,
}

/// Server → client: the claims of `dim` (x, z pairs, flattened), which of them are someone
/// else's, and this player's own totals and per-player limits.
#[derive(PayloadCodec, Clone, Default)]
pub struct ClaimSync {
    pub dim: String,
    pub claimed: Vec<i32>,
    pub forced: Vec<i32>,
    pub total_claimed: i32,
    pub total_forced: i32,
    pub max_claims: i32,
    pub max_force: i32,
    /// A `policy::REFUSED_*` code: 0 nothing refused; 1 the claim limit stopped some; 2 the
    /// force-load limit did; 3 force-loading is unavailable here; 4 some chunks are another
    /// player's; 5 too many requests; 6 the request named another dimension.
    pub refused: u8,
    /// Claimed chunks of `dim` that belong to another player (or to nobody).
    pub foreign: Vec<i32>,
}

/// Server → client: the player died here.
#[derive(PayloadCodec, Clone, Default)]
pub struct DeathPoint {
    pub dim: String,
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

/// Client → server: teleport the player to a waypoint (needs command permission, level 2).
#[derive(PayloadCodec, Clone, Default)]
pub struct TeleportRequest {
    pub dim: String,
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

/// Server → client: whether this player may teleport to waypoints (cheats / operator).
#[derive(PayloadCodec, Clone, Copy, Default)]
pub struct TeleportAllowed {
    pub allowed: bool,
}

pub static TELEPORT: OnceLock<ToServer<TeleportRequest>> = OnceLock::new();
pub static TP_ALLOWED: OnceLock<ToClient<TeleportAllowed>> = OnceLock::new();
pub static HELLO: OnceLock<ToServer<Hello>> = OnceLock::new();
pub static TILES: OnceLock<ToClient<TileBatch>> = OnceLock::new();
pub static CLAIM: OnceLock<ToServer<ClaimRequest>> = OnceLock::new();
pub static SYNC: OnceLock<ToClient<ClaimSync>> = OnceLock::new();
pub static DEATH: OnceLock<ToClient<DeathPoint>> = OnceLock::new();
pub static VIEW: OnceLock<ToServer<ViewMode>> = OnceLock::new();
pub static EXPLORE: OnceLock<ToServer<ExploreRequest>> = OnceLock::new();
pub static EXPLORE_STATUS: OnceLock<ToClient<ExploreStatus>> = OnceLock::new();
pub static STRUCTURES: OnceLock<ToClient<StructureList>> = OnceLock::new();

pub fn register(r: &mut dyn Registrar) {
    let mut payloads = r.payload_handlers();
    let mut view = payloads.registrar("1");
    let hello = view.play_to_server_typed::<Hello>(PayloadId("chunkmap:hello".into()), |_v, cx| {
        let player = cx.player().map_err(|e| format!("{e:?}"))?;
        crate::server::on_hello(player.uuid());
        Ok(())
    });
    let claim = view.play_to_server_typed::<ClaimRequest>(PayloadId("chunkmap:claim".into()), |v, cx| {
        let player = cx.player().map_err(|e| format!("{e:?}"))?;
        crate::server::on_claim_request(player.uuid(), v);
        Ok(())
    });
    let tiles = view.play_to_client_typed::<TileBatch>(PayloadId("chunkmap:tiles".into()), |v, _| {
        crate::client::on_tiles(v);
        Ok(())
    });
    let sync = view.play_to_client_typed::<ClaimSync>(PayloadId("chunkmap:claims".into()), |v, _| {
        crate::client::on_claims(v);
        Ok(())
    });
    let death = view.play_to_client_typed::<DeathPoint>(PayloadId("chunkmap:death".into()), |v, _| {
        crate::client::on_death(v);
        Ok(())
    });
    let view_t = view.play_to_server_typed::<ViewMode>(PayloadId("chunkmap:view".into()), |v, cx| {
        let player = cx.player().map_err(|e| format!("{e:?}"))?;
        crate::server::on_view(player.uuid(), v);
        Ok(())
    });
    let explore = view.play_to_server_typed::<ExploreRequest>(PayloadId("chunkmap:explore".into()), |v, cx| {
        let player = cx.player().map_err(|e| format!("{e:?}"))?;
        crate::server::on_explore(player.uuid(), v);
        Ok(())
    });
    let explore_status =
        view.play_to_client_typed::<ExploreStatus>(PayloadId("chunkmap:explore_status".into()), |v, _| {
            crate::client::on_explore_status(v);
            Ok(())
        });
    let structures = view.play_to_client_typed::<StructureList>(PayloadId("chunkmap:structures".into()), |v, _| {
        crate::client::on_structures(v);
        Ok(())
    });
    let teleport = view.play_to_server_typed::<TeleportRequest>(PayloadId("chunkmap:teleport".into()), |v, cx| {
        let player = cx.player().map_err(|e| format!("{e:?}"))?;
        crate::server::on_teleport(player.uuid(), v);
        Ok(())
    });
    let tp_allowed =
        view.play_to_client_typed::<TeleportAllowed>(PayloadId("chunkmap:tp_allowed".into()), |v, _| {
            crate::client::on_tp_allowed(v);
            Ok(())
        });
    let _ = TELEPORT.set(teleport);
    let _ = TP_ALLOWED.set(tp_allowed);
    let _ = VIEW.set(view_t);
    let _ = EXPLORE.set(explore);
    let _ = EXPLORE_STATUS.set(explore_status);
    let _ = STRUCTURES.set(structures);
    let _ = HELLO.set(hello);
    let _ = CLAIM.set(claim);
    let _ = TILES.set(tiles);
    let _ = SYNC.set(sync);
    let _ = DEATH.set(death);
}
