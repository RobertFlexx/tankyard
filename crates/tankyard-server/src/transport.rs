use crate::{LocalSession, NetError, ServerSettings, unix_time};
use bastion_anticheat::{InputHistory, Ledger, PROOFS_TO_REMOVE, Proof, Verdict};
use renet::{Bytes, RenetServer, ServerEvent};
use renet_netcode::{ServerAuthentication, ServerConfig};
use std::{
    collections::HashMap,
    net::{SocketAddr, UdpSocket},
    time::Duration,
};
use tankyard_core::{DT, EntityId, EventKind, GameEvent, Mode, PlayerInput, TICK_RATE, V2};
use tankyard_protocol::*;

/// Snapshots in a row that carry walls after they change.
const WALL_REPEATS: f64 = 4.;

#[derive(Debug)]
pub(crate) struct Peer {
    pub entity: Option<EntityId>,
    pub connected_at: Duration,
    pub last_input_at: Duration,
    pub last_sequence: Option<u32>,
    input_history: InputHistory,
    /// Bastion's distinct proofs against this connection, kept across
    /// rounds, and which kinds have reached the audit.
    bastion: Ledger,
    pub control_tokens: f32,
    pub queued_control: Option<Bytes>,
    pub input_tokens: f32,
    pub voice_tokens: f32,
    pub last_voice_sequence: Option<u32>,
    pub voice_muted: bool,
    pub spectating: Option<EntityId>,
    pub disconnect_at: Option<Duration>,
    pub admin_key: Option<[u8; 32]>,
    pub admin_nonce: Option<[u8; 32]>,
    pub last_admin_sequence: Option<u64>,
    pub central_owner: bool,
    pub central_proof_used: bool,
    pub creator_nonce: Option<[u8; 32]>,
    pub creator: bool,
    pub creator_session_nonce: Option<[u8; 32]>,
    pub last_owner_sequence: Option<u64>,
    pub party_nonce: Option<[u8; 32]>,
    pub party_in_menu: bool,
    pub party_ready: bool,
    /// The arena this connection plays in.
    pub arena: usize,
    /// Wall geometry revision last carried in this peer's snapshots.
    pub walls_revision: Option<u32>,
    pub walls_sent_at: Duration,
    /// Malformed or invalid packets within the current strike window.
    pub strikes: u32,
    pub strike_window: Duration,
    /// The protocol version this client said hello with.
    pub protocol: u32,
    /// The last HUD list sent to this client, encoded, and when.
    pub hud_sent: Option<Bytes>,
    pub hud_sent_at: Duration,
}
impl Peer {
    pub(crate) fn new(now: Duration) -> Self {
        Self {
            entity: None,
            connected_at: now,
            last_input_at: now,
            last_sequence: None,
            input_history: InputHistory::default(),
            bastion: Ledger::default(),
            control_tokens: 24.,
            queued_control: None,
            input_tokens: 256.,
            voice_tokens: 8.,
            last_voice_sequence: None,
            voice_muted: false,
            spectating: None,
            disconnect_at: None,
            admin_key: None,
            admin_nonce: None,
            last_admin_sequence: None,
            central_owner: false,
            central_proof_used: false,
            creator_nonce: None,
            creator: false,
            creator_session_nonce: None,
            last_owner_sequence: None,
            party_nonce: None,
            party_in_menu: false,
            party_ready: false,
            arena: 0,
            walls_revision: None,
            walls_sent_at: Duration::ZERO,
            strikes: 0,
            strike_window: Duration::ZERO,
            protocol: PROTOCOL_VERSION,
            hud_sent: None,
            hud_sent_at: Duration::ZERO,
        }
    }
}

#[derive(Default, Clone, Debug)]
pub struct ServerMetrics {
    pub ticks: u64,
    pub dropped_catchup_ticks: u64,
    pub snapshots_sent: u64,
    pub snapshots_skipped: u64,
    pub snapshot_bytes: u64,
    /// Reliable notices not queued to a congested client.
    pub events_deferred: u64,
    pub rejected_packets: u64,
    pub last_tick_micros: u64,
    pub max_tick_micros: u64,
    pub last_snapshot_micros: u64,
    pub max_snapshot_micros: u64,
    tick_samples: Vec<u64>,
    sample_index: usize,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TickTiming {
    pub average_micros: f64,
    pub p95_micros: u64,
    pub p99_micros: u64,
    pub samples: usize,
}
impl ServerMetrics {
    fn record_tick(&mut self, micros: u64) {
        self.last_tick_micros = micros;
        self.max_tick_micros = self.max_tick_micros.max(micros);
        self.ticks += 1;
        if self.tick_samples.len() < 4096 {
            self.tick_samples.push(micros);
        } else {
            self.tick_samples[self.sample_index] = micros;
            self.sample_index = (self.sample_index + 1) % 4096;
        }
    }
    /// Percentiles of the most recent 4096 ticks. Sorting occurs only when
    /// diagnostics are requested, outside authoritative hot paths.
    pub fn tick_timing(&self) -> TickTiming {
        if self.tick_samples.is_empty() {
            return TickTiming::default();
        }
        let mut samples = self.tick_samples.clone();
        samples.sort_unstable();
        TickTiming {
            average_micros: samples.iter().map(|sample| *sample as f64).sum::<f64>()
                / samples.len() as f64,
            p95_micros: samples[(samples.len() - 1) * 95 / 100],
            p99_micros: samples[(samples.len() - 1) * 99 / 100],
            samples: samples.len(),
        }
    }
}

pub type OwnerExtension = fn(&mut UdpServer, EntityId, &[u8]) -> Result<String, String>;

#[cfg(test)]
#[path = "creator_tests.rs"]
mod creator_tests;

pub struct UdpServer {
    pub bastion: bastion_anticheat::Bastion,
    /// Independent matches on this server; arena 0 always exists.
    pub arenas: Vec<crate::arena::Arena>,
    pub settings: ServerSettings,
    pub address: SocketAddr,
    pub metrics: ServerMetrics,
    pub(crate) server: RenetServer,
    pub(crate) transport: crate::netcode::Transport,
    pub(crate) peers: HashMap<u64, Peer>,
    pub(crate) bans: Vec<crate::admin::Ban>,
    password_guard: crate::password_guard::PasswordGuard,
    pub(crate) elapsed: Duration,
    accumulator: Duration,
    snapshot_accumulator: Duration,
    important_events: Vec<GameEvent>,
    client_ids: Vec<u64>,
    snapshot_buffer: tankyard_core::Snapshot,
    snapshot_encoder: SnapshotEncoder,
    pub(crate) shutting_down: bool,
    content_hash: u64,
    pub(crate) loaded_mods: tankyard_mods::LoadedMods,
    /// The leader's plan for the next party round, its packs already loaded.
    pub(crate) party_plan: Option<(crate::PartyPlan, tankyard_mods::LoadedMods)>,
    game_data: Bytes,
    pub(crate) native_plugins: Vec<fn() -> Box<dyn tankyard_core::modding::ServerPlugin>>,
    pub(crate) access: crate::access::Access,
    pub(crate) account_verifier: Option<std::sync::Arc<dyn crate::access::AccountVerifier>>,
    global_authority: Option<std::sync::Arc<dyn crate::access::GlobalAuthority>>,
    pub(crate) chat: crate::chat::Chat,
    accounts_checked_at: u64,
    pub(crate) rotation_checked_at: Option<u64>,
    status_published: Option<Duration>,
    pub(crate) next_rotation: u64,
    pub(crate) party_roster_checked_at: Option<u64>,
    pub(crate) party_roster: Vec<PartyMember>,
    owner_extension: Option<OwnerExtension>,
    /// What bots learn, shared by every arena and saved now and then.
    pub(crate) bot_memory: tankyard_ai::SharedKnowledge,
    bot_memory_saved: Duration,
}

#[derive(Clone, Debug)]
pub struct AdminReply {
    pub message: String,
    pub shutdown: bool,
}

impl UdpServer {
    pub fn bind(mut settings: ServerSettings) -> Result<Self, NetError> {
        settings.validate()?;
        if settings.server_id.is_empty() {
            settings.server_id = renet_netcode::generate_random_bytes::<16>()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
        }
        let access =
            crate::access::Access::new(settings.server_id.clone(), settings.access_file.clone())
                .map_err(NetError)?;
        let chat = crate::chat::Chat::new(settings.kind, settings.chat_enabled);
        let loaded_mods = tankyard_lua::load_sources(&settings.mods).map_err(NetError)?;
        let mut session = LocalSession::with_mods(
            settings.world.clone(),
            settings.desired_bots(0),
            loaded_mods.clone(),
        )
        .map_err(NetError)?;
        session.bots.difficulty = settings.difficulty;
        let bot_memory =
            crate::bot_memory::load(settings.bot_memory_path(), &session.bundle.content);
        session.bots.share_knowledge(bot_memory.clone());
        if let Some(rules) = settings.rules_override {
            session.world.set_rules(rules).map_err(NetError)?;
        }
        let (content_hash, game_data) = player_game_data(&session.bundle)?;
        let socket = UdpSocket::bind(&settings.bind)?;
        crate::sockets::tune_udp(&socket, 1024 * 1024);
        let address = socket.local_addr()?;
        if settings.netcode_private_key.is_none() && !address.ip().is_loopback() {
            log::warn!(
                "Server is listening without secure netcode authentication. Do not expose private data or assume a password encrypts traffic."
            );
        }
        let transport = crate::netcode::Transport::new(
            ServerConfig {
                current_time: unix_time(),
                max_clients: settings.max_players,
                protocol_id: PROTOCOL_ID,
                public_addresses: if settings.public_addresses.is_empty() {
                    vec![address]
                } else {
                    settings.public_addresses.clone()
                },
                authentication: match &settings.netcode_private_key {
                    Some(key) => ServerAuthentication::Secure {
                        private_key: crate::config::parse_private_key(key)?,
                    },
                    None => ServerAuthentication::Unsecure,
                },
            },
            socket,
        )?;
        let bans = crate::admin::load_bans(&settings.ban_file)?;
        let snapshot_buffer = session.world.snapshot();
        let client_ids = Vec::with_capacity(settings.max_players);
        if settings.creator_admin_enabled() {
            log::info!(
                "Operator enabled signed creator administration for {} (audit: {}).",
                settings.server_id,
                settings.creator_audit_file()
            );
        }
        Ok(Self {
            bastion: Default::default(),
            arenas: vec![crate::arena::Arena::new(session)],
            next_rotation: u64::from(settings.map_rotation_seconds),
            rotation_checked_at: None,
            status_published: None,
            party_roster_checked_at: None,
            party_roster: Vec::new(),
            settings,
            address,
            metrics: ServerMetrics {
                tick_samples: Vec::with_capacity(4096),
                ..Default::default()
            },
            server: RenetServer::new(connection_config()),
            transport,
            peers: HashMap::new(),
            bans,
            password_guard: Default::default(),
            elapsed: Duration::ZERO,
            accumulator: Duration::ZERO,
            snapshot_accumulator: Duration::ZERO,
            important_events: Vec::with_capacity(128),
            client_ids,
            snapshot_buffer,
            snapshot_encoder: SnapshotEncoder::default(),
            shutting_down: false,
            content_hash,
            loaded_mods,
            party_plan: None,
            game_data,
            native_plugins: vec![],
            access,
            account_verifier: None,
            global_authority: None,
            chat,
            accounts_checked_at: 0,
            owner_extension: None,
            bot_memory,
            bot_memory_saved: Duration::ZERO,
        })
    }

