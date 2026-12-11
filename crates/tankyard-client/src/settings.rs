use directories::ProjectDirs;
use macroquad::prelude::KeyCode;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const CENTRAL_SERVER: &str = "tankyard.kokonico.me";

/// The server behind Play and the main server card. `TANKYARD_MAIN_SERVER`
/// points it elsewhere, for testing a server before it goes live.
pub fn main_server() -> &'static str {
    static ADDRESS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ADDRESS.get_or_init(|| {
        std::env::var("TANKYARD_MAIN_SERVER")
            .ok()
            .map(|a| a.trim().to_owned())
            .filter(|a| !a.is_empty() && a.len() <= 256)
            .unwrap_or_else(|| CENTRAL_SERVER.to_owned())
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerSort {
    #[default]
    Saved,
    Address,
    ReverseAddress,
}
impl ServerSort {
    pub fn next(self) -> Self {
        match self {
            Self::Saved => Self::Address,
            Self::Address => Self::ReverseAddress,
            Self::ReverseAddress => Self::Saved,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum ServerList {
    #[default]
    Favorites,
    Recent,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub player_name: String,
    pub auto_party_network: bool,
    pub server_address: String,
    pub favorites: Vec<String>,
    pub recent_servers: Vec<String>,
    pub favorite_sort: ServerSort,
    pub recent_sort: ServerSort,
    pub width: u32,
    pub height: u32,
    pub window_position: Option<[i32; 2]>,
    pub native_resolution: bool,
    pub fullscreen: bool,
    pub vsync: bool,
    /// With vsync, let a late frame tear rather than wait a whole refresh
    /// (where the driver supports it).
    pub adaptive_vsync: bool,
    /// Render with Metal on Macs (OpenGL otherwise). Other systems ignore it.
    pub metal: bool,
    pub anti_aliasing: u8,
    /// The arena's render resolution relative to the output, 0.5 to 2.0.
    pub render_scale: f32,
    /// Index into `upscale::UPSCALERS`.
    pub upscaler: u8,
    /// Contrast-adaptive sharpening strength, 0 to 1.
    pub sharpness: f32,
    pub fxaa: bool,
    pub shape_quality: u8,
    pub anisotropic_filtering: u8,
    pub camera_smoothing: f32,
    pub frame_cap: u32,
    /// Lower frame rates, and the integrated GPU on Macs that have two.
    pub battery_saver: bool,
    pub ui_scale: f32,
    pub effects: f32,
    pub shake: f32,
    pub reduced_motion: bool,
    pub colorblind: bool,
    pub colorblind_palette: crate::accessibility::VisionPalette,
    pub team_symbols: bool,
    pub high_contrast: bool,
    pub dark_arena: bool,
    pub theme_chosen: bool,
    pub master_volume: f32,
    pub effects_volume: f32,
    pub voice_volume: f32,
    pub auto_fire: bool,
    pub bot_difficulty: usize,
    /// The bosses a Boss Rush fights, by id; empty plays the classic six.
    pub boss_rush: Vec<String>,
    pub show_fps: bool,
    /// The scoreboard is folded away behind its tab.
    pub leaderboard_hidden: bool,
    pub skills_hidden: bool,
    pub bindings: [String; 6],
    pub games_played: u32,
    pub total_kills: u32,
    pub highest_score: u32,
    pub unlocked_achievements: Vec<String>,
    pub achievement_mode: tankyard_client::achievements::AchievementMode,
    pub practice_records: Vec<tankyard_client::practice::Record>,
    /// IDs of enabled packs, in load order. Older versions saved paths;
    /// `mod_library::migrate` converts them.
    pub enabled_mods: Vec<String>,
    /// Packs named with `--mod` replace the enabled list for one run and are
    /// never saved.
    #[serde(skip)]
    pub session_mods: Option<Vec<PathBuf>>,
    /// `--accept-mod-risk`: load `session_mods` without review, this run only.
    #[serde(skip)]
    pub session_mods_trusted: bool,
    /// Content digests of flagged packs the player reviewed and accepted.
    pub approved_mods: Vec<String>,
    pub community_server: CommunityServer,
}

/// A dedicated community server launched from the Host page.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CommunityServer {
    pub name: String,
    pub port: u16,
    pub max_players: u16,
    /// Players per lobby; 0 keeps everyone in one lobby.
    pub lobby_size: u16,
    pub bots: u16,
    pub password: String,
    /// Loopback WebSocket listener for a separately configured TLS proxy.
    pub websocket: bool,
}
impl Default for CommunityServer {
    fn default() -> Self {
        Self {
            name: "My Tank Yard server".into(),
            port: 5000,
            max_players: 24,
            lobby_size: 20,
            bots: 8,
            password: String::new(),
            websocket: false,
        }
    }
}
impl CommunityServer {
    pub fn clean(&mut self) {
        self.name = self
            .name
            .chars()
            .filter(|c| !c.is_control())
            .take(48)
            .collect();
        if self.name.trim().is_empty() {
            self.name = Self::default().name;
        }
        self.port = self.port.max(1024);
        self.max_players = self.max_players.clamp(2, 128);
        if self.lobby_size != 0 {
            self.lobby_size = self.lobby_size.clamp(2, self.max_players);
            // A server has at most sixteen lobbies.
            self.lobby_size = self.lobby_size.max(self.max_players.div_ceil(16));
        }
        self.bots = self.bots.min(48);
        let mut end = self.password.len().min(64);
        while !self.password.is_char_boundary(end) {
            end -= 1;
        }
        self.password.truncate(end);
    }
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            player_name: "Pilot".into(),
            auto_party_network: true,
            server_address: CENTRAL_SERVER.into(),
            favorites: vec![],
            recent_servers: vec![],
            favorite_sort: ServerSort::Saved,
            recent_sort: ServerSort::Saved,
            width: 1280,
            height: 800,
            window_position: None,
            native_resolution: false,
            fullscreen: false,
            vsync: true,
            adaptive_vsync: true,
            metal: true,
            anti_aliasing: 4,
            render_scale: 1.0,
            upscaler: 1,
            sharpness: 0.0,
            fxaa: false,
            shape_quality: 2,
            anisotropic_filtering: 1,
            camera_smoothing: 0.75,
            frame_cap: 0,
            battery_saver: false,
            ui_scale: 1.0,
            effects: 0.8,
            shake: 0.25,
            reduced_motion: false,
            colorblind: false,
            colorblind_palette: Default::default(),
            team_symbols: false,
            high_contrast: false,
            dark_arena: false,
            theme_chosen: false,
            master_volume: 0.65,
            effects_volume: 0.7,
            voice_volume: 0.8,
            auto_fire: false,
            bot_difficulty: 1,
            boss_rush: vec![],
            show_fps: false,
            leaderboard_hidden: false,
            skills_hidden: false,
            bindings: ["W", "S", "A", "D", "Space", "E"].map(str::to_owned),
            games_played: 0,
            total_kills: 0,
            highest_score: 0,
            unlocked_achievements: vec![],
            achievement_mode: Default::default(),
            practice_records: vec![],
            enabled_mods: vec![],
            session_mods: None,
            session_mods_trusted: false,
            approved_mods: vec![],
            community_server: CommunityServer::default(),
        }
    }
}
impl Settings {
    pub fn reset_preferences(&mut self) {
        *self = Self {
            player_name: std::mem::take(&mut self.player_name),
            server_address: std::mem::take(&mut self.server_address),
            favorites: std::mem::take(&mut self.favorites),
            recent_servers: std::mem::take(&mut self.recent_servers),
            boss_rush: std::mem::take(&mut self.boss_rush),
            window_position: self.window_position,
            theme_chosen: true,
            games_played: self.games_played,
            total_kills: self.total_kills,
            highest_score: self.highest_score,
            unlocked_achievements: std::mem::take(&mut self.unlocked_achievements),
            practice_records: std::mem::take(&mut self.practice_records),
            enabled_mods: std::mem::take(&mut self.enabled_mods),
            session_mods: self.session_mods.take(),
            session_mods_trusted: self.session_mods_trusted,
            approved_mods: std::mem::take(&mut self.approved_mods),
            community_server: std::mem::take(&mut self.community_server),
            ..Self::default()
        };
    }
    pub fn use_safe_graphics(&mut self) {
        self.native_resolution = false;
        self.fullscreen = false;
        self.width = 1280;
        self.height = 800;
        self.anti_aliasing = 1;
        self.anisotropic_filtering = 1;
        self.render_scale = 1.0;
        self.sharpness = 0.0;
        self.fxaa = false;
        // OpenGL is the long-standing renderer to fall back on.
        self.metal = false;
    }
    pub fn record_session(&mut self, tracker: &tankyard_client::achievements::Tracker) {
        let (rounds, kills) = tracker.session_totals();
        self.games_played = self.games_played.saturating_add(rounds);
        self.total_kills = self.total_kills.saturating_add(kills);
        self.highest_score = self.highest_score.max(tracker.highest_score());
    }
    pub fn path() -> PathBuf {
        ProjectDirs::from("org", "Tank Yard", "Tank Yard")
            .map(|p| p.config_dir().join("settings.json"))
            .unwrap_or_else(|| PathBuf::from("tankyard-settings.json"))
    }
    pub fn load() -> Self {
        let current = Self::path();
        let legacy = ProjectDirs::from("org", "Shellvector", "Shellvector")
            .map(|p| p.config_dir().join("settings.json"))
            .unwrap_or_else(|| PathBuf::from("shellvector-settings.json"));
        let path = if current.exists() { current } else { legacy };
        let mut value = tankyard_mods::read_bounded(&path)
            .ok()
            .and_then(|bytes| {
                let json: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
                let mut value: Self = serde_json::from_value(json.clone()).ok()?;
                // Existing installations have already chosen a preference.
                if json.get("theme_chosen").is_none() {
                    value.theme_chosen = true;
                }
                Some(value)
            })
            .unwrap_or_default();
        value.validate();
        value
    }
    pub fn save(&mut self) -> Result<(), String> {
        self.validate();
        let path = Self::path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        write_settings(&path, &bytes)
    }
    pub fn validate(&mut self) {
        self.bot_difficulty = self.bot_difficulty.min(3);
        let mut bosses = std::collections::HashSet::new();
        self.boss_rush.retain(|id| {
            tankyard_core::BossKind::from_id(id).is_some() && bosses.insert(id.clone())
        });
        let mut ids = std::collections::HashSet::new();
        self.practice_records.retain(|record| {
            tankyard_client::practice::CHALLENGES
                .iter()
                .any(|challenge| {
                    challenge.id == record.id
                        && record.best_ticks <= challenge.seconds * 60
                        && record.best_progress <= challenge.target()
                        && record.completed <= record.attempts
                })
                && ids.insert(record.id.clone())
        });
        self.practice_records
            .truncate(tankyard_client::practice::CHALLENGES.len());
        self.width = self.width.clamp(800, 7680);
        self.height = self.height.clamp(600, 4320);
        if self.window_position.is_some_and(|position| {
            position
                .into_iter()
                .any(|coordinate| !(-131072..=131072).contains(&coordinate))
        }) {
            self.window_position = None;
        }
        self.frame_cap = self.frame_cap.min(1000);
        if !matches!(self.anti_aliasing, 1 | 4 | 8) {
            self.anti_aliasing = 4;
        }
        // Typed values can be finer than the drag step. Keep their precision
        // when saving/reloading, subject to the renderer's supported range.
        self.render_scale = if self.render_scale.is_finite() {
            self.render_scale.clamp(0.5, 2.0)
        } else {
            1.0
        };
        self.upscaler = self.upscaler.min(crate::upscale::UPSCALERS.len() as u8 - 1);
        self.sharpness = if self.sharpness.is_finite() {
            self.sharpness.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.shape_quality = self.shape_quality.min(2);
        if !matches!(self.anisotropic_filtering, 1 | 2 | 4 | 8 | 16) {
            self.anisotropic_filtering = 1;
        }
        self.camera_smoothing = finite_clamp(self.camera_smoothing, 0.0, 1.0, 0.75);
        self.ui_scale = finite_clamp(self.ui_scale, 0.8, 1.4, 1.0);
        for value in [
            &mut self.effects,
            &mut self.shake,
            &mut self.master_volume,
            &mut self.effects_volume,
            &mut self.voice_volume,
        ] {
            *value = finite_clamp(*value, 0.0, 1.0, 0.5);
        }
        self.player_name = self
            .player_name
            .chars()
            .filter(|c| !c.is_control())
            .take(24)
            .collect();
        if self.player_name.trim().is_empty() {
            self.player_name = "Pilot".into();
        }
        self.server_address = clean_address(&self.server_address);
        clean_servers(&mut self.favorites, 32);
        clean_servers(&mut self.recent_servers, 12);
        self.unlocked_achievements.retain(|id| {
            tankyard_client::achievements::ACHIEVEMENTS
                .iter()
                .any(|achievement| achievement.id == id)
        });
        self.unlocked_achievements.sort_unstable();
        self.unlocked_achievements.dedup();
        self.enabled_mods
            .retain(|p| !p.is_empty() && p.len() <= 512 && !p.chars().any(char::is_control));
        let mut seen = std::collections::HashSet::new();
        self.enabled_mods.retain(|p| seen.insert(p.clone()));
        self.enabled_mods.truncate(tankyard_mods::MAX_MODS);
        let mut approved = std::collections::HashSet::new();
        self.approved_mods.retain_mut(|digest| {
            // Old approvals are still read so migration can bind them to
            // the SHA-256 of the matching installed pack.
            let valid = tankyard_mods::PackFiles::valid_digest(digest)
                || (digest.len() == 32 && digest.bytes().all(|b| b.is_ascii_hexdigit()));
            if valid {
                digest.make_ascii_lowercase();
            }
            valid && approved.insert(digest.clone())
        });
        let excess = self.approved_mods.len().saturating_sub(128);
        self.approved_mods.drain(..excess);
        self.community_server.clean();
        for (index, binding) in self.bindings.iter_mut().enumerate() {
            if key_from_name(binding).is_none() {
                *binding = Settings::default().bindings[index].clone();
            }
        }
    }
    pub fn remember_server(&mut self, address: &str) {
        let address = clean_address(address);
        if address.is_empty() {
            return;
        }
        self.recent_servers.retain(|s| !same_server(s, &address));
        self.recent_servers.insert(0, address);
        self.recent_servers.truncate(12);
    }
    pub fn add_favorite(&mut self, address: &str) -> Result<(), String> {
        let address = clean_address(address);
        if address.is_empty() {
            return Err("Enter a server address first.".into());
        }
        if self.favorites.iter().any(|s| same_server(s, &address)) {
            return Ok(());
        }
        if self.favorites.len() >= 32 {
            return Err("Favorites are full. Remove a saved server first.".into());
        }
        self.favorites.push(address);
        Ok(())
    }
    pub fn server_sort(&self, list: ServerList) -> ServerSort {
        match list {
            ServerList::Favorites => self.favorite_sort,
            ServerList::Recent => self.recent_sort,
        }
    }
    pub fn cycle_server_sort(&mut self, list: ServerList) {
        let sort = match list {
            ServerList::Favorites => &mut self.favorite_sort,
            ServerList::Recent => &mut self.recent_sort,
        };
        *sort = sort.next();
    }
    pub fn servers(&self, list: ServerList) -> &[String] {
        match list {
            ServerList::Favorites => &self.favorites,
            ServerList::Recent => &self.recent_servers,
        }
    }
    pub fn sorted_servers(&self, list: ServerList) -> Vec<String> {
        let mut result = self.servers(list).to_vec();
        match self.server_sort(list) {
            ServerSort::Saved => {}
            ServerSort::Address => result.sort_by_cached_key(|a| a.to_ascii_lowercase()),
            ServerSort::ReverseAddress => {
                result.sort_by_cached_key(|a| std::cmp::Reverse(a.to_ascii_lowercase()))
            }
        }
        result
    }
    pub fn remove_server(&mut self, list: ServerList, address: &str) {
        let servers = match list {
            ServerList::Favorites => &mut self.favorites,
            ServerList::Recent => &mut self.recent_servers,
        };
        servers.retain(|s| !same_server(s, address));
    }
    pub fn move_favorite(&mut self, address: &str, direction: isize) {
        if let Some(index) = self.favorites.iter().position(|s| same_server(s, address)) {
            let target = index
                .saturating_add_signed(direction)
                .min(self.favorites.len() - 1);
            self.favorites.swap(index, target);
            self.favorite_sort = ServerSort::Saved;
        }
    }
    pub fn key(&self, index: usize) -> KeyCode {
        key_from_name(&self.bindings[index]).unwrap_or(KeyCode::Space)
    }
}
fn clean_servers(servers: &mut Vec<String>, limit: usize) {
    let mut seen = std::collections::HashSet::new();
    for address in servers.iter_mut() {
        *address = clean_address(address);
    }
    servers.retain(|address| !address.is_empty() && seen.insert(server_key(address)));
    servers.truncate(limit);
}
pub fn same_server(a: &str, b: &str) -> bool {
    server_key(a) == server_key(b)
}
fn server_key(value: &str) -> String {
    let value = value.trim();
    let (scheme, rest) = value
        .split_once("://")
        .map_or((String::new(), value), |(scheme, rest)| {
            (format!("{}://", scheme.to_ascii_lowercase()), rest)
        });
    let (authority, path) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    // Hosts are case insensitive; WebSocket paths and query strings are not.
    format!("{scheme}{}{path}", authority.to_ascii_lowercase())
}
fn clean_address(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(128)
        .collect()
}
// Settings may hold a community server password. A new private temporary
// file avoids following stale temp-file links and replaces the saved profile
// only after the complete write succeeds.
fn write_settings(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temporary = path.with_extension(format!("json.{}.{stamp}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary).map_err(|e| e.to_string())?;
    let result = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = result.and_then(|()| std::fs::rename(&temporary, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|e| e.to_string())
}

fn finite_clamp(value: f32, lo: f32, hi: f32, default: f32) -> f32 {
    if value.is_finite() {
        value.clamp(lo, hi)
    } else {
        default
    }
}
pub fn key_from_name(name: &str) -> Option<KeyCode> {
    Some(match name {
        "W" => KeyCode::W,
        "S" => KeyCode::S,
        "A" => KeyCode::A,
        "D" => KeyCode::D,
        "E" => KeyCode::E,
        "Q" => KeyCode::Q,
        "R" => KeyCode::R,
        "F" => KeyCode::F,
        "Z" => KeyCode::Z,
        "X" => KeyCode::X,
        "C" => KeyCode::C,
        "V" => KeyCode::V,
        "I" => KeyCode::I,
        "J" => KeyCode::J,
        "K" => KeyCode::K,
        "L" => KeyCode::L,
        "Up" => KeyCode::Up,
        "Down" => KeyCode::Down,
        "Left" => KeyCode::Left,
        "Right" => KeyCode::Right,
        "Space" => KeyCode::Space,
        "LeftShift" => KeyCode::LeftShift,
        "LeftControl" => KeyCode::LeftControl,
        _ => return None,
    })
}
pub fn bindable_pressed() -> Option<String> {
    [
        "W",
        "S",
        "A",
        "D",
        "E",
        "Q",
        "R",
        "F",
        "Z",
        "X",
        "C",
        "V",
        "I",
        "J",
        "K",
        "L",
        "Up",
        "Down",
        "Left",
        "Right",
        "Space",
        "LeftShift",
        "LeftControl",
    ]
    .into_iter()
    .find(|name| macroquad::prelude::is_key_pressed(key_from_name(name).unwrap()))
    .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restoring_preferences_keeps_identity_servers_mods_and_earned_progress() {
        let mut settings: Settings = serde_json::from_str(r#"{
            "player_name":"Mira","server_address":"arena.example:5000",
            "favorites":["favorite.example:5000"],"recent_servers":["recent.example:5000"],
            "window_position":[-1800,75],"enabled_mods":["mods/fast_arena"],
            "games_played":12,"total_kills":55,"highest_score":9000,
            "unlocked_achievements":["meet_central_owner"],
            "practice_records":[{"id":"shape_sprint","attempts":3,"completed":1,"best_ticks":2400,"best_progress":500}],
            "width":1920,"height":1080,"fullscreen":true,"native_resolution":true,
            "ui_scale":1.4,"master_volume":0.0,"colorblind":true,"high_contrast":true,
            "reduced_motion":true,"auto_fire":true,"dark_arena":true,
            "bindings":["Up","Down","Left","Right","Q","R"]
        }"#).unwrap();
        let before = serde_json::to_value(&settings).unwrap();
        settings.reset_preferences();
        settings.validate();
        let after = serde_json::to_value(&settings).unwrap();
        let defaults = Settings::default();
        assert_eq!(
            (settings.width, settings.height),
            (defaults.width, defaults.height)
        );
        assert_eq!(settings.bindings, defaults.bindings);
        assert_eq!(settings.ui_scale, defaults.ui_scale);
        assert_eq!(settings.master_volume, defaults.master_volume);
        assert!(!settings.fullscreen && !settings.native_resolution && !settings.auto_fire);
        assert!(
            !settings.colorblind
                && !settings.high_contrast
                && !settings.reduced_motion
                && !settings.dark_arena
        );
        assert!(settings.theme_chosen);
        for field in [
            "player_name",
            "server_address",
            "favorites",
            "recent_servers",
            "window_position",
            "enabled_mods",
            "games_played",
            "total_kills",
            "highest_score",
            "unlocked_achievements",
            "practice_records",
        ] {
            assert_eq!(before[field], after[field], "{field}");
        }
    }

    #[test]
    fn profile_records_only_observed_player_progress_even_without_a_final_snapshot() {
        use crate::session::{Engine, Session};
        use tankyard_content::Content;
        use tankyard_core::{PlayerInput, WorldConfig};

        let mut settings = Settings::default();
        settings.record_session(&tankyard_client::achievements::Tracker::default());
        assert_eq!(
            (
                settings.games_played,
                settings.total_kills,
                settings.highest_score
            ),
            (0, 0, 0)
        );
        let mut session = Session::offline(
            WorldConfig {
                target_count: 0,
                ..Default::default()
            },
            1,
            "Pilot",
        );
        if let Engine::Offline(local) = &mut session.engine {
            for tank in &mut local.world.tanks {
                tank.kills = if tank.bot { 100 } else { 2 };
                tank.score = if tank.bot { 50_000 } else { 500 };
            }
        }
        session.tick(PlayerInput::default(), &Content::builtin());
        session.display = None;
        settings.record_session(&session.achievement_tracker);
        assert_eq!(
            (
                settings.games_played,
                settings.total_kills,
                settings.highest_score
            ),
            (1, 2, 500)
        );
    }

    #[test]
    fn old_profiles_keep_safe_defaults() {
        let mut settings: Settings = serde_json::from_str(
            r#"{"player_name":"Old pilot","width":0,"master_volume":4.0,"future_option":true}"#,
        )
        .unwrap();
        settings.validate();
        assert_eq!(settings.player_name, "Old pilot");
        assert_eq!(settings.width, 800);
        assert_eq!(settings.master_volume, 1.0);
        assert_eq!(settings.bindings[0], "W");
        assert!(!settings.dark_arena);
        assert!(settings.unlocked_achievements.is_empty());
        assert!(settings.practice_records.is_empty());
    }

    #[test]
    fn accessibility_choices_round_trip_and_old_colorblind_profiles_keep_their_palette() {
        let old: Settings = serde_json::from_str(r#"{"colorblind":true}"#).unwrap();
        assert!(old.colorblind);
        assert_eq!(
            old.colorblind_palette,
            crate::accessibility::VisionPalette::RedGreen
        );
        assert!(!old.team_symbols);
        for palette in crate::accessibility::VisionPalette::ALL {
            let settings = Settings {
                colorblind_palette: palette,
                team_symbols: true,
                ..Default::default()
            };
            let saved = serde_json::to_string(&settings).unwrap();
            let loaded: Settings = serde_json::from_str(&saved).unwrap();
            assert_eq!(loaded.colorblind_palette, palette);
            assert!(loaded.team_symbols);
        }
        let unknown: Settings = serde_json::from_str(
            r#"{"colorblind_palette":"future_palette","player_name":"Pilot"}"#,
        )
        .unwrap();
        assert_eq!(
            unknown.colorblind_palette,
            crate::accessibility::VisionPalette::RedGreen
        );
        assert_eq!(unknown.player_name, "Pilot");
    }

    #[test]
    fn practice_records_round_trip_and_reject_invalid_or_duplicate_entries() {
        let mut settings: Settings = serde_json::from_str(
            r#"{"practice_records":[
            {"id":"shape_sprint","attempts":3,"completed":1,"best_ticks":2400,"best_progress":500},
            {"id":"shape_sprint","attempts":7,"completed":2,"best_ticks":2000,"best_progress":500},
            {"id":"unknown","attempts":1,"completed":0,"best_ticks":0,"best_progress":0},
            {"id":"drone_drill","attempts":1,"completed":2,"best_ticks":60,"best_progress":1500},
            {"id":"skirmish","attempts":1,"completed":0,"best_ticks":0,"best_progress":999}
        ]}"#,
        )
        .unwrap();
        settings.validate();
        assert_eq!(settings.practice_records.len(), 1);
        assert_eq!(settings.practice_records[0].attempts, 3);
        let loaded: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(loaded.practice_records[0].best_ticks, 2400);
        assert_eq!(loaded.games_played, 0);
    }

    #[test]
    fn validation_bounds_numbers_and_unicode_without_panicking() {
        let mut settings = Settings {
            ui_scale: f32::NAN,
            effects: f32::INFINITY,
            player_name: "\n\t".into(),
            server_address: "界".repeat(200),
            favorites: vec![" \n ".into()],
            ..Default::default()
        };
        settings.bindings[0] = "invalid-key".into();
        settings.validate();
        assert_eq!(settings.ui_scale, 1.0);
        assert!(settings.effects.is_finite());
        assert_eq!(settings.player_name, "Pilot");
        assert_eq!(settings.server_address.chars().count(), 128);
        assert!(settings.favorites.is_empty());
        assert_eq!(settings.key(0), KeyCode::W);
    }

    #[test]
    fn community_password_limits_preserve_unicode_boundaries() {
        for password in [
            "界".repeat(32),
            "🙂".repeat(24),
            format!("{}🙂tail", "a".repeat(63)),
            "ascii".into(),
        ] {
            let mut config = CommunityServer {
                password: password.clone(),
                ..Default::default()
            };
            config.clean();
            assert!(config.password.len() <= 64);
            assert!(password.starts_with(&config.password));
            let next = password[config.password.len()..].chars().next();
            assert!(next.is_none_or(|c| config.password.len() + c.len_utf8() > 64));
        }
    }

    #[test]
    fn precise_render_scale_survives_profile_validation_and_round_trip() {
        let mut settings = Settings {
            render_scale: 1.23,
            ..Default::default()
        };
        settings.validate();
        let mut loaded: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        loaded.validate();
        assert_eq!(loaded.render_scale, 1.23);
    }

    #[test]
    fn profile_writes_are_private_atomic_and_remove_failed_temporaries() {
        let root = std::env::temp_dir().join(format!(
            "tankyard-settings-write-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("settings.json");
        std::fs::write(&path, b"old profile").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        write_settings(&path, br#"{"width":1280}"#).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), br#"{"width":1280}"#);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let blocked = root.join("cannot-replace-directory");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("keep.txt"), b"keep").unwrap();
        assert!(write_settings(&blocked, b"incomplete").is_err());
        assert_eq!(std::fs::read(blocked.join("keep.txt")).unwrap(), b"keep");
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            2,
            "failed writes must clean their own temporary file"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn default_server_is_central_and_saved_manual_addresses_are_preserved() {
        assert_eq!(Settings::default().server_address, CENTRAL_SERVER);
        assert_eq!(
            tankyard_server::websocket::websocket_url(CENTRAL_SERVER),
            Some("wss://tankyard.kokonico.me".into())
        );
        let mut saved: Settings =
            serde_json::from_str(r#"{"server_address":"127.0.0.1:5000"}"#).unwrap();
        saved.validate();
        assert_eq!(saved.server_address, "127.0.0.1:5000");
    }

    #[test]
    fn recent_servers_are_unique_and_bounded() {
        let mut settings = Settings::default();
        for index in 0..25 {
            settings.remember_server(&format!("192.168.1.{index}:5000"));
        }
        settings.remember_server("192.168.1.24:5000");
        assert_eq!(settings.recent_servers.len(), 12);
        assert_eq!(settings.recent_servers[0], "192.168.1.24:5000");
        assert_eq!(
            settings
                .recent_servers
                .iter()
                .filter(|s| s.as_str() == "192.168.1.24:5000")
                .count(),
            1
        );
    }

    #[test]
    fn saved_server_migration_deduplicates_before_limits_and_keeps_lists_independent() {
        let mut settings: Settings = serde_json::from_str(
            r#"{
            "favorites":[" Arena.Example:5000 ","arena.example:5000","  ","other:5000"],
            "recent_servers":["arena.example:5000"," recent:5000 ","RECENT:5000"]
        }"#,
        )
        .unwrap();
        settings.validate();
        assert_eq!(settings.favorites, ["Arena.Example:5000", "other:5000"]);
        assert_eq!(
            settings.recent_servers,
            ["arena.example:5000", "recent:5000"]
        );
        settings.remove_server(ServerList::Recent, "ARENA.EXAMPLE:5000");
        assert_eq!(settings.favorites.len(), 2);
        assert_eq!(settings.recent_servers, ["recent:5000"]);
        settings.remove_server(ServerList::Favorites, "arena.example:5000");
        assert_eq!(settings.favorites, ["other:5000"]);
    }

    #[test]
    fn server_sorting_persists_without_rewriting_connection_recency() {
        let mut settings = Settings::default();
        for address in ["zeta:5000", "Alpha:5000", "beta:5000"] {
            settings.add_favorite(address).unwrap();
            settings.remember_server(address);
        }
        settings.cycle_server_sort(ServerList::Recent);
        assert_eq!(
            settings.sorted_servers(ServerList::Recent),
            ["Alpha:5000", "beta:5000", "zeta:5000"]
        );
        assert_eq!(settings.recent_servers[0], "beta:5000");
        settings.cycle_server_sort(ServerList::Favorites);
        settings.cycle_server_sort(ServerList::Favorites);
        assert_eq!(
            settings.sorted_servers(ServerList::Favorites),
            ["zeta:5000", "beta:5000", "Alpha:5000"]
        );
        let loaded: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(loaded.favorite_sort, ServerSort::ReverseAddress);
        assert_eq!(loaded.recent_sort, ServerSort::Address);
        settings.remember_server(" ALPHA:5000 ");
        assert_eq!(
            settings.recent_servers,
            ["ALPHA:5000", "beta:5000", "zeta:5000"]
        );
    }

    #[test]
    fn server_deduplication_preserves_case_sensitive_websocket_paths_and_queries() {
        let mut settings = Settings::default();
        for address in [
            "wss://Arena.example/Room?room=A",
            "wss://arena.EXAMPLE/Room?room=A",
            "wss://arena.example/room?room=A",
            "wss://arena.example/Room?room=a",
        ] {
            settings.add_favorite(address).unwrap();
            settings.remember_server(address);
        }
        settings.validate();
        assert_eq!(settings.favorites.len(), 3);
        assert_eq!(settings.recent_servers.len(), 3);
        settings.remove_server(ServerList::Favorites, "wss://ARENA.EXAMPLE/Room?room=A");
        assert_eq!(settings.favorites.len(), 2);
        assert!(
            settings
                .favorites
                .iter()
                .any(|s| s.ends_with("room?room=A"))
        );
        assert!(
            settings
                .favorites
                .iter()
                .any(|s| s.ends_with("Room?room=a"))
        );
    }

    #[test]
    fn favorite_reordering_handles_bounds_capacity_and_empty_addresses() {
        let mut settings = Settings::default();
        assert!(settings.add_favorite(" \n").is_err());
        for i in 0..32 {
            settings.add_favorite(&format!("arena-{i}:5000")).unwrap();
        }
        assert!(settings.add_favorite("extra:5000").is_err());
        assert!(settings.add_favorite(" ARENA-0:5000 ").is_ok());
        settings.move_favorite("arena-0:5000", -1);
        settings.move_favorite("arena-31:5000", 1);
        settings.move_favorite("arena-2:5000", -1);
        assert_eq!(settings.favorites[1], "arena-2:5000");
        assert_eq!(settings.favorite_sort, ServerSort::Saved);
        settings.remove_server(ServerList::Favorites, "arena-31:5000");
        settings.add_favorite("extra:5000").unwrap();
        assert_eq!(settings.favorites.len(), 32);
    }

    #[test]
    fn achievement_profile_discards_unknown_ids_and_duplicates() {
        let mut settings: Settings = serde_json::from_str(
            r#"{"unlocked_achievements":["first_kill","unknown","first_kill","level_45"]}"#,
        )
        .unwrap();
        settings.validate();
        assert_eq!(settings.unlocked_achievements, ["first_kill", "level_45"]);
        let saved = serde_json::to_string(&settings).unwrap();
        let loaded: Settings = serde_json::from_str(&saved).unwrap();
        assert_eq!(loaded.unlocked_achievements, settings.unlocked_achievements);
        assert_eq!(
            loaded.achievement_mode,
            tankyard_client::achievements::AchievementMode::PerMatch
        );
    }
}
