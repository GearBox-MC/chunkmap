//! Chunk Map: a minimap, a full-screen world map, waypoints and chunk claiming / force-loading
//! for single player, in the spirit of FTB Chunks (an independent reimplementation for Horizon:
//! behaviour and layout only).
//!
//! - Server (the integrated server): summarises the top block of every column of the chunks
//!   round the player (`read_columns`, one call for many chunks, with biome tints) and sends them
//!   to the client as colour + height + water depth (`chunkmap:tiles`), for the surface or for
//!   the cave layer the client shows (Xaero-style cave mode). Keeps the claimed / force-loaded
//!   chunk list in the world folder and holds force-loaded chunks as the world's forced chunks,
//!   so they tick in every dimension; and loads / generates chunks round a point for the map's
//!   Explore button, marking the structures the game's locate search finds there.
//! - Client: stores explored chunks per world and dimension in `horizon-mod-data/chunkmap/`,
//!   renders the minimap and the map into the shared mod image (`mod_image`), draws waypoints on
//!   the minimap, the map and in the world, and sends claim requests.

mod blockcolor;
mod client;
mod colors;
mod config;
mod migrate;
mod net;
mod png;
mod policy;
mod server;

use mod_api::*;

pub const MOD_ID: &str = "chunkmap";

#[derive(Default)]
struct ChunkMap;

#[mod_api::horizon_mod]
impl Hooks for ChunkMap {
    fn register(&self, r: &mut dyn Registrar, _cx: &RegistrationContext) {
        logbuf::init();
        let key = |id: &str, default: &str, label: &str| {
            KeyRegistration::new(id, default)
                .label(label)
                .category("key.category.chunkmap")
                .context(KeyConflictContext::InGame)
        };
        r.register_key_mapping(key(client::KEY_MAP, "key.keyboard.m", "key.chunkmap.open_map"));
        r.register_key_mapping(
            key(client::KEY_TOGGLE, "key.keyboard.m", "key.chunkmap.toggle_minimap").modifiers(ClientModifiers::new(2)),
        );
        r.register_key_mapping(key(client::KEY_ZOOM_IN, "key.keyboard.equal", "key.chunkmap.zoom_in"));
        r.register_key_mapping(key(client::KEY_ZOOM_OUT, "key.keyboard.minus", "key.chunkmap.zoom_out"));
        r.register_key_mapping(key(client::KEY_WAYPOINT, "key.keyboard.b", "key.chunkmap.add_waypoint"));
        r.register_key_mapping(key(client::KEY_CAVE, "key.keyboard.v", "key.chunkmap.cave_mode"));
        r.register_key_mapping(key(client::KEY_CAVE_UP, "key.keyboard.page.up", "key.chunkmap.cave_up"));
        r.register_key_mapping(key(client::KEY_CAVE_DOWN, "key.keyboard.page.down", "key.chunkmap.cave_down"));
        r.register_key_mapping(key(client::KEY_CAVE_RESET, "key.keyboard.home", "key.chunkmap.cave_reset"));
        net::register(r);
    }

    fn register_configs(&self, _host: HostSide, event: &mut RegisterConfigsEvent<'_>) {
        event.configs.push(Config::new(MOD_ID, ConfigKind::Common, config::DEFAULT_CONFIG));
    }

    fn config_loading(&self, _host: HostSide, event: &mut ConfigLoadingEvent<'_>) {
        if event.config.mod_id == MOD_ID {
            config::apply(&event.config.text);
        }
    }

    fn config_reloading(&self, _host: HostSide, event: &mut ConfigReloadingEvent<'_>) {
        if event.config.mod_id == MOD_ID {
            config::apply(&event.config.text);
        }
    }

    // ---- server ----

    fn server_tick(&self, host: &mut dyn ServerHost, event: &mut ServerTickEvent<'_>) {
        if matches!(event.phase, ServerTickPhase::ServerTickEnd { .. }) {
            server::tick(host);
        }
    }

    fn level_tick_post(&self, host: HostSide, event: &mut LevelTickPostEvent) {
        if let HostSide::Server(host) = host {
            server::level_tick(host, event.level);
        }
    }

    fn block_changed(&self, _level: &dyn LevelHost, event: &mut BlockChangedEvent) {
        server::on_block_changed(event.dimension.key().id(), [event.pos.x, event.pos.y, event.pos.z]);
    }