    /// Receive immediately, run fixed 60 Hz steps, send 20 Hz AOI snapshots.
    /// Catch-up work is bounded to eight ticks; excess time is measured and
    /// dropped rather than allowing an overloaded host to spiral indefinitely.
    pub fn update(&mut self, elapsed: Duration) -> Result<(), NetError> {
        if self.shutting_down {
            return Ok(());
        }
        self.elapsed += elapsed;
        self.server.update(elapsed);
        self.publish_status();
        self.transport
            .update(elapsed, &mut self.server)
            .map_err(|e| NetError(e.to_string()))?;
        self.handle_connections();
        self.client_ids.clear();
        self.client_ids.extend(self.peers.keys().copied());
        for index in 0..self.client_ids.len() {
            let client = self.client_ids[index];
            if let Some(peer) = self.peers.get_mut(&client) {
                peer.control_tokens = (peer.control_tokens + elapsed.as_secs_f32() * 12.).min(24.);
                peer.input_tokens = (peer.input_tokens + elapsed.as_secs_f32() * 120.).min(256.);
                peer.voice_tokens = (peer.voice_tokens + elapsed.as_secs_f32() * 50.).min(8.);
            }
            self.receive_client(client);
        }
        self.expire_clients();
        self.update_map_rotation();
        self.update_party_roster();
        self.sync_bots();
        self.trim_arenas();
        // Transport and joins keep running; an empty arena pauses, and idle
        // time is discarded so the first player does not inherit catch-up work.
        let occupied: Vec<bool> = (0..self.arenas.len())
            .map(|arena| self.arena_humans(arena) > 0)
            .collect();
        let tick_time = Duration::from_secs_f64(1. / f64::from(TICK_RATE));
        if occupied.contains(&true) {
            self.accumulator += elapsed;
        } else {
            self.accumulator = Duration::ZERO;
        }
        let mut catchup = 0;
        while self.accumulator >= tick_time && catchup < 8 {
            self.accumulator -= tick_time;
            catchup += 1;
            let started = std::time::Instant::now();
            step_arenas(&mut self.arenas, &occupied);
            for (arena, &busy) in occupied.iter().enumerate() {
                if !busy || arena >= self.arenas.len() {
                    continue;
                }
                self.replicate_events(arena);
                let restart = {
                    let state = &mut self.arenas[arena];
                    if state.session.world.match_state.finished {
                        state.finished_for += DT;
                    }
                    state.finished_for >= self.settings.round_restart_seconds
                };
                if restart {
                    self.restart_arena(arena);
                }
            }
            self.metrics
                .record_tick(started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64);
        }
        if self.accumulator >= tick_time {
            let skipped = (self.accumulator.as_secs_f64() / tick_time.as_secs_f64()) as u64;
            self.metrics.dropped_catchup_ticks += skipped;
            self.accumulator =
                Duration::from_secs_f64(self.accumulator.as_secs_f64() % tick_time.as_secs_f64());
            log::warn!("server overloaded: dropped {skipped} catch-up ticks");
        }
        self.snapshot_accumulator += elapsed;
        let snapshot_time = Duration::from_secs_f64(1. / f64::from(self.settings.snapshot_rate));
        if self.snapshot_accumulator >= snapshot_time {
            self.snapshot_accumulator = Duration::from_secs_f64(
                self.snapshot_accumulator.as_secs_f64() % snapshot_time.as_secs_f64(),
            );
            self.replicate_snapshots();
            for arena in &mut self.arenas {
                arena.pending_effects.clear();
            }
        }
        self.transport.send_packets(&mut self.server);
        if self.elapsed.saturating_sub(self.bot_memory_saved)
            >= Duration::from_secs(crate::bot_memory::SAVE_SECONDS)
        {
            self.bot_memory_saved = self.elapsed;
            self.save_bot_memory();
        }
        Ok(())
    }

    /// Lets bots here learn into `memory`, shared with the game hosting this
    /// server, instead of their own.
    pub fn share_bot_memory(&mut self, memory: tankyard_ai::SharedKnowledge) {
        for arena in &mut self.arenas {
            arena.session.bots.share_knowledge(memory.clone());
        }
        self.bot_memory = memory;
    }

    /// Writes what bots learned, if anything, to the configured file.
    pub fn save_bot_memory(&self) {
        let path = self.settings.bot_memory_path();
        if let Err(error) = crate::bot_memory::save(path, &self.bot_memory) {
            log::warn!("Couldn't save bot memory to {}: {error}", path.display());
        }
    }

