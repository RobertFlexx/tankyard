use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::OnceLock,
    time::{Duration, Instant},
};
use tankyard_client::achievements::Tracker;
use tankyard_content::Content;
use tankyard_core::{
    BossKind, DT, EntityId, GameEvent, Mode, PlayerInput, Snapshot, Tank, V2, WorldConfig,
    physics::predict_tank,
};
use tankyard_server::bot_memory::SharedKnowledge;
use tankyard_server::{HostedServer, LocalSession, NetworkClient, ServerSettings};

/// What bots learn in offline and hosted games: which tanks earn the most,
/// which beat which, and their pooled networks. It lives in the game's data
/// folder, so bots keep improving from one session to the next.
fn bot_memory() -> &'static (PathBuf, SharedKnowledge) {
    static MEMORY: OnceLock<(PathBuf, SharedKnowledge)> = OnceLock::new();
    MEMORY.get_or_init(|| {
        // Tests never touch the player's real memory.
        let path = if cfg!(test) {
            PathBuf::new()
        } else {
            directories::ProjectDirs::from("org", "Tank Yard", "Tank Yard")
                .map(|p| p.data_dir().join("bot-memory.json"))
                .unwrap_or_default()
        };
        let memory = tankyard_server::bot_memory::load(&path, &Content::builtin());
        (path, memory)
    })
}

fn save_bot_memory() {
    let (path, memory) = bot_memory();
    if let Err(error) = tankyard_server::bot_memory::save(path, memory) {
        log::warn!("Couldn't save bot memory to {}: {error}", path.display());
    }
}

