//! `config/chunkmap.toml`: one Common config read by both sides (single player).

use std::sync::Mutex;

pub const DEFAULT_CONFIG: &str = r##"# Chunk Map settings. Changes are picked up while the game runs.

# ---- Minimap ----
# Show the minimap (the toggle key flips this for the session).
minimap = true
# "square" or "round".
minimap_shape = "square"
# false: north is always up. true: the map turns with you and your heading is up.
minimap_rotate = false
# Size on screen in GUI pixels (40 to 200).
minimap_size = 90
# Corner: "top_right", "top_left", "bottom_right" or "bottom_left".
minimap_position = "top_right"
# Starting zoom step, 0 (closest) to 5 (farthest). The zoom keys change it.
minimap_zoom = 2
# Lines under the minimap.
minimap_show_coords = true
minimap_show_biome = true
# Dots for nearby entities on the minimap.
minimap_show_hostile = true
minimap_show_passive = true
minimap_show_players = true
# Draw the N/E/S/W letters round the minimap.
minimap_compass = true
# Draw claimed chunks tinted on the minimap.
minimap_show_claims = true

# ---- Cave mode (as Xaero's minimap) ----
# "off": always the surface. "auto": a cave layer when you are underground (no sky above you)
# and always in dimensions with a ceiling (the Nether, modded ones alike). "on": always a cave layer.
# The cave mode key (V) cycles off / auto / on while the game runs.
cave_mode = "auto"
# The layer starts this many blocks above your feet when it follows you (rounded up to a step of 8).
cave_offset = 3
# How many blocks down from the start the cave layer is scanned for a floor (8 to 128).
cave_depth = 32

# ---- Waypoints ----
# A coloured beam in the world at each waypoint.
waypoint_beams = true
# Waypoint names and distances drawn over the world.
waypoint_labels = true
# Waypoints farther than this many blocks are not drawn in the world (0: no limit).
waypoint_max_distance = 5000
# Add a waypoint where you die (the previous death waypoint is replaced).
death_waypoint = true

# ---- Chunk claiming (server side) ----
# Quotas per player: how many chunks each player may claim, and force-load, in all dimensions.
# A player changes only their own claims; operators (permission level 2+, or the single-player
# host with cheats on) may also unclaim / stop loading anyone's.
max_claimed_chunks = 500
max_force_loaded_chunks = 25
# Chunk scan radius for map data, in chunks (0: the server's view distance).
scan_radius = 0

# ---- Exploring unvisited land (the fullscreen map's Explore button) ----
# The server loads (and, where they never were, generates) the chunks round the map's centre and
# draws them. Generated chunks are saved in the world for good, as if you had walked there.
# The largest radius, in chunks, one Explore covers (1 to 16; 16 is 33 x 33 = 1089 chunks).
explore_max_radius = 16
# Seconds a player waits after an Explore ends before starting the next (0 to 3600).
# Operators don't wait. One Explore runs at a time per player.
explore_cooldown_seconds = 30
# Structures to look for and mark on the map while exploring (ids or #tags, comma separated;
# modded ones work too). Found with the game's locate search, which generates nothing.
# Strongholds are left out: their first search places every stronghold of the world at once,
# which can run past the time the game gives a mod.
explore_structures = "#minecraft:village, minecraft:pillager_outpost, minecraft:desert_pyramid, minecraft:jungle_pyramid, minecraft:swamp_hut, minecraft:igloo, minecraft:woodland_mansion, minecraft:monument, minecraft:ancient_city, minecraft:trial_chambers, minecraft:trail_ruins, minecraft:fortress, minecraft:bastion_remnant, minecraft:end_city"
# Show the structures found on the map.
show_structures = true
"##;

const DEFAULT_STRUCTURES: &str = "#minecraft:village, minecraft:pillager_outpost, minecraft:desert_pyramid, minecraft:jungle_pyramid, minecraft:swamp_hut, minecraft:igloo, minecraft:woodland_mansion, minecraft:monument, minecraft:ancient_city, minecraft:trial_chambers, minecraft:trail_ruins, minecraft:fortress, minecraft:bastion_remnant, minecraft:end_city";