    pub fn player_count(&self) -> usize {
        self.peers.values().filter(|p| p.entity.is_some()).count()
    }
    pub(crate) fn sync_bots(&mut self) {
        if self.settings.party.is_some() {
            let humans = self.arena_humans(0);
            self.sync_party_bots(humans);
            return;
        }
        for arena in 0..self.arenas.len() {
            let desired = self.settings.desired_bots(self.arena_humans(arena));
            let world = &mut self.arenas[arena].session.world;
            // Wave enemies are managed by co-op, not the arena population policy.
            let is_arena_bot = |tank: &&tankyard_core::Tank| {
                tank.bot && !(world.config.mode == Mode::CoopPve && tank.team == 2)
            };
            let current = world.tanks.iter().filter(is_arena_bot).count();
            if current > desired {
                let ids: Vec<_> = world
                    .tanks
                    .iter()
                    .filter(is_arena_bot)
                    .skip(desired)
                    .map(|t| t.id)
                    .collect();
                for id in ids {
                    world.remove_player(id);
                }
            } else {
                for i in current..desired {
                    world.add_player(&format!("Vector {:02}", i + 1), true);
                }
            }
        }
    }
    pub fn player_id(&self, client: u64) -> Option<EntityId> {
        self.peers.get(&client)?.entity
    }
    pub fn set_account_verifier(
        &mut self,
        verifier: std::sync::Arc<dyn crate::access::AccountVerifier>,
    ) -> Result<(), NetError> {
        if self.player_count() > 0 || self.settings.netcode_private_key.is_none() {
            return Err(NetError(
                "configure account verification before players join, with authenticated transport"
                    .into(),
            ));
        }
        self.account_verifier = Some(verifier);
        Ok(())
    }
    pub fn set_global_authority(
        &mut self,
        gateway: std::sync::Arc<dyn crate::access::GlobalAuthority>,
    ) -> Result<(), NetError> {
        if self.settings.kind != ServerKind::Official
            || self.settings.netcode_private_key.is_none()
            || self.settings.global_audit_file.is_empty()
        {
            return Err(NetError(
                "global authority requires an official server, authenticated transport, and a private audit file".into(),
            ));
        }
        self.global_authority = Some(gateway);
        Ok(())
    }
    pub fn global_moderation(
        &mut self,
        credential: &str,
        action: crate::access::GlobalAction,
    ) -> Result<(), NetError> {
        let now = unix_time().as_secs();
        let staff = crate::access::authorize_global(
            self.settings.kind,
            self.global_authority.as_deref(),
            credential,
            &action,
            now,
        )
        .map_err(NetError)?;
        crate::access::audit(
            &self.settings.global_audit_file,
            &crate::access::AuditRecord {
                time: now,
                actor: &staff.account,
                action: "global_moderation",
                target: "backend",
                reason: &format!("{action:?}"),
                ..Default::default()
            },
        )
        .map_err(NetError)?;
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.global_authority
                .as_ref()
                .unwrap()
                .enforce(&staff, &action)
        }))
        .map_err(|_| NetError("global enforcement failed".into()))?
        .map_err(NetError)?;
        if let crate::access::GlobalAction::SuspendAccount { account, .. } = &action {
            for client in self.access.clients_for_account(account) {
                self.reject(client, "Account access is unavailable.");
            }
        }
        if let crate::access::GlobalAction::KickOfficialPlayer { client, reason } = action
            && self.peers.contains_key(&client)
        {
            self.reject(client, &reason);
        }
        Ok(())
    }

    fn handle_connections(&mut self) {
        while let Some(event) = self.server.get_event() {
            match event {
                ServerEvent::ClientConnected { client_id } => {
                    self.peers.insert(client_id, Peer::new(self.elapsed));
                    let blocked = self
                        .transport
                        .client_addr(client_id)
                        .is_some_and(|address| {
                            self.bans.iter().any(|ban| {
                                ban.matches(
                                    address.ip(),
                                    client_id,
                                    self.settings.shared_relay(address.ip()),
                                    unix_time().as_secs(),
                                )
                            })
                        });
                    if blocked {
                        self.reject(client_id, "This address is temporarily banned.");
                    }
                }
                ServerEvent::ClientDisconnected { client_id, reason } => {
                    self.party_roster_checked_at = None;
                    self.access.remove(client_id);
                    self.chat.remove(client_id);
                    self.status_published = None;
                    if let Some(peer) = self.peers.remove(&client_id)
                        && let Some(entity) = peer.entity
                    {
                        let arena = peer.arena.min(self.arenas.len() - 1);
                        self.arenas[arena].session.world.remove_player(entity);
                        self.broadcast_arena(arena, &ServerControl::PlayerLeft { player: entity });
                    }
                    log::info!("client {client_id} disconnected: {reason}");
                }
            }
        }
    }

    fn receive_client(&mut self, client: u64) {
        if self
            .peers
            .get(&client)
            .is_none_or(|p| p.disconnect_at.is_some())
        {
            return;
        }
        for _ in 0..32 {
            let Some(bytes) = self
                .peers
                .get_mut(&client)
                .and_then(|peer| peer.queued_control.take())
                .or_else(|| self.server.receive_message(client, CONTROL_CHANNEL))
            else {
                break;
            };
            if !self.take_token(client, true) {
                // A delayed reliable burst is backpressured, not discarded or
                // treated as cheating. The reliable channel and this one-slot
                // pending buffer have fixed memory and work limits.
                if let Some(peer) = self.peers.get_mut(&client) {
                    peer.queued_control = Some(bytes);
                }
                break;
            }
            match decode_control_request(&bytes) {
                Ok(message) if message.valid() => self.handle_control(client, message),
                Ok(message) => {
                    // Validation before a successful version negotiation is a
                    // handshake failure, including a party's second Hello.
                    if matches!(message, ClientControl::Hello { .. })
                        || self.peers.get(&client).is_none_or(|p| p.entity.is_none())
                    {
                        self.metrics.rejected_packets += 1;
                        self.bastion.note_rejected_request();
                        self.reject(client, "Invalid handshake.");
                        return;
                    }
                    // Staff requests are checked against game data, such as
                    // rule ranges, that can move between patch releases of
                    // one protocol. A mismatch is refused, never a proof.
                    if matches!(message, ClientControl::Admin { .. }) {
                        self.metrics.rejected_packets += 1;
                        self.bastion.note_rejected_request();
                        self.community_result(
                            client,
                            Err(crate::NetError(
                                "The server could not accept that request.".into(),
                            )),
                        );
                    } else if let Some(peer) = self.peers.get_mut(&client) {
                        let proof = peer.bastion.control_proof();
                        if self.bastion_proof(client, proof) {
                            return;
                        }
                    }
                }
                Err(_) => {
                    self.metrics.rejected_packets += 1;
                    self.bastion.note_rejected_request();
                    // The handshake must be well formed. Afterwards a bad
                    // request is refused on its own; only sustained abuse,
                    // never one odd packet, ends the connection.
                    let joined = self.peers.get(&client).is_some_and(|p| p.entity.is_some());
                    if !joined || self.strike(client) {
                        self.reject(client, "Malformed control request.");
                        return;
                    }
                    self.community_result(
                        client,
                        Err(crate::NetError(
                            "The server could not accept that request.".into(),
                        )),
                    );
                }
            }
            if self
                .peers
                .get(&client)
                .is_none_or(|p| p.disconnect_at.is_some())
            {
                return;
            }
        }
        let mut newest = None;
        for _ in 0..64 {
            let Some(bytes) = self.server.receive_message(client, REALTIME_CHANNEL) else {
                break;
            };
            if !self.take_token(client, false) {
                // Delayed UDP / WebSocket traffic can arrive in a burst. Drop
                // excess realtime state within the fixed work budget; never
                // disconnect a player because their packets arrived together.
                self.metrics.rejected_packets += 1;
                continue;
            }
            let inputs = match decode_input_frames(&bytes) {
                Ok(inputs) => inputs,
                Err(_) => {
                    self.metrics.rejected_packets += 1;
                    self.bastion.note_rejected_request();
                    if self.strike(client) {
                        self.reject(client, "Malformed player input.");
                        return;
                    }
                    continue;
                }
            };
            let Some(peer) = self.peers.get_mut(&client) else {
                return;
            };
            if peer.entity.is_none() {
                continue;
            }
            if let Err(proof) = peer.input_history.check(&inputs, self.elapsed) {
                if self.bastion_proof(client, proof) {
                    return;
                }
                continue;
            }
            for input in inputs.iter() {
                let baseline = newest
                    .map(|i: PlayerInput| i.sequence)
                    .or(peer.last_sequence);
                let Some(mut input) = self.bastion.input(input, baseline) else {
                    continue;
                };
                if let Some(previous) = newest {
                    // A short click can share a delayed packet batch with its
                    // release. Keep the tap while using the newest movement/aim.
                    input.fire |= previous.fire;
                    input.ability |= previous.ability;
                }
                newest = Some(input);
            }
        }
        let last = self.arenas.len() - 1;
        if let Some(input) = newest
            && let Some(peer) = self.peers.get_mut(&client)
            && let Some(entity) = peer.entity
        {
            let world = &mut self.arenas[peer.arena.min(last)].session.world;
            // A fresh connection may start anywhere in the u32 sequence space.
            // Later sequence gaps establish order without advancing game time.
            if peer.last_sequence.is_none()
                && let Some(tank) = world.tanks.iter_mut().find(|t| t.id == entity)
            {
                tank.last_input = input.sequence;
            }
            if world.set_input(entity, input) {
                peer.last_sequence = Some(input.sequence);
                peer.last_input_at = self.elapsed;
            }
        }
        self.receive_voice(client);
    }

    fn receive_voice(&mut self, client: u64) {
        // Who hears this speaker, and how loudly: positions hold still for
        // every frame that arrived together, so it is worked out once.
        let mut heard_by: Option<Vec<(u64, u8)>> = None;
        // A party talks like a call: its members hear each other at full
        // volume wherever they are, down or alive, in menus and between rounds.
        let party = self.settings.party.is_some();
        for _ in 0..16 {
            let Some(bytes) = self.server.receive_message(client, VOICE_CHANNEL) else {
                break;
            };
            let Some(peer) = self.peers.get_mut(&client) else {
                return;
            };
            if peer.voice_tokens < 1. {
                self.metrics.rejected_packets += 1;
                continue;
            }
            peer.voice_tokens -= 1.;
            let Ok(frame) = decode_voice(&bytes) else {
                self.metrics.rejected_packets += 1;
                continue;
            };
            let arena = peer.arena.min(self.arenas.len() - 1);
            let world = &self.arenas[arena].session.world;
            if !self.settings.voice_enabled
                || peer.disconnect_at.is_some()
                || (world.match_state.finished && !party)
                || frame.round != world.match_state.round
                || peer
                    .last_voice_sequence
                    .is_some_and(|last| !sequence_newer(frame.sequence, last))
            {
                continue;
            }
            peer.last_voice_sequence = Some(frame.sequence);
            let Some(player) = peer.entity else { continue };
            if self.access.muted(client, unix_time().as_secs()) {
                continue;
            }
            let recipients = heard_by.get_or_insert_with(|| {
                if party {
                    return self
                        .peers
                        .iter()
                        .filter(|&(&id, peer)| {
                            id != client && peer.disconnect_at.is_none() && peer.entity.is_some()
                        })
                        .map(|(&id, _)| (id, u8::MAX))
                        .collect();
                }
                let world = &self.arenas[arena].session.world;
                let alive = |id: EntityId| {
                    world
                        .tanks
                        .iter()
                        .find(|t| t.id == id && t.tangible() && t.health > 0.)
                        .map(|t| t.pos)
                };
                // Voice position and sender identity come exclusively from the
                // server. Dead players cannot relay scouting information to
                // living players.
                let Some(position) = alive(player) else {
                    return Vec::new();
                };
                self.peers
                    .iter()
                    .filter_map(|(&id, peer)| {
                        if id == client || peer.disconnect_at.is_some() || peer.arena != arena {
                            return None;
                        }
                        let listener = alive(peer.entity?)?;
                        let volume = (voice_gain(position.distance(listener)) * 255.).round() as u8;
                        (volume > 0).then_some((id, volume))
                    })
                    .collect()
            });
            let mut packet = VoicePacket {
                player,
                volume: 0,
                frame,
            };
            for &(recipient, volume) in recipients.iter() {
                packet.volume = volume;
                if let Ok(bytes) = encode(&packet, MAX_VOICE_BYTES)
                    && self
                        .server
                        .can_send_message(recipient, VOICE_CHANNEL, bytes.len())
                {
                    self.server.send_message(recipient, VOICE_CHANNEL, bytes);
                }
            }
        }
    }

    /// Count a malformed packet. True once a peer sends a sustained stream of
    /// them, which no correct client does, even on a lossy link.
    fn strike(&mut self, client: u64) -> bool {
        let Some(peer) = self.peers.get_mut(&client) else {
            return true;
        };
        if self.elapsed.saturating_sub(peer.strike_window) > Duration::from_secs(10) {
            peer.strike_window = self.elapsed;
            peer.strikes = 0;
        }
        peer.strikes += 1;
        peer.strikes > 12
    }

    /// Refuse the complete offending message and count its proof. Only a
    /// joined connection can reach this path, and only the connection is
    /// removed: no account, address or other relay user is sanctioned.
    /// Returns whether the connection is being removed.
    fn bastion_proof(&mut self, client: u64, proof: Proof) -> bool {
        self.metrics.rejected_packets += 1;
        self.bastion.note_rejected_request();
        let enforce = self.settings.bastion_mode == crate::BastionMode::Enforce;
        let Some(peer) = self.peers.get_mut(&client) else {
            return true;
        };
        if peer.disconnect_at.is_some() {
            return true;
        }
        let verdict = peer.bastion.record(proof, self.elapsed);
        let Verdict::Recorded { count } = verdict else {
            return false;
        };
        let remove = enforce && verdict.removes();
        let violation = proof.violation;
        // Enforcing, every distinct proof is written: at most a few before
        // removal. Observing, each kind once per connection; a failed write
        // leaves it to the next proof of that kind.
        if enforce || peer.bastion.unreported(violation) {
            let name = peer
                .entity
                .and_then(|id| {
                    self.arenas
                        .get(peer.arena)?
                        .session
                        .world
                        .tanks
                        .iter()
                        .find(|tank| tank.id == id)
                        .map(|tank| tank.name.as_str())
                })
                .unwrap_or("player");
            let reason = if remove {
                format!(
                    "Disconnected {name} (connection {client}) after {count} proofs. {}",
                    violation.reason()
                )
            } else if enforce {
                format!(
                    "Recorded proof {count} of {PROOFS_TO_REMOVE} against {name} (connection {client}). {}",
                    violation.reason()
                )
            } else {
                format!(
                    "Observed {name} (connection {client}). {}",
                    violation.reason()
                )
            };
            log::warn!("Bastion: {reason}");
            match crate::access::audit(
                self.settings.creator_audit_file(),
                &crate::access::AuditRecord {
                    time: unix_time().as_secs(),
                    actor: "Bastion",
                    actor_name: "Bastion",
                    action: "server_moderation",
                    target: &client.to_string(),
                    target_name: name,
                    reason: &reason,
                },
            ) {
                Ok(()) => peer.bastion.mark_reported(violation),
                Err(error) => log::warn!("Could not write the Bastion audit entry: {error}"),
            }
        }
        if remove {
            self.reject(
                client,
                &format!("Bastion disconnected this session. {}", violation.reason()),
            );
        }
        remove
    }

    fn take_token(&mut self, client: u64, control: bool) -> bool {
        let Some(peer) = self.peers.get_mut(&client) else {
            return false;
        };
        let tokens = if control {
            &mut peer.control_tokens
        } else {
            &mut peer.input_tokens
        };
        if *tokens < 1. {
            return false;
        }
        *tokens -= 1.;
        true
    }

    fn handle_control(&mut self, client: u64, message: ClientControl) {
        let entity = self.peers.get(&client).and_then(|p| p.entity);
        if let ClientControl::Hello {
            protocol,
            content: _,
            name,
            password,
            account_token,
            admin_key,
            party_proof,
            arena: preferred,
        } = message
        {
            if entity.is_some() {
                self.reject(client, "Duplicate handshake.");
                return;
            }
            if !(MIN_PROTOCOL_VERSION..=PROTOCOL_VERSION).contains(&protocol) {
                self.reject(client, protocol_mismatch(protocol));
                return;
            }
            if let Some(peer) = self.peers.get_mut(&client) {
                peer.protocol = protocol;
            }
            if let Some(party) = &self.settings.party {
                if let Some(signature) = party_proof {
                    let nonce = self
                        .peers
                        .get_mut(&client)
                        .and_then(|p| p.party_nonce.take());
                    let verified = nonce.is_some_and(|nonce| {
                        verify_party(
                            &party.public_key,
                            client,
                            &nonce,
                            &self.settings.server_id,
                            &admin_key,
                            &signature,
                        )
                    });
                    if !verified {
                        self.reject(client, "Invalid or expired party invite proof.");
                        return;
                    }
                } else {
                    let nonce = renet_netcode::generate_random_bytes();
                    if let Some(peer) = self.peers.get_mut(&client) {
                        if peer.party_nonce.is_some() {
                            self.reject(client, "Party proof required.");
                            return;
                        }
                        peer.party_nonce = Some(nonce);
                    }
                    self.send_control(
                        client,
                        &ServerControl::PartyChallenge {
                            nonce,
                            server_id: self.settings.server_id.clone(),
                        },
                    );
                    return;
                }
            }
            let address = self.transport.client_addr(client).map(|a| a.ip());
            if !self.settings.password.is_empty()
                && let Some(ip) = address
                && self
                    .password_guard
                    .locked(ip, self.settings.shared_relay(ip), self.elapsed)
            {
                self.reject(client, crate::password_guard::LOCKED_OUT);
                return;
            }
            if !crate::password_guard::same_password(&password, &self.settings.password) {
                if !self.settings.password.is_empty()
                    && let Some(ip) = address
                {
                    self.password_guard.missed(ip, self.elapsed);
                }
                self.reject(client, "Incorrect server password.");
                return;
            }
            if let Some(ip) = address {
                let shared = self.settings.shared_relay(ip);
                self.password_guard.passed(ip, shared);
            }
            let account = if let Some(credential) = account_token {
                if self.settings.netcode_private_key.is_none() {
                    self.reject(client, "Accounts require authenticated transport.");
                    return;
                }
                let context = crate::access::AccountContext {
                    server_id: &self.settings.server_id,
                    client_id: client,
                    now: unix_time().as_secs(),
                    secure_transport: true,
                };
                match self
                    .account_verifier
                    .as_ref()
                    .ok_or("Account verification is unavailable.")
                    .and_then(|v| {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            v.verify(&credential, &context)
                        }))
                        .map_err(|_| "Account verification failed.")?
                        .map_err(|_| "Account verification failed.")
                    }) {
                    Ok(account) => Some(account),
                    Err(error) => {
                        self.reject(client, error);
                        return;
                    }
                }
            } else {
                None
            };
            if self.settings.require_accounts && account.is_none() {
                self.reject(client, "An account is required.");
                return;
            }
            if let Err(error) = self.access.add(client, account, unix_time().as_secs()) {
                self.reject(client, &error);
                return;
            }
            if self.chat.enabled() {
                let role = self.access.grant(client, unix_time().as_secs()).role;
                let _ = self.chat.join(client, "lobby", role);
            }
            let name = sanitize_name(&name);
            let arena = match self.choose_arena(preferred.map(usize::from)) {
                Ok(arena) => arena,
                Err(error) => {
                    log::error!("could not open an arena: {error}");
                    self.reject(client, "The server could not open another arena.");
                    return;
                }
            };
            let player = self.join_arena(client, arena, &name);
            if let Some(peer) = self.peers.get_mut(&client) {
                peer.admin_key = Some(admin_key);
            }
            self.admin_challenge(client);
            let nonce = renet_netcode::generate_random_bytes::<32>();
            if let Some(peer) = self.peers.get_mut(&client) {
                peer.creator_nonce = Some(nonce);
            }
            self.send_control(
                client,
                &ServerControl::CreatorChallenge {
                    nonce,
                    owner_extension: self.creator_admin_available(),
                    server_id: self.settings.server_id.clone(),
                },
            );
            self.broadcast_arena(
                arena,
                &ServerControl::PlayerJoined {
                    player,
                    name: name.clone(),
                },
            );
            self.party_roster_checked_at = None;
            log::info!(
                "{name} joined arena {} as entity {player} (client {client})",
                arena + 1
            );
            return;
        }
        let Some(player) = entity else {
            self.reject(
                client,
                "Complete the handshake before sending gameplay requests.",
            );
            return;
        };
        let arena = self.arena_of(client);
        let permitted = self.settings.allow_sandbox
            && self.arenas[arena].session.world.config.mode == Mode::Sandbox;
        let accepted = match message {
            ClientControl::PartyReady { ready } => {
                if self.settings.party.is_some() {
                    if let Some(peer) = self.peers.get_mut(&client) {
                        peer.party_ready = ready;
                    }
                    self.party_roster_checked_at = None;
                    true
                } else {
                    false
                }
            }
            ClientControl::PartyPresence { in_menu } => {
                if self.settings.party.is_some() {
                    if let Some(peer) = self.peers.get_mut(&client) {
                        peer.party_in_menu = in_menu;
                    }
                    self.party_roster_checked_at = None;
                    true
                } else {
                    false
                }
            }
            ClientControl::CreatorProof { signature } => {
                let proof = self
                    .peers
                    .get_mut(&client)
                    .and_then(|p| p.creator_nonce.take());
                let verified = proof.is_some_and(|nonce| {
                    bastion_anticheat::creator_proof(
                        client,
                        &nonce,
                        &self.settings.server_id,
                        &signature,
                    )
                });
                if verified {
                    if let Some(p) = self.peers.get_mut(&client) {
                        p.creator = true;
                        p.creator_session_nonce = proof;
                    }
                    if let Some(t) = self.arenas[arena]
                        .session
                        .world
                        .tanks
                        .iter_mut()
                        .find(|t| t.id == player)
                    {
                        t.game_creator = true;
                    }
                }
                verified
            }
            ClientControl::OwnerExtension {
                round,
                sequence,
                payload,
                signature,
            } => {
                let result = self
                    .apply_owner_extension(client, player, round, sequence, &payload, &signature);
                match result {
                    Ok(reason) => self.send_control(
                        client,
                        &ServerControl::Action {
                            accepted: true,
                            reason,
                        },
                    ),
                    Err(error) => self.community_result(client, Err(error)),
                }
                return;
            }
            ClientControl::Spectate { round, target } => {
                let tanks = &self.arenas[arena].session.world.tanks;
                let valid = round == self.arenas[arena].session.world.match_state.round
                    && tanks.iter().any(|t| t.id == player && !t.alive)
                    && target.is_none_or(|requested| {
                        tankyard_core::spectator_target(
                            tanks,
                            player,
                            target,
                            self.arenas[arena].session.world.config.mode,
                        )
                        .is_some_and(|t| t.id == requested)
                    });
                if valid && let Some(peer) = self.peers.get_mut(&client) {
                    peer.spectating = target;
                }
                valid
            }
            ClientControl::Chat { room, text } => {
                let result = self.player_chat(client, room, text);
                self.community_result(client, result);
                return;
            }
            ClientControl::JoinRoom { room } => {
                let result = self.join_room(client, &room);
                self.community_result(client, result);
                return;
            }
            ClientControl::CentralOwnerProof { signature } => {
                let result = self.central_owner_proof(client, &signature);
                self.community_result(client, result);
                return;
            }
            ClientControl::Admin {
                round,
                sequence,
                command,
                signature,
            } => {
                let applied = match command {
                    ServerCommand::Kick { .. } => "Player removed.",
                    ServerCommand::LiftBan { .. } => "Ban lifted.",
                    ServerCommand::SummonBoss { .. } => "Boss summoned.",
                    ServerCommand::DismissBosses => "Bosses dismissed.",
                    ServerCommand::SetOwnTank { .. } => "Your tank settings were applied.",
                    // A read answers with its data, which is reply enough.
                    ServerCommand::ReadAudit
                    | ServerCommand::ReadOwnTank
                    | ServerCommand::ReadBans
                    | ServerCommand::ReadHealth => "",
                    _ => "Server command applied.",
                };
                let result =
                    self.signed_server_command(client, round, sequence, command, &signature);
                match result {
                    Ok(()) => self.send_control(
                        client,
                        &ServerControl::Action {
                            accepted: true,
                            reason: applied.into(),
                        },
                    ),
                    Err(error) => self.community_result(client, Err(error)),
                }
                return;
            }
            ClientControl::UpgradeStat { stat, count } => {
                let mut accepted = false;
                for _ in 0..count {
                    if !self.arenas[arena]
                        .session
                        .world
                        .upgrade_stat(player, usize::from(stat))
                    {
                        break;
                    }
                    accepted = true;
                }
                accepted
            }
            ClientControl::Evolve { class } => {
                self.arenas[arena].session.world.evolve(player, &class)
            }
            ClientControl::Choose { menu, option } => self.arenas[arena]
                .session
                .world
                .choose(player, menu, option),
            ClientControl::SandboxLevel { level } => {
                permitted
                    && self.arenas[arena]
                        .session
                        .world
                        .sandbox_level(player, level)
            }
            ClientControl::SandboxClass { class } => {
                permitted
                    && self.arenas[arena]
                        .session
                        .world
                        .sandbox_class(player, &class)
            }
            ClientControl::SandboxInvulnerability { enabled } => {
                permitted
                    && self.arenas[arena]
                        .session
                        .world
                        .sandbox_invulnerability(player, enabled)
            }
            ClientControl::SandboxBoss { kind } => {
                if permitted && self.arenas[arena].session.world.bosses.len() < 12 {
                    self.arenas[arena].session.world.spawn_boss(kind) != 0
                } else {
                    false
                }
            }
            ClientControl::Leave => {
                self.reject(client, "Disconnected.");
                return;
            }
            ClientControl::Hello { .. } => unreachable!(),
        };
        self.send_control(
            client,
            &ServerControl::Action {
                accepted,
                reason: if accepted {
                    String::new()
                } else {
                    "Upgrade is locked, invalid, or not permitted by this server.".into()
                },
            },
        );
        // Evolution events are emitted by validated control requests between
        // simulation steps; publish them before World::step clears its events.
        self.replicate_events(arena);
    }

    /// Add a connected client's tank to an arena and greet it.
    pub(crate) fn join_arena(&mut self, client: u64, arena: usize, name: &str) -> EntityId {
        self.status_published = None;
        if let Some(peer) = self.peers.get_mut(&client) {
            peer.arena = arena;
            peer.walls_revision = None;
        }
        let world = &mut self.arenas[arena].session.world;
        let player = world.add_player(name, false);
        if let Some(party) = &self.settings.party
            && party.starting_level > 1
        {
            world.set_practice_level(player, party.starting_level);
        }
        if self.settings.party.is_some() && world.config.mode.teams() > 0 {
            let team = if world.config.mode == Mode::Infection && world.match_state.arena.wave > 0 {
                2
            } else {
                1
            };
            world.assign_team(player, team);
        }
        if let Some(peer) = self.peers.get_mut(&client) {
            peer.entity = Some(player);
            peer.last_sequence = None;
            peer.input_history = InputHistory::default();
            peer.spectating = None;
            peer.last_voice_sequence = None;
            if let Some(tank) = world.tanks.iter_mut().find(|t| t.id == player) {
                tank.game_creator = peer.creator;
            }
        }
        self.sync_bots();
        self.welcome(client, player);
        player
    }

    /// Refresh the status answer each second, and at once after a join or
    /// leave so a probe never reports a stale population.
    fn publish_status(&mut self) {
        if self
            .status_published
            .is_none_or(|at| self.elapsed.saturating_sub(at) >= Duration::from_secs(1))
        {
            self.status_published = Some(self.elapsed);
            self.transport.status = tankyard_protocol::encode_status(&self.status());
        }
    }

    /// What a status query reports: the server and each open lobby.
    pub fn status(&self) -> tankyard_protocol::ServerStatus {
        // One arena of any size holds up to max_players.
        let capacity = match self.arena_capacity() {
            0 => self.settings.max_players,
            capacity => capacity,
        };
        let lobbies = self
            .arenas
            .iter()
            .enumerate()
            .map(|(index, arena)| {
                let session = &arena.session;
                tankyard_protocol::LobbyStatus {
                    humans: self.arena_humans(index).min(255) as u8,
                    bots: session
                        .world
                        .tanks
                        .iter()
                        .filter(|t| t.bot)
                        .count()
                        .min(255) as u8,
                    capacity: capacity.min(255) as u8,
                    mode: session
                        .bundle
                        .mode_name
                        .clone()
                        .unwrap_or_else(|| session.world.config.mode.name().to_owned()),
                    map: session
                        .bundle
                        .maps
                        .iter()
                        .find(|map| map.id == session.world.config.map)
                        .map_or_else(|| session.world.config.map.clone(), |map| map.name.clone()),
                }
            })
            .collect::<Vec<_>>();
        tankyard_protocol::ServerStatus {
            protocol: tankyard_protocol::PROTOCOL_VERSION,
            version: env!("CARGO_PKG_VERSION").into(),
            name: self.settings.name.clone(),
            players: lobbies.iter().map(|l| u16::from(l.humans)).sum(),
            max_players: self.settings.max_players.min(u16::MAX as usize) as u16,
            password: !self.settings.password.is_empty(),
            official: self.settings.kind == tankyard_protocol::ServerKind::Official,
            mods: self.arenas[0]
                .session
                .bundle
                .mods
                .iter()
                .map(|m| m.name.clone())
                .collect(),
            lobbies,
        }
    }

    fn welcome(&mut self, client: u64, player: EntityId) {
        let arena = self.arena_of(client);
        // Players in a split server see which group they joined.
        let server_name = if self.max_arenas() > 1 {
            let suffix = format!(" · Arena {}", arena + 1);
            let mut name = String::new();
            for c in self.settings.name.chars() {
                if name.len() + c.len_utf8() + suffix.len() > 96 {
                    break;
                }
                name.push(c);
            }
            name + &suffix
        } else {
            self.settings.name.clone()
        };
        self.send_control_bytes(client, self.game_data.clone());
        // Clients check that the welcome carries their own version.
        let protocol = self
            .peers
            .get_mut(&client)
            .map_or(PROTOCOL_VERSION, |peer| {
                // A new welcome starts a new HUD on the client.
                peer.hud_sent = None;
                peer.protocol
            });
        self.send_control(
            client,
            &ServerControl::Welcome {
                protocol,
                content: self.content_hash,
                player,
                round: self.arenas[arena].session.world.match_state.round,
                server_name,
                sandbox_allowed: self.settings.allow_sandbox
                    && self.settings.world.mode == Mode::Sandbox,
                tick_rate: TICK_RATE,
            },
        );
        self.send_access(client);
        self.send_rooms(client);
        self.send_rotation(client);
        self.send_control(
            client,
            &ServerControl::MatchSettings {
                settings: self.match_settings(),
            },
        );
    }
    pub(crate) fn send_access(&mut self, client: u64) {
        self.sync_player_badge(client);
        let grant = self.access.grant(client, unix_time().as_secs());
        self.send_control(
            client,
            &ServerControl::Access {
                kind: self.settings.kind,
                chat_enabled: self.settings.kind == ServerKind::Community
                    && self.settings.chat_enabled,
                role: grant.role,
                permissions: grant.permissions,
            },
        );
        self.send_voice_status(client);
    }
    pub(crate) fn send_voice_status(&mut self, client: u64) {
        let muted = self.access.muted(client, unix_time().as_secs());
        if let Some(peer) = self.peers.get_mut(&client) {
            peer.voice_muted = muted;
        }
        self.send_control(
            client,
            &ServerControl::VoiceStatus {
                enabled: self.settings.voice_enabled,
                muted,
            },
        );
    }
    /// Load the packs for the party's next round, without touching this one.
    /// Nothing changes until the leader's `ConfigureParty` proves they work.
    pub fn plan_party(&mut self, plan: crate::PartyPlan) -> Result<(), NetError> {
        if self.settings.party.is_none() {
            return Err(NetError("Only a party can plan its next round.".into()));
        }
        if plan.mods.len() > tankyard_mods::MAX_MODS
            || plan.boss_rush.len() > tankyard_core::MOST_RUSH_BOSSES
        {
            return Err(NetError("That is too much for one party round.".into()));
        }
        let loaded = tankyard_lua::load_sources(&plan.mods).map_err(NetError)?;
        self.party_plan = Some((plan, loaded));
        Ok(())
    }
    /// Check that `plan` can start a round of `candidate`, then adopt its
    /// packs. Until this succeeds the server carries on as it was.
    pub(crate) fn adopt_party_plan(
        &mut self,
        candidate: &mut ServerSettings,
        (plan, loaded): (crate::PartyPlan, tankyard_mods::LoadedMods),
    ) -> Result<(), NetError> {
        candidate.mods = plan.mods;
        candidate.world.boss_rush = plan.boss_rush;
        candidate.validate()?;
        let mut trial = LocalSession::with_mods(
            candidate.world.clone(),
            candidate.desired_bots(0),
            loaded.clone(),
        )
        .map_err(NetError)?;
        for factory in &self.native_plugins {
            trial.install_plugin(factory()).map_err(NetError)?;
        }
        player_game_data(&trial.bundle)?;
        self.loaded_mods = loaded;
        Ok(())
    }
    pub fn reload_mods(&mut self) -> Result<(), NetError> {
        self.party_plan = None;
        let loaded = tankyard_lua::load_sources(&self.settings.mods).map_err(NetError)?;
        let mut candidate = LocalSession::with_mods(
            self.settings.world.clone(),
            self.settings.bot_count,
            loaded.clone(),
        )
        .map_err(NetError)?;
        for factory in &self.native_plugins {
            candidate.install_plugin(factory()).map_err(NetError)?;
        }
        let (hash, data) = player_game_data(&candidate.bundle)?;
        self.content_hash = hash;
        self.loaded_mods = loaded;
        self.game_data = data;
        self.restart_round();
        Ok(())
    }
    /// Install trusted, host-owned administration code before accepting peers.
    /// Host policy must allow it; no gameplay role or username can enable it.
    pub fn set_owner_extension(&mut self, handler: OwnerExtension) -> Result<(), NetError> {
        if !self.creator_admin_available() {
            return Err(NetError(
                "The operator must enable creator_admin first.".into(),
            ));
        }
        if self.player_count() > 0 {
            return Err(NetError(
                "Install extensions before players connect.".into(),
            ));
        }
        self.owner_extension = Some(handler);
        Ok(())
    }
    fn apply_owner_extension(
        &mut self,
        client: u64,
        player: EntityId,
        round: u32,
        sequence: u64,
        payload: &[u8],
        signature: &[u8],
    ) -> Result<String, NetError> {
        if !self
            .peers
            .get(&client)
            .is_some_and(|p| p.creator && p.disconnect_at.is_none())
        {
            return Err(NetError("Verified creator identity required.".into()));
        }
        if !self.creator_admin_available() {
            return Err(NetError(
                "Creator administration is disabled by this host.".into(),
            ));
        }
        let arena = self.arena_of(client);
        let current_round = self.arenas[arena].session.world.match_state.round;
        if round != current_round || payload.is_empty() || payload.len() > 1024 {
            return Err(NetError("Invalid or outdated extension command.".into()));
        }
        let peer = self
            .peers
            .get_mut(&client)
            .ok_or_else(|| NetError("Creator connection closed.".into()))?;
        let nonce = peer
            .creator_session_nonce
            .ok_or_else(|| NetError("Creator verification required.".into()))?;
        if !bastion_anticheat::creator_command(bastion_anticheat::CreatorCommand {
            client,
            nonce: &nonce,
            server: &self.settings.server_id,
            round,
            current_round,
            sequence,
            previous_sequence: peer.last_owner_sequence,
            payload,
            signature,
        }) {
            return Err(NetError(
                "Invalid or replayed creator command signature.".into(),
            ));
        }
        peer.last_owner_sequence = Some(sequence);
        let handler = self.owner_extension.unwrap_or(crate::creator::handle);
        if !self.access.take_admin_token(client, unix_time().as_secs()) {
            return Err(NetError("Wait before sending another command.".into()));
        }
        let creator_name = self.tank_name(player).unwrap_or_default();
        crate::access::audit(
            self.settings.creator_audit_file(),
            &crate::access::AuditRecord {
                time: unix_time().as_secs(),
                actor: &client.to_string(),
                action: "creator_request",
                target: &player.to_string(),
                reason: &String::from_utf8_lossy(payload),
                actor_name: &creator_name,
                ..Default::default()
            },
        )
        .map_err(NetError)?;
        let was_modified = self.arenas[arena].session.world.config.modded;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handler(self, player, payload)
        }))
        .map_err(|_| NetError("Owner extension failed.".into()))
        .and_then(|result| result.map_err(NetError));
        if self.owner_extension.is_some() {
            self.arenas[arena].session.world.config.modded = true;
        }
        if !was_modified && self.arenas[arena].session.world.config.modded {
            self.broadcast_control(&ServerControl::Action {
                accepted: true,
                reason: "Creator tools changed this arena. Regular achievements are disabled for this round.".into(),
            });
        }
        if let Err(error) = crate::access::audit(
            self.settings.creator_audit_file(),
            &crate::access::AuditRecord {
                time: unix_time().as_secs(),
                actor: &client.to_string(),
                action: "creator_result",
                target: &player.to_string(),
                reason: &match &result {
                    Ok(message) => message.clone(),
                    Err(NetError(error)) => format!("Refused: {error}"),
                },
                actor_name: &creator_name,
                ..Default::default()
            },
        ) {
            log::error!("Could not audit creator command outcome: {error}");
        }
        result
    }

    pub(crate) fn creator_admin_available(&self) -> bool {
        self.settings.creator_admin_enabled()
            && !self.settings.creator_audit_file().is_empty()
            && !self.settings.server_id.is_empty()
    }

    /// Process-console policy only. Disabling always revokes active modifiers,
    /// even if an audit disk is unavailable. Remote admin roles cannot call this.
    pub(crate) fn set_creator_admin(&mut self, enabled: bool) -> Result<String, NetError> {
        if enabled {
            let mut candidate = self.settings.clone();
            candidate.creator_admin = Some(true);
            candidate.validate()?;
        }
        let record = crate::access::AuditRecord {
            time: unix_time().as_secs(),
            actor: "console",
            action: "creator_policy",
            target: &self.settings.server_id,
            reason: if enabled { "enabled" } else { "disabled" },
            ..Default::default()
        };
        let audit = crate::access::audit(self.settings.creator_audit_file(), &record);
        if enabled {
            audit.map_err(NetError)?;
        } else if let Err(error) = audit {
            log::error!("Could not audit creator revocation: {error}");
        }
        self.settings.creator_admin = Some(enabled);
        if !enabled {
            for arena in &mut self.arenas {
                arena.session.world.reset_administration();
            }
        }
        // Rotate session authorization on every policy change. Commands signed
        // before revocation cannot execute later if the operator opts in again.
        let clients: Vec<_> = self
            .peers
            .iter()
            .filter_map(|(&client, peer)| peer.entity.map(|_| client))
            .collect();
        for client in clients {
            let nonce = renet_netcode::generate_random_bytes::<32>();
            if let Some(peer) = self.peers.get_mut(&client) {
                peer.creator_nonce = Some(nonce);
                peer.creator_session_nonce = None;
                peer.last_owner_sequence = None;
            }
            self.send_control(
                client,
                &ServerControl::CreatorChallenge {
                    nonce,
                    owner_extension: enabled,
                    server_id: self.settings.server_id.clone(),
                },
            );
        }
        log::info!(
            "Operator {} creator administration.",
            if enabled { "enabled" } else { "disabled" }
        );
        Ok(format!(
            "Creator administration {}.",
            if enabled {
                "enabled"
            } else {
                "disabled; active powers revoked"
            }
        ))
    }

    /// Trusted Rust extensions are registered before accepting players. The
    /// factory recreates them for each round; data hooks use runtime manifests.
    pub fn register_plugin(
        &mut self,
        factory: fn() -> Box<dyn tankyard_core::modding::ServerPlugin>,
    ) -> Result<(), NetError> {
        if self.player_count() > 0 {
            return Err(NetError("register plugins before players connect".into()));
        }
        for arena in &mut self.arenas {
            arena.session.install_plugin(factory()).map_err(NetError)?;
        }
        (self.content_hash, self.game_data) = player_game_data(&self.arenas[0].session.bundle)?;
        self.native_plugins.push(factory);
        Ok(())
    }

    fn expire_clients(&mut self) {
        let now = unix_time().as_secs();
        if self.elapsed.as_secs() != self.accounts_checked_at {
            self.accounts_checked_at = self.elapsed.as_secs();
            let changed_mutes: Vec<_> = self
                .peers
                .iter()
                .filter_map(|(&id, peer)| {
                    (peer.entity.is_some()
                        && peer.disconnect_at.is_none()
                        && peer.voice_muted != self.access.muted(id, now))
                    .then_some(id)
                })
                .collect();
            for id in changed_mutes {
                self.send_voice_status(id);
            }
            if let Some(verifier) = &self.account_verifier {
                let revoked: Vec<_> = self
                    .access
                    .accounts()
                    .into_iter()
                    .filter_map(|(client, account)| {
                        let context = crate::access::AccountContext {
                            server_id: &self.settings.server_id,
                            client_id: client,
                            now,
                            secure_transport: self.settings.netcode_private_key.is_some(),
                        };
                        let current =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                verifier.is_current(&account, &context)
                            }))
                            .unwrap_or(false);
                        (!current).then_some(client)
                    })
                    .collect();
                for client in revoked {
                    self.reject(client, "Account authorization expired or was revoked.");
                }
            }
        }
        for client in self.access.expire(now) {
            self.chat.refresh_role(client, ServerRole::Player);
            self.send_access(client);
            self.send_rooms(client);
            self.send_rotation(client);
        }
        let last_arena = self.arenas.len() - 1;
        for index in 0..self.client_ids.len() {
            let client = self.client_ids[index];
            let Some(peer) = self.peers.get(&client) else {
                continue;
            };
            if let Some(deadline) = peer.disconnect_at {
                if self.elapsed >= deadline {
                    self.server.disconnect(client);
                }
            } else if peer.entity.is_some()
                && self.settings.require_accounts
                && !self.access.account_valid(client, now)
            {
                self.reject(client, "Account authorization expired.");
            } else if peer.entity.is_none()
                && self.elapsed.saturating_sub(peer.connected_at).as_secs_f32()
                    > self.settings.handshake_timeout
            {
                self.reject(client, "Application handshake timed out.");
            } else if let Some(entity) = peer.entity
                && self
                    .elapsed
                    .saturating_sub(peer.last_input_at)
                    .as_secs_f32()
                    > self.settings.input_timeout
                && let Some(tank) = self.arenas[peer.arena.min(last_arena)]
                    .session
                    .world
                    .tanks
                    .iter_mut()
                    .find(|t| t.id == entity)
            {
                tank.input.movement = V2::ZERO;
                tank.input.fire = false;
                tank.input.alt_fire = false;
                tank.input.ability = false;
            }
        }
    }

    fn replicate_snapshots(&mut self) {
        let started = std::time::Instant::now();
        // Changed walls ride in the next few snapshots, so one lost packet
        // costs nothing; the two-second resend covers worse links. Doors that
        // map logic opens and shuts no longer resend every wall for a second.
        let wall_repeats =
            Duration::from_secs_f64(WALL_REPEATS / f64::from(self.settings.snapshot_rate.max(1)));
        for arena in &mut self.arenas {
            let world = &arena.session.world;
            arena
                .walls
                .refresh(&world.rest_walls, &world.wall_groups, self.elapsed);
        }
        let elapsed = self.elapsed;
        for (&client, peer) in &mut self.peers {
            if peer.disconnect_at.is_some() {
                continue;
            }
            let Some(entity) = peer.entity else {
                continue;
            };
            let arena = &self.arenas[peer.arena.min(self.arenas.len() - 1)];
            let world = &arena.session.world;
            let Some(tank) = world.tanks.iter().find(|tank| tank.id == entity) else {
                continue;
            };
            let viewer_team = tank.team;
            let focus = tankyard_core::spectator_target(
                &world.tanks,
                entity,
                peer.spectating,
                world.config.mode,
            );
            let center = focus.map_or(tank.pos, |target| target.pos);
            let focus_id = focus.map_or(entity, |target| target.id);
            // A map's Zoom view on the player widens or moves what they see.
            let (center, reach) = world.view_reach(entity, center, self.settings.interest_radius);
            let effect_radius = (reach + 300.).powi(2);
            // Hostile tanks this far from the viewer are sent without aim,
            // motion, cursor or weapon state: enough for the leaderboard and
            // the minimap, too coarse for a radar or aim overlay.
            let detail_radius = (reach + 400.).powi(2);
            let snapshot = &mut self.snapshot_buffer;
            world.snapshot_for_into(snapshot, center, reach);
            snapshot.events.clear();
            snapshot.events.extend(
                arena
                    .pending_effects
                    .iter()
                    .filter(|e| (e.pos - center).length_squared() < effect_radius)
                    .take(2048)
                    .cloned(),
            );
            // Hit histories are server bookkeeping that clients never read.
            for projectile in &mut snapshot.projectiles {
                projectile.hit.clear();
            }
            for other in &mut snapshot.tanks {
                let hostile = viewer_team == 0 || other.team != viewer_team;
                if other.id != entity
                    && other.id != focus_id
                    && hostile
                    && (other.pos - center).length_squared() > detail_radius
                {
                    tankyard_core::conceal_distant_tank(other);
                }
            }
            let walls = &arena.walls;
            let include_walls = peer.walls_revision != Some(walls.revision)
                || elapsed.saturating_sub(walls.changed_at) < wall_repeats
                || elapsed.saturating_sub(peer.walls_sent_at) >= Duration::from_secs(2);
            snapshot.wall_revision = walls.revision;
            snapshot.walls_included = include_walls;
            if !include_walls {
                snapshot.walls.clear();
                snapshot.wall_groups.clear();
            }
            let bytes = match bounded_snapshot(snapshot, center, &mut self.snapshot_encoder) {
                Ok(bytes) => bytes,
                Err(e) => {
                    self.metrics.snapshots_skipped += 1;
                    log::warn!("snapshot omitted for client {client}: {e}");
                    continue;
                }
            };
            if self
                .server
                .can_send_message(client, REALTIME_CHANNEL, bytes.len())
            {
                self.metrics.snapshots_sent += 1;
                self.metrics.snapshot_bytes += bytes.len() as u64;
                self.server.send_message(client, REALTIME_CHANNEL, bytes);
                if include_walls {
                    peer.walls_revision = Some(walls.revision);
                    peer.walls_sent_at = elapsed;
                }
            } else {
                self.metrics.snapshots_skipped += 1;
            }
            // Mod HUDs change rarely; each client gets its whole list again
            // when it differs, at most ten times a second. A congested
            // channel skips the update and the next one catches up.
            if peer.protocol >= MOD_HUD_PROTOCOL
                && (!world.hud.is_empty() || peer.hud_sent.is_some())
                && elapsed.saturating_sub(peer.hud_sent_at) >= Duration::from_millis(100)
            {
                let widgets = world.hud_for(entity);
                let bytes = if widgets.is_empty() {
                    None
                } else {
                    encode(&ServerControl::ModHud { widgets }, MAX_SERVER_CONTROL_BYTES)
                        .ok()
                        .map(Bytes::from)
                };
                if bytes != peer.hud_sent {
                    let message = bytes.clone().map_or_else(
                        || {
                            encode(
                                &ServerControl::ModHud { widgets: vec![] },
                                MAX_SERVER_CONTROL_BYTES,
                            )
                            .ok()
                            .map(Bytes::from)
                        },
                        Some,
                    );
                    if let Some(message) = message
                        && self
                            .server
                            .can_send_message(client, CONTROL_CHANNEL, message.len())
                    {
                        self.server.send_message(client, CONTROL_CHANNEL, message);
                        peer.hud_sent = bytes;
                        peer.hud_sent_at = elapsed;
                    }
                }
            }
        }
        self.metrics.last_snapshot_micros =
            started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        self.metrics.max_snapshot_micros = self
            .metrics
            .max_snapshot_micros
            .max(self.metrics.last_snapshot_micros);
    }

    pub(crate) fn replicate_events(&mut self, arena: usize) {
        self.important_events.clear();
        // A sound meant for one tank goes only to that tank's player, so no
        // one else's client plays it, whatever version it is.
        let mut private = Vec::new();
        let state = &mut self.arenas[arena];
        for event in state.session.world.events.drain(..) {
            if matches!(event.kind, EventKind::MapSound)
                && let Some(cue) = tankyard_core::SoundCue::decode(event.value, event.subject)
                && cue.range == tankyard_content::SoundRange::Cause
            {
                // Nobody set it off, so nobody hears it.
                if cue.listener != 0 {
                    private.push((cue.listener, event));
                }
                continue;
            }
            match event.kind {
                EventKind::LevelUp
                | EventKind::Evolve
                | EventKind::Capture
                | EventKind::Victory
                | EventKind::BossSpawn
                | EventKind::Kill
                | EventKind::BodyParry
                | EventKind::StasisRelease
                | EventKind::BossAttack
                | EventKind::PocketEject
                | EventKind::MapShake
                | EventKind::MapSound => self.important_events.push(event),
                // A clash lands on a boss that may be a long way from the parry.
                EventKind::Parry if event.value != 0 => self.important_events.push(event),
                _ if state.pending_effects.len() < 4096 => state.pending_effects.push(event),
                _ => {}
            }
        }
        let round = state.session.world.match_state.round;
        for (listener, event) in private {
            let Some(client) = self.peers.iter().find_map(|(&id, peer)| {
                (peer.arena == arena
                    && peer.entity == Some(listener)
                    && peer.disconnect_at.is_none())
                .then_some(id)
            }) else {
                continue;
            };
            let Ok(packets) = encode_event_batches(round, std::slice::from_ref(&event)) else {
                continue;
            };
            for bytes in packets {
                if self
                    .server
                    .can_send_message(client, EVENT_CHANNEL, bytes.len())
                {
                    self.server
                        .send_message(client, EVENT_CHANNEL, Bytes::from(bytes));
                } else {
                    self.metrics.events_deferred += 1;
                }
            }
        }
        if self.important_events.is_empty() {
            return;
        }
        let packets = match encode_event_batches(
            state.session.world.match_state.round,
            &self.important_events,
        ) {
            Ok(packets) => packets,
            Err(_) => {
                log::error!("Unable to serialize a reliable event batch");
                return;
            }
        };
        let clients = self.arena_clients(arena);
        for bytes in packets {
            let bytes = Bytes::from(bytes);
            for &client in &clients {
                // A congested reliable channel only loses cosmetic notices;
                // authoritative state still arrives in every snapshot. Lag
                // never disconnects a player here.
                if self
                    .server
                    .can_send_message(client, EVENT_CHANNEL, bytes.len())
                {
                    self.server
                        .send_message(client, EVENT_CHANNEL, bytes.clone());
                } else {
                    self.metrics.events_deferred += 1;
                }
            }
        }
    }

    pub(crate) fn send_control(&mut self, client: u64, message: &ServerControl) {
        if let Ok(bytes) = encode(message, MAX_SERVER_CONTROL_BYTES) {
            self.send_control_bytes(client, bytes.into());
        }
    }
    fn send_control_bytes(&mut self, client: u64, bytes: Bytes) {
        if self
            .server
            .can_send_message(client, CONTROL_CHANNEL, bytes.len())
        {
            self.server.send_message(client, CONTROL_CHANNEL, bytes);
        } else {
            self.server.disconnect(client);
        }
    }
    pub(crate) fn broadcast_control(&mut self, message: &ServerControl) {
        let Ok(bytes) = encode(message, MAX_SERVER_CONTROL_BYTES) else {
            return;
        };
        let bytes = Bytes::from(bytes);
        for (&client, peer) in &self.peers {
            if peer.entity.is_some() {
                if self
                    .server
                    .can_send_message(client, CONTROL_CHANNEL, bytes.len())
                {
                    self.server
                        .send_message(client, CONTROL_CHANNEL, bytes.clone());
                } else {
                    self.server.disconnect(client);
                }
            }
        }
    }
    /// Send to the players of one arena only.
    pub(crate) fn broadcast_arena(&mut self, arena: usize, message: &ServerControl) {
        let Ok(bytes) = encode(message, MAX_SERVER_CONTROL_BYTES) else {
            return;
        };
        let bytes = Bytes::from(bytes);
        for client in self.arena_clients(arena) {
            if self
                .server
                .can_send_message(client, CONTROL_CHANNEL, bytes.len())
            {
                self.server
                    .send_message(client, CONTROL_CHANNEL, bytes.clone());
            } else {
                self.server.disconnect(client);
            }
        }
    }
    pub(crate) fn reject(&mut self, client: u64, reason: &str) {
        self.access.remove(client);
        self.chat.remove(client);
        self.send_control(
            client,
            &ServerControl::Rejected {
                reason: reason.into(),
            },
        );
        if let Some(peer) = self.peers.get_mut(&client) {
            peer.disconnect_at = Some(self.elapsed + Duration::from_millis(250));
        }
    }

    /// Start a new round in every arena, regrouping players into as few
    /// arenas as their group sizes allow.
    pub(crate) fn restart_round(&mut self) {
        let players = self.connected_players(None);
        let placement = self.regroup(
            &players
                .iter()
                .map(|(client, _, arena)| (*client, *arena))
                .collect::<Vec<_>>(),
        );
        let arenas = placement
            .iter()
            .map(|(_, arena)| arena + 1)
            .max()
            .unwrap_or(1)
            .max(1);
        // Regrouped players may change arenas; a shared round and tick keep
        // every client's round sequence increasing wherever it lands.
        let round = self
            .arenas
            .iter()
            .map(|arena| arena.session.world.match_state.round)
            .max()
            .unwrap_or(1);
        let tick = self
            .arenas
            .iter()
            .map(|arena| arena.session.world.tick)
            .max()
            .unwrap_or(0);
        let mut next = Vec::with_capacity(arenas);
        for index in 0..arenas {
            next.push(self.next_round(index, round, tick));
        }
        self.arenas = next;
        self.after_restart();
        for (client, arena) in placement {
            if let Some((_, name, _)) = players.iter().find(|(id, _, _)| *id == client) {
                self.join_arena(client, arena, name);
            }
        }
    }

    /// Start a new round in one arena; its players stay together.
    pub(crate) fn restart_arena(&mut self, index: usize) {
        let players = self.connected_players(Some(index));
        let session = &self.arenas[index].session;
        let next = self.next_round(index, session.world.match_state.round, session.world.tick);
        self.arenas[index] = next;
        self.after_restart();
        for (client, name, _) in players {
            self.join_arena(client, index, &name);
        }
    }

    fn connected_players(&self, arena: Option<usize>) -> Vec<(u64, String, usize)> {
        let mut players: Vec<_> = self
            .peers
            .iter()
            .filter_map(|(&client, peer)| {
                if peer.disconnect_at.is_some() || arena.is_some_and(|a| a != peer.arena) {
                    return None;
                }
                let tank = self
                    .arenas
                    .get(peer.arena)?
                    .session
                    .world
                    .tanks
                    .iter()
                    .find(|tank| Some(tank.id) == peer.entity)?;
                Some((client, tank.name.clone(), peer.arena))
            })
            .collect();
        // Map iteration order is arbitrary; joins are deterministic by client.
        players.sort_unstable_by_key(|(client, _, _)| *client);
        players
    }

    fn next_round(&self, index: usize, round: u32, tick: u64) -> crate::arena::Arena {
        let previous = self.arenas.get(index).map(|arena| &arena.session);
        let mut next = self
            .arena_session(index, round)
            .expect("previously validated mod pack");
        if let Some(previous) = previous {
            let previous_bots = previous.world.tanks.iter().filter(|tank| tank.bot);
            let next_bots = next.world.tanks.iter().filter(|tank| tank.bot);
            let pairs: Vec<_> = previous_bots
                .zip(next_bots)
                .map(|(a, b)| (a.id, b.id))
                .collect();
            next.bots.inherit_models(&previous.bots, &pairs);
        }
        next.world.tick = tick.saturating_add(1);
        next.world.match_state.round = round.saturating_add(1);
        crate::arena::Arena::new(next)
    }

    fn after_restart(&mut self) {
        self.party_roster_checked_at = None;
        (self.content_hash, self.game_data) =
            player_game_data(&self.arenas[0].session.bundle).expect("validated game data");
        for peer in self.peers.values_mut() {
            peer.walls_revision = None;
            peer.party_ready = false;
        }
    }

    pub fn shutdown(&mut self) {
        if self.shutting_down {
            return;
        }
        self.broadcast_control(&ServerControl::Shutdown {
            reason: "Server is shutting down.".into(),
        });
        self.transport.send_packets(&mut self.server);
        self.transport.disconnect_all(&mut self.server);
        self.shutting_down = true;
        self.save_bot_memory();
    }
}