    fn player_died(&self, host: &mut dyn ServerHost, event: &mut PlayerDiedEvent<'_>) {
        server::on_player_died(host, event.player);
    }

    fn player_logged_out(&self, host: &mut dyn ServerHost, event: &mut PlayerLoggedOutEvent<'_>) {
        server::on_logged_out(host, event.player);
    }

    fn server_stopping(&self, host: &mut dyn ServerHost, _event: &mut ServerStoppingEvent) {
        server::on_stopping(host);
    }

    // ---- client ----

    fn client_player_logging_in(&self, _host: &mut dyn ClientHost, _event: &mut ClientPlayerLoggingInEvent) {
        client::logging_in();
    }

    fn client_player_logging_out(&self, host: &mut dyn ClientHost, _event: &mut ClientPlayerLoggingOutEvent) {
        client::logging_out(host);
    }

    fn client_tick_post(&self, host: &mut dyn ClientHost, _event: &mut ClientTickPostEvent) {
        client::tick(host);
    }

    fn gui_render_post(&self, host: &dyn ClientHost, event: &mut GuiRenderPostEvent<'_>) {
        client::draw_hud(host, event);
    }

    fn submit_custom_geometry(&self, host: &dyn ClientHost, event: &mut SubmitCustomGeometryEvent<'_>) {
        client::draw_beams(host, event);
    }

    fn screen_render_post(&self, host: &dyn ClientHost, event: &mut ScreenRenderPostEvent<'_>) {
        client::draw_map(host, event);
    }

    fn screen_mouse_button_pressed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseButtonPressedPreEvent<'_>,
    ) -> Flow {
        client::mouse_pressed(host, event)
    }

    fn screen_mouse_button_released_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseButtonReleasedPreEvent<'_>,
    ) -> Flow {
        client::mouse_released(host, event)
    }

    fn screen_mouse_dragged_pre(&self, host: &dyn ClientHost, event: &mut ScreenMouseDraggedPreEvent<'_>) -> Flow {
        client::mouse_dragged(host, event)
    }

    fn screen_mouse_scrolled_pre(&self, host: &dyn ClientHost, event: &mut ScreenMouseScrolledPreEvent<'_>) -> Flow {
        client::mouse_scrolled(host, event)
    }

    fn screen_key_pressed_pre(&self, host: &dyn ClientHost, event: &mut ScreenKeyPressedPreEvent<'_>) -> Flow {
        client::key_pressed(host, event)
    }

    fn screen_char_typed_pre(&self, host: &dyn ClientHost, event: &mut ScreenCharTypedPreEvent<'_>) -> Flow {
        client::char_typed(host, event)
    }

    fn screen_closing(&self, host: &dyn ClientHost, _event: &mut ScreenClosingEvent<'_>) {
        client::screen_closing(host);
    }
}

/// The wasm guest has no logger of its own: lines are kept here and written by the client tick to
/// `horizon-mod-data/chunkmap/log.txt` (the last 400 lines of this session).
pub mod logbuf {
    use std::sync::Mutex;

    pub static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
    pub static DIRTY: Mutex<bool> = Mutex::new(false);

    struct Logger;

    impl log::Log for Logger {
        fn enabled(&self, m: &log::Metadata) -> bool {
            m.level() <= log::Level::Info
        }
        fn log(&self, r: &log::Record) {
            if !self.enabled(r.metadata()) {
                return;
            }
            if let Ok(mut l) = LINES.lock() {
                l.push(format!("[{}] {}", r.level(), r.args()));
                let n = l.len();
                if n > 400 {
                    l.drain(..n - 400);
                }
            }
            if let Ok(mut d) = DIRTY.lock() {
                *d = true;
            }
        }
        fn flush(&self) {}
    }

    static LOGGER: Logger = Logger;

    pub fn init() {
        if log::set_logger(&LOGGER).is_ok() {
            log::set_max_level(log::LevelFilter::Info);
        }
    }

    /// The text to write, when there are new lines.
    pub fn take() -> Option<String> {
        let mut d = DIRTY.lock().ok()?;
        if !*d {
            return None;
        }
        *d = false;
        Some(LINES.lock().ok()?.join("\n"))
    }
}