#[derive(Clone, Debug)]
pub struct Config {
    pub minimap: bool,
    pub round: bool,
    pub rotate: bool,
    pub size: f32,
    pub position: u8, // 0 top-right, 1 top-left, 2 bottom-right, 3 bottom-left
    pub zoom: usize,
    pub show_coords: bool,
    pub show_biome: bool,
    pub show_hostile: bool,
    pub show_passive: bool,
    pub show_players: bool,
    pub compass: bool,
    pub minimap_claims: bool,
    pub beams: bool,
    pub labels: bool,
    pub waypoint_max_distance: f64,
    pub death_waypoint: bool,
    pub max_claims: usize,
    pub max_force: usize,
    pub scan_radius: i32,
    pub cave_mode: u8, // 0 off, 1 auto, 2 on
    pub cave_offset: i32,
    pub cave_depth: i32,
    pub explore_max_radius: i32,
    pub explore_cooldown_secs: u32,
    pub explore_structures: Vec<String>,
    pub show_structures: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            minimap: true,
            round: false,
            rotate: false,
            size: 90.0,
            position: 0,
            zoom: 2,
            show_coords: true,
            show_biome: true,
            show_hostile: true,
            show_passive: true,
            show_players: true,
            compass: true,
            minimap_claims: true,
            beams: true,
            labels: true,
            waypoint_max_distance: 5000.0,
            death_waypoint: true,
            max_claims: 500,
            max_force: 25,
            scan_radius: 0,
            cave_mode: 1,
            cave_offset: 3,
            cave_depth: 32,
            explore_max_radius: 16,
            explore_cooldown_secs: 30,
            explore_structures: DEFAULT_STRUCTURES.split(',').map(|s| s.trim().to_owned()).collect(),
            show_structures: true,
        }
    }
}

pub static CONFIG: Mutex<Option<Config>> = Mutex::new(None);

pub fn get() -> Config {
    CONFIG.lock().unwrap().clone().unwrap_or_default()
}

pub fn apply(text: &str) {
    let mut c = Config::default();
    for line in text.lines() {
        let line = match line.find('#') {
            Some(i) if !line[..i].contains('"') => &line[..i],
            _ => line,
        }
        .trim();
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value.trim().trim_matches('"');
        let b = value == "true";
        match key.trim() {
            "minimap" => c.minimap = b,
            "minimap_shape" => c.round = value.eq_ignore_ascii_case("round"),
            "minimap_rotate" => c.rotate = b,
            "minimap_size" => {
                if let Ok(v) = value.parse::<f32>() {
                    c.size = v.clamp(40.0, 200.0);
                }
            }
            "minimap_position" => {
                c.position = match value {
                    "top_left" => 1,
                    "bottom_right" => 2,
                    "bottom_left" => 3,
                    _ => 0,
                }
            }
            "minimap_zoom" => {
                if let Ok(v) = value.parse::<usize>() {
                    c.zoom = v.min(5);
                }
            }
            "minimap_show_coords" => c.show_coords = b,
            "minimap_show_biome" => c.show_biome = b,
            "minimap_show_hostile" => c.show_hostile = b,
            "minimap_show_passive" => c.show_passive = b,
            "minimap_show_players" => c.show_players = b,
            "minimap_compass" => c.compass = b,
            "minimap_show_claims" => c.minimap_claims = b,
            "waypoint_beams" => c.beams = b,
            "waypoint_labels" => c.labels = b,
            "waypoint_max_distance" => {
                if let Ok(v) = value.parse::<f64>() {
                    c.waypoint_max_distance = v.max(0.0);
                }
            }
            "death_waypoint" => c.death_waypoint = b,
            "max_claimed_chunks" => {
                if let Ok(v) = value.parse::<usize>() {
                    c.max_claims = v.min(100_000);
                }
            }
            "max_force_loaded_chunks" => {
                if let Ok(v) = value.parse::<usize>() {
                    c.max_force = v.min(4096);
                }
            }
            "scan_radius" => {
                if let Ok(v) = value.parse::<i32>() {
                    c.scan_radius = v.clamp(0, 32);
                }
            }
            "cave_mode" => {
                c.cave_mode = match value {
                    "off" => 0,
                    "on" | "always" => 2,
                    _ => 1,
                }
            }
            "cave_offset" => {
                if let Ok(v) = value.parse::<i32>() {
                    c.cave_offset = v.clamp(-32, 64);
                }
            }
            "cave_depth" => {
                if let Ok(v) = value.parse::<i32>() {
                    c.cave_depth = v.clamp(8, 128);
                }
            }
            "explore_max_radius" => {
                if let Ok(v) = value.parse::<i32>() {
                    c.explore_max_radius = v.clamp(1, crate::policy::EXPLORE_RADIUS_CAP);
                }
            }
            "explore_cooldown_seconds" => {
                if let Ok(v) = value.parse::<u32>() {
                    c.explore_cooldown_secs = v.min(3600);
                }
            }
            "explore_structures" => {
                c.explore_structures =
                    value.split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect();
            }
            "show_structures" => c.show_structures = b,
            _ => {}
        }
    }
    log::info!(
        "chunkmap: config loaded (minimap {}, {}, size {}, claims {}/{})",
        c.minimap,
        if c.round { "round" } else { "square" },
        c.size,
        c.max_claims,
        c.max_force
    );
    *CONFIG.lock().unwrap() = Some(c);
}