// Keeping the high-priority stuff in small ordered chunks means a crowded
// fight can't silently erase every kill and capture event in one huge blob.
/// Step every occupied arena once. Arenas share nothing, so on a server
/// with several busy arenas each one steps on its own core; one busy arena
/// (the common case) steps on this thread without spawning anything.
fn step_arenas(arenas: &mut [crate::arena::Arena], occupied: &[bool]) {
    // Most hosts have one busy arena: no allocation or thread bookkeeping.
    if occupied.iter().filter(|&&busy| busy).take(2).count() < 2 {
        for (arena, &busy) in arenas.iter_mut().zip(occupied) {
            if busy {
                arena.session.step();
            }
        }
        return;
    }
    let mut busy: Vec<&mut crate::arena::Arena> = arenas
        .iter_mut()
        .zip(occupied)
        .filter_map(|(arena, &busy)| busy.then_some(arena))
        .collect();
    // Linux answers this from cgroup files, so ask once, not every tick.
    static CORES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let cores =
        (*CORES.get_or_init(|| std::thread::available_parallelism().map_or(1, usize::from))).min(4);
    if busy.len() < 2 || cores < 2 {
        for arena in busy {
            arena.session.step();
        }
        return;
    }
    let per_thread = busy.len().div_ceil(cores);
    std::thread::scope(|scope| {
        let mut chunks = busy.chunks_mut(per_thread);
        let first = chunks.next();
        for chunk in chunks {
            scope.spawn(move || {
                for arena in chunk {
                    arena.session.step();
                }
            });
        }
        for arena in first.into_iter().flatten() {
            arena.session.step();
        }
    });
}