pub enum Engine {
    Offline(Box<LocalSession>),
    Online {
        client: Box<NetworkClient>,
        host: Option<HostedServer>,
    },
}
pub struct Session {
    /// When this game last saved bot memory, for games whose bots learn into
    /// it.
    bot_memory_saved: Option<Instant>,
    pub party_invite: Option<tankyard_server::party::Invite>,
    pub party_network: String,
    party_discovery: Option<tankyard_client::party_network::Discovery>,
    party_relay: Option<tankyard_server::party_relay::HostedRelay>,
    party_relay_ready: Option<bool>,
    party_manual_address: bool,
    pub practice: Option<tankyard_client::practice::Run>,
    pub engine: Engine,
    /// Whether staff identity proofs go to this server without asking; see
    /// [`trusted_address`].
    pub staff_trusted: bool,
    pub player: EntityId,
    pub spectating: Option<EntityId>,
    spectating_round: u32,
    pub display: Option<Snapshot>,
    pub failure: Option<String>,
    pub notice: Option<String>,
    pub action_result: Option<(bool, String)>,
    pub events: Vec<GameEvent>,
    predicted: Option<Tank>,
    predicted_tick: u64,
    pending: VecDeque<PlayerInput>,
    correction: V2,
    received_tick: Option<(u32, u64)>,
    received_at: f64,
    render_time: f32,
    /// The latest snapshot's walls where map logic has moved them, and the
    /// group poses that put them there, for prediction.
    walls_now: Vec<tankyard_core::Rect>,
    poses_now: tankyard_content::GroupPoses,
    /// Bodies where the predicted tank has pushed them, one per map body,
    /// and the walls with them there: what the next input predicts against.
    bodies_ahead: Vec<tankyard_core::BodyState>,
    walls_ahead: Vec<tankyard_core::Rect>,
    /// Bodies the predicted tank pushes, or pushed and the server has yet to
    /// settle, as a group mask. They're drawn where prediction has them.
    pushing: u32,
    /// Offline, where bodies were a tick ago and in which round, so they're
    /// drawn between ticks like tanks.
    bodies_before: (u32, Vec<tankyard_content::BodyPose>),
    pub previous_positions: HashMap<EntityId, (V2, f32)>,
    /// How far from its true place each boss was drawn when the latest
    /// snapshot arrived, eased away rather than jumped.
    boss_error: HashMap<EntityId, V2>,
    /// Where the old timeline had each boss as the latest snapshot arrived.
    boss_drawn: Vec<(EntityId, V2)>,
    /// The snapshot spacing the display blended over last frame, in seconds.
    shown_interval: f64,
    pub ticks: u64,
    pub dropped_ticks: u64,
    pub achievement_tracker: Tracker,
    pub bundle: tankyard_mods::GameBundle,
    pub bundle_revision: u64,
    owner_registered: bool,
    host_request: Option<std::sync::mpsc::Receiver<String>>,
}
impl Session {
    pub fn set_party_address(&mut self, address: std::net::SocketAddr) {
        if let Some(invite) = &mut self.party_invite {
            if invite.address != address {
                self.party_manual_address = true;
                invite.relay = None;
                // Keep the existing tunnel alive for members who already use
                // it. Editing the invite only changes how future guests join.
            }
            invite.address = address;
        }
    }
    pub fn party_network_status(&self) -> String {
        if self.party_manual_address
            && let Some(invite) = &self.party_invite
        {
            return format!(
                "Direct invite: {}. Allow incoming UDP and forward this port for internet guests. Existing members stay connected.",
                invite.address
            );
        }
        match self.party_relay_ready {
            Some(true) => {
                "Internet relay ready · no port forwarding needed. The match runs on your computer."
                    .into()
            }
            Some(false) => format!("Internet relay unavailable. {}", self.party_network),
            None => self.party_network.clone(),
        }
    }
    pub fn practice(index: usize, name: &str, seed: u64) -> Result<Self, String> {
        let challenge = *tankyard_client::practice::CHALLENGES
            .get(index)
            .ok_or("Choose a practice challenge.")?;
        let mut local = LocalSession::new(challenge.config(seed), challenge.bots);
        // Records compare runs, so trial bots keep one fixed difficulty.
        local.bots.adaptive = false;
        let player = local.world.add_player(name, false);
        if local.world.config.mode == tankyard_core::Mode::Sandbox {
            let ids = local
                .world
                .tanks
                .iter()
                .map(|tank| tank.id)
                .collect::<Vec<_>>();
            for id in ids {
                local.world.sandbox_class(id, challenge.class);
                local.world.sandbox_level(id, challenge.level);
            }
        }
        if matches!(challenge.id, "parry_lab" | "stasis_lab" | "trap_fort") {
            let class = if challenge.id == "stasis_lab" {
                "gunner"
            } else {
                "bulwark"
            };
            let bots: Vec<_> = local
                .world
                .tanks
                .iter()
                .filter(|t| t.bot)
                .map(|t| t.id)
                .collect();
            for bot in bots {
                local.world.sandbox_class(bot, class);
                local.world.sandbox_level(bot, challenge.level);
            }
        }
        if let Some(kind) = challenge.boss() {
            let center = local.world.config.bounds().center();
            let spawn = local
                .world
                .tanks
                .iter()
                .find(|t| t.id == player)
                .map_or(center, |t| t.pos);
            let near = spawn + (center - spawn).normalized() * 460.;
            if local.world.spawn_boss_near(kind, near) == 0 && local.world.spawn_boss(kind) == 0 {
                return Err("Could not place the practice boss.".into());
            }
        }
        if challenge.boss().is_some()
            || matches!(challenge.id, "parry_lab" | "stasis_lab" | "trap_fort")
        {
            for index in [6, 5, 4, 3, 7, 0, 1, 2] {
                while local.world.upgrade_stat(player, index) {}
            }
        }
        if challenge.id == "drone_drill" {
            for index in [6, 5, 4, 3, 7, 1, 0] {
                while local.world.upgrade_stat(player, index) {}
            }
        }
        let snapshot = local.world.display_snapshot();
        let run = tankyard_client::practice::Run::new(index, &snapshot, player)
            .ok_or("Could not start practice.")?;
        let mut session = Self::create(Engine::Offline(Box::new(local)), player, Some(snapshot));
        session.practice = Some(run);
        Ok(session)
    }
    pub fn offline(config: WorldConfig, bots: usize, name: &str) -> Self {
        let mut local = LocalSession::new(config, bots);
        local.bots.share_knowledge(bot_memory().1.clone());
        let id = local.world.add_player(name, false);
        let snapshot = local.world.display_snapshot();
        let mut session = Self::create(Engine::Offline(Box::new(local)), id, Some(snapshot));
        session.bot_memory_saved = Some(Instant::now());
        session
    }
    /// A workshop playtest, starting at `start` when it has room for a tank.
    pub fn editor(
        mut config: WorldConfig,
        loaded: tankyard_mods::LoadedMods,
        name: &str,
        start: Option<V2>,
    ) -> Result<Self, String> {
        config.mode_name = Some("Workshop playtest".into());
        let mut local = LocalSession::with_mods(config, 2, loaded)?;
        let id = local.world.add_player(name, false);
        local.world.sandbox_level(id, tankyard_core::MAX_LEVEL);
        let world = &mut local.world;
        if let Some(at) = start
            && let Some(index) = world.tanks.iter().position(|t| t.id == id)
            && let Some(clear) = tankyard_core::physics::clear_circle_position(
                at,
                world.tanks[index].radius,
                world.config.bounds(),
                &world.walls,
            )
        {
            world.tanks[index].pos = clear;
        }
        let snapshot = local.world.display_snapshot();
        Ok(Self::create(
            Engine::Offline(Box::new(local)),
            id,
            Some(snapshot),
        ))
    }
    pub fn offline_modded(
        config: WorldConfig,
        bots: usize,
        name: &str,
        paths: &[tankyard_mods::PackSource],
    ) -> Result<Self, String> {
        let loaded = crate::mod_library::load(paths)?;
        let mut local = LocalSession::with_mods(config, bots, loaded)?;
        let id = local.world.add_player(name, false);
        let snapshot = local.world.display_snapshot();
        Ok(Self::create(
            Engine::Offline(Box::new(local)),
            id,
            Some(snapshot),
        ))
    }
    pub fn join(
        address: &str,
        name: &str,
        password: &str,
        lobby: Option<u8>,
    ) -> Result<Self, String> {
        let invite = address
            .starts_with("tankyard://party/")
            .then(|| tankyard_server::party::Invite::parse(address))
            .transpose()
            .map_err(|e| e.to_string())?;
        let mut client =
            NetworkClient::connect(address, name, password).map_err(|e| e.to_string())?;
        if let Some(lobby) = lobby {
            client.prefer_arena(lobby);
        }
        let mut session = Self::create(
            Engine::Online {
                client: Box::new(client),
                host: None,
            },
            0,
            None,
        );
        session.party_invite = invite;
        session.staff_trusted = trusted_address(address);
        Ok(session)
    }
    pub fn party(
        config: WorldConfig,
        slots: usize,
        starting_level: u8,
        name: &str,
        difficulty: &str,
        mods: Vec<tankyard_mods::PackSource>,
        automatic_network: bool,
    ) -> Result<Self, String> {
        let invite = tankyard_server::party::Invite::create(std::net::SocketAddr::new(
            tankyard_server::party::local_ip(),
            5000,
        ));
        let mut settings = ServerSettings {
            allow_sandbox: true,
            world: config,
            name: format!("{}'s party", name.chars().take(21).collect::<String>()),
            max_players: 8,
            bot_count: 0,
            adaptive_bots: false,
            party: Some(invite.settings(slots)),
            map_rotation_seconds: 0,
            creator_admin: Some(false),
            ban_file: String::new(),
            difficulty: tankyard_server::difficulty_from_name(difficulty)?,
            mods,
            ..Default::default()
        };
        settings
            .party
            .as_mut()
            .expect("party settings")
            .starting_level = starting_level;
        settings.world.modded |= starting_level > 1;
        let host = HostedServer::start(settings.clone())
            .or_else(|original| {
                // Retry on an OS-assigned port if the preferred port is occupied.
                // Preserve the original error when the failure wasn't the port.
                settings.bind = "0.0.0.0:0".into();
                HostedServer::start(settings).map_err(|_| original)
            })
            .map_err(|error| error.to_string())?;
        let mut invite = invite;
        invite.address.set_port(host.address.port());
        let discovery = automatic_network
            .then(|| tankyard_client::party_network::Discovery::start(invite.address));
        let mut local_invite = invite.clone();
        local_invite
            .address
            .set_ip(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
        let client =
            NetworkClient::connect(&local_invite.link(), name, "").map_err(|e| e.to_string())?;
        let relay = automatic_network
            .then(|| {
                tankyard_server::party_relay::HostedRelay::start(
                    local_invite.address,
                    invite.settings(slots).public_key,
                )
            })
            .and_then(Result::ok);
        let mut session = Self::create(
            Engine::Online {
                client: Box::new(client),
                host: Some(host),
            },
            0,
            None,
        );
        session.party_invite = Some(invite);
        session.party_discovery = discovery;
        session.party_relay = relay;
        session.party_network = if automatic_network {
            "Finding your public IP and checking automatic UDP forwarding…".into()
        } else {
            let address = session.party_invite.as_ref().expect("party invite").address;
            format!(
                "Manual internet setup. Enter your public IP:PORT and forward UDP {} to {address}. For LAN play, use {address}.",
                address.port()
            )
        };
        Ok(session)
    }
    /// HUD widgets that behavior mods show this player.
    pub fn mod_hud(&self) -> std::borrow::Cow<'_, [tankyard_mods::HudWidget]> {
        match &self.engine {
            Engine::Offline(local) => local.world.hud_for(self.player).into(),
            Engine::Online { client, .. } => client.mod_hud.as_slice().into(),
        }
    }
    pub fn map_remaining(&self) -> Option<u32> {
        match &self.engine {
            Engine::Online { client, .. } => client.map_rotation.map(|(remaining, received)| {
                remaining.saturating_sub(received.elapsed().as_secs() as u32)
            }),
            _ => None,
        }
    }
    pub fn join_token(
        path: &std::path::Path,
        name: &str,
        password: &str,
        credential: Option<String>,
    ) -> Result<Self, String> {
        let token =
            tankyard_server::accounts::load_connection_token(path).map_err(|e| e.to_string())?;
        let client = NetworkClient::connect_authenticated(token, name, password, credential)
            .map_err(|e| e.to_string())?;
        Ok(Self::create(
            Engine::Online {
                client: Box::new(client),
                host: None,
            },
            0,
            None,
        ))
    }
    pub fn host(
        config: WorldConfig,
        bots: usize,
        name: &str,
        password: &str,
        mods: Vec<tankyard_mods::PackSource>,
        difficulty: &str,
    ) -> Result<Self, String> {
        let sandbox = config.mode == tankyard_core::Mode::Sandbox;
        let settings = ServerSettings {
            world: config,
            bot_count: bots,
            password: password.into(),
            name: format!("{}'s arena", name.chars().take(21).collect::<String>()),
            allow_sandbox: sandbox,
            difficulty: tankyard_server::difficulty_from_name(difficulty)?,
            mods,
            ..Default::default()
        };
        let host = HostedServer::start_sharing(settings, Some(bot_memory().1.clone()))
            .map_err(|e| e.to_string())?;
        let address = format!("127.0.0.1:{}", host.address.port());
        let client = NetworkClient::connect(&address, name, password).map_err(|e| e.to_string())?;
        let mut session = Self::create(
            Engine::Online {
                client: Box::new(client),
                host: Some(host),
            },
            0,
            None,
        );
        session.bot_memory_saved = Some(Instant::now());
        Ok(session)
    }
    fn create(engine: Engine, player: EntityId, display: Option<Snapshot>) -> Self {
        let bundle = match &engine {
            Engine::Offline(local) => local.bundle.clone(),
            Engine::Online { client, .. } => client.bundle.clone(),
        };
        let bundle_revision = bundle.fingerprint();
        let mut achievement_tracker = Tracker::default();
        if let Engine::Offline(local) = &engine {
            achievement_tracker.observe_world(&local.world, player);
        }
        Self {
            practice: None,
            bot_memory_saved: None,
            staff_trusted: matches!(engine, Engine::Online { host: Some(_), .. }),
            party_invite: None,
            party_network: String::new(),
            party_discovery: None,
            party_relay: None,
            party_relay_ready: None,
            party_manual_address: false,
            engine,
            player,
            spectating: None,
            spectating_round: 0,
            display,
            failure: None,
            notice: None,
            action_result: None,
            events: Vec::with_capacity(512),
            predicted: None,
            predicted_tick: 0,
            pending: VecDeque::with_capacity(256),
            correction: V2::ZERO,
            received_tick: None,
            received_at: 0.0,
            render_time: 0.0,
            walls_now: Vec::new(),
            poses_now: Default::default(),
            bodies_ahead: Vec::new(),
            walls_ahead: Vec::new(),
            pushing: 0,
            bodies_before: (0, Vec::new()),
            previous_positions: HashMap::new(),
            boss_error: HashMap::new(),
            boss_drawn: Vec::new(),
            shown_interval: 0.05,
            ticks: 0,
            dropped_ticks: 0,
            achievement_tracker,
            bundle,
            bundle_revision,
            owner_registered: false,
            host_request: None,
        }
    }
    pub fn offline_mode(&self) -> bool {
        matches!(self.engine, Engine::Offline(_))
    }
    pub fn sync_spectating(&mut self) {
        let Some(snapshot) = &self.display else {
            return;
        };
        if self.spectating_round != snapshot.match_state.round {
            self.spectating = None;
            self.spectating_round = snapshot.match_state.round;
        }
        let target = tankyard_core::spectator_target(
            &snapshot.tanks,
            self.player,
            self.spectating,
            snapshot.config.mode,
        )
        .map(|tank| tank.id);
        self.set_spectating(target);
    }
    fn set_spectating(&mut self, target: Option<EntityId>) {
        if target != self.spectating {
            // Retry on the next frame if the reliable control queue is full.
            if let Engine::Online { client, .. } = &mut self.engine
                && target.is_some()
                && !client.spectate(target)
            {
                return;
            }
            self.spectating = target;
        }
    }
    /// Watch `target` if the local player is dead and may watch them.
    pub fn watch(&mut self, target: EntityId) {
        let Some(snapshot) = &self.display else {
            return;
        };
        let allowed = snapshot
            .tanks
            .iter()
            .find(|t| t.id == self.player)
            .zip(snapshot.tanks.iter().find(|t| t.id == target))
            .is_some_and(|(viewer, target)| {
                tankyard_core::can_spectate(viewer, target, snapshot.config.mode)
            });
        if allowed {
            self.set_spectating(Some(target));
        }
    }
    pub fn cycle_spectating(&mut self, direction: i8) {
        let Some(snapshot) = &self.display else {
            return;
        };
        let Some(viewer) = snapshot.tanks.iter().find(|t| t.id == self.player) else {
            return;
        };
        let mut candidates: Vec<_> = snapshot
            .tanks
            .iter()
            .filter(|target| tankyard_core::can_spectate(viewer, target, snapshot.config.mode))
            .map(|t| t.id)
            .collect();
        candidates.sort_unstable();
        if candidates.is_empty() {
            self.set_spectating(None);
            return;
        }
        let index = candidates
            .iter()
            .position(|id| Some(*id) == self.spectating)
            .unwrap_or(0);
        let next = if direction < 0 {
            (index + candidates.len() - 1) % candidates.len()
        } else {
            (index + 1) % candidates.len()
        };
        self.set_spectating(Some(candidates[next]));
    }
    pub fn flush_network(&mut self) {
        if let Engine::Online { client, .. } = &mut self.engine
            && let Err(error) = client.flush()
        {
            self.failure = Some(error.to_string());
        }
    }
    pub fn update_network(&mut self, dt: f32, now: f64, _content: &Content) {
        if let Some(status) = self.party_relay.as_ref().and_then(|relay| relay.poll()) {
            let ready = matches!(status, tankyard_server::party_relay::Status::Ready);
            self.party_relay_ready = Some(ready);
            if !self.party_manual_address
                && let Some(invite) = &mut self.party_invite
            {
                invite.relay = ready.then(|| self.party_relay.as_ref().expect("active relay").room);
            }
        }

        if let Some(status) = self
            .party_discovery
            .as_ref()
            .and_then(|discovery| discovery.poll())
        {
            self.party_network = status.message;
            if !self.party_manual_address
                && let Some(address) = status.address
                && let Some(invite) = &mut self.party_invite
            {
                invite.address = address;
            }
        }
        let Engine::Online { client, host } = &mut self.engine else {
            return;
        };
        if let Some(error) = host.as_ref().and_then(HostedServer::error) {
            self.failure = Some(error);
        }
        if let Err(error) = client.update(Duration::from_secs_f32(dt)) {
            self.failure = Some(error.to_string());
        }
        if self.bundle_revision != client.bundle_revision {
            self.bundle.clone_from(&client.bundle);
            self.bundle_revision = client.bundle_revision;
        }
        let content = &self.bundle.content;
        if let Some(error) = &client.error {
            self.failure = Some(error.clone());
        }
        if let Some(accepted) = client.last_action_accepted.take() {
            self.action_result = Some((accepted, client.last_action.clone().unwrap_or_default()));
        }
        if let Some(reason) = client.last_action.take() {
            self.notice = Some(reason);
        }
        self.events.extend(
            client
                .events
                .iter()
                .take(4096_usize.saturating_sub(self.events.len()))
                .cloned(),
        );
        let Some(snapshot) = client.player_snapshot() else {
            self.achievement_tracker.suspend();
            return;
        };
        if let Some(id) = client.player_id {
            if !self.owner_registered
                && let Some(host) = host
            {
                self.owner_registered = true;
                let public: String = client
                    .admin_public_key()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                match host.command_async(&format!("owner-client {} {public}", client.client_id())) {
                    Ok(reply) => self.host_request = Some(reply),
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }
            if let Some(receiver) = self.host_request.take() {
                match receiver.try_recv() {
                    Ok(reply) => {
                        if reply.starts_with("Error:") {
                            self.notice = Some(reply);
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => self.host_request = Some(receiver),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        self.notice = Some("Host command was interrupted.".into())
                    }
                }
            }
            if self.player != id {
                self.pending.clear();
                self.predicted = None;
                self.correction = V2::ZERO;
            }
            self.player = id;
        }
        if Some((snapshot.match_state.round, snapshot.tick)) != self.received_tick {
            if self
                .display
                .as_ref()
                .is_some_and(|previous| previous.match_state.round != snapshot.match_state.round)
            {
                self.pending.clear();
                self.predicted = None;
                self.correction = V2::ZERO;
            }
            self.events.extend(
                snapshot
                    .events
                    .iter()
                    .take(4096_usize.saturating_sub(self.events.len()))
                    .cloned(),
            );
            // Where the old timeline has each boss at this moment. The new
            // snapshot eases on from there. Measuring from the last frame
            // instead would draw that frame twice every time a packet lands.
            self.boss_drawn.clear();
            if self
                .display
                .as_ref()
                .is_some_and(|display| display.match_state.round == snapshot.match_state.round)
                && let Some(old) = client
                    .previous_snapshot
                    .as_ref()
                    .filter(|old| old.match_state.round == snapshot.match_state.round)
            {
                let blend = blend(now - self.received_at, self.shown_interval);
                let decay = (-BOSS_EASE * dt).exp();
                for boss in &old.bosses {
                    let previous = self.previous_positions.get(&boss.id).map(|at| at.0);
                    let error = self
                        .boss_error
                        .get(&boss.id)
                        .map_or(V2::ZERO, |e| *e * decay);
                    let place =
                        shown_boss(previous, boss, blend, &old.config, &self.walls_now) + error;
                    self.boss_drawn.push((boss.id, place));
                }
            }
            self.received_tick = Some((snapshot.match_state.round, snapshot.tick));
            self.received_at = now;
            self.poses_now = tankyard_core::snapshot_poses(snapshot, snapshot.match_state.elapsed);
            tankyard_core::place_walls(snapshot, &self.poses_now, &mut self.walls_now);
            self.boss_error
                .retain(|id, _| snapshot.bosses.iter().any(|boss| boss.id == *id));
            self.previous_positions.clear();
            if let Some(previous) = &client.previous_snapshot
                && previous.match_state.round == snapshot.match_state.round
            {
                for t in previous.tanks.iter().filter(|t| t.alive) {
                    self.previous_positions.insert(t.id, (t.pos, t.aim));
                }
                for p in &previous.projectiles {
                    self.previous_positions.insert(p.id, (p.pos, p.vel.angle()));
                }
                for shot in &previous.rift_shots {
                    self.previous_positions.insert(shot.id, (shot.pos, 0.));
                }
                for target in &previous.targets {
                    self.previous_positions
                        .insert(target.id, (target.pos, target.angle));
                }
                for boss in &previous.bosses {
                    self.previous_positions
                        .insert(boss.id, (boss.pos, boss.aim));
                }
            }
            if let Some(authoritative) = snapshot.tanks.iter().find(|t| t.id == self.player) {
                self.achievement_tracker
                    .observe(snapshot, self.player, content, 0, 0);
                while self.pending.front().is_some_and(|input| {
                    authoritative.last_input.wrapping_sub(input.sequence) < 0x80000000
                }) {
                    self.pending.pop_front();
                }
                let old = self
                    .predicted
                    .as_ref()
                    .filter(|t| {
                        t.alive == authoritative.alive
                            && (t.pocket > 0.) == (authoritative.pocket > 0.)
                    })
                    .map(|t| t.pos + self.correction)
                    .unwrap_or(authoritative.pos);
                let mut predicted = authoritative.clone();
                self.predicted_tick = snapshot.tick;
                // Bodies start where the server has them and move with the
                // predicted tank, as the server will move them on its inputs.
                let map = self
                    .bundle
                    .maps
                    .iter()
                    .find(|map| map.id == snapshot.config.map);
                self.walls_ahead.clone_from(&self.walls_now);
                match map {
                    Some(map) => {
                        tankyard_core::snapshot_body_states(snapshot, map, &mut self.bodies_ahead)
                    }
                    None => self.bodies_ahead.clear(),
                }
                let mut pushed = 0;
                for input in &self.pending {
                    predicted.input = *input;
                    self.predicted_tick += 1;
                    predict_pads(&self.bundle.maps, snapshot, &self.poses_now, &mut predicted);
                    pushed |= predict_step(
                        snapshot,
                        content,
                        map,
                        &mut self.walls_ahead,
                        &mut self.bodies_ahead,
                        &mut predicted,
                        self.predicted_tick,
                    );
                }
                self.pushing = map.map_or(0, |map| {
                    still_predicted(snapshot, map, &self.bodies_ahead, self.pushing | pushed)
                });
                let error = old - predicted.pos;
                self.correction = if error.length() < 150.0 {
                    error
                } else {
                    V2::ZERO
                };
                self.predicted = Some(predicted);
            }
            self.display = Some(snapshot.clone());
        }
        self.correction *= (-12.0 * dt).exp();
        let Some(display) = &mut self.display else {
            return;
        };
        let interval = client
            .previous_snapshot
            .as_ref()
            .map(|previous| snapshot.tick.saturating_sub(previous.tick).max(1) as f64 / 60.0)
            .unwrap_or(0.05);
        let (alpha, extrapolation) = blend(now - self.received_at, interval);
        self.shown_interval = interval;
        self.render_time = client
            .previous_snapshot
            .as_ref()
            .filter(|previous| previous.match_state.round == snapshot.match_state.round)
            .map_or(snapshot.tick as f32 * DT, |previous| {
                previous.tick as f32 * DT
                    + snapshot.tick.saturating_sub(previous.tick) as f32 * DT * alpha
            })
            + extrapolation;
        for (tank, latest) in display.tanks.iter_mut().zip(&snapshot.tanks) {
            // Doubles are host-controlled. Interpolate authoritative poses
            // without extrapolating them through the private room's walls.
            let previous_echoes = client
                .previous_snapshot
                .as_ref()
                .filter(|previous| previous.match_state.round == snapshot.match_state.round)
                .and_then(|previous| previous.tanks.iter().find(|t| t.id == tank.id))
                .filter(|previous| previous.pocket >= latest.pocket && latest.pocket > 0.);
            for (index, (echo, current)) in tank
                .pocket_echoes
                .iter_mut()
                .zip(&latest.pocket_echoes)
                .enumerate()
            {
                if let Some(old) = previous_echoes
                    .and_then(|t| t.pocket_echoes.get(index))
                    .filter(|old| old.class == current.class)
                {
                    echo.pos = old.pos.lerp(current.pos, alpha);
                    echo.aim = lerp_angle(old.aim, current.aim, alpha);
                } else {
                    echo.pos = current.pos;
                }
                echo.previous = echo.pos;
            }
            if tank.id == self.player {
                if let Some(predicted) = &self.predicted {
                    tank.pos = predicted.pos + self.correction;
                    tank.aim = predicted.aim;
                    tank.vel = predicted.vel;
                }
            } else if let Some((previous, angle)) = self.previous_positions.get(&tank.id) {
                tank.pos = extrapolate_position(
                    interpolate_position(*previous, latest.pos, alpha),
                    latest.vel,
                    extrapolation,
                    latest.radius,
                    &snapshot.config,
                    &self.walls_now,
                );
                tank.aim = lerp_angle(*angle, latest.aim, alpha);
            }
        }
        for (projectile, latest) in display.projectiles.iter_mut().zip(&snapshot.projectiles) {
            if let Some((previous, _)) = self.previous_positions.get(&projectile.id) {
                projectile.pos = extrapolate_position(
                    shown_round(
                        *previous,
                        (latest.pos, latest.vel),
                        &snapshot.rifts,
                        interval as f32,
                        alpha,
                    ),
                    latest.vel,
                    extrapolation,
                    latest.radius,
                    &snapshot.config,
                    &self.walls_now,
                );
            }
        }
        for (shot, latest) in display.rift_shots.iter_mut().zip(&snapshot.rift_shots) {
            if let Some((previous, _)) = self.previous_positions.get(&shot.id) {
                shot.pos = previous.lerp(latest.pos, alpha) + latest.vel * extrapolation;
            }
        }
        for (target, latest) in display.targets.iter_mut().zip(&snapshot.targets) {
            if let Some((previous, angle)) = self.previous_positions.get(&target.id) {
                target.pos = extrapolate_position(
                    interpolate_position(*previous, latest.pos, alpha),
                    latest.vel,
                    extrapolation,
                    latest.radius,
                    &snapshot.config,
                    &self.walls_now,
                );
                target.angle = lerp_angle(*angle, latest.angle, alpha);
            }
        }
        for (boss, latest) in display.bosses.iter_mut().zip(&snapshot.bosses) {
            let previous = self.previous_positions.get(&boss.id);
            boss.pos = shown_boss(
                previous.map(|at| at.0),
                latest,
                (alpha, extrapolation),
                &snapshot.config,
                &self.walls_now,
            );
            if let Some((_, angle)) = previous {
                boss.aim = lerp_angle(*angle, latest.aim, alpha);
            }
            ease_boss_error(
                boss,
                &mut self.boss_drawn,
                &mut self.boss_error,
                (-BOSS_EASE * dt).exp(),
            );
        }
        // Map groups glide by the round clock, so draw them at the moment
        // the rest of the display shows rather than at the packet's.
        let map_time = snapshot.match_state.elapsed
            + (self.render_time - snapshot.tick as f32 * DT).clamp(-0.5, 0.1);
        display.match_state.elapsed = map_time;
        if let Some(map) = self
            .bundle
            .maps
            .iter()
            .find(|map| map.id == snapshot.config.map)
            .filter(|map| !map.bodies.is_empty())
        {
            let previous = client
                .previous_snapshot
                .as_ref()
                .filter(|previous| previous.match_state.round == snapshot.match_state.round);
            shown_bodies(
                map,
                snapshot,
                previous,
                alpha,
                extrapolation,
                (&self.bodies_ahead, self.pushing),
                &mut display.match_state.bodies,
            );
        }
        // Display bodies hold where to draw them now, so poses take them as is.
        let poses = tankyard_core::snapshot_poses(display, map_time);
        tankyard_core::place_walls(snapshot, &poses, &mut display.walls);
    }
    pub fn tick(&mut self, input: PlayerInput, content: &Content) {
        if self.practice.as_ref().is_some_and(|run| run.done()) {
            return;
        }
        if let Some(saved) = self.bot_memory_saved
            && saved.elapsed().as_secs() >= tankyard_server::bot_memory::SAVE_SECONDS
        {
            self.bot_memory_saved = Some(Instant::now());
            // Writing can take a moment; the game shouldn't stutter for it.
            std::thread::spawn(save_bot_memory);
        }
        match &mut self.engine {
            Engine::Offline(local) => {
                self.achievement_tracker
                    .observe_world(&local.world, self.player);
                self.previous_positions.clear();
                for tank in local.world.tanks.iter().filter(|t| t.alive) {
                    self.previous_positions
                        .insert(tank.id, (tank.pos, tank.aim));
                }
                for target in &local.world.targets {
                    self.previous_positions
                        .insert(target.id, (target.pos, target.angle));
                }
                for boss in &local.world.bosses {
                    self.previous_positions
                        .insert(boss.id, (boss.pos, boss.aim));
                }
                self.bodies_before.0 = local.world.match_state.round;
                self.bodies_before
                    .1
                    .clone_from(&local.world.match_state.bodies);
                local.world.set_input(self.player, input);
                let reported = local.mods.errors.len();
                local.step();
                if local.mods.errors.len() > reported {
                    self.notice = Some(local.mods.errors[reported..].join(" "));
                }
                self.achievement_tracker
                    .observe_world(&local.world, self.player);
                self.events.extend(
                    local
                        .world
                        .events
                        .iter()
                        .take(4096_usize.saturating_sub(self.events.len()))
                        .cloned(),
                );
                if let Some(display) = &mut self.display {
                    local.world.snapshot_into(display);
                } else {
                    self.display = Some(local.world.display_snapshot());
                }
                if let (Some(run), Some(snapshot)) = (&mut self.practice, &self.display) {
                    run.observe(snapshot);
                }
            }
            Engine::Online { client, .. } => {
                if client.send_input(input) {
                    self.pending.push_back(input);
                    if self.pending.len() > 256 {
                        self.pending.pop_front();
                    }
                    if let (Some(predicted), Some(snapshot)) =
                        (&mut self.predicted, &client.snapshot)
                    {
                        predicted.input = input;
                        self.predicted_tick += 1;
                        predict_pads(&self.bundle.maps, snapshot, &self.poses_now, predicted);
                        let map = self
                            .bundle
                            .maps
                            .iter()
                            .find(|map| map.id == snapshot.config.map);
                        self.pushing |= predict_step(
                            snapshot,
                            content,
                            map,
                            &mut self.walls_ahead,
                            &mut self.bodies_ahead,
                            predicted,
                            self.predicted_tick,
                        );
                    }
                }
            }
        }
        self.ticks += 1;
    }
    /// Show the latest local prediction in the same frame as its input.
    /// Offline, place moving cover where the frame draws tanks instead.
    pub fn present_prediction(&mut self, fraction: f32) {
        if self.offline_mode() {
            self.present_offline_cover(fraction);
            return;
        }
        if let (Some(predicted), Some(display)) = (&self.predicted, &mut self.display)
            && let Some(tank) = display.tanks.iter_mut().find(|t| t.id == self.player)
        {
            let mut position =
                predicted.pos + self.correction + predicted.vel * (DT * fraction.clamp(0.0, 1.0));
            let mut contact: f32 = 1.0;
            for &wall in &display.walls {
                if let Some((time, _)) =
                    tankyard_core::physics::sweep_rect(predicted.pos, position, tank.radius, wall)
                {
                    contact = contact.min(time);
                }
            }
            position = predicted.pos.lerp(position, contact);
            // A tank wider than the arena (a huge one, or a hostile host's
            // numbers) must not make `clamp` panic.
            tank.pos = V2::new(
                tankyard_core::within(position.x, tank.radius, display.config.width - tank.radius),
                tankyard_core::within(position.y, tank.radius, display.config.height - tank.radius),
            );
            tank.aim = predicted.aim;
            tank.vel = predicted.vel;
            tank.ability_cooldown = predicted.ability_cooldown;
            tank.boost = predicted.boost;
            tank.shield = predicted.shield;
            tank.stasis = predicted.stasis;
            tank.knockback = predicted.knockback;
            tank.protection = predicted.protection;
            tank.spawn_immunity = predicted.spawn_immunity;
            tank.barrel_shots.clone_from(&predicted.barrel_shots);
            tank.cooldowns.clone_from(&predicted.cooldowns);
            tank.charge = predicted.charge;
            tank.input = predicted.input;
        }
    }
    /// Offline, tanks are drawn `fraction` of the way from the tick before
    /// to the latest one. Gliding and pushed cover is placed at that same
    /// moment, so a crate a tank pushes stays against it however fast the
    /// screen refreshes.
    fn present_offline_cover(&mut self, fraction: f32) {
        let (Engine::Offline(local), Some(display)) = (&self.engine, &mut self.display) else {
            return;
        };
        let world = &local.world;
        if world.rest_walls.len() != world.wall_groups.len()
            || display.walls.len() != world.walls.len()
        {
            return;
        }
        let fraction = fraction.clamp(0., 1.);
        let now = world.match_state.elapsed;
        display.match_state.elapsed = (now - DT * (1. - fraction)).max(0.);
        let (round, before) = &self.bodies_before;
        let before = |group: u8| {
            before
                .iter()
                .find(|pose| pose.group == group && *round == world.match_state.round)
                .map_or([0., 0.], |pose| pose.offset)
        };
        let shown = &mut display.match_state.bodies;
        shown.clear();
        for pose in &world.match_state.bodies {
            let from = before(pose.group);
            shown.push(tankyard_content::BodyPose {
                offset: [
                    from[0] + (pose.offset[0] - from[0]) * fraction,
                    from[1] + (pose.offset[1] - from[1]) * fraction,
                ],
                ..*pose
            });
        }
        // A body that came to rest at home this tick still slides there.
        for pose in &self.bodies_before.1 {
            if *round == world.match_state.round
                && !world
                    .match_state
                    .bodies
                    .iter()
                    .any(|now| now.group == pose.group)
            {
                shown.push(tankyard_content::BodyPose {
                    offset: pose.offset.map(|offset| offset * (1. - fraction)),
                    velocity: [0., 0.],
                    ..*pose
                });
            }
        }
        let poses = tankyard_core::snapshot_poses(display, display.match_state.elapsed);
        if !poses.moved {
            display.walls.clone_from(&world.rest_walls);
            return;
        }
        let scale = world.config.arena_scale;
        let size = V2::new(world.config.width * scale, world.config.height * scale);
        for ((wall, rest), &group) in display
            .walls
            .iter_mut()
            .zip(&world.rest_walls)
            .zip(&world.wall_groups)
        {
            let [dx, dy] = poses.offset(group);
            *wall = tankyard_core::Rect {
                x: rest.x + dx * size.x,
                y: rest.y + dy * size.y,
                ..*rest
            };
        }
    }
    /// Where a HUD widget pinned to `pin` floats on screen through `view`,
    /// `fraction` of a tick after the last one, as the arena is drawn.
    pub fn pin_place(
        &self,
        view: &crate::render::View,
        fraction: f32,
        pin: tankyard_content::HudPin,
    ) -> Option<crate::hud_widgets::Pinned> {
        crate::render::pin_place(
            self.display.as_ref()?,
            self.player,
            view,
            self.render_fraction(fraction),
            &self.previous_positions,
            pin,
        )
    }
    pub fn render_fraction(&self, fraction: f32) -> f32 {
        if self.offline_mode() {
            fraction.clamp(0.0, 1.0)
        } else {
            1.0
        }
    }
    pub fn worm_body_time(&self, fraction: f32, now: f64) -> crate::boss_fx::BodyTime {
        if self.offline_mode() {
            crate::boss_fx::BodyTime::Local(fraction)
        } else {
            crate::boss_fx::BodyTime::Network {
                now,
                landed: self.received_at,
            }
        }
    }
    pub fn animation_time(&self, fraction: f32) -> f32 {
        if self.offline_mode() {
            self.display.as_ref().map_or(0.0, |snapshot| {
                (snapshot.tick.saturating_sub(1) as f32 + fraction.clamp(0.0, 1.0)) * DT
            })
        } else {
            self.render_time
        }
    }
    pub fn local_animation_time(&self, fraction: f32) -> f32 {
        if self.offline_mode() {
            self.animation_time(fraction)
        } else {
            (self.predicted_tick as f32 + fraction.clamp(0.0, 1.0)) * DT
        }
    }
    pub fn neutral_input(&self, sequence: u32) -> PlayerInput {
        let aim = self
            .display
            .as_ref()
            .and_then(|snapshot| snapshot.tanks.iter().find(|tank| tank.id == self.player))
            .map_or(0.0, |tank| tank.aim);
        PlayerInput {
            sequence,
            aim,
            ..Default::default()
        }
    }
    pub fn position(&self, id: EntityId, current: V2, fraction: f32) -> V2 {
        self.previous_positions
            .get(&id)
            .map_or(current, |&(previous, _)| {
                interpolate_position(previous, current, self.render_fraction(fraction))
            })
    }
    pub fn upgrade_stat(&mut self, index: usize, fill: bool) {
        let count = self
            .display
            .as_ref()
            .and_then(|s| s.tanks.iter().find(|t| t.id == self.player && t.alive))
            .and_then(|t| {
                t.stats
                    .get(index)
                    .map(|spent| 7_u8.saturating_sub(*spent).min(t.points))
            })
            .unwrap_or(0)
            .min(if fill { 7 } else { 1 });
        if count == 0 {
            return;
        }
        match &mut self.engine {
            Engine::Offline(local) => {
                for _ in 0..count {
                    local.world.upgrade_stat(self.player, index);
                }
                self.achievement_tracker
                    .observe_world(&local.world, self.player);
                self.display = Some(local.world.display_snapshot());
            }
            Engine::Online { client, .. } => {
                client.upgrade_stat_amount(index, count);
            }
        }
    }
    /// Pick choice `option` of HUD widget `menu`.
    pub fn choose(&mut self, menu: u32, option: u8) {
        match &mut self.engine {
            Engine::Offline(local) => {
                local.world.choose(self.player, menu, option);
            }
            Engine::Online { client, .. } => {
                client.choose(menu, option);
            }
        }
    }
    pub fn evolve(&mut self, class: &str) {
        match &mut self.engine {
            Engine::Offline(local) => {
                if local.world.evolve(self.player, class) {
                    self.achievement_tracker
                        .observe_world(&local.world, self.player);
                    self.events.extend(local.world.events.last().cloned());
                    self.display = Some(local.world.display_snapshot());
                }
            }
            Engine::Online { client, .. } => {
                client.evolve(class);
            }
        }
    }
    pub fn sandbox_level(&mut self, level: u8) {
        if self.practice.is_some() {
            return;
        }
        match &mut self.engine {
            Engine::Offline(local) => {
                local.world.sandbox_level(self.player, level);
                self.display = Some(local.world.display_snapshot());
            }
            Engine::Online { client, .. } => {
                client.sandbox_level(level);
            }
        }
    }
    pub fn sandbox_adjust_level(&mut self, step: i16) {
        if self.practice.is_some() {
            return;
        }
        let Some(tank) = self
            .display
            .as_ref()
            .filter(|snapshot| {
                snapshot.config.mode == Mode::Sandbox && !snapshot.match_state.finished
            })
            .and_then(|snapshot| {
                snapshot
                    .tanks
                    .iter()
                    .find(|tank| tank.id == self.player && tank.alive)
            })
        else {
            return;
        };
        let level = i16::from(tank.level)
            .saturating_add(step)
            .clamp(1, i16::from(tankyard_core::MAX_LEVEL)) as u8;
        if level != tank.level {
            self.sandbox_level(level);
        }
    }
    pub fn sandbox_class(&mut self, class: &str) {
        if self.practice.is_some() {
            return;
        }
        match &mut self.engine {
            Engine::Offline(local) => {
                if local.world.sandbox_class(self.player, class) {
                    self.events.extend(local.world.events.last().cloned());
                    self.display = Some(local.world.display_snapshot());
                }
            }
            Engine::Online { client, .. } => {
                client.sandbox_class(class);
            }
        }
    }
    pub fn sandbox_invulnerability(&mut self, enabled: bool) {
        if self.practice.is_some() {
            return;
        }
        match &mut self.engine {
            Engine::Offline(local) => {
                local.world.sandbox_invulnerability(self.player, enabled);
            }
            Engine::Online { client, .. } => {
                client.sandbox_invulnerability(enabled);
            }
        }
    }
    pub fn sandbox_boss(&mut self, kind: BossKind) {
        if self.practice.is_some() {
            return;
        }
        match &mut self.engine {
            Engine::Offline(local) => {
                if local.world.bosses.len() < 12 && local.world.spawn_boss(kind) != 0 {
                    self.events.extend(local.world.events.last().cloned());
                    self.display = Some(local.world.display_snapshot());
                }
            }
            Engine::Online { client, .. } => {
                client.sandbox_boss(kind);
            }
        }
    }
    pub fn add_bot(&mut self) {
        if self.practice.is_some() {
            return;
        }
        match &mut self.engine {
            Engine::Offline(local) => {
                if local.world.tanks.iter().filter(|t| t.bot).count() < 64 {
                    local.world.add_player("Practice bot", true);
                }
            }
            Engine::Online {
                host: Some(host), ..
            } => {
                if self.host_request.is_some() {
                    return;
                }
                let count = self
                    .display
                    .as_ref()
                    .map_or(1, |s| s.tanks.iter().filter(|t| t.bot).count() + 1);
                match host.command_async(&format!("bots {count}")) {
                    Ok(reply) => self.host_request = Some(reply),
                    Err(error) => self.notice = Some(error.to_string()),
                }
            }
            _ => {}
        }
    }
    pub fn diagnostics(&self) -> Option<(f64, f64, f64, f64)> {
        if let Engine::Online { client, .. } = &self.engine {
            let d = client.diagnostics();
            Some((
                d.ping_ms,
                d.packet_loss,
                d.sent_bytes_per_sec,
                d.received_bytes_per_sec,
            ))
        } else {
            None
        }
    }
    pub fn close(&mut self) {
        if let Engine::Online { client, host } = &mut self.engine {
            client.disconnect();
            if let Some(server) = host {
                server.shutdown();
            }
        }
        if self.bot_memory_saved.take().is_some() {
            save_bot_memory();
        }
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}
pub(super) fn lerp_angle(a: f32, b: f32, t: f32) -> f32 {
    let delta =
        (b - a + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU) - std::f32::consts::PI;
    a + delta * t
}
/// Pads under a predicted tank, with the server's arithmetic, since pad
/// effects do not travel in snapshots.
/// One predicted tick: the tank moves, then the bodies it pushes, in the
/// server's order. Returns the bodies it pushed, as a group mask.
fn predict_step(
    snapshot: &Snapshot,
    content: &Content,
    map: Option<&tankyard_content::MapDef>,
    walls: &mut [tankyard_core::Rect],
    bodies: &mut Vec<tankyard_core::BodyState>,
    tank: &mut Tank,
    tick: u64,
) -> u32 {
    predict_tank(tank, content, &snapshot.config, walls, tick, DT);
    let Some(map) = map.filter(|map| !map.bodies.is_empty()) else {
        return 0;
    };
    if walls.len() != snapshot.wall_groups.len() {
        return 0;
    }
    let bosses: Vec<_> = snapshot.bosses.iter().map(|b| (b.pos, b.radius)).collect();
    tankyard_core::BodySpace {
        map,
        config: &snapshot.config,
        content,
        walls,
        wall_groups: &snapshot.wall_groups,
        tanks: std::slice::from_mut(tank),
        bosses: &bosses,
        hidden: snapshot.match_state.hidden_groups,
    }
    .step(bodies, &[])
    .pushed
}

/// Of the bodies in `shown`, those to keep drawing where prediction has
/// them: ones pushed now, and ones the server hasn't caught up with yet.
/// A body hands back to snapshots only once both agree it has stopped,
/// so it never jumps on letting go.
fn still_predicted(
    snapshot: &Snapshot,
    map: &tankyard_content::MapDef,
    ahead: &[tankyard_core::BodyState],
    shown: u32,
) -> u32 {
    let size = V2::new(snapshot.config.width, snapshot.config.height) * snapshot.config.arena_scale;
    let mut keep = 0;
    for (body, state) in map.bodies.iter().zip(ahead) {
        let bit = tankyard_content::MapDef::group_bit(body.group);
        if shown & bit == 0 {
            continue;
        }
        let server = snapshot
            .match_state
            .bodies
            .iter()
            .find(|pose| pose.group == body.group)
            .copied()
            .unwrap_or_default();
        let offset = V2::new(server.offset[0] * size.x, server.offset[1] * size.y);
        let settled = server.velocity == [0., 0.]
            && state.velocity.length() < 1.
            && (state.offset - offset).length() < 0.5;
        if !settled {
            keep |= bit;
        }
    }
    keep
}

/// Where to draw each body of `map` this frame, into `out`: one the local
/// tank pushes where prediction has it, so it moves with the tank, and the
/// rest between the last two snapshots, like other tanks and shots.
fn shown_bodies(
    map: &tankyard_content::MapDef,
    latest: &Snapshot,
    previous: Option<&Snapshot>,
    alpha: f32,
    extrapolation: f32,
    (ahead, pushing): (&[tankyard_core::BodyState], u32),
    out: &mut Vec<tankyard_content::BodyPose>,
) {
    let size = V2::new(latest.config.width, latest.config.height) * latest.config.arena_scale;
    let pose = |snapshot: &Snapshot, group: u8| {
        snapshot
            .match_state
            .bodies
            .iter()
            .find(|pose| pose.group == group)
            .copied()
            .unwrap_or(tankyard_content::BodyPose {
                group,
                ..Default::default()
            })
    };
    out.clear();
    for (index, body) in map.bodies.iter().enumerate() {
        let now = pose(latest, body.group);
        let predicted = ahead
            .get(index)
            .filter(|_| pushing & tankyard_content::MapDef::group_bit(body.group) != 0);
        let offset = match predicted {
            Some(state) => [state.offset.x / size.x, state.offset.y / size.y],
            None => {
                let before = previous.map_or(now, |previous| pose(previous, body.group));
                let at = |axis: usize| {
                    before.offset[axis]
                        + (now.offset[axis] - before.offset[axis]) * alpha
                        + now.velocity[axis] * extrapolation
                };
                // Sliding on never takes a body past the end of its reach.
                [
                    at(0).clamp(-body.reach[0], body.reach[2]),
                    at(1).clamp(-body.reach[1], body.reach[3]),
                ]
            }
        };
        if offset != [0., 0.] || now.velocity != [0., 0.] {
            out.push(tankyard_content::BodyPose {
                group: body.group,
                offset,
                velocity: now.velocity,
            });
        }
    }
}

fn predict_pads(
    maps: &[tankyard_content::MapDef],
    snapshot: &Snapshot,
    poses: &tankyard_content::GroupPoses,
    tank: &mut Tank,
) {
    // Like the server, pads leave alone tanks that are not in the arena.
    let Some(map) = maps
        .iter()
        .find(|map| map.id == snapshot.config.map)
        .filter(|_| tank.tangible())
    else {
        tank.terrain = 1.;
        tank.push = V2::ZERO;
        tank.grip = 1.;
        return;
    };
    let hidden = snapshot.match_state.hidden_groups;
    let config = &snapshot.config;
    tank.terrain = tankyard_core::terrain_factor(map, config, hidden, poses, tank.pos);
    tank.push = tankyard_core::terrain_push(map, config, hidden, poses, tank.pos);
    tank.grip = tankyard_core::terrain_grip(map, config, hidden, poses, tank.pos);
    tankyard_core::launch_tank(
        tank,
        tankyard_core::terrain_launch(map, config, hidden, poses, tank.pos),
    );
}

/// Where to show a round `fraction` of the way from its place in the last
/// snapshot, `previous`, to `latest`, its place and velocity in this one,
/// `interval` seconds on. One that went through a rift in between follows
/// its path into the entry's heart and out of the exit's at its own pace,
/// rather than sliding across the arena between them; one that moved
/// farther than it could fly is shown where it is.
pub fn shown_round(
    previous: V2,
    latest: (V2, V2),
    rifts: &[tankyard_core::Rift],
    interval: f32,
    fraction: f32,
) -> V2 {
    let (pos, vel) = latest;
    let fraction = fraction.clamp(0., 1.);
    let speed = vel.length();
    if previous.distance(pos) <= speed * interval * 1.5 + 60. {
        return previous.lerp(pos, fraction);
    }
    if speed < 1. {
        return pos;
    }
    let dir = vel / speed;
    let reach = tankyard_core::RIFT_RADIUS;
    let path = rifts
        .iter()
        .filter(|exit| exit.end == tankyard_core::RiftEnd::Exit && exit.partner != 0)
        .find_map(|exit| {
            let entry = rifts.iter().find(|rift| rift.id == exit.partner)?;
            // On its way into the entry, and on its way out of the exit.
            let into = (entry.pos - previous).dot(dir);
            let out = (pos - exit.pos).dot(dir);
            let near = (previous + dir * into).distance(entry.pos) <= reach
                && (exit.pos + dir * out).distance(pos) <= reach;
            (near && into > -reach && out > -reach).then_some((entry.pos, exit.pos, into, out))
        });
    let Some((entry, exit, into, out)) = path else {
        return pos;
    };
    let (into, out) = (into.max(0.), out.max(0.));
    let travelled = (into + out) * fraction;
    if travelled < into {
        previous.lerp(entry, travelled / into)
    } else if out > 0. {
        exit.lerp(pos, (travelled - into) / out)
    } else {
        pos
    }
}

/// How fast a boss's drawn place closes on its true one, per second.
pub(crate) const BOSS_EASE: f32 = 14.;
/// A gap this wide is a teleport, not jitter, and is crossed at once.
pub(crate) const BOSS_SNAP: f32 = 140.;
/// The longest the display runs on past the newest snapshot, in seconds.
const MOST_EXTRAPOLATION: f32 = 0.075;

/// How far the display is from the last snapshot to the newest one
/// `elapsed` seconds after the newest landed, and how many seconds it runs
/// on past it when the next is late.
pub(crate) fn blend(elapsed: f64, interval: f64) -> (f32, f32) {
    let interval = interval.max(1e-3);
    (
        (elapsed / interval).clamp(0.0, 1.0) as f32,
        ((elapsed - interval) as f32).clamp(0.0, MOST_EXTRAPOLATION),
    )
}

/// Where the display has a boss on a snapshot timeline, before easing.
fn shown_boss(
    previous: Option<V2>,
    latest: &tankyard_core::Boss,
    (alpha, extrapolation): (f32, f32),
    config: &tankyard_core::WorldConfig,
    walls: &[tankyard_core::Rect],
) -> V2 {
    previous.map_or(latest.pos, |previous| {
        extrapolate_position(
            interpolate_position(previous, latest.pos, alpha),
            latest.vel,
            extrapolation,
            latest.radius,
            config,
            walls,
        )
    })
}

/// Packets don't arrive evenly, so each one can move a boss a little from
/// where the old timeline had it. Take that step up as an error that fades,
/// with no lag once it has. The frame a packet lands draws the boss exactly
/// there; `decay` is what remains of the error after each later frame.
fn ease_boss_error(
    boss: &mut tankyard_core::Boss,
    drawn: &mut Vec<(EntityId, V2)>,
    errors: &mut HashMap<EntityId, V2>,
    decay: f32,
) {
    if let Some(at) = drawn.iter().position(|(id, _)| *id == boss.id) {
        let (_, place) = drawn.swap_remove(at);
        let error = place - boss.pos;
        if error.length() < BOSS_SNAP {
            errors.insert(boss.id, error);
            boss.pos = place;
        } else {
            errors.remove(&boss.id);
        }
        return;
    }
    if let Some(error) = errors.get_mut(&boss.id) {
        *error *= decay;
        boss.pos += *error;
    }
}

pub fn interpolate_position(previous: V2, current: V2, fraction: f32) -> V2 {
    if previous.distance(current) > 150.0 {
        current
    } else {
        previous.lerp(current, fraction.clamp(0.0, 1.0))
    }
}

/// Bridge brief packet gaps, then stop rather than inventing continuing motion.
fn extrapolate_position(
    position: V2,
    velocity: V2,
    seconds: f32,
    radius: f32,
    config: &tankyard_core::WorldConfig,
    walls: &[tankyard_core::Rect],
) -> V2 {
    if seconds <= 0.0 {
        return position;
    }
    let end = position + velocity * seconds.min(MOST_EXTRAPOLATION);
    let mut contact: f32 = 1.0;
    for &wall in walls {
        if let Some((time, _)) = tankyard_core::physics::sweep_rect(position, end, radius, wall) {
            contact = contact.min(time);
        }
    }
    let position = position.lerp(end, contact);
    let edge_x = radius.min(config.width * 0.5);
    let edge_y = radius.min(config.height * 0.5);
    V2::new(
        position.x.clamp(edge_x, config.width - edge_x),
        position.y.clamp(edge_y, config.height - edge_y),
    )
}

/// Whether a server address names the official server or this computer.
/// Staff identity proofs go only there, or to a game this client hosts,
/// without asking: any server could pass a proof it was handed on to another
/// server, so elsewhere the player chooses to verify.
pub fn trusted_address(address: &str) -> bool {
    let address = address.trim();
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
    let host = rest.split('/').next().unwrap_or_default();
    if let Ok(socket) = host.parse::<std::net::SocketAddr>() {
        return socket.ip().is_loopback();
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    let name = host
        .rsplit_once(':')
        .filter(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        .map_or(host, |(name, _)| name);
    name.eq_ignore_ascii_case(crate::settings::CENTRAL_SERVER)
        || name.eq_ignore_ascii_case("localhost")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn online_bosses_move_evenly_when_packets_land_early_or_late() {
        // The same steps update_network takes for each boss, frame by frame.
        const SPEED: f32 = 600.;
        const PATTERN: [f64; 7] = [0., 1., -0.7, 0.35, -1., 0.6, -0.2];
        let mut world = tankyard_core::World::new(
            tankyard_core::WorldConfig {
                target_count: 0,
                ..Default::default()
            },
            Content::builtin(),
        );
        world.spawn_boss(tankyard_core::BossKind::Sentinel);
        let mut template = world.bosses[0].clone();
        template.vel = V2::new(SPEED, 0.);
        let config = world.config.clone();
        for fps in [60_f64, 144.] {
            for jitter in [0., 0.014] {
                let at = |n: u64| {
                    let mut boss = template.clone();
                    boss.pos = V2::new(1000. + SPEED * n as f32 * 0.05, 1500.);
                    boss
                };
                let (mut latest, mut previous) = (None::<(u64, tankyard_core::Boss)>, None);
                let (mut landed, mut interval, mut shown_interval) = (0., 0.05, 0.05);
                let (mut drawn, mut errors) = (Vec::new(), HashMap::new());
                let mut steps = Vec::new();
                for frame in 0..(3. * fps) as usize {
                    let now = frame as f64 / fps;
                    let dt = (1. / fps) as f32;
                    let decay = (-BOSS_EASE * dt).exp();
                    let newest = (0..80_u64)
                        .filter(|n| {
                            *n as f64 * 0.05 + 0.08 + PATTERN[*n as usize % 7] * jitter <= now
                        })
                        .max();
                    if let Some(n) = newest
                        && latest.as_ref().is_none_or(|(old, _)| n > *old)
                    {
                        drawn.clear();
                        if let Some((old, boss)) = &latest {
                            let blend = blend(now - landed, shown_interval);
                            let error = errors.get(&boss.id).map_or(V2::ZERO, |e: &V2| *e * decay);
                            let place = shown_boss(previous, boss, blend, &config, &[]) + error;
                            drawn.push((boss.id, place));
                            interval = (n - old) as f64 * 0.05;
                            previous = Some(boss.pos);
                        }
                        latest = Some((n, at(n)));
                        landed = now;
                    }
                    let Some((_, boss)) = &latest else {
                        continue;
                    };
                    let blend = blend(now - landed, interval);
                    shown_interval = interval;
                    let mut shown = boss.clone();
                    shown.pos = shown_boss(previous, boss, blend, &config, &[]);
                    ease_boss_error(&mut shown, &mut drawn, &mut errors, decay);
                    if now >= 1. {
                        steps.push(shown.pos.x);
                    }
                }
                let even = SPEED / fps as f32;
                let worst = steps
                    .windows(2)
                    .map(|pair| ((pair[1] - pair[0]) - even).abs() / even)
                    .fold(0., f32::max);
                let allowed = if jitter > 0. { 0.5 } else { 0.08 };
                assert!(
                    worst < allowed,
                    "{fps} fps, {jitter} s jitter: a step was {:.0}% off",
                    worst * 100.
                );
            }
        }
    }

    #[test]
    fn rounds_through_a_rift_keep_their_pace_between_snapshots() {
        use tankyard_core::{Rift, RiftEnd};
        let rift = |id, end, pos, partner| Rift {
            id,
            owner: 1,
            team: 0,
            end,
            pos,
            angle: 0.,
            age: 1.,
            life: 10.,
            partner,
        };
        let rifts = [
            rift(10, RiftEnd::Entry, V2::new(1000., 500.), 11),
            rift(11, RiftEnd::Exit, V2::new(300., 1500.), 10),
        ];
        let vel = V2::new(1200., 0.);
        // 40 units short of the entry, then 20 past the exit, in 50 ms.
        let previous = V2::new(960., 500.);
        let latest = (V2::new(320., 1500.), vel);
        let at = |fraction| shown_round(previous, latest, &rifts, 0.05, fraction);
        assert!(at(0.).distance(previous) < 1e-3);
        assert!(at(1.).distance(latest.0) < 1e-3);
        // Two thirds of the path lie before the entry's heart.
        assert!(at(0.5).distance(V2::new(990., 500.)) < 1e-3);
        assert!(at(0.9).distance(V2::new(314., 1500.)) < 1e-3);
        // Never on the line between the two rifts.
        for step in 0..=20 {
            let p = at(step as f32 / 20.);
            assert!(
                p.distance(V2::new(1000., 500.)) < 41. || p.distance(V2::new(300., 1500.)) < 21.
            );
        }
        // An ordinary round slides, and one that jumped elsewhere snaps.
        let slide = shown_round(V2::ZERO, (V2::new(60., 0.), vel), &rifts, 0.05, 0.5);
        assert!(slide.distance(V2::new(30., 0.)) < 1e-3);
        let snap = shown_round(V2::ZERO, (V2::new(2000., 2000.), vel), &rifts, 0.05, 0.5);
        assert_eq!(snap, V2::new(2000., 2000.));
    }
    #[test]
    fn staff_proofs_go_unasked_only_to_the_official_server_or_this_computer() {
        for address in [
            "tankyard.kokonico.me",
            "TankYard.Kokonico.me:7777",
            "wss://tankyard.kokonico.me/play",
            "localhost:7777",
            "127.0.0.1:7777",
            "[::1]:7777",
            "::1",
        ] {
            assert!(trusted_address(address), "{address}");
        }
        for address in [
            "203.0.113.5:7777",
            "192.168.1.20:7777",
            "tankyard.kokonico.me.example.com",
            "evil.example:7777",
            "wss://example.com/tankyard.kokonico.me",
            "tankyard://party/abc",
            "",
        ] {
            assert!(!trusted_address(address), "{address}");
        }
    }
    #[test]
    fn local_spawn_protection_display_ends_without_waiting_for_a_server_snapshot() {
        let content = Content::builtin();
        let config = WorldConfig {
            target_count: 0,
            ..Default::default()
        };
        let mut world = tankyard_core::World::new(config.clone(), content.clone());
        let id = world.add_player("Pilot", false);
        let snapshot = world.snapshot();
        let client = NetworkClient::connect("127.0.0.1:9", "Pilot", "").unwrap();
        let mut session = Session::create(
            Engine::Online {
                client: Box::new(client),
                host: None,
            },
            id,
            Some(snapshot),
        );
        let mut predicted = world.tanks[0].clone();
        assert!(predicted.spawn_immunity);
        predicted.input.movement = V2::new(1.0, 0.0);
        predict_tank(&mut predicted, &content, &config, &[], 1, DT);
        session.predicted = Some(predicted);
        session.present_prediction(0.5);
        let displayed = &session.display.as_ref().unwrap().tanks[0];
        assert!(!displayed.spawn_immunity);
        assert_eq!(displayed.protection, 0.0);
    }

    #[test]
    fn online_reload_display_uses_predicted_firing_instead_of_the_last_snapshot() {
        let content = Content::builtin();
        let config = WorldConfig {
            target_count: 0,
            spawn_protection: 0.,
            ..Default::default()
        };
        let mut world = tankyard_core::World::new(config.clone(), content.clone());
        let id = world.add_player("Pilot", false);
        let client = NetworkClient::connect("127.0.0.1:9", "Pilot", "").unwrap();
        let mut session = Session::create(
            Engine::Online {
                client: Box::new(client),
                host: None,
            },
            id,
            Some(world.snapshot()),
        );
        let mut predicted = world.tanks[0].clone();
        predicted.input.fire = true;
        predict_tank(&mut predicted, &content, &config, &[], 1, DT);
        session.predicted = Some(predicted);
        session.present_prediction(0.5);
        let displayed = &session.display.as_ref().unwrap().tanks[0];
        let progress = tankyard_core::reload_progress(
            displayed,
            content.class(&displayed.class).unwrap(),
            &config,
        )
        .unwrap();
        assert!(
            progress < 0.04,
            "a local shot should drain the bar immediately"
        );
        assert!(displayed.input.fire);
        assert_eq!(
            world.tanks[0].shot_count, 0,
            "the authoritative snapshot is still before the shot"
        );
    }
    #[test]
    fn offline_crates_are_drawn_between_ticks_like_tanks() {
        let mut map = tankyard_content::builtin_maps().remove(0);
        map.blocks.push(tankyard_content::MapBlock {
            rect: [0.45, 0.45, 0.04, 0.05],
            style: Default::default(),
            color: None,
            group: 3,
        });
        map.bodies.push(tankyard_content::MapBody {
            group: 3,
            ..Default::default()
        });
        let mut session = Session::offline(
            WorldConfig {
                mode: Mode::Sandbox,
                target_count: 0,
                ..Default::default()
            },
            0,
            "Pilot",
        );
        let Engine::Offline(local) = &mut session.engine else {
            unreachable!("an offline session");
        };
        local.world.change_map(map).unwrap();
        let crate_wall = local
            .world
            .wall_groups
            .iter()
            .position(|&g| g == 3)
            .unwrap();
        let content = Content::builtin();
        let mut before = Vec::new();
        for _ in 0..6 {
            let Engine::Offline(local) = &mut session.engine else {
                unreachable!();
            };
            local.world.shove_body(3, V2::new(240., 0.));
            before = local.world.walls.clone();
            session.tick(session.neutral_input(0), &content);
        }
        let Engine::Offline(local) = &session.engine else {
            unreachable!();
        };
        let after = local.world.walls.clone();
        assert!(
            after[crate_wall].x > before[crate_wall].x + 1.,
            "the crate slides"
        );
        for (fraction, expected) in [
            (0., before[crate_wall].x),
            (0.5, (before[crate_wall].x + after[crate_wall].x) * 0.5),
            (1., after[crate_wall].x),
        ] {
            session.present_prediction(fraction);
            let shown = session.display.as_ref().unwrap().walls[crate_wall];
            assert!(
                (shown.x - expected).abs() < 0.01,
                "{fraction}: {} {expected}",
                shown.x
            );
        }
        // Everything else stands where the world has it.
        let shown = &session.display.as_ref().unwrap().walls;
        for (index, (shown, wall)) in shown.iter().zip(&after).enumerate() {
            if index != crate_wall {
                assert_eq!(shown, wall);
            }
        }
    }

    #[test]
    fn sandbox_level_shortcuts_respect_bounds_and_game_state() {
        let mut session = Session::offline(
            WorldConfig {
                mode: Mode::Sandbox,
                target_count: 0,
                ..Default::default()
            },
            0,
            "Pilot",
        );
        session.sandbox_adjust_level(1);
        assert_eq!(session.display.as_ref().unwrap().tanks[0].level, 31);
        session.sandbox_adjust_level(15);
        assert_eq!(session.display.as_ref().unwrap().tanks[0].level, 46);
        session.sandbox_adjust_level(i16::MAX);
        assert_eq!(session.display.as_ref().unwrap().tanks[0].level, 55);
        session.sandbox_adjust_level(i16::MIN);
        assert_eq!(session.display.as_ref().unwrap().tanks[0].level, 1);
        session.display.as_mut().unwrap().tanks[0].alive = false;
        session.sandbox_adjust_level(15);
        assert_eq!(session.display.as_ref().unwrap().tanks[0].level, 1);
        session.display.as_mut().unwrap().tanks[0].alive = true;
        session.display.as_mut().unwrap().match_state.finished = true;
        session.sandbox_adjust_level(15);
        assert_eq!(session.display.as_ref().unwrap().tanks[0].level, 1);
        let mut normal = Session::offline(
            WorldConfig {
                target_count: 0,
                ..Default::default()
            },
            0,
            "Pilot",
        );
        normal.sandbox_adjust_level(15);
        assert_eq!(normal.display.as_ref().unwrap().tanks[0].level, 1);
    }

    #[test]
    fn practice_loadouts_match_the_challenge_and_sandbox_commands_are_blocked() {
        for (index, challenge) in tankyard_client::practice::CHALLENGES.iter().enumerate() {
            let mut session = Session::practice(index, "Pilot", 42).unwrap();
            if let Engine::Offline(local) = &session.engine {
                assert_eq!(local.world.tanks.len(), challenge.bots + 1);
                assert!(
                    local
                        .world
                        .tanks
                        .iter()
                        .all(|tank| tank.level == challenge.level
                            && (tank.bot || tank.class == challenge.class))
                );
                let human = local.world.tanks.iter().find(|tank| !tank.bot).unwrap();
                if challenge.id == "drone_drill" {
                    assert_eq!(human.points, 0);
                }
            }
            session.sandbox_level(45);
            session.sandbox_adjust_level(15);
            session.sandbox_class("annihilator");
            session.sandbox_invulnerability(true);
            session.sandbox_boss(BossKind::Sentinel);
            session.add_bot();
            if let Engine::Offline(local) = &session.engine {
                assert_eq!(local.world.tanks.len(), challenge.bots + 1);
                assert_eq!(
                    local.world.bosses.len(),
                    usize::from(challenge.boss().is_some())
                );
                if let Some(kind) = challenge.boss() {
                    assert_eq!(local.world.bosses[0].kind, kind);
                }
                let human = local.world.tanks.iter().find(|tank| !tank.bot).unwrap();
                assert_eq!(human.level, challenge.level);
                assert_eq!(human.class, challenge.class);
            }
        }
        assert!(
            Session::practice(tankyard_client::practice::CHALLENGES.len(), "Pilot", 42).is_err()
        );
    }
    #[test]
    fn finished_practice_freezes_and_does_not_award_normal_achievements() {
        for index in [0, 3] {
            let mut session = Session::practice(index, "Pilot", 42).unwrap();
            if let Engine::Offline(local) = &mut session.engine {
                let human = local.world.tanks.iter_mut().find(|tank| !tank.bot).unwrap();
                human.score = 500;
                human.kills = 3;
                if index == 3 {
                    human.alive = false;
                }
            }
            session.tick(PlayerInput::default(), &Content::builtin());
            assert!(session.practice.as_ref().unwrap().done());
            let tick = session.display.as_ref().unwrap().tick;
            session.tick(
                PlayerInput {
                    movement: V2::new(1., 0.),
                    fire: true,
                    ability: true,
                    ..Default::default()
                },
                &Content::builtin(),
            );
            assert_eq!(session.display.as_ref().unwrap().tick, tick);
            assert_eq!(session.achievement_tracker.session_totals(), (0, 0));
            assert_eq!(session.achievement_tracker.highest_score(), 0);
        }
    }
    #[test]
    fn shift_upgrades_use_available_points_and_stop_at_the_stat_limit() {
        let mut session = Session::offline(
            WorldConfig {
                mode: tankyard_core::Mode::Sandbox,
                target_count: 0,
                ..Default::default()
            },
            0,
            "Pilot",
        );
        session.upgrade_stat(3, true);
        let tank = &session.display.as_ref().unwrap().tanks[0];
        assert_eq!(tank.stats[3], 7);
        let remaining = tank.points;
        session.upgrade_stat(3, true);
        assert_eq!(session.display.as_ref().unwrap().tanks[0].points, remaining);
        session.upgrade_stat(tankyard_core::STAT_COUNT, true);
        assert_eq!(session.display.as_ref().unwrap().tanks[0].points, remaining);
        session.upgrade_stat(tankyard_core::RECOIL_STAT, true);
        let tank = &session.display.as_ref().unwrap().tanks[0];
        assert_eq!(tank.stats[tankyard_core::RECOIL_STAT], 7);
        assert_eq!(tank.points, remaining - 7);
        if let Engine::Offline(local) = &mut session.engine {
            local.world.tanks[0].points = 2;
        }
        session.tick(PlayerInput::default(), &Content::builtin());
        session.upgrade_stat(4, true);
        let tank = &session.display.as_ref().unwrap().tanks[0];
        assert_eq!(tank.stats[4], 2);
        assert_eq!(tank.points, 0);
    }

    #[test]
    fn packet_gap_motion_is_bounded_and_stops_at_walls_and_arena_edges() {
        let mut session = Session::offline(
            WorldConfig {
                target_count: 0,
                ..Default::default()
            },
            0,
            "Pilot",
        );
        let snapshot = session.display.as_mut().unwrap();
        let origin = V2::new(500., 500.);
        let velocity = V2::new(1000., 0.);
        let capped = extrapolate_position(
            origin,
            velocity,
            10.,
            22.,
            &snapshot.config,
            &snapshot.walls,
        );
        assert!((capped.x - 575.).abs() < 0.001);
        snapshot.walls.push(tankyard_core::Rect {
            x: 550.,
            y: 400.,
            w: 20.,
            h: 200.,
        });
        let contact = extrapolate_position(
            origin,
            velocity,
            0.075,
            22.,
            &snapshot.config,
            &snapshot.walls,
        );
        assert!((contact.x - 528.).abs() < 0.001);
        snapshot.walls.clear();
        let edge = extrapolate_position(
            V2::new(snapshot.config.width - 30., 500.),
            velocity,
            0.075,
            22.,
            &snapshot.config,
            &snapshot.walls,
        );
        assert_eq!(edge.x, snapshot.config.width - 22.);
        assert_eq!(
            extrapolate_position(origin, velocity, 0., 22., &snapshot.config, &snapshot.walls),
            origin
        );
        assert_eq!(
            extrapolate_position(
                origin,
                velocity,
                0.075,
                2000.,
                &snapshot.config,
                &snapshot.walls
            ),
            V2::new(snapshot.config.width * 0.5, snapshot.config.height * 0.5)
        );
    }

    #[test]
    fn catchup_keeps_events_from_all_simulation_ticks() {
        let config = WorldConfig {
            target_count: 0,
            spawn_protection: 0.,
            ..Default::default()
        };
        let content = Content::builtin();
        let mut session = Session::offline(config, 0, "Pilot");
        for sequence in 1..=40 {
            session.tick(
                PlayerInput {
                    sequence,
                    fire: true,
                    ..Default::default()
                },
                &content,
            );
        }
        let shot_ticks: Vec<_> = session
            .events
            .iter()
            .filter(|event| matches!(event.kind, tankyard_core::EventKind::Shot))
            .map(|event| event.tick)
            .collect();
        assert!(
            shot_ticks.len() >= 2,
            "all firing events must survive rendering catch-up"
        );
        assert!(shot_ticks.windows(2).all(|pair| pair[1] > pair[0]));
        assert_eq!(session.display.as_ref().unwrap().tick, 40);
    }

    #[test]
    fn angle_interpolation_takes_short_path_across_wrap() {
        let interpolated = lerp_angle(3.1, -3.1, 0.5);
        assert!((interpolated - std::f32::consts::PI).abs() < 0.001);
    }

    #[test]
    fn neutral_input_keeps_aim_and_releases_controls() {
        let mut session = Session::offline(WorldConfig::default(), 0, "Pilot");
        let tank = &mut session.display.as_mut().unwrap().tanks[0];
        tank.aim = 1.75;
        tank.input = PlayerInput {
            movement: V2::new(1.0, 0.0),
            fire: true,
            steer_return: true,
            alt_fire: true,
            ability: true,
            ..Default::default()
        };
        let input = session.neutral_input(42);
        assert_eq!(input.sequence, 42);
        assert_eq!(input.aim, 1.75);
        assert_eq!(input.movement, V2::ZERO);
        assert!(!input.fire && !input.alt_fire && !input.ability);
        assert!(!input.steer_return);
    }

    #[test]
    fn highest_score_survives_death_and_respawn() {
        let content = Content::builtin();
        let mut session = Session::offline(
            WorldConfig {
                target_count: 0,
                ..Default::default()
            },
            0,
            "Pilot",
        );
        if let Engine::Offline(local) = &mut session.engine {
            local.world.tanks[0].score = 50_000;
            local.world.tanks[0].health = 0.0;
        }
        session.tick(PlayerInput::default(), &content);
        assert_eq!(session.achievement_tracker.highest_score(), 50_000);
        let tank = &session.display.as_ref().unwrap().tanks[0];
        assert!(!tank.alive && tank.score < 50_000);

        for sequence in 1..=200 {
            session.tick(
                PlayerInput {
                    sequence,
                    ability: true,
                    ..Default::default()
                },
                &content,
            );
        }
        assert!(session.display.as_ref().unwrap().tanks[0].alive);
        assert_eq!(session.achievement_tracker.highest_score(), 50_000);
    }

    #[test]
    fn living_idle_player_gets_no_bot_achievements_locally_or_from_wire_snapshots() {
        use tankyard_client::achievements::{Feed, unlock};
        use tankyard_core::Rect;
        use tankyard_protocol::{decode_snapshot, encode_snapshot};

        let content = Content::builtin();
        let mut session = Session::offline(
            WorldConfig {
                width: 1500.,
                height: 1100.,
                target_count: 36,
                seed: 42,
                ..Default::default()
            },
            8,
            "Pilot",
        );
        if let Engine::Offline(local) = &mut session.engine {
            // Keep the living player away from body-contact damage and shape
            // rewards while the bots play a real, unmodified FFA match.
            let player = local
                .world
                .tanks
                .iter_mut()
                .find(|t| t.id == session.player)
                .unwrap();
            player.pos = V2::new(35., 35.);
            player.protection = 3600.;
            local.world.walls.push(Rect {
                x: 80.,
                y: 0.,
                w: 20.,
                h: 100.,
            });
            local.world.walls.push(Rect {
                x: 0.,
                y: 80.,
                w: 100.,
                h: 20.,
            });
            local
                .world
                .targets
                .retain(|t| t.pos.x > 130. || t.pos.y > 130.);
        }
        let mut remote = Tracker::default();
        let mut offline_ids = vec![];
        let mut remote_ids = vec![];
        let mut offline_feed = Feed::default();
        let mut remote_feed = Feed::default();
        let mut tactics_exercised = (false, false);
        for sequence in 1..=12_000 {
            session.tick(
                PlayerInput {
                    sequence,
                    ..Default::default()
                },
                &content,
            );
            if sequence % 3 == 0 {
                let snapshot = session.display.as_ref().unwrap();
                for bot in snapshot.tanks.iter().filter(|tank| tank.bot) {
                    tactics_exercised.0 |= bot.kills > 0;
                    tactics_exercised.1 |= bot.class != "vector";
                }
                let received = decode_snapshot(&encode_snapshot(snapshot).unwrap())
                    .unwrap_or_else(|error| panic!("{error} at tick {}", snapshot.tick));
                let progress = remote
                    .observe(&received, session.player, &content, 0, 0)
                    .unwrap();
                unlock(progress, &mut remote_ids, &mut remote_feed);
                unlock(
                    session.achievement_tracker.progress(0, 0).unwrap(),
                    &mut offline_ids,
                    &mut offline_feed,
                );
            }
        }
        let snapshot = session.display.as_ref().unwrap();
        let player = snapshot
            .tanks
            .iter()
            .find(|t| t.id == session.player)
            .unwrap();
        assert!(player.alive);
        assert_eq!((player.kills, player.score, player.level), (0, 0, 1));
        assert!(tactics_exercised.0, "bots must actually fight");
        assert!(tactics_exercised.1, "bots must actually upgrade");
        assert_eq!(offline_ids, ["first_round"]);
        assert_eq!(remote_ids, offline_ids);
        assert_eq!(session.achievement_tracker.session_totals(), (1, 0));
        assert_eq!(remote.session_totals(), (1, 0));
    }

    #[test]
    fn sandbox_and_modded_sessions_never_record_personal_progress() {
        for config in [
            WorldConfig {
                mode: tankyard_core::Mode::Sandbox,
                ..Default::default()
            },
            WorldConfig {
                modded: true,
                ..Default::default()
            },
        ] {
            let mut session = Session::offline(config, 2, "Pilot");
            if let Engine::Offline(local) = &mut session.engine {
                let player = local
                    .world
                    .tanks
                    .iter_mut()
                    .find(|t| t.id == session.player)
                    .unwrap();
                player.kills = 100;
                player.score = 50_000;
            }
            session.tick(PlayerInput::default(), &Content::builtin());
            assert!(session.achievement_tracker.progress(0, 0).is_none());
            assert_eq!(session.achievement_tracker.session_totals(), (0, 0));
            assert_eq!(session.achievement_tracker.highest_score(), 0);
        }
    }
}