fn encode_event_batches(round: u32, events: &[GameEvent]) -> Result<Vec<Vec<u8>>, DecodeError> {
    const MAX_EVENTS_PER_BATCH: usize = 128;
    events
        .chunks(MAX_EVENTS_PER_BATCH)
        .map(|events| {
            encode(
                &EventMessage {
                    round,
                    events: events.to_vec(),
                },
                MAX_EVENT_BYTES,
            )
        })
        .collect()
}

/// Overloaded arenas still send useful state. Keep nearby entities and reduce
/// the payload until it fits; one fixed truncation could still exceed the cap.
fn bounded_snapshot(
    snapshot: &mut tankyard_core::Snapshot,
    center: V2,
    encoder: &mut SnapshotEncoder,
) -> Result<Vec<u8>, DecodeError> {
    if let Ok(bytes) = encoder.encode(snapshot) {
        return Ok(bytes);
    }
    snapshot.projectiles.sort_unstable_by(|a, b| {
        (a.pos - center)
            .length_squared()
            .total_cmp(&(b.pos - center).length_squared())
            .then_with(|| a.id.cmp(&b.id))
    });
    snapshot.targets.sort_unstable_by(|a, b| {
        (a.pos - center)
            .length_squared()
            .total_cmp(&(b.pos - center).length_squared())
            .then_with(|| a.id.cmp(&b.id))
    });
    snapshot.events.truncate(128);
    loop {
        let previous = snapshot.projectiles.len() + snapshot.targets.len();
        snapshot
            .projectiles
            .truncate(snapshot.projectiles.len() / 2);
        snapshot.targets.truncate(snapshot.targets.len() / 2);
        if let Ok(bytes) = encoder.encode(snapshot) {
            return Ok(bytes);
        }
        if previous == 0 {
            return Err(DecodeError("essential state exceeds snapshot size limit"));
        }
    }
}

/// The game data players receive and the hash their welcome carries, both
/// without map logic (see [`players_bundle`]).
fn player_game_data(bundle: &tankyard_mods::GameBundle) -> Result<(u64, Bytes), NetError> {
    let message = game_data(bundle).map_err(|e| NetError(e.to_string()))?;
    let bundle = players_bundle(bundle);
    let bytes = encode(&message, MAX_SERVER_CONTROL_BYTES)
        .map(Bytes::from)
        .map_err(|e| NetError(e.to_string()))?;
    Ok((bundle.fingerprint(), bytes))
}
impl Drop for UdpServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bastion_anticheat::Violation;
    fn proof(server: &mut UdpServer, client: u64, violation: Violation) -> Proof {
        let mut history = InputHistory::default();
        let peer = server.peers.get_mut(&client).unwrap();
        match violation {
            Violation::ControlValues => peer.bastion.control_proof(),
            _ => {
                // A fresh frame each time, so each is a distinct proof.
                peer.last_input_at += Duration::from_millis(1);
                let mut bundle = tankyard_protocol::InputBundle::default();
                bundle.push(PlayerInput {
                    sequence: peer.last_input_at.as_millis() as u32,
                    aim_distance: 1e9,
                    ..Default::default()
                });
                history.check(&bundle, Duration::ZERO).unwrap_err()
            }
        }
    }

    fn bastion_server(audit: &std::path::Path, mode: crate::BastionMode) -> UdpServer {
        let mut server = UdpServer::bind(ServerSettings {
            bind: "127.0.0.1:0".into(),
            ban_file: String::new(),
            bot_count: 0,
            audit_file: audit.to_string_lossy().into(),
            bastion_mode: mode,
            ..Default::default()
        })
        .unwrap();
        let player = server.arenas[0].session.world.add_player("Pilot", false);
        let mut peer = Peer::new(Duration::ZERO);
        peer.entity = Some(player);
        server.peers.insert(7, peer);
        server.peers.insert(8, Peer::new(Duration::ZERO));
        server
    }

    #[test]
    fn bastion_observes_once_per_reason_or_removes_only_that_peer_after_three_proofs() {
        let audit = std::env::temp_dir().join(format!(
            "tankyard-bastion-{:x}.jsonl",
            u64::from_le_bytes(renet_netcode::generate_random_bytes())
        ));
        let mut server = bastion_server(&audit, crate::BastionMode::Observe);
        for _ in 0..5 {
            let found = proof(&mut server, 7, Violation::InputValues);
            assert!(!server.bastion_proof(7, found));
        }
        assert!(server.peers[&7].disconnect_at.is_none());
        server.settings.bastion_mode = crate::BastionMode::Enforce;
        // The five observed proofs still count: the sixth distinct one is
        // past the threshold.
        let found = proof(&mut server, 7, Violation::ControlValues);
        assert!(server.bastion_proof(7, found));
        assert!(server.peers[&7].disconnect_at.is_some());
        assert!(server.peers[&8].disconnect_at.is_none());
        assert!(server.bans.is_empty());
        let rows = audit_rows(&audit);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["target_name"], "Pilot");
        assert!(rows[0]["reason"].as_str().unwrap().starts_with("Observed"));
        assert!(
            rows[1]["reason"]
                .as_str()
                .unwrap()
                .starts_with("Disconnected")
        );
    }

    #[test]
    fn enforcing_bastion_refuses_and_records_two_proofs_and_removes_at_the_third() {
        let audit = std::env::temp_dir().join(format!(
            "tankyard-bastion-enforce-{:x}.jsonl",
            u64::from_le_bytes(renet_netcode::generate_random_bytes())
        ));
        let mut server = bastion_server(&audit, crate::BastionMode::Enforce);
        let first = proof(&mut server, 7, Violation::InputValues);
        assert!(!server.bastion_proof(7, first));
        // The same frame again, as the next packets repeat it: no new count.
        assert!(!server.bastion_proof(7, first));
        let second = proof(&mut server, 7, Violation::ControlValues);
        assert!(!server.bastion_proof(7, second));
        assert!(server.peers[&7].disconnect_at.is_none());
        let third = proof(&mut server, 7, Violation::InputValues);
        assert!(server.bastion_proof(7, third));
        assert!(server.peers[&7].disconnect_at.is_some());
        assert!(server.peers[&8].disconnect_at.is_none());
        // Anything still queued from it changes nothing more.
        let late = proof(&mut server, 7, Violation::ControlValues);
        assert!(server.bastion_proof(7, late));
        let rows = audit_rows(&audit);
        let reasons: Vec<_> = rows
            .iter()
            .map(|row| row["reason"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(reasons.len(), 3, "{reasons:?}");
        assert!(reasons[0].starts_with("Recorded proof 1 of 3"));
        assert!(reasons[1].starts_with("Recorded proof 2 of 3"));
        assert!(reasons[2].starts_with("Disconnected Pilot"));
    }

    fn audit_rows(audit: &std::path::Path) -> Vec<serde_json::Value> {
        let text = std::fs::read_to_string(audit).unwrap();
        std::fs::remove_file(audit).unwrap();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn bastion_retries_an_unwritten_finding_in_observe_mode() {
        let audit = std::env::temp_dir().join(format!(
            "tankyard-bastion-retry-{:x}.jsonl",
            u64::from_le_bytes(renet_netcode::generate_random_bytes())
        ));
        let blocked_dir = std::env::temp_dir().join(format!(
            "tankyard-bastion-blocked-{:x}",
            u64::from_le_bytes(renet_netcode::generate_random_bytes())
        ));
        std::fs::create_dir_all(&blocked_dir).unwrap();
        let mut server = bastion_server(&blocked_dir, crate::BastionMode::Observe);
        for _ in 0..2 {
            let found = proof(&mut server, 7, Violation::ControlValues);
            assert!(!server.bastion_proof(7, found));
            assert!(
                server.peers[&7]
                    .bastion
                    .unreported(Violation::ControlValues)
            );
        }
        server.settings.audit_file = audit.to_string_lossy().into();
        let found = proof(&mut server, 7, Violation::ControlValues);
        assert!(!server.bastion_proof(7, found));
        assert!(
            !server.peers[&7]
                .bastion
                .unreported(Violation::ControlValues)
        );
        let found = proof(&mut server, 7, Violation::ControlValues);
        assert!(!server.bastion_proof(7, found));
        let text = std::fs::read_to_string(&audit).unwrap();
        std::fs::remove_file(audit).unwrap();
        std::fs::remove_dir(blocked_dir).unwrap();
        assert_eq!(text.lines().count(), 1);
    }

    #[test]
    fn players_get_maps_without_triggers_and_a_matching_hash() {
        use tankyard_content::{MapTrigger, TriggerAction, TriggerWhen};
        let mut bundle = tankyard_mods::GameBundle::builtin();
        bundle.maps[0].triggers.push(MapTrigger {
            when: TriggerWhen::Occupied,
            action: TriggerAction::Award,
            rect: [0.4, 0.4, 0.2, 0.2],
            ..Default::default()
        });
        bundle.maps[0].paths.push(tankyard_content::MapPath {
            points: vec![tankyard_content::PathPoint::default()],
            ..Default::default()
        });
        // This wall only opens through server logic. Its stripped player
        // representation is temporarily divided, which is valid presentation.
        bundle.maps[0].walls.clear();
        bundle.maps[0].team_bases.clear();
        bundle.maps[0].objective_positions.clear();
        bundle.maps[0].spawn_regions = vec![tankyard_content::SpawnRegion {
            team: 0,
            rect: [0.1, 0.4, 0.1, 0.2],
        }];
        bundle.maps[0].blocks.push(tankyard_content::MapBlock {
            rect: [0.49, 0., 0.02, 1.],
            group: 1,
            style: Default::default(),
            color: None,
        });
        bundle.maps[0].triggers[0].action = TriggerAction::Hide;
        bundle.maps[0].triggers[0].group = 1;
        let (hash, bytes) = player_game_data(&bundle).unwrap();
        let ServerControl::GameData { compressed } =
            decode(&bytes, MAX_SERVER_CONTROL_BYTES).unwrap()
        else {
            panic!("game data message");
        };
        let received = decode_game_data(&compressed).unwrap();
        assert!(
            received
                .maps
                .iter()
                .all(|map| map.triggers.is_empty() && map.paths.is_empty())
        );
        assert_eq!(received.fingerprint(), hash);
        assert_eq!(bundle.maps[0].triggers.len(), 1, "the server keeps them");
    }
    #[test]
    fn large_reliable_event_bursts_are_batched_without_losing_order() {
        let events: Vec<_> = (0..2048)
            .map(|n| GameEvent {
                tick: n,
                kind: EventKind::Kill,
                pos: V2::new(30.0, 40.0),
                subject: n + 1,
                value: 9,
                team: 2,
                elimination: None,
            })
            .collect();
        let mut events = events;
        events[100].elimination = Some(tankyard_core::Elimination {
            victim: 5000,
            name: "Same-tick rival".into(),
            game_creator: false,
            server_badge: Default::default(),
        });
        let batches = encode_event_batches(7, &events).unwrap();
        assert!(batches.len() > 1);
        assert!(batches.iter().all(|bytes| bytes.len() <= MAX_EVENT_BYTES));
        let decoded: Vec<GameEvent> = batches
            .iter()
            .flat_map(|bytes| {
                let message: EventMessage = decode(bytes, MAX_EVENT_BYTES).unwrap();
                assert_eq!(message.round, 7);
                message.events
            })
            .collect();
        assert_eq!(decoded.len(), events.len());
        assert_eq!(decoded[100].elimination.as_ref().unwrap().victim, 5000);
        assert_eq!(
            decoded[100].elimination.as_ref().unwrap().name,
            "Same-tick rival"
        );
        assert!(
            decoded
                .iter()
                .enumerate()
                .all(|(i, e)| e.subject == (i as u64 + 1))
        );
    }

    #[test]
    fn timing_samples_are_bounded_and_percentiles_are_measured() {
        let mut metrics = ServerMetrics::default();
        for micros in 1..=100 {
            metrics.record_tick(micros);
        }
        let timing = metrics.tick_timing();
        assert_eq!(timing.samples, 100);
        assert_eq!(timing.average_micros, 50.5);
        assert_eq!(timing.p95_micros, 95);
        assert_eq!(timing.p99_micros, 99);
        for _ in 0..10000 {
            metrics.record_tick(7);
        }
        assert_eq!(metrics.tick_samples.len(), 4096);
        assert_eq!(metrics.tick_timing().p99_micros, 7);
        assert_eq!(metrics.max_tick_micros, 100);
    }
}

#[cfg(test)]
mod snapshot_regressions {
    use super::*;
    use tankyard_content::{Content, ProjectileKind};
    use tankyard_core::{Projectile, World, WorldConfig};

    #[test]
    fn overloaded_snapshots_preserve_players_and_nearest_projectiles() {
        let mut world = World::new(
            WorldConfig {
                target_count: 0,
                ..Default::default()
            },
            Content::builtin(),
        );
        let player = world.add_player("Player", false);
        let mut snapshot = world.snapshot();
        let center = V2::new(1000., 1000.);
        for n in 0..6000 {
            snapshot.projectiles.push(Projectile {
                id: n + 10000,
                owner: player,
                team: 0,
                pos: V2::new(100. + (n % 100) as f32 * 20., 100. + (n / 100) as f32 * 20.),
                previous: center,
                vel: V2::ZERO,
                cruise_speed: 0.,
                radius: 5.,
                damage: 20.,
                penetration: 3.,
                lifetime: 1.,
                kind: ProjectileKind::Bullet,
                ricochets: 0,
                age: 0.,
                hit: (0..24).map(|n| u64::MAX - n).collect(),
                gun: None,
                homing_target: 0,
                last_seen: None,
                frozen: None,
                stasis_used: false,
            });
        }
        assert!(encode_snapshot(&snapshot).is_err());
        let bytes =
            bounded_snapshot(&mut snapshot, center, &mut SnapshotEncoder::default()).unwrap();
        let decoded = decode_snapshot(&bytes).unwrap();
        assert_eq!(decoded.tanks[0].id, player);
        assert!(!decoded.projectiles.is_empty() && decoded.projectiles.len() < 6000);
        assert!(
            decoded
                .projectiles
                .windows(2)
                .all(|pair| (pair[0].pos - center).length_squared()
                    <= (pair[1].pos - center).length_squared())
        );
    }
}
