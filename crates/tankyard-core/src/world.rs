use crate::drones::DroneContacts;
use crate::physics::{
    Body, SpatialGrid, Spot, WallIndex, circle_rect, constrain_tank, polygon_vertices_into,
    segment_distance_squared, slide_reach, slide_tank_with_recoil, steer_tank, sweep_circle,
    sweep_polygon, sweep_rect,
};
use crate::*;
use std::collections::BTreeMap;
use tankyard_content::Content;
use tankyard_content::ProjectileKind;
/// Server-side record of one damage application, consumed by behavior mods.
#[derive(Clone, Copy, Debug)]
pub struct DamageRecord {
    pub victim: EntityId,
    pub attacker: EntityId,
    pub amount: f32,
    pub position: V2,
}
pub(crate) type HudKey = (String, EntityId, String);

pub struct World {
    /// Trusted host state; never accepted from input packets or snapshots.
    pub admin_modifiers: BTreeMap<EntityId, crate::administration::Modifiers>,
    pub(crate) owner_tanks: BTreeMap<EntityId, crate::administration::OwnerTankOverride>,
    /// Incoming damage multipliers set by behavior mods.
    pub incoming_damage: BTreeMap<EntityId, f32>,
    /// HUD widgets from behavior mods by pack, viewer (0 for everyone) and
    /// widget id. Servers send each player theirs outside snapshots.
    pub hud: BTreeMap<HudKey, tankyard_mods::HudWidget>,
    pub(crate) hud_expiry: BTreeMap<HudKey, u64>,
    pub(crate) next_mod_menu: u32,
    pub(crate) mod_defeat_events: Vec<crate::modding::HookEvent>,
    pub(crate) mod_boss_defeated: bool,
    pub(crate) mod_shape_destroyed: bool,
    /// Damage dealt during the current tick; never replicated.
    pub damage_log: Vec<DamageRecord>,
    pub bots_frozen: bool,
    pub config: WorldConfig,
    pub content: Content,
    pub map: tankyard_content::MapDef,
    pub tick: u64,
    pub tanks: Vec<Tank>,
    pub(crate) pocket_plan: Option<Box<crate::PocketLayout>>,
    pub projectiles: Vec<Projectile>,
    /// Rifts open or collapsing, and rift shots in flight.
    pub rifts: Vec<Rift>,
    pub rift_shots: Vec<RiftShot>,
    pub targets: Vec<Target>,
    pub bosses: Vec<Boss>,
    /// Cover as it stands now, moved by map logic: what everything collides with.
    pub walls: Vec<Rect>,
    /// Cover where the map places it, before group motions; snapshots carry
    /// these and `wall_groups`, and clients apply the motions themselves.
    pub rest_walls: Vec<Rect>,
    /// The map group of each wall; 0 for walls that never move.
    pub wall_groups: Vec<u8>,
    /// Where map logic has put each group this tick.
    pub(crate) poses: tankyard_content::GroupPoses,
    pub(crate) motion_scratch: Vec<Rect>,
    pub(crate) map_walls: Vec<Rect>,
    /// Unscaled walls that never change during a round (map walls, generated
    /// cover); blocks in shown groups are added to these.
    pub(crate) static_walls: Vec<Rect>,
    pub(crate) logic: crate::map_features::MapLogic,
    pub(crate) logic_tanks: Vec<crate::map_features::Occupant>,
    /// Zoom views that widen or move what players see.
    pub(crate) map_views: Vec<crate::map_features::MapView>,
    /// Script events map triggers raised this tick.
    pub map_events: Vec<crate::map_features::MapEvent>,
    /// Picks from packs' widgets this tick, for their `choice` events.
    pub hud_picks: Vec<crate::map_features::HudPick>,
    /// Picks made since the last tick began.
    pub(crate) picks_in: Vec<crate::map_features::HudPick>,
    /// The tick each player last picked a choice.
    pub(crate) pick_ticks: BTreeMap<EntityId, u64>,
    /// Map widgets on screen.
    pub(crate) map_ui: Vec<crate::map_features::ShownUi>,
    pub(crate) map_ui_dirty: bool,
    /// The counters, hidden groups and tick map widgets were last filled
    /// in with.
    pub(crate) map_ui_filled: (tankyard_content::MapCounters, u32, u64),
    pub(crate) next_menu: u32,
    pub(crate) zone_areas: Vec<(usize, Rect)>,
    /// Seconds before each tank may use a portal again; never replicated.
    pub(crate) portal_rest: BTreeMap<EntityId, f32>,
    /// How each of the map's bodies has been pushed, in the map's order.
    pub(crate) bodies: Vec<crate::map_features::BodyState>,
    /// Shoves shots gave bodies this step, by group.
    pub(crate) body_hits: Vec<(u8, V2)>,
    pub objectives: Vec<Objective>,
    pub match_state: MatchState,
    pub events: Vec<GameEvent>,
    pub(crate) next_id: u64,
    pub(crate) rng: u64,
    pub(crate) grid: SpatialGrid<Spot>,
    pub(crate) scratch: Vec<Body>,
    collision_hits: Vec<(f32, Body, EntityId)>,
    drone_contacts: DroneContacts,
    pub(crate) wall_index: WallIndex,
    pub(crate) boss_routes: crate::bosses::PursuitRoutes,
    body_padding: f32,
    pub(crate) contributions: BTreeMap<EntityId, Vec<(EntityId, f32, u64)>>,
    pub(crate) mode_timer: f32,
    pub(crate) last_arena_event: ArenaEvent,
    pub(crate) score_fraction: [f32; 4],
    pub(crate) sandbox_god: Vec<EntityId>,
    pub(crate) arena_velocity: f32,
    pub(crate) boss_roll_at: u64,
    pub(crate) base_guard_timers: [f32; 4],
}
/// SplitMix64 as a unit float; the world's and map logic's random source.
pub(crate) fn next_random(state: &mut u64) -> f32 {
    *state = state.wrapping_add(0x9e3779b97f4a7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
    ((z ^ (z >> 31)) >> 40) as f32 / (1u32 << 24) as f32
}

/// How long a hit on a boss still earns a share of its reward.
pub(crate) const BOSS_CREDIT_TICKS: u64 = 3600;

impl World {
    /// The HUD widgets one player sees, in a stable order.
    pub fn hud_for(&self, viewer: EntityId) -> Vec<tankyard_mods::HudWidget> {
        self.visible_widgets(viewer)
            .map(|(_, widget)| widget.clone())
            .collect()
    }
    pub(crate) fn visible_widgets(
        &self,
        viewer: EntityId,
    ) -> impl Iterator<Item = (&HudKey, &tankyard_mods::HudWidget)> {
        self.hud
            .iter()
            .filter(move |((_, shown_to, _), _)| *shown_to == 0 || *shown_to == viewer)
            .take(tankyard_mods::MAX_HUD_SENT)
    }
    pub fn new(mut config: WorldConfig, content: Content) -> Self {
        if config.rules.validate().is_err() {
            config.rules = tankyard_mods::GameRules::default();
        }
        Self::with_maps(config, content, tankyard_content::builtin_maps())
    }
    pub fn with_bundle(
        mut config: WorldConfig,
        bundle: &tankyard_mods::GameBundle,
    ) -> Result<Self, String> {
        bundle.validate()?;
        config.rules = bundle.rules;
        config.modded = bundle.modded() || config.modded;
        config.mode_name = bundle.mode_name.clone();
        Ok(Self::with_maps(
            config,
            bundle.content.clone(),
            bundle.maps.clone(),
        ))
    }
    #[cfg(test)]
    pub(crate) fn with_maps_for_tests(
        config: WorldConfig,
        maps: Vec<tankyard_content::MapDef>,
    ) -> Self {
        Self::with_maps(config, Content::builtin(), maps)
    }
    fn with_maps(
        mut config: WorldConfig,
        content: Content,
        maps: Vec<tankyard_content::MapDef>,
    ) -> Self {
        if !config.width.is_finite() {
            config.width = 3600.;
        }
        if !config.height.is_finite() {
            config.height = 2600.;
        }
        config.width = config.width.clamp(900., 16000.);
        config.height = config.height.clamp(700., 16000.);
        config.arena_scale = 1.;
        config.target_count = config.target_count.min(10000);
        config.max_projectiles = config.max_projectiles.clamp(100, 30000);
        config.spawn_protection = if config.spawn_protection.is_finite() {
            config.spawn_protection.clamp(0., 30.)
        } else {
            30.
        };
        config.time_limit = if config.time_limit.is_finite() {
            config.time_limit.clamp(10., 86400.)
        } else {
            600.
        };
        config.score_limit = config.score_limit.max(1);
        config.lives = config.lives.clamp(1, 10);
        let valid = if config.modded {
            content.validate_modded()
        } else {
            content.validate()
        };
        let content = if valid.is_ok() {
            content
        } else {
            Content::builtin()
        };
        if config.mode == Mode::Maze && config.map == "open" {
            config.map = "maze".into();
        }
        let map = maps
            .iter()
            .find(|m| m.id == config.map)
            .unwrap_or(&maps[0])
            .clone();
        config.map = map.id.clone();
        let mut world = Self {
            pocket_plan: None,
            admin_modifiers: BTreeMap::new(),
            owner_tanks: BTreeMap::new(),
            incoming_damage: BTreeMap::new(),
            hud: BTreeMap::new(),
            hud_expiry: BTreeMap::new(),
            next_mod_menu: 1 << 31,
            mod_defeat_events: Vec::new(),
            mod_boss_defeated: false,
            mod_shape_destroyed: false,
            damage_log: Vec::with_capacity(64),
            bots_frozen: false,
            grid: SpatialGrid::new(config.width, config.height),
            drone_contacts: DroneContacts::new(config.width, config.height),
            wall_index: WallIndex::new(config.width, config.height),
            boss_routes: Default::default(),
            rng: config.seed,
            next_id: config.id_base.clamp(1, 1 << 52),
            tick: 0,
            tanks: Vec::with_capacity(128),
            projectiles: Vec::with_capacity(config.max_projectiles),
            rifts: Vec::new(),
            rift_shots: Vec::new(),
            targets: Vec::with_capacity(config.target_count),
            bosses: vec![],
            walls: vec![],
            rest_walls: vec![],
            wall_groups: vec![],
            poses: Default::default(),
            motion_scratch: vec![],
            map_walls: vec![],
            static_walls: vec![],
            logic: Default::default(),
            logic_tanks: Vec::new(),
            map_views: Vec::new(),
            map_events: Vec::new(),
            hud_picks: Vec::new(),
            picks_in: Vec::new(),
            pick_ticks: BTreeMap::new(),
            map_ui: Vec::new(),
            map_ui_dirty: false,
            map_ui_filled: Default::default(),
            next_menu: 0,
            zone_areas: Vec::new(),
            portal_rest: BTreeMap::new(),
            bodies: Vec::new(),
            body_hits: Vec::new(),
            objectives: vec![],
            match_state: MatchState {
                elapsed: 0.,
                scores: [0; 4],
                winner: None,
                finished: false,
                round: 1,
                boss_wave: 0,
                rush_wave: 0,
                rush_stalls: 0,
                safe_radius: config.width.max(config.height),
                announcement: config
                    .mode_name
                    .clone()
                    .unwrap_or_else(|| config.mode.name().into()),
                arena: ArenaStatus::default(),
                hidden_groups: map.starting_mask(),
                counters: Default::default(),
                shown_counters: Vec::new(),
                tweens: Vec::new(),
                bodies: Vec::new(),
            },
            config,
            content,
            map,
            events: Vec::with_capacity(256),
            scratch: Vec::with_capacity(128),
            collision_hits: Vec::with_capacity(32),
            body_padding: 0.0,
            contributions: BTreeMap::new(),
            mode_timer: 0.,
            last_arena_event: ArenaEvent::None,
            score_fraction: [0.; 4],
            sandbox_god: vec![],
            arena_velocity: 0.,
            boss_roll_at: 60 * 60,
            base_guard_timers: [0.; 4],
        };
        world.initialize_map();
        if !world.config.scripted_round {
            world.initialize_mode();
        }
        for _ in 0..world.config.target_count {
            world.spawn_target();
        }
        world
    }
    pub(crate) fn id(&mut self) -> EntityId {
        let id = self.next_id;
        self.next_id = self
            .next_id
            .checked_add(1)
            .expect("entity ID space exhausted");
        id
    }
    pub(crate) fn random(&mut self) -> f32 {
        next_random(&mut self.rng)
    }
    pub(crate) fn event(
        &mut self,
        kind: EventKind,
        pos: V2,
        subject: EntityId,
        value: u32,
        team: u8,
    ) {
        self.event_detail(kind, pos, subject, value, team, None);
    }
    fn event_detail(
        &mut self,
        kind: EventKind,
        pos: V2,
        subject: EntityId,
        value: u32,
        team: u8,
        elimination: Option<Elimination>,
    ) {
        // Particle spam must not erase a confirmed kill or a match result.
        if self.events.len() == 512 {
            if matches!(
                kind,
                EventKind::Kill
                    | EventKind::Destroy
                    | EventKind::Victory
                    | EventKind::Capture
                    | EventKind::Evolve
                    | EventKind::LevelUp
                    | EventKind::Parry
                    | EventKind::BodyParry
                    | EventKind::StasisRelease
                    | EventKind::BossAttack
                    | EventKind::PocketEject
                    | EventKind::MapShake
                    | EventKind::MapSound
            ) && let Some(index) = self
                .events
                .iter()
                .position(|event| matches!(event.kind, EventKind::Shot | EventKind::Impact))
            {
                self.events.remove(index);
            } else {
                return;
            }
        }
        self.events.push(GameEvent {
            tick: self.tick,
            kind,
            pos,
            subject,
            value,
            team,
            elimination,
        });
    }
    pub fn add_player(&mut self, name: &str, bot: bool) -> EntityId {
        let teams = self.config.mode.teams();
        let team = if self.config.mode == Mode::Infection {
            if self.match_state.arena.wave > 0 {
                2
            } else {
                1
            }
        } else if teams == 0 {
            0
        } else {
            (1..=teams)
                .min_by_key(|t| self.tanks.iter().filter(|p| p.team == *t).count())
                .unwrap_or(1)
        };
        let pos = self.spawn_position(team, 22., 0);
        let id = self.id();
        let name = sanitize_name(name);
        let lives = self.config.lives;
        let protection = self.config.spawn_protection;
        self.tanks.push(Tank {
            id,
            name,
            pos,
            vel: V2::ZERO,
            aim: 0.,
            radius: 22.,
            health: 100.,
            max_health: 100.,
            xp: 0,
            score: 0,
            level: 1,
            stats: [0; STAT_COUNT],
            points: 0,
            class: "vector".into(),
            team,
            bot,
            alive: true,
            respawn_timer: 0.,
            protection,
            shield: 0.,
            ability_cooldown: 0.,
            last_input: 0,
            kills: 0,
            deaths: 0,
            lives,
            input: PlayerInput::default(),
            cooldowns: vec![],
            shot_count: 0,
            damaged_at: 0,
            last_attacker: 0,
            charge: 0.,
            boost: 0.,
            barrel_shots: vec![],
            barrel_aims: vec![],
            carrying: false,
            deployed_drones: 0,
            deployed_defenses: [0; 4],
            spawn_immunity: protection > 0.0,
            knockback: 0.,
            recoil_time: 0.,
            speed_scale: 1.,
            terrain: 1.,
            grip: 1.,
            push: V2::ZERO,
            reload_scale: 1.,
            damage_scale: 1.,
            stasis: 0.,
            pocket: 0.,
            pocket_echoes: vec![],
            rift_shots: 0,
            rift_armed: 0.,
            game_creator: false,
            creator_boss: false,
            creator_attacks: [0.; crate::creator_boss::ATTACK_COUNT],
            creator_reload: 0.,
            creator_turn: 0,
            server_badge: Default::default(),
        });
        if matches!(
            self.config.mode,
            Mode::Deathmatch | Mode::Sandbox | Mode::Infection | Mode::KingOfTheHill
        ) {
            self.set_level_unchecked(id, 30);
        } else if self.config.mode == Mode::CoopPve {
            self.set_level_unchecked(
                id,
                (12 + self.match_state.arena.wave * 3).clamp(15, MAX_LEVEL),
            );
        }
        self.refresh_stats(id, true);
        id
    }
    pub fn remove_player(&mut self, id: EntityId) {
        self.admin_modifiers.remove(&id);
        self.owner_tanks.remove(&id);
        self.incoming_damage.remove(&id);
        self.tanks.retain(|t| t.id != id);
        if !self.tanks.iter().any(|tank| tank.game_creator && !tank.bot) {
            self.bots_frozen = false;
        }
        self.projectiles.retain(|p| p.owner != id);
        self.sandbox_god.retain(|&p| p != id);
        for o in &mut self.objectives {
            if o.carrier == Some(id) {
                o.carrier = None;
            }
        }
    }
    pub fn set_input(&mut self, id: EntityId, input: PlayerInput) -> bool {
        if !input.valid() {
            return false;
        }
        let Some(tank) = self.tanks.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        if input.sequence != tank.last_input
            && input.sequence.wrapping_sub(tank.last_input) > 0x80000000
        {
            return false;
        }
        tank.last_input = input.sequence;
        tank.input = PlayerInput {
            movement: input.movement.clamp_length(1.),
            ..input
        };
        true
    }
    pub fn upgrade_stat(&mut self, id: EntityId, index: usize) -> bool {
        if index >= STAT_COUNT {
            return false;
        }
        let Some(t) = self.tanks.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        if t.points == 0 || t.stats[index] >= MAX_STAT_LEVEL || !t.alive {
            return false;
        }
        let previous = t.stats[index];
        t.stats[index] += 1;
        t.points -= 1;
        if index == RECOIL_STAT {
            return true;
        }
        let ratio = stat_scale(t.stats[index]) / stat_scale(previous);
        for drone in self.projectiles.iter_mut().filter(|p| {
            p.owner == id
                && p.kind.is_drone()
                && !p.is_return_drone()
                && p.lifetime > 0.
                && p.penetration > 0.
        }) {
            match index {
                3 => {
                    drone.cruise_speed *= ratio;
                    drone.vel *= ratio;
                }
                // Preserve damage already taken, as a fraction of durability.
                4 => drone.penetration *= ratio,
                5 => drone.damage *= ratio,
                6 => {
                    if let Some(gun) = &mut drone.gun {
                        gun.cooldown /= ratio;
                    }
                }
                _ => {}
            }
        }
        self.refresh_stats(id, false);
        true
    }
    pub fn evolve(&mut self, id: EntityId, class: &str) -> bool {
        let Some(t) = self.tanks.iter().find(|t| t.id == id) else {
            return false;
        };
        let Some(def) = self.content.class(class) else {
            return false;
        };
        let Some(current) = self.content.class(&t.class) else {
            return false;
        };
        if !t.alive
            || t.level < def.min_level
            || !current.upgrades.iter().any(|u| u == class)
            || !def.parents.contains(&t.class)
        {
            return false;
        }
        self.set_class(id, class);
        true
    }
    pub(crate) fn set_class(&mut self, id: EntityId, class: &str) {
        if let Some(t) = self.tanks.iter_mut().find(|t| t.id == id) {
            t.class = class.into();
            t.cooldowns.clear();
            t.barrel_shots.clear();
            t.barrel_aims.clear();
            t.charge = 0.;
            t.rift_shots = 0;
            t.rift_armed = 0.;
            t.recoil_time = 0.;
            let pos = t.pos;
            let team = t.team;
            self.refresh_stats(id, false);
            self.event(EventKind::Evolve, pos, id, 0, team);
        }
        if let Some(class) = self.content.class(class) {
            let mut kept = 0_u8;
            self.projectiles.retain(|p| {
                if p.owner != id || !p.kind.is_drone() {
                    return true;
                }
                if p.is_return_drone() {
                    return class.ability.is_parry();
                }
                if !class
                    .barrels
                    .iter()
                    .any(|barrel| barrel.projectile == p.kind)
                    || kept >= class.drone_limit
                {
                    return false;
                }
                kept += 1;
                true
            });
            if let Some(tank) = self.tanks.iter_mut().find(|tank| tank.id == id) {
                tank.deployed_drones = kept;
            }
        }
    }
    pub fn sandbox_level(&mut self, id: EntityId, level: u8) -> bool {
        if self.config.mode != Mode::Sandbox || !(1..=MAX_LEVEL).contains(&level) {
            return false;
        }
        if !self.tanks.iter().any(|t| t.id == id) {
            return false;
        }
        self.set_level_unchecked(id, level);
        true
    }
    pub fn sandbox_class(&mut self, id: EntityId, class: &str) -> bool {
        if self.config.mode != Mode::Sandbox
            || self.content.class(class).is_none()
            || !self.tanks.iter().any(|t| t.id == id)
        {
            return false;
        }
        self.set_level_unchecked(id, MAX_LEVEL);
        self.set_class(id, class);
        true
    }
    pub fn sandbox_invulnerability(&mut self, id: EntityId, enabled: bool) -> bool {
        if self.config.mode != Mode::Sandbox || !self.tanks.iter().any(|t| t.id == id) {
            return false;
        }
        self.sandbox_god.retain(|&p| p != id);
        if enabled {
            self.sandbox_god.push(id);
        }
        true
    }
    /// Trusted offline setup; modified loadouts cannot earn arena achievements.
    pub fn set_practice_level(&mut self, id: EntityId, level: u8) -> bool {
        if !self.config.modded || !(1..=MAX_LEVEL).contains(&level) {
            return false;
        }
        self.set_level_unchecked(id, level);
        true
    }
    pub(crate) fn set_level_unchecked(&mut self, id: EntityId, level: u8) {
        let Some(t) = self.tanks.iter_mut().find(|t| t.id == id) else {
            return;
        };
        t.xp = xp_for_level(level);
        t.level = level;
        let allowed = points_for_level(level);
        if t.stats.iter().copied().sum::<u8>() > allowed {
            t.stats = [0; STAT_COUNT];
        }
        t.points = allowed.saturating_sub(t.stats.iter().copied().sum());
        self.refresh_stats(id, true);
    }
    /// Apply validated live rules without resetting players or the round.
    /// Health changes preserve each tank's health fraction, including deaths.
    pub fn set_rules(&mut self, rules: tankyard_mods::GameRules) -> Result<(), String> {
        rules.validate()?;
        if rules == self.config.rules {
            return Ok(());
        }
        self.config.rules = rules;
        self.config.modded = true;
        for tank in &mut self.tanks {
            let fraction = if tank.max_health > 0. {
                (tank.health / tank.max_health).clamp(0., 1.)
            } else {
                0.
            };
            Self::refresh_tank_stats(tank, &self.content, rules.health_multiplier, false);
            tank.health = tank.max_health * fraction;
            tank.respawn_timer = tank.respawn_timer.min(rules.respawn_seconds);
        }
        Ok(())
    }
    pub(crate) fn refresh_stats(&mut self, id: EntityId, heal: bool) {
        let Some(t) = self.tanks.iter_mut().find(|t| t.id == id) else {
            return;
        };
        Self::refresh_tank_stats(t, &self.content, self.config.rules.health_multiplier, heal);
    }

    fn refresh_tank_stats(t: &mut Tank, content: &Content, health_multiplier: f32, heal: bool) {
        let def = content.class(&t.class);
        let old = t.max_health;
        if t.creator_boss {
            t.max_health = crate::creator_boss::HEALTH;
            t.radius = crate::creator_boss::RADIUS;
            t.health = if heal {
                t.max_health
            } else {
                t.health.min(t.max_health)
            };
            return;
        }
        t.max_health = 100.
            * health_multiplier
            * stat_scale(t.stats[0])
            * def.map_or(1., |c| c.multipliers[0]);
        t.radius = 22.
            * def.map_or(1., |c| {
                c.multipliers[0].sqrt().clamp(0.85, 1.6) * c.body_scale
            });
        t.health = if heal {
            t.max_health
        } else {
            (t.health + (t.max_health - old).max(0.)).min(t.max_health)
        };
    }
    pub(crate) fn award(&mut self, id: EntityId, xp: u32, score: u32) {
        let (xp, score) = if self.config.mode == Mode::RandomEvents
            && self.match_state.arena.event == ArenaEvent::DoublePoints
        {
            (xp.saturating_mul(2), score.saturating_mul(2))
        } else {
            (xp, score)
        };
        let xp = (xp as f64 * f64::from(self.config.rules.xp_multiplier)).min(f64::from(u32::MAX))
            as u32;
        let score = (score as f64 * f64::from(self.config.rules.score_multiplier))
            .min(f64::from(u32::MAX)) as u32;
        let Some(t) = self.tanks.iter_mut().find(|t| t.id == id) else {
            return;
        };
        t.xp = t.xp.saturating_add(xp);
        t.score = t.score.saturating_add(score);
        let level = level_for_xp(t.xp);
        if level > t.level {
            let gain = points_for_level(level) - points_for_level(t.level);
            t.level = level;
            t.points = t.points.saturating_add(gain);
            let pos = t.pos;
            let team = t.team;
            self.event(EventKind::LevelUp, pos, id, level as u32, team);
        }
    }
    pub fn step(&mut self) {
        self.step_with(|_| {});
    }
    /// Run a server hook after clearing the previous frame's events. Events
    /// produced by the hook remain available to clients and later hooks.
    pub fn step_with(&mut self, before: impl FnOnce(&mut Self)) {
        self.events.clear();
        self.damage_log.clear();
        self.mod_defeat_events.clear();
        self.map_events.clear();
        self.hud_picks.clear();
        std::mem::swap(&mut self.hud_picks, &mut self.picks_in);
        before(self);
        if self.match_state.finished {
            return;
        }
        self.tick += 1;
        self.match_state.elapsed += DT;
        self.update_arena_size();
        if !self.config.scripted_round {
            self.random_boss_event();
        }
        self.run_triggers();
        self.sync_map_ui();
        self.update_zones();
        self.update_tanks();
        self.update_bodies();
        self.update_targets();
        self.update_bosses();
        self.update_base_guards();
        self.fire_weapons();
        self.rebuild_grid();
        self.update_stasis();
        self.update_projectiles();
        self.update_rifts();
        self.drone_contacts
            .resolve(&mut self.projectiles, &self.config);
        self.resolve_contacts();
        self.resolve_boss_contacts();
        let bounds = self.config.bounds();
        self.wall_index.sync(&self.walls);
        for tank in self.tanks.iter_mut().filter(|tank| tank.tangible()) {
            // Inside the arena and clear of every wall, constraining changes
            // nothing; most tanks are, and checking only nearby walls is cheap.
            if bounds.contains_circle(tank.pos, tank.radius)
                && self
                    .wall_index
                    .near(tank.pos, tank.radius)
                    .iter()
                    .all(|&wall| circle_rect(tank.pos, tank.radius, wall).is_none())
            {
                continue;
            }
            constrain_tank(tank, &self.config, &self.walls);
        }
        self.resolve_deaths();
        if !self.config.scripted_round {
            self.update_mode();
        }
        self.projectiles
            .retain(|p| p.lifetime > 0. && p.penetration > 0. && p.pos.finite());
        for tank in &mut self.tanks {
            tank.deployed_drones = 0;
            tank.deployed_defenses = [0; 4];
        }
        for projectile in &self.projectiles {
            let defense = crate::weapons::defense_slot(projectile.kind);
            if (projectile.kind.is_drone() || defense.is_some())
                && let Some(tank) = self
                    .tanks
                    .iter_mut()
                    .find(|tank| tank.id == projectile.owner)
            {
                if let Some(slot) = defense {
                    tank.deployed_defenses[slot] = tank.deployed_defenses[slot].saturating_add(1);
                } else {
                    tank.deployed_drones = tank.deployed_drones.saturating_add(1);
                }
            }
        }
        self.targets.retain(|t| t.health > 0.);
        self.bosses.retain(|b| b.health > 0.);
        if self.tick.is_multiple_of(15) {
            let count = self
                .target_capacity()
                .saturating_sub(self.targets.len())
                .min(8);
            for _ in 0..count {
                self.spawn_target();
            }
        }
        if self.tick.is_multiple_of(300) {
            self.contributions.retain(|victim, v| {
                // A boss fight runs long; see `resolve_deaths`.
                let window = if self.bosses.iter().any(|boss| boss.id == *victim) {
                    BOSS_CREDIT_TICKS
                } else {
                    600
                };
                v.retain(|(_, _, tick)| self.tick.saturating_sub(*tick) < window);
                !v.is_empty()
            });
        }
    }
    fn update_tanks(&mut self) {
        let mut respawns = vec![];
        let mut ejected = Vec::new();
        if self.tanks.iter().any(|t| t.pocket > 0.)
            && self
                .pocket_plan
                .as_deref()
                .is_none_or(|plan| !plan.matches(&self.config))
        {
            self.pocket_plan = Some(Box::new(crate::PocketLayout::new(&self.config)));
        }
        let pocket_plan = self.pocket_plan.as_deref();
        self.wall_index.sync(&self.walls);
        for tank in &mut self.tanks {
            if !tank.alive {
                tank.respawn_timer = (tank.respawn_timer - DT).max(0.);
                if tank.respawn_timer <= 0.
                    && (tank.bot || tank.input.ability || self.config.mode == Mode::Infection)
                    && !self.config.scripted_respawns
                    && !(self.config.mode == Mode::Survival && tank.lives == 0)
                    && self.config.mode != Mode::CoopPve
                {
                    respawns.push(tank.id);
                }
                continue;
            }
            // Lethal changes made by a host hook must reach death resolution;
            // passive regeneration cannot revive a tank before that phase.
            if tank.health <= 0. {
                continue;
            }
            for cooldown in &mut tank.creator_attacks {
                *cooldown = (*cooldown - DT).max(0.);
            }
            let before_position = tank.pos;
            let was_pocket = tank.pocket > 0.;
            crate::pocket::advance(tank, DT, true);
            if tank.pocket > 0. {
                for cooldown in &mut tank.cooldowns {
                    *cooldown = (*cooldown - DT).max(0.);
                }
            }
            crate::physics::update_protection(tank, DT);
            if self
                .admin_modifiers
                .get(&tank.id)
                .is_some_and(|m| m.unlimited_ability)
            {
                tank.ability_cooldown = 0.;
            }
            tank.shield = (tank.shield - DT).max(0.);
            tank.boost = (tank.boost - DT).max(0.);
            tank.knockback = (tank.knockback - DT).max(0.);
            tank.recoil_time = (tank.recoil_time - DT).max(0.);
            tank.stasis = (tank.stasis - DT).max(0.);
            tank.ability_cooldown = (tank.ability_cooldown - DT).max(0.);
            crate::rifts::tick_armed(tank, DT);
            let def = self.content.class(&tank.class);
            let regen = 2. * stat_scale(tank.stats[1]) * def.map_or(1., |c| c.multipliers[1])
                + def.map_or(0., |c| c.passive_regen);
            if !was_pocket && self.tick.saturating_sub(tank.damaged_at) > 180 {
                tank.health = (tank.health + regen * DT * self.config.rules.regen_multiplier)
                    .min(tank.max_health);
            }
            if self.bots_frozen && tank.bot {
                tank.vel = V2::ZERO;
                tank.input = PlayerInput::default();
            } else {
                // move_tank, with only the walls this step can reach. A hull
                // already in a wall may be pushed anywhere, so it gets them all.
                steer_tank(tank, &self.content, &self.config, DT);
                let reach = tank.radius + slide_reach(tank, DT) + 2.;
                let near = self.wall_index.near(tank.pos, reach);
                let walls = if tank.pocket > 0. {
                    pocket_plan.map_or(&[][..], |plan| plan.walls.as_slice())
                } else if near
                    .iter()
                    .any(|&wall| circle_rect(tank.pos, tank.radius, wall).is_some())
                {
                    &self.walls
                } else {
                    near
                };
                slide_tank_with_recoil(
                    tank,
                    &self.config,
                    walls,
                    DT,
                    def.map_or(0., |class| class.recoil_bounce),
                );
            }
            if let Some(plan) = pocket_plan
                && crate::pocket::pursue(tank, before_position, &self.content, plan, DT)
            {
                constrain_tank(tank, &self.config, &self.walls);
                ejected.push((tank.pos, tank.id, tank.team));
            }
        }
        for (pos, id, team) in ejected {
            self.event(EventKind::PocketEject, pos, id, 0, team);
        }
        for id in respawns {
            self.respawn_down_tank(id);
        }
    }
    pub(crate) fn respawn_down_tank(&mut self, id: EntityId) {
        let Some(index) = self.tanks.iter().position(|t| t.id == id && !t.alive) else {
            return;
        };
        let tank = &self.tanks[index];
        let pos = self.spawn_position(tank.team, tank.radius, id);
        let t = &mut self.tanks[index];
        t.alive = true;
        t.pos = pos;
        t.vel = V2::ZERO;
        t.input = PlayerInput::default();
        t.protection = self.config.spawn_protection;
        t.spawn_immunity = t.protection > 0.;
        t.health = t.max_health;
        t.pocket = 0.;
        t.pocket_echoes.clear();
        t.rift_shots = 0;
        t.rift_armed = 0.;
        t.cooldowns.fill(0.);
        t.respawn_timer = 0.;
    }
    fn update_targets(&mut self) {
        self.wall_index.sync(&self.walls);
        let bounds = self.config.bounds();
        for t in &mut self.targets {
            if t.kind != TargetKind::Mobile {
                t.vel *= (-2.5 * DT).exp();
            }
            t.vel = t.vel.clamp_length(120.0);
            push_target_out_of_walls(t, &self.walls, &mut self.wall_index);
            t.angle += DT * 0.16;
            let old = t.pos;
            t.pos += t.vel * DT;
            if t.pos.x < bounds.x + t.radius || t.pos.x > bounds.x + bounds.w - t.radius {
                t.vel.x = -t.vel.x;
            }
            if t.pos.y < bounds.y + t.radius || t.pos.y > bounds.y + bounds.h - t.radius {
                t.vel.y = -t.vel.y;
            }
            t.pos = bounds.clamp_circle(t.pos, t.radius);
            if self
                .wall_index
                .query(t.pos, t.pos, t.radius)
                .iter()
                .any(|&wall| circle_rect(t.pos, t.radius, self.walls[wall]).is_some())
            {
                t.pos = old;
                t.vel *= -1.;
            }
        }
    }
    fn rebuild_grid(&mut self) {
        self.grid.clear();
        self.body_padding = 0.0;
        for (i, t) in self.tanks.iter().enumerate() {
            if t.tangible() {
                self.grid.insert_body(t.pos, t.radius, Body::Tank(i));
                self.body_padding = self.body_padding.max(t.radius);
            }
        }
        for (i, t) in self.targets.iter().enumerate() {
            if t.health > 0. {
                self.grid.insert_body(t.pos, t.radius, Body::Target(i));
                self.body_padding = self.body_padding.max(t.radius);
            }
        }
        // Bosses are checked directly; their radius would inflate every query.
        for (i, p) in self.projectiles.iter().enumerate() {
            if p.lifetime > 0. && p.penetration > 0. {
                self.grid.insert_body(p.pos, p.radius, Body::Deployable(i));
                self.body_padding = self.body_padding.max(p.radius);
            }
        }
    }
    pub(crate) fn spawn_position(&mut self, team: u8, radius: f32, ignore: EntityId) -> V2 {
        use tankyard_content::{MapDef, ZoneKind};
        let bounds = self.config.bounds();
        let base = self.config.team_base(team);
        let spawn_team = if self
            .map
            .spawn_regions
            .iter()
            .any(|region| region.team == team)
        {
            team
        } else {
            0
        };
        let regions: Vec<Rect> = if base.is_some() {
            Vec::new()
        } else {
            self.map
                .spawn_regions
                .iter()
                .filter(|region| region.team == spawn_team)
                .map(|region| crate::map_rect(&self.config, region.rect))
                .collect()
        };
        let dangerous: Vec<Rect> = self
            .map
            .zones
            .iter()
            .filter(|zone| {
                matches!(zone.kind, ZoneKind::Hazard | ZoneKind::Portal)
                    && MapDef::group_bit(zone.group) & self.match_state.hidden_groups == 0
            })
            .map(|zone| crate::map_rect(&self.config, self.poses.shift(zone.rect, zone.group)))
            .collect();
        let traps: Vec<_> = self
            .projectiles
            .iter()
            .filter(|shot| {
                matches!(shot.kind, ProjectileKind::Mine | ProjectileKind::Trap)
                    && shot.lifetime > 0.
                    && shot.penetration > 0.
                    && self.hostile(team, shot.team)
                    && shot.owner != ignore
            })
            .map(|shot| (shot.pos, (shot.radius + radius + 24.).powi(2)))
            .collect();
        let area = base.unwrap_or(bounds);
        self.wall_index.sync(&self.walls);
        let mut best = None;
        let mut last = area.center();
        let radius_with_room = radius + 12.;
        for attempt in 0..96 {
            // Authored spawns come first. Moving cover can close all of them,
            // so a map with no usable region also has an arena-wide search.
            if attempt == 64 && best.is_some_and(|(_, safety)| safety >= 0.) {
                break;
            }
            let (fx, fy) = (self.random(), self.random());
            let (region, fx) = if attempt < 64 && !regions.is_empty() {
                let slot = (fx * regions.len() as f32) as usize;
                (regions[slot.min(regions.len() - 1)], self.random())
            } else {
                (area, fx)
            };
            let inset = if region == area { radius_with_room } else { 0. };
            let x = inset + fx * (region.w - 2. * inset).max(0.);
            let y = inset + fy * (region.h - 2. * inset).max(0.);
            let p = area.clamp_circle(V2::new(region.x + x, region.y + y), radius_with_room);
            last = p;
            if !area.contains_circle(p, radius)
                || self
                    .wall_index
                    .near(p, radius_with_room)
                    .iter()
                    .any(|&wall| circle_rect(p, radius_with_room, wall).is_some())
            {
                continue;
            }
            let mut safety = self.spawn_safety(p, radius, team, ignore);
            if dangerous.iter().any(|rect| rect.distance(p) < radius)
                || (self.config.mode == Mode::Survival
                    && p.distance(bounds.center()) + radius > self.match_state.safe_radius)
            {
                safety = safety.min(-200.);
            }
            if traps
                .iter()
                .any(|&(at, reach)| (p - at).length_squared() < reach)
            {
                safety = safety.min(-160.);
            }
            if best.is_none_or(|(_, score)| safety > score) {
                best = Some((p, safety));
            }
            // This is clearance outside hulls. Keep about 650 units between
            // the centers of two ordinary tanks in an uncrowded arena.
            if safety > 650. - radius - 22. - 42. {
                break;
            }
        }
        best.map(|(pos, _)| pos).unwrap_or_else(|| {
            crate::physics::clear_circle_position(last, radius, area, &self.walls)
                .or_else(|| {
                    crate::physics::clear_circle_position(last, radius, bounds, &self.walls)
                })
                .unwrap_or_else(|| bounds.clamp_circle(last, radius))
        })
    }

    fn spawn_safety(&self, pos: V2, radius: f32, team: u8, ignore: EntityId) -> f32 {
        let mut score: f32 = 1e4;
        let mut avoid = |at: V2, size: f32, hostile: bool| {
            let reach = radius + size;
            let distance = (pos - at).length_squared();
            if distance < (reach + 16.).powi(2) {
                score = score.min(-240. + distance.sqrt() - reach);
            } else if hostile {
                score = score.min(distance.sqrt() - reach - 42.);
            }
        };
        for tank in self
            .tanks
            .iter()
            .filter(|tank| tank.tangible() && tank.id != ignore)
        {
            avoid(tank.pos, tank.radius, self.hostile(team, tank.team));
        }
        for target in self.targets.iter().filter(|target| target.health > 0.) {
            avoid(target.pos, target.radius, false);
        }
        for boss in self
            .bosses
            .iter()
            .filter(|boss| boss.health > 0. && boss.id != ignore)
        {
            let hostile = self.hostile(team, boss.team);
            if let Some(worm) = &boss.worm {
                for ring in worm.rings.iter().filter(|ring| ring.surfaced()) {
                    avoid(ring.pos, ring.radius, hostile);
                }
            } else {
                avoid(boss.pos, boss.radius, hostile);
            }
        }
        score
    }
    pub fn team_home(&self, team: u8) -> V2 {
        if let Some(base) = self.config.team_base(team) {
            return base.center();
        }
        if let Some(base) = self.map.team_bases.iter().find(|b| b.team == team) {
            return self.config.arena_point(V2::new(
                base.position[0] * self.config.width,
                base.position[1] * self.config.height,
            ));
        }
        self.config.arena_point(match team {
            1 => V2::new(220., 220.),
            2 => V2::new(self.config.width - 220., self.config.height - 220.),
            3 => V2::new(self.config.width - 220., 220.),
            _ => V2::new(220., self.config.height - 220.),
        })
    }
    pub(crate) fn spawn_target(&mut self) {
        self.spawn_target_in(None);
    }
    /// One shape at a clear random point, inside `area` when given (world
    /// units, already following the arena border). Returns whether it fit.
    pub(crate) fn spawn_target_in(&mut self, area: Option<Rect>) -> bool {
        let roll = self.random();
        let (kind, radius, health, xp) = if roll < 0.003 {
            (TargetKind::Rare, 30., 450., 1800)
        } else if roll < 0.07 {
            (TargetKind::Fortress, 54., 650., 400)
        } else if roll < 0.19 {
            (TargetKind::Pentagon, 33., 150., 130)
        } else if roll < 0.3 {
            (TargetKind::Reinforced, 25., 190., 90)
        } else if roll < 0.42 {
            (TargetKind::Mobile, 19., 65., 55)
        } else if roll < 0.65 {
            (TargetKind::Triangle, 17., 75., 45)
        } else {
            (TargetKind::Square, 14., 35., 22)
        };
        for _ in 0..32 {
            let pos = match area {
                Some(area) => V2::new(
                    area.x + self.random() * area.w,
                    area.y + self.random() * area.h,
                ),
                None => {
                    let base = V2::new(
                        radius + 50. + self.random() * (self.config.width - 2. * radius - 100.),
                        radius + 50. + self.random() * (self.config.height - 2. * radius - 100.),
                    );
                    self.config.arena_point(base)
                }
            };
            let bounds = self.config.bounds();
            if pos.x < bounds.x + radius
                || pos.y < bounds.y + radius
                || pos.x > bounds.x + bounds.w - radius
                || pos.y > bounds.y + bounds.h - radius
            {
                continue;
            }
            if (1..=self.config.mode.teams()).any(|team| {
                self.config
                    .team_base(team)
                    .is_some_and(|base| circle_rect(pos, radius + 8., base).is_some())
            }) || self
                .walls
                .iter()
                .any(|&w| circle_rect(pos, radius + 8., w).is_some())
                || self
                    .targets
                    .iter()
                    .any(|target| pos.distance(target.pos) < target.radius + radius + 4.0)
                || self
                    .tanks
                    .iter()
                    .any(|t| t.alive && pos.distance(t.pos) < 180.)
                || self
                    .objectives
                    .iter()
                    .any(|o| pos.distance(o.pos) < o.radius + radius)
            {
                continue;
            }
            let angle = self.random() * std::f32::consts::TAU;
            let vel = if kind == TargetKind::Mobile {
                V2::from_angle(angle) * 38.
            } else {
                V2::ZERO
            };
            let id = self.id();
            self.targets.push(Target {
                id,
                pos,
                vel,
                radius,
                health,
                max_health: health,
                kind,
                angle,
                xp,
            });
            return true;
        }
        false
    }
    pub fn snapshot(&self) -> Snapshot {
        self.make_snapshot(None)
    }
    /// A snapshot to draw: walls stand where map logic has moved them, as
    /// a client puts them after receiving a snapshot.
    pub fn display_snapshot(&self) -> Snapshot {
        let mut snapshot = self.make_snapshot(None);
        snapshot.walls.clone_from(&self.walls);
        snapshot
    }
    /// Refresh an offline display without discarding its entity buffers.
    /// Walls stand where map logic has moved them, as in `display_snapshot`.
    pub fn snapshot_into(&self, snapshot: &mut Snapshot) {
        snapshot.tick = self.tick;
        snapshot.config.clone_from(&self.config);
        snapshot.tanks.clone_from(&self.tanks);
        snapshot.projectiles.clone_from(&self.projectiles);
        snapshot.targets.clone_from(&self.targets);
        snapshot.bosses.clear();
        snapshot
            .bosses
            .extend(self.bosses.iter().map(Boss::for_viewer));
        crate::sunderworm::snapshot_bodies(&self.bosses, &mut snapshot.worm_bodies);
        snapshot.walls.clone_from(&self.walls);
        snapshot.wall_groups.clone_from(&self.wall_groups);
        snapshot.objectives.clone_from(&self.objectives);
        snapshot.match_state.clone_from(&self.match_state);
        snapshot.events.clone_from(&self.events);
        snapshot.rifts.clone_from(&self.rifts);
        snapshot.rift_shots.clone_from(&self.rift_shots);
        snapshot.walls_included = true;
    }
    pub fn snapshot_for(&self, center: V2, radius: f32) -> Snapshot {
        self.make_snapshot(Some((center, radius.clamp(400., 5000.))))
    }
    /// Reuse entity and per-tank buffers between server viewers and snapshots.
    pub fn snapshot_for_into(&self, snapshot: &mut Snapshot, center: V2, radius: f32) {
        let radius_squared = radius.clamp(400., 5000.).powi(2);
        let visible = |pos: V2| (pos - center).length_squared() < radius_squared;
        snapshot.tick = self.tick;
        snapshot.config.clone_from(&self.config);
        snapshot.tanks.clone_from(&self.tanks);
        clone_filtered(&mut snapshot.projectiles, &self.projectiles, |p| {
            visible(p.pos)
        });
        clone_filtered(&mut snapshot.targets, &self.targets, |t| visible(t.pos));
        snapshot.bosses.clear();
        snapshot
            .bosses
            .extend(self.bosses.iter().map(Boss::for_viewer));
        crate::sunderworm::snapshot_bodies(&self.bosses, &mut snapshot.worm_bodies);
        snapshot.walls.clone_from(&self.rest_walls);
        snapshot.wall_groups.clone_from(&self.wall_groups);
        snapshot.objectives.clone_from(&self.objectives);
        snapshot.match_state.clone_from(&self.match_state);
        clone_filtered(&mut snapshot.events, &self.events, |e| visible(e.pos));
        // A pair stays whole on screen when either end is in view, so a
        // client can draw the thread between them.
        let near_rift = |rift: &Rift| {
            (rift.pos - center).length_squared() < (radius.clamp(400., 5000.) + RIFT_RADIUS).powi(2)
        };
        clone_filtered(&mut snapshot.rifts, &self.rifts, |rift| {
            near_rift(rift)
                || (rift.partner != 0
                    && self
                        .rifts
                        .iter()
                        .any(|other| other.id == rift.partner && near_rift(other)))
        });
        clone_filtered(&mut snapshot.rift_shots, &self.rift_shots, |shot| {
            visible(shot.pos)
        });
        snapshot.walls_included = true;
    }
    fn make_snapshot(&self, view: Option<(V2, f32)>) -> Snapshot {
        let mut worm_bodies = Vec::new();
        crate::sunderworm::snapshot_bodies(&self.bosses, &mut worm_bodies);
        let visible = |pos: V2| {
            view.is_none_or(|(center, radius)| (pos - center).length_squared() < radius * radius)
        };
        Snapshot {
            worm_bodies,
            tick: self.tick,
            config: self.config.clone(),
            tanks: self.tanks.clone(),
            projectiles: self
                .projectiles
                .iter()
                .filter(|p| visible(p.pos))
                .cloned()
                .collect(),
            targets: self
                .targets
                .iter()
                .filter(|t| visible(t.pos))
                .cloned()
                .collect(),
            bosses: self.bosses.iter().map(Boss::for_viewer).collect(),
            walls: self.rest_walls.clone(),
            wall_groups: self.wall_groups.clone(),
            objectives: self.objectives.clone(),
            match_state: self.match_state.clone(),
            events: self
                .events
                .iter()
                .filter(|e| visible(e.pos))
                .cloned()
                .collect(),
            wall_revision: 0,
            walls_included: true,
            rifts: self
                .rifts
                .iter()
                .filter(|rift| {
                    visible(rift.pos)
                        || (rift.partner != 0
                            && self
                                .rifts
                                .iter()
                                .any(|other| other.id == rift.partner && visible(other.pos)))
                })
                .cloned()
                .collect(),
            rift_shots: self
                .rift_shots
                .iter()
                .filter(|shot| visible(shot.pos))
                .cloned()
                .collect(),
        }
    }
    pub(crate) fn hostile(&self, team: u8, other: u8) -> bool {
        team == 0 || other == 0 || team != other || self.config.friendly_fire
    }
    pub(crate) fn damage_tank(
        &mut self,
        index: usize,
        damage: f32,
        owner: EntityId,
        knockback: V2,
    ) {
        let owner_god = self.owner_invulnerable(self.tanks[index].id);
        let t = &mut self.tanks[index];
        if !t.tangible()
            || t.health <= 0.
            || t.protection > 0.
            || self.config.base_protected(t.team, t.pos, t.radius)
            || self.sandbox_god.contains(&t.id)
            || owner_god
            || self.admin_modifiers.get(&t.id).is_some_and(|m| m.god)
        {
            return;
        }
        let sheltered = if self.map.zones.is_empty() {
            1.
        } else {
            crate::shelter_factor(
                &self.map,
                &self.config,
                self.match_state.hidden_groups,
                &self.poses,
                t.pos,
            )
        };
        let reduction = if t.shield > 0. { 0.18 } else { 1. }
            * self.incoming_damage.get(&t.id).copied().unwrap_or(1.)
            * sheltered;
        let amount = (damage * reduction).max(0.);
        t.vel = (t.vel + knockback).clamp_length(1200.);
        if amount <= 0.0 || !amount.is_finite() {
            return;
        }
        t.health -= amount;
        t.damaged_at = self.tick;
        t.last_attacker = owner;
        let id = t.id;
        let pos = t.pos;
        let team = t.team;
        // A lethal round counts for no more than a heavy hit, so it doesn't
        // erase the credit of everyone who hurt this tank before it.
        let amount = amount.min(LETHAL_CAP);
        self.record_damage(id, owner, amount);
        if self.damage_log.len() < 4096 {
            self.damage_log.push(DamageRecord {
                victim: id,
                attacker: owner,
                amount,
                position: pos,
            });
        }
        if amount > 0.5 {
            self.event(EventKind::Impact, pos, id, amount as u32, team);
        }
    }
    pub(crate) fn record_damage(&mut self, victim: EntityId, owner: EntityId, amount: f32) {
        if owner == 0 || amount <= 0.0 || !amount.is_finite() {
            return;
        }
        let list = self.contributions.entry(victim).or_default();
        if let Some(v) = list.iter_mut().find(|v| v.0 == owner) {
            v.1 += amount;
            v.2 = self.tick;
        } else if list.len() < 16 {
            list.push((owner, amount, self.tick));
        }
    }
    fn resolve_deaths(&mut self) {
        let dead: Vec<_> = self
            .tanks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.alive && t.health <= 0.)
            .map(|(i, _)| i)
            .collect();
        for i in dead {
            let (id, pos, team, killer, xp) = {
                let t = &mut self.tanks[i];
                t.alive = false;
                // Clear held attack/ability keys on death. Otherwise a stale
                // input could implicitly trigger redeployment after cooldown.
                t.input = PlayerInput::default();
                t.shield = 0.;
                t.stasis = 0.;
                t.pocket = 0.;
                t.pocket_echoes.clear();
                t.knockback = 0.;
                t.recoil_time = 0.;
                t.boost = 0.;
                t.ability_cooldown = 0.;
                t.carrying = false;
                t.deaths += 1;
                t.respawn_timer = self.config.rules.respawn_seconds;
                t.lives = t.lives.saturating_sub(1);
                (
                    t.id,
                    t.pos,
                    t.team,
                    t.last_attacker,
                    (t.xp / 4 + 150).min(8000),
                )
            };
            let killer_team = self.tanks.iter().find(|t| t.id == killer).map(|t| t.team);
            self.tanks[i].creator_boss = false;
            self.tanks[i].creator_attacks = [0.; crate::creator_boss::ATTACK_COUNT];
            self.tanks[i].last_attacker = 0;
            self.tanks[i].damaged_at = self.tick;
            if self.config.mode == Mode::Tag
                && let Some(kteam) = killer_team
            {
                self.tanks[i].team = kteam;
            }
            if self.config.mode == Mode::Infection && self.match_state.arena.wave > 0 {
                self.tanks[i].team = 2;
                self.projectiles.retain(|shot| shot.owner != id);
            }
            if let Some(k) = self.tanks.iter_mut().find(|t| t.id == killer) {
                k.kills += 1;
            }
            self.reward_contributors(id, killer, xp, xp);
            if let Some(kteam) = killer_team
                && kteam > 0
                && matches!(
                    self.config.mode,
                    Mode::TwoTeams | Mode::FourTeams | Mode::Deathmatch
                )
            {
                self.match_state.scores[kteam as usize - 1] += 1;
            }
            // Death costs actual levels and leaderboard score, not just a
            // percentage of XP (which barely changes level on a curved scale).
            // Re-enter at the beginning of the recovered level, with its normal
            // stat budget, and pick a new class path as you level again.
            if !matches!(
                self.config.mode,
                Mode::CoopPve | Mode::Infection | Mode::KingOfTheHill
            ) {
                let recovered_level = respawn_level(self.tanks[i].level);
                let recovered_score = xp_for_level(recovered_level);
                self.tanks[i].xp = recovered_score;
                self.tanks[i].score = recovered_score;
                self.tanks[i].level = recovered_level;
                self.tanks[i].class = "vector".into();
                self.tanks[i].stats = [0; STAT_COUNT];
                self.tanks[i].points = points_for_level(recovered_level);
            }
            self.tanks[i].cooldowns.clear();
            self.tanks[i].barrel_shots.clear();
            self.tanks[i].barrel_aims.clear();
            self.tanks[i].shot_count = 0;
            self.tanks[i].charge = 0.0;
            self.refresh_stats(id, true);
            for objective in &mut self.objectives {
                if objective.carrier == Some(id) {
                    objective.carrier = None;
                    objective.pos = pos;
                    objective.return_timer = 15.;
                }
            }
            self.event(EventKind::Destroy, pos, id, 0, team);
            let elimination = Elimination {
                victim: id,
                name: self.tanks[i].name.clone(),
                game_creator: self.tanks[i].game_creator,
                server_badge: self.tanks[i].server_badge,
            };
            self.event_detail(
                EventKind::Kill,
                pos,
                killer,
                xp,
                killer_team.unwrap_or(0),
                Some(elimination),
            );
        }
        let dead_targets: Vec<_> = self
            .targets
            .iter()
            .filter(|t| t.health <= 0.)
            .map(|t| (t.id, t.pos, t.xp))
            .collect();
        for (id, pos, xp) in dead_targets {
            let killer = self
                .contributions
                .get(&id)
                .and_then(|c| c.iter().max_by(|a, b| a.2.cmp(&b.2)))
                .map_or(0, |c| c.0);
            self.reward_contributors(id, killer, xp, xp);
            self.event(EventKind::Destroy, pos, id, xp, 0);
            if self.mod_shape_destroyed && self.mod_defeat_events.len() < 512 {
                self.mod_defeat_events.push(crate::modding::HookEvent {
                    target: id,
                    value: xp as f32,
                    ..crate::modding::HookEvent::new(
                        tankyard_mods::Trigger::ShapeDestroyed,
                        killer,
                        pos,
                        self.tick,
                    )
                });
            }
        }
        // A whole Sunderworm never simply dies: it tears in two.
        self.tear_dying_worms();
        let dead_bosses: Vec<_> = self
            .bosses
            .iter()
            .filter(|b| b.health <= 0.)
            .map(|b| (b.id, b.pos, b.team, b.mothership, b.kind))
            .collect();
        let watched = self
            .map
            .triggers
            .iter()
            .any(|trigger| trigger.when == tankyard_content::TriggerWhen::Defeated);
        for (id, pos, team, mother, kind) in dead_bosses {
            // A half pays out on its own. Completion belongs to the last
            // living half; when both die this tick, the lower ID handles it
            // once, including map triggers and the Boss Rush team bonus.
            let completes_encounter = !self.bosses.iter().any(|b| {
                (b.health > 0. || b.id < id) && b.worm.as_deref().is_some_and(|w| w.pair == id)
            });
            if watched && completes_encounter {
                self.logic
                    .input(crate::map_features::LogicInput::Defeated(kind));
            }
            let killer = self
                .contributions
                .get(&id)
                .and_then(|c| c.iter().max_by(|a, b| a.2.cmp(&b.2)))
                .map_or(0, |c| c.0);
            if completes_encounter && self.mod_boss_defeated && self.mod_defeat_events.len() < 576 {
                self.mod_defeat_events.push(crate::modding::HookEvent {
                    target: id,
                    value: kind as u32 as f32,
                    ..crate::modding::HookEvent::new(
                        tankyard_mods::Trigger::BossDefeated,
                        killer,
                        pos,
                        self.tick,
                    )
                });
            }
            // A boss fight runs for a minute or more, so everyone who helped
            // in the last one counts, not only the last few seconds.
            let reward = BOSS_REWARD * kind.bounty();
            self.reward_within(id, killer, reward, reward, BOSS_CREDIT_TICKS);
            if self.config.mode == Mode::BossRush && completes_encounter {
                let allies: Vec<_> = self.tanks.iter().map(|t| t.id).collect();
                for ally in allies {
                    self.award(ally, 3500, 3500);
                }
                self.mode_timer = 4.;
                let next = usize::from(self.match_state.rush_wave);
                if let Some(next) = self.config.rush_lineup().get(next) {
                    self.match_state.announcement =
                        format!("{} down · {} is next", kind.name(), next.name());
                }
            }
            if mother && self.config.mode == Mode::Mothership {
                self.finish(Some(if team == 1 { 2 } else { 1 }), "Mothership destroyed");
            }
            self.event(EventKind::Destroy, pos, id, BOSS_REWARD, team);
            // Credit the player who did the most damage, so everyone can see
            // who brought the boss down. Older clients show it as a normal kill.
            if let Some(hunter) = self.tanks.iter().find(|t| t.id == killer) {
                let elimination = Elimination {
                    victim: id,
                    name: self
                        .bosses
                        .iter()
                        .find(|boss| boss.id == id)
                        .and_then(Boss::worm_part)
                        .map_or(kind.name(), |part| part.name())
                        .into(),
                    game_creator: false,
                    server_badge: Default::default(),
                };
                let hunter_team = hunter.team;
                self.event_detail(
                    EventKind::Kill,
                    pos,
                    killer,
                    reward,
                    hunter_team,
                    Some(elimination),
                );
            }
        }
    }
    pub(crate) fn reward_contributors(
        &mut self,
        victim: EntityId,
        killer: EntityId,
        xp: u32,
        score: u32,
    ) {
        self.reward_within(victim, killer, xp, score, 600);
    }
    /// Shares a reward among those who hurt `victim` within `ticks`.
    pub(crate) fn reward_within(
        &mut self,
        victim: EntityId,
        killer: EntityId,
        xp: u32,
        score: u32,
        ticks: u64,
    ) {
        let entries = self.contributions.remove(&victim).unwrap_or_default();
        let valid: Vec<_> = entries
            .into_iter()
            .filter(|c| self.tick.saturating_sub(c.2) < ticks)
            .collect();
        let total: f32 = valid.iter().map(|c| c.1).sum();
        for (id, damage, _) in valid {
            let share = if total > 0. { damage / total } else { 0. };
            let credit = if id == killer {
                0.5 + share * 0.5
            } else {
                share * 0.5
            };
            self.award(
                id,
                (xp as f32 * credit) as u32,
                (score as f32 * credit) as u32,
            );
        }
    }
    fn resolve_contacts(&mut self) {
        let mut contacts = Vec::new();
        for i in 0..self.tanks.len() {
            let a = &self.tanks[i];
            if !a.tangible() {
                continue;
            }
            self.grid.query_bodies(
                a.pos,
                a.pos,
                a.radius + self.body_padding,
                &mut self.scratch,
            );
            for body in &self.scratch {
                match *body {
                    Body::Tank(j) if j > i => {
                        let b = &self.tanks[j];
                        if !b.tangible() {
                            continue;
                        }
                        let d = b.pos - a.pos;
                        let distance = d.length();
                        let overlap = a.radius + b.radius - distance;
                        if overlap > 0. {
                            let normal = if distance > 0.001 {
                                d / distance
                            } else {
                                V2::new(1., 0.)
                            };
                            contacts.push((i, Some(j), None, normal, overlap));
                        }
                    }
                    Body::Target(j) => {
                        let b = &self.targets[j];
                        let d = b.pos - a.pos;
                        let distance = d.length();
                        let overlap = a.radius + b.radius - distance;
                        if overlap > 0. {
                            let normal = if distance > 0.001 {
                                d / distance
                            } else {
                                V2::new(1.0, 0.0)
                            };
                            contacts.push((i, None, Some(j), normal, overlap));
                        }
                    }
                    _ => {}
                }
            }
        }
        for (i, j, target, normal, _) in contacts {
            if let Some(j) = j {
                let (a, b) = self.tanks.split_at_mut(j);
                let delta = b[0].pos - a[i].pos;
                let distance = delta.length();
                let depth = a[i].radius + b[0].radius - distance;
                if depth <= 0.0 {
                    continue;
                }
                let normal = if distance > 0.001 {
                    delta / distance
                } else {
                    normal
                };
                a[i].pos -= normal * depth * 0.5;
                b[0].pos += normal * depth * 0.5;
                let closing = (b[0].vel - a[i].vel).dot(normal).min(0.0);
                a[i].vel += normal * closing * 0.55;
                b[0].vel -= normal * closing * 0.55;
                let id1 = a[i].id;
                let id2 = b[0].id;
                let team1 = a[i].team;
                let team2 = b[0].team;
                if self.hostile(team1, team2) {
                    if self.parry_body(j, i, normal) || self.parry_body(i, j, normal * -1.) {
                        continue;
                    }
                    let da = self.body_damage(i) * DT;
                    let db = self.body_damage(j) * DT;
                    self.damage_tank(i, db, id2, normal * -5.);
                    self.damage_tank(j, da, id1, normal * 5.);
                }
            } else if let Some(j) = target {
                if self.targets[j].health <= 0. {
                    continue;
                }
                let delta = self.targets[j].pos - self.tanks[i].pos;
                let distance = delta.length();
                let depth = self.tanks[i].radius + self.targets[j].radius - distance;
                if depth <= 0.0 {
                    continue;
                }
                let normal = if distance > 0.001 {
                    delta / distance
                } else {
                    normal
                };
                self.tanks[i].pos -= normal * depth * 0.6;
                self.targets[j].pos += normal * depth * 0.4;
                let damage = self.body_damage(i) * DT;
                self.targets[j].health -= damage;
                self.record_damage(self.targets[j].id, self.tanks[i].id, damage);
                self.damage_tank(i, 14. * DT, 0, normal * -3.);
            }
        }
    }
    fn body_damage(&self, i: usize) -> f32 {
        let t = &self.tanks[i];
        if t.protection > 0.0 {
            return 0.0;
        }
        30. * self.config.rules.damage_multiplier
            * stat_scale(t.stats[2])
            * self
                .content
                .class(&t.class)
                .map_or(1., |c| c.multipliers[2])
            * (if t.boost > 0. { 1.8 } else { 1. })
    }
    fn resolve_boss_contacts(&mut self) {
        let mut contacts = Vec::new();
        // Hull contacts have already moved tanks since the grid was built.
        // Boss populations are small and bounded; use current positions here.
        for (j, boss) in self
            .bosses
            .iter()
            .enumerate()
            .filter(|(_, boss)| boss.health > 0.0)
        {
            let Some((middle, reach)) = boss.reach() else {
                continue;
            };
            for (i, tank) in self
                .tanks
                .iter()
                .enumerate()
                .filter(|(_, tank)| tank.tangible())
            {
                if middle.distance(tank.pos) >= reach + tank.radius {
                    continue;
                }
                // The part it overlaps most: a hull, or one of the worm's
                // rings, the first of which is its head.
                let mut deepest: Option<(V2, f32, bool)> = None;
                for (center, size) in boss.parts() {
                    let delta = center - tank.pos;
                    let radius = size + tank.radius;
                    if delta.length_squared() >= radius * radius {
                        continue;
                    }
                    let distance = delta.length();
                    let overlap = radius - distance;
                    if deepest.is_none_or(|(_, most, _)| overlap > most) {
                        let normal = if distance > 0.001 {
                            delta / distance
                        } else {
                            V2::new(1.0, 0.0)
                        };
                        deepest = Some((normal, overlap, center == boss.pos));
                    }
                }
                if let Some((normal, overlap, head)) = deepest {
                    contacts.push((i, j, normal, overlap, head));
                }
            }
        }
        for (i, j, normal, overlap, head) in contacts {
            self.tanks[i].pos -= normal * (overlap + 0.01);
            if self.bosses[j].arrival <= 0. && self.hostile(self.tanks[i].team, self.bosses[j].team)
            {
                let damage = self.body_damage(i) * DT;
                let owner = self.tanks[i].id;
                let boss_id = self.bosses[j].id;
                if self.tanks[i].protection <= 0. {
                    self.bosses[j].health -= damage;
                    self.bosses[j].last_attacker = owner;
                    self.record_damage(boss_id, owner, damage);
                }
                // The worm's jaws bite harder than its body, and its body
                // harder than a hull.
                let (bite, shove) = match self.bosses[j].worm_part() {
                    Some(crate::sunderworm::WormPart::Back) => (36., 11.),
                    Some(_) if head => (55., 14.),
                    Some(_) => (30., 10.),
                    None => (35., 7.),
                };
                self.damage_tank(i, bite * DT, boss_id, normal * -shove);
            }
        }
    }
    fn update_projectiles(&mut self) {
        self.drone_contacts.prepare_walls(&self.walls);
        self.wall_index.sync(&self.walls);
        let mut spawned = Vec::new();
        let mut strikes = Vec::new();
        let mut hits = std::mem::take(&mut self.collision_hits);
        let count = self.projectiles.len();
        let moving_padding = self
            .projectiles
            .iter()
            .map(|p| p.vel.length() * DT)
            .fold(0., f32::max);
        for i in 0..count {
            if self.projectiles[i].lifetime <= 0. || self.projectiles[i].penetration <= 0. {
                continue;
            }
            if self.projectiles[i].frozen.is_some() {
                continue;
            }
            self.steer_projectile(i);
            if self.projectiles[i].lifetime <= 0.0 {
                continue;
            }
            let p = &mut self.projectiles[i];
            p.previous = p.pos;
            let flight_dt = if p.kind == ProjectileKind::Homing {
                p.lifetime.min(DT)
            } else {
                DT
            };
            p.age += flight_dt;
            p.lifetime -= DT;
            if matches!(
                p.kind,
                ProjectileKind::Trap
                    | ProjectileKind::Mine
                    | ProjectileKind::Barrier
                    | ProjectileKind::Turret
            ) {
                let drag = if p.kind == ProjectileKind::Trap {
                    2.5
                } else {
                    4.
                };
                p.vel *= (-drag * DT).exp();
            }
            let start = p.pos;
            let mut end = start + p.vel * flight_dt;
            let radius = p.radius;
            if p.kind.is_drone() {
                self.drone_contacts.move_drone(p, &self.config);
                end = p.pos;
            } else {
                let mut wallhit = None;
                let mut struck = None;
                for &wall in self.wall_index.query(start, end, radius) {
                    if let Some((t, n)) = sweep_rect(start, end, radius, self.walls[wall])
                        && wallhit.is_none_or(|h: (f32, V2)| t < h.0)
                    {
                        wallhit = Some((t, n));
                        struck = Some(wall);
                    }
                }
                for (t, n) in boundary_hits(start, end, radius, &self.config)
                    .into_iter()
                    .flatten()
                {
                    if wallhit.is_none_or(|h| t < h.0) {
                        wallhit = Some((t, n));
                        struck = None;
                    }
                }
                if let (Some(wall), true) = (struck, wallhit.is_some()) {
                    strikes.push((wall, p.vel, p.damage));
                }
                if let Some((t, n)) = wallhit {
                    end = start + (end - start) * t;
                    if p.ricochets > 0 {
                        p.vel -= n * (2. * p.vel.dot(n));
                        p.ricochets -= 1;
                        end += n * 0.1;
                    } else {
                        p.lifetime = 0.;
                    }
                }
                p.pos = end;
            }
            let (owner, team, kind, damage, velocity) = (p.owner, p.team, p.kind, p.damage, p.vel);
            if kind == ProjectileKind::Turret
                && p.age > 0.6
                && (p.age * 2.) as u32 > ((p.age - DT) * 2.) as u32
                && let Some(aim) = self.nearest_aim(end, team, owner, 700.)
            {
                let shot = self.simple_projectile(
                    owner,
                    team,
                    end,
                    V2::from_angle(aim) * 450.,
                    ProjectileKind::Bullet,
                    damage * 0.6,
                    5.,
                    2.,
                    1.,
                );
                spawned.push(shot);
            }
            if kind == ProjectileKind::Mine && self.projectiles[i].age < 0.4 {
                continue;
            }
            hits.clear();
            {
                // Cells are visited in place; copying every candidate cost more
                // than testing it. Bosses are few and large, so they stay out of
                // the grid instead of inflating every projectile's query.
                let world = &*self;
                // A body moves at most `moving_padding` this tick, and a
                // parry can shift a projectile and widen it by about 22
                // units more, so anything farther than this from the sweep
                // can't touch it. Most candidates end here.
                let slack = radius + moving_padding + 32.;
                world.grid.for_each_in(
                    start,
                    end,
                    world.body_padding + radius + moving_padding,
                    |spot| {
                        let reach = spot.radius + slack;
                        if segment_distance_squared(spot.pos, start, end) > reach * reach {
                            return;
                        }
                        if let Some(hit) =
                            world.projectile_contact(i, spot.body, start, end, radius, owner, team)
                        {
                            hits.push(hit);
                        }
                    },
                );
                for boss in 0..world.bosses.len() {
                    if let Some(hit) = world.projectile_contact(
                        i,
                        Body::Boss(boss),
                        start,
                        end,
                        radius,
                        owner,
                        team,
                    ) {
                        hits.push(hit);
                    }
                }
            }
            hits.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
            for &(time, body, id) in &hits {
                if self.projectiles[i].penetration <= 0. {
                    break;
                }
                // Earlier impacts can destroy a candidate from this sweep.
                if match body {
                    Body::Tank(j) => self.tanks[j].health <= 0.0,
                    Body::Target(j) => self.targets[j].health <= 0.0,
                    Body::Boss(j) => self.bosses[j].health <= 0.0,
                    Body::Deployable(j) => {
                        self.projectiles[j].lifetime <= 0.0
                            || self.projectiles[j].penetration <= 0.0
                    }
                } {
                    continue;
                }
                let impact = start.lerp(end, time);
                let parrying = match body {
                    Body::Tank(defender) => Some(defender),
                    // The first captured body must not destroy the rest of a
                    // swarm before it reaches the still-active parry. This
                    // extension only applies beside the defending tank.
                    Body::Deployable(j)
                        if kind.is_drone() && self.projectiles[j].is_return_drone() =>
                    {
                        let guard = &self.projectiles[j];
                        self.tanks.iter().position(|tank| {
                            tank.id == guard.owner
                                && tank.alive
                                && tank.shield > 0.
                                && tank.pos.distance(impact)
                                    <= tank.radius + guard.radius + radius + 8.
                        })
                    }
                    _ => None,
                };
                if let Some(defender) = parrying
                    && self.parry_projectile(i, defender, impact)
                {
                    break;
                }
                if self.projectiles[i].hit.len() < 24 {
                    self.projectiles[i].hit.push(id);
                }
                let knock = velocity.normalized() * (damage.min(LETHAL_CAP) * 0.9);
                let age = self.projectiles[i].age;
                // A lethal round destroys tanks outright, but not a boss or
                // the staff's own.
                let lethal = damage >= LETHAL_DAMAGE;
                let damage = match body {
                    Body::Boss(_) if lethal => LETHAL_CAP,
                    Body::Tank(j) if lethal && self.tanks[j].creator_boss => LETHAL_CAP,
                    _ => damage,
                };
                let applied = damage
                    * (if matches!(kind, ProjectileKind::Bullet | ProjectileKind::Scatter)
                        && age > 1.
                    {
                        (1. - (age - 1.) * 0.08).max(0.6)
                    } else {
                        1.
                    });
                let penetration_cost = if let Body::Deployable(j) = body {
                    (self.projectiles[j].damage / 20.0).max(0.1)
                } else {
                    1.0
                };
                match body {
                    Body::Tank(j) => self.damage_tank(j, applied, owner, knock),
                    Body::Target(j) => {
                        self.targets[j].health -= applied;
                        self.targets[j].vel += knock * 0.08;
                        let credited = applied.min(LETHAL_CAP);
                        self.record_damage(id, owner, credited);
                        self.event(
                            EventKind::Impact,
                            self.targets[j].pos,
                            id,
                            credited as u32,
                            0,
                        );
                    }
                    Body::Boss(j) => {
                        let applied = applied * self.bosses[j].damage_taken();
                        self.bosses[j].health -= applied;
                        self.bosses[j].last_attacker = owner;
                        self.record_damage(id, owner, applied);
                        self.event(
                            EventKind::Impact,
                            impact,
                            id,
                            applied as u32,
                            self.bosses[j].team,
                        );
                    }
                    Body::Deployable(j) => {
                        // Each unordered projectile pair exchanges damage once.
                        // Without reciprocal history it was processed again
                        // when the second surviving projectile took its turn.
                        if self.projectiles[j].hit.len() < 24 {
                            let current_id = self.projectiles[i].id;
                            self.projectiles[j].hit.push(current_id);
                        }
                        self.projectiles[j].penetration -= applied / 20.;
                        if self.projectiles[j].penetration <= 0. {
                            self.projectiles[j].lifetime = 0.;
                        }
                    }
                }
                self.projectiles[i].penetration -= penetration_cost;
                if self.projectiles[i].penetration <= 0.0 {
                    self.projectiles[i].pos = impact;
                }
                if matches!(
                    kind,
                    ProjectileKind::Explosive | ProjectileKind::Mine | ProjectileKind::Fragment
                ) {
                    self.projectiles[i].pos = impact;
                    self.explode(impact, radius * 8. + 45., damage * 0.7, owner, team);
                    self.projectiles[i].lifetime = 0.;
                    if kind == ProjectileKind::Fragment {
                        for n in 0..6 {
                            let dir = V2::from_angle(
                                n as f32 * std::f32::consts::TAU / 6. + velocity.angle(),
                            );
                            let frag = self.simple_projectile(
                                owner,
                                team,
                                impact,
                                dir * 400.,
                                ProjectileKind::Scatter,
                                damage * 0.3,
                                4.,
                                0.7,
                                1.,
                            );
                            spawned.push(frag);
                        }
                    }
                    break;
                }
                if kind.is_drone() {
                    self.projectiles[i].hit.clear();
                    self.projectiles[i].pos = impact - velocity.normalized() * 12.;
                    self.projectiles[i].vel *= -0.4;
                    break;
                }
            }
            if self.projectiles[i].lifetime <= 0.
                && matches!(kind, ProjectileKind::Explosive | ProjectileKind::Fragment)
                && self.projectiles[i].hit.is_empty()
            {
                self.explode(end, radius * 8. + 45., damage * 0.6, owner, team);
            }
            if kind == ProjectileKind::Minion
                && let Some(shot) = self.fire_minion(i, spawned.len())
            {
                spawned.push(shot);
            }
        }
        let room = self
            .config
            .max_projectiles
            .saturating_sub(self.projectiles.len());
        self.projectiles.extend(spawned.into_iter().take(room));
        self.collision_hits = hits;
        if !self.map.bodies.is_empty() {
            for (wall, velocity, damage) in strikes {
                self.shot_hit_wall(wall, velocity, damage);
            }
        }
    }
    /// Earliest contact between projectile `i`'s sweep and one candidate body.
    #[allow(clippy::too_many_arguments)]
    fn projectile_contact(
        &self,
        i: usize,
        body: Body,
        start: V2,
        end: V2,
        radius: f32,
        owner: EntityId,
        team: u8,
    ) -> Option<(f32, Body, EntityId)> {
        let (position, r, id, valid) = match body {
            Body::Tank(j) => {
                let t = &self.tanks[j];
                (
                    t.pos,
                    t.radius,
                    t.id,
                    t.tangible()
                        && t.health > 0.
                        && t.id != owner
                        && t.protection <= 0.
                        && self.hostile(team, t.team),
                )
            }
            Body::Target(j) => {
                let t = &self.targets[j];
                // Guardians defend their base; they never farm shapes.
                (
                    t.pos,
                    t.radius,
                    t.id,
                    t.health > 0. && crate::team_bases::base_guard_team(owner).is_none(),
                )
            }
            Body::Boss(j) => {
                let b = &self.bosses[j];
                if b.worm.is_some() {
                    // Every ring above ground can be hit; the first one the
                    // round reaches takes it.
                    if b.health <= 0.
                        || b.id == owner
                        || !self.hostile(team, b.team)
                        || self.projectiles[i].hit.contains(&b.id)
                    {
                        return None;
                    }
                    let (middle, reach) = b.reach()?;
                    if segment_distance_squared(middle, start, end) > (reach + radius).powi(2) {
                        return None;
                    }
                    return b
                        .parts()
                        .filter_map(|(center, size)| {
                            sweep_circle(start, end, center, size + radius)
                        })
                        .min_by(f32::total_cmp)
                        .map(|t| (t, body, b.id));
                }
                (
                    b.pos,
                    b.radius,
                    b.id,
                    b.health > 0. && b.id != owner && self.hostile(team, b.team),
                )
            }
            Body::Deployable(j) => {
                let d = &self.projectiles[j];
                (
                    d.pos,
                    d.radius,
                    d.id,
                    j != i && d.lifetime > 0. && d.owner != owner && self.hostile(team, d.team),
                )
            }
        };
        if !valid || self.projectiles[i].hit.contains(&id) {
            return None;
        }
        if sweep_circle(start, end, position, r + radius).is_none()
            && !matches!(body, Body::Deployable(_))
        {
            return None;
        }
        let collision = if let Body::Target(j) = body {
            let target = &self.targets[j];
            let sides = target_sides(target.kind);
            let mut vertices = [V2::ZERO; 8];
            let vertices = &mut vertices[..usize::from(sides)];
            polygon_vertices_into(position, r, target.angle, vertices);
            sweep_polygon(start, end, radius, vertices)
        } else if let Body::Deployable(j) = body {
            let other = &self.projectiles[j];
            let (other_start, other_end) = if j < i {
                (other.previous, other.pos)
            } else {
                (other.pos, other.pos + other.vel * DT)
            };
            sweep_circle(start - other_start, end - other_end, V2::ZERO, r + radius)
        } else {
            sweep_circle(start, end, position, r + radius)
        };
        collision.map(|t| (t, body, id))
    }
    pub(crate) fn steer_projectile(&mut self, i: usize) {
        if self.projectiles[i].kind == ProjectileKind::Homing {
            self.steer_homing(i);
            return;
        }
        let shot = &self.projectiles[i];
        let (kind, pos, owner, team, speed, id) = (
            shot.kind,
            shot.pos,
            shot.owner,
            shot.team,
            shot.cruise_speed,
            shot.id,
        );
        if kind.is_drone() {
            let mut sighting = shot.last_seen;
            if let Some(guard_team) = crate::team_bases::base_guard_team(owner) {
                let Some(goal) = self.base_guard_goal(guard_team, shot, &mut sighting) else {
                    // The mode or arena no longer has this base.
                    self.projectiles[i].lifetime = 0.;
                    return;
                };
                let offset = goal - pos;
                let desired_speed = speed * (offset.length() / 60.).clamp(0.0, 1.0);
                let target = offset.normalized() * desired_speed;
                self.projectiles[i].vel = self.projectiles[i].vel.lerp(target, (DT * 7.).min(1.));
                self.projectiles[i].last_seen = sighting;
                return;
            }
            let desired = if let Some(t) = self.tanks.iter().find(|t| t.id == owner && t.alive) {
                let returning = shot.is_return_drone();
                let commanded = if returning {
                    t.input.steer_return
                } else {
                    t.input.fire
                };
                if t.input.alt_fire {
                    sighting = None;
                    Some(t.pos + V2::from_angle(drone_phase(id)) * 90.)
                } else if commanded {
                    sighting = None;
                    let cursor = t.pos + V2::from_angle(t.aim) * t.input.aim_distance.min(1600.);
                    if kind == ProjectileKind::Minion {
                        // Stable slots leave each minion room to aim and fire.
                        let orbit = drone_phase(id);
                        Some(cursor + V2::from_angle(orbit) * 90.0)
                    } else {
                        Some(cursor)
                    }
                } else {
                    let observed = if returning {
                        self.homing_position(shot.homing_target, team, owner)
                            .filter(|&at| self.can_see(pos, at, 2.))
                            .map(|at| (shot.homing_target, at))
                    } else {
                        None
                    };
                    let range = if returning {
                        900.
                    } else if kind == ProjectileKind::Minion {
                        500.
                    } else {
                        700.
                    };
                    let observed = observed.or_else(|| {
                        self.minion_target_with_id(pos, team, owner, range, shot.homing_target)
                    });
                    let orbit = drone_phase(id) + self.tick as f32 * DT * 0.35;
                    if let Some((target, at)) = observed {
                        sighting = Some((target, at));
                        Some(if kind == ProjectileKind::Minion {
                            at + V2::from_angle(orbit) * 90.
                        } else {
                            at
                        })
                    } else {
                        self.search_drone(pos, shot.radius, team, &mut sighting)
                            .or_else(|| {
                                if returning {
                                    None
                                } else if kind == ProjectileKind::Minion {
                                    Some(t.pos + V2::from_angle(orbit) * 110.)
                                } else {
                                    Some(
                                        t.pos
                                            + V2::from_angle(
                                                self.tick as f32 * 0.02 + drone_phase(id),
                                            ) * 120.,
                                    )
                                }
                            })
                    }
                }
            } else if let Some(b) = self.bosses.iter().find(|b| b.id == owner && b.health > 0.) {
                Some(self.boss_drone_goal(b, id, pos, team, shot.radius, &mut sighting))
            } else {
                self.projectiles[i].lifetime = 0.;
                None
            };
            self.projectiles[i].last_seen = sighting;
            if let Some(goal) = desired {
                let offset = goal - pos;
                // Arrive at a nearby cursor or guard slot without orbiting
                // forever at full speed. Distant commands keep full speed.
                let desired_speed = speed.max(170.) * (offset.length() / 90.).clamp(0.0, 1.0);
                let target = offset.normalized() * desired_speed;
                self.projectiles[i].vel = self.projectiles[i].vel.lerp(target, (DT * 5.).min(1.));
            }
        }
    }
    pub(crate) fn nearest_position(
        &self,
        pos: V2,
        team: u8,
        owner: EntityId,
        range: f32,
    ) -> Option<V2> {
        let mut best = range * range;
        let mut target = None;
        for t in &self.tanks {
            let d = (pos - t.pos).length_squared();
            if t.tangible()
                && t.id != owner
                && t.protection <= 0.
                && !self.config.base_protected(t.team, t.pos, t.radius)
                && self.hostile(team, t.team)
                && d < best
                && self.can_see(pos, t.pos, 2.)
            {
                best = d;
                target = Some(t.pos);
            }
        }
        for b in &self.bosses {
            let Some((center, _)) = b.nearest_part(pos) else {
                continue;
            };
            let d = (pos - center).length_squared();
            if b.id != owner
                && b.health > 0.
                && self.hostile(team, b.team)
                && d < best
                && self.can_see(pos, center, 2.)
            {
                best = d;
                target = Some(center);
            }
        }
        if target.is_none() {
            for t in &self.targets {
                let d = (pos - t.pos).length_squared();
                if t.health > 0. && d < best && self.can_see(pos, t.pos, 2.) {
                    best = d;
                    target = Some(t.pos);
                }
            }
        }
        target
    }
    pub(crate) fn nearest_aim(
        &self,
        pos: V2,
        team: u8,
        owner: EntityId,
        range: f32,
    ) -> Option<f32> {
        self.nearest_position(pos, team, owner, range)
            .map(|p| (p - pos).angle())
    }
    pub(crate) fn explode(&mut self, pos: V2, radius: f32, damage: f32, owner: EntityId, team: u8) {
        self.grid
            .query_bodies(pos, pos, radius + 160., &mut self.scratch);
        let mut bodies = std::mem::take(&mut self.scratch);
        bodies.extend((0..self.bosses.len()).map(Body::Boss));
        for &body in &bodies {
            match body {
                Body::Tank(i) => {
                    let t = &self.tanks[i];
                    let distance = t.pos.distance(pos);
                    if t.id != owner && self.hostile(team, t.team) && distance < radius + t.radius {
                        let normal = (t.pos - pos).normalized();
                        self.damage_tank(
                            i,
                            damage * (1. - distance / (radius + t.radius)).max(0.15),
                            owner,
                            normal * damage * 2.,
                        );
                    }
                }
                Body::Target(i) => {
                    let t = &mut self.targets[i];
                    if t.pos.distance(pos) < radius + t.radius && t.health > 0. {
                        t.health -= damage;
                        let id = t.id;
                        self.record_damage(id, owner, damage);
                    }
                }
                Body::Boss(i) => {
                    let b = &mut self.bosses[i];
                    let near = b
                        .nearest_part(pos)
                        .is_some_and(|(center, size)| center.distance(pos) < radius + size);
                    if b.id != owner && near && b.health > 0. && (team == 0 || team != b.team) {
                        b.health -= damage;
                        b.last_attacker = owner;
                        let id = b.id;
                        self.record_damage(id, owner, damage);
                    }
                }
                _ => {}
            }
        }
        bodies.clear();
        self.scratch = bodies;
        self.event(EventKind::Destroy, pos, owner, radius as u32, team);
    }
}
/// Resolve shape/wall overlap in map order. Walls beyond the query margin can
/// only matter after a push travels that far, which falls back to a full scan.
fn push_target_out_of_walls(target: &mut Target, walls: &[Rect], index: &mut WallIndex) {
    const MARGIN: f32 = 48.0;
    let (origin, velocity) = (target.pos, target.vel);
    let mut farthest = 0.0_f32;
    for &wall in index.query(origin, origin, target.radius + MARGIN) {
        if let Some((normal, depth)) = circle_rect(target.pos, target.radius, walls[wall]) {
            target.pos += normal * (depth + 0.01);
            target.vel -= normal * target.vel.dot(normal).min(0.0);
            farthest = farthest.max(target.pos.distance(origin));
        }
    }
    if farthest <= MARGIN {
        return;
    }
    target.pos = origin;
    target.vel = velocity;
    for &wall in walls {
        if let Some((normal, depth)) = circle_rect(target.pos, target.radius, wall) {
            target.pos += normal * (depth + 0.01);
            target.vel -= normal * target.vel.dot(normal).min(0.0);
        }
    }
}
pub(crate) fn drone_phase(id: EntityId) -> f32 {
    // Stable across projectile removals and vector compaction.
    (id % 4096) as f32 * 2.399_963_1
}
fn clone_filtered<T: Clone>(
    destination: &mut Vec<T>,
    source: &[T],
    mut keep: impl FnMut(&T) -> bool,
) {
    let mut count = 0;
    for item in source.iter().filter(|item| keep(item)) {
        if let Some(existing) = destination.get_mut(count) {
            existing.clone_from(item);
        } else {
            destination.push(item.clone());
        }
        count += 1;
    }
    destination.truncate(count);
}
/// Characters that draw nothing or rearrange the text around them. A name made
/// of these is a blank on the leaderboard, or a perfect copy of someone else's.
pub fn invisible_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}'
                | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{2800}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}' | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}
pub fn sanitize_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .filter(|&c| !invisible_char(c) && c != '<' && c != '>')
        .take(24)
        .collect();
    let clean = clean.trim();
    if clean.is_empty() {
        "Pilot".into()
    } else {
        clean.into()
    }
}
pub fn target_sides(kind: TargetKind) -> u8 {
    match kind {
        TargetKind::Square | TargetKind::Reinforced => 4,
        TargetKind::Triangle | TargetKind::Mobile => 3,
        TargetKind::Pentagon | TargetKind::Rare => 5,
        TargetKind::Fortress => 8,
        TargetKind::Custom(sides) => sides,
    }
}
pub(crate) fn boundary_hits(
    start: V2,
    end: V2,
    r: f32,
    config: &WorldConfig,
) -> [Option<(f32, V2)>; 2] {
    let d = end - start;
    let mut hits = [None; 2];
    let bounds = config.bounds();
    for (index, (a, b, delta, low, high, axis)) in [
        (
            start.x,
            end.x,
            d.x,
            bounds.x + r,
            bounds.x + bounds.w - r,
            true,
        ),
        (
            start.y,
            end.y,
            d.y,
            bounds.y + r,
            bounds.y + bounds.h - r,
            false,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        if b < low && delta < 0. {
            hits[index] = Some((
                ((low - a) / delta).clamp(0., 1.),
                if axis {
                    V2::new(1., 0.)
                } else {
                    V2::new(0., 1.)
                },
            ));
        }
        if b > high && delta > 0. {
            hits[index] = Some((
                ((high - a) / delta).clamp(0., 1.),
                if axis {
                    V2::new(-1., 0.)
                } else {
                    V2::new(0., -1.)
                },
            ));
        }
    }
    hits
}

#[cfg(test)]
mod name_hardening_tests {
    use super::*;

    #[test]
    fn offline_names_strip_unicode_direction_overrides() {
        assert_eq!(sanitize_name("\u{2066}Pilot\u{2069}"), "Pilot");
        assert_eq!(sanitize_name("bob\u{202e}txt"), "bobtxt");
        assert_eq!(sanitize_name("世界 艾"), "世界 艾");
        // Nothing that draws as a blank can stand in for a name.
        assert_eq!(sanitize_name("\u{200b}\u{3164}\u{2800}\u{feff}"), "Pilot");
        assert_eq!(sanitize_name("Mi\u{200d}ra\u{e0041}"), "Mira");
    }
}

#[cfg(test)]
mod drone_upgrade_regressions {
    use super::*;
    #[test]
    fn upgrades_apply_to_deployed_drones_without_restoring_damage_or_respawning() {
        let mut world = World::new(
            WorldConfig {
                mode: Mode::Sandbox,
                target_count: 0,
                ..Default::default()
            },
            Content::builtin(),
        );
        let owner = world.add_player("Pilot", false);
        world.tanks[0].points = 20;
        for kind in [
            ProjectileKind::Drone,
            ProjectileKind::Minion,
            ProjectileKind::Bullet,
        ] {
            let mut projectile = world.simple_projectile(
                owner,
                0,
                V2::new(1000., 1000.),
                V2::new(200., 0.),
                kind,
                12.,
                10.,
                5.,
                4.,
            );
            projectile.penetration = 2.; // Half of the drone's durability remains.
            if kind == ProjectileKind::Minion {
                projectile.gun = Some(MinionGun {
                    aim: 0.,
                    cooldown: 0.6,
                    shots: 0,
                });
            }
            world.projectiles.push(projectile);
        }
        let before = world.projectiles.clone();
        for stat in [3, 4, 5, 6] {
            assert!(world.upgrade_stat(owner, stat));
        }
        let ratio = stat_scale(1) / stat_scale(0);
        for (projectile, before) in world.projectiles.iter().zip(&before).take(2) {
            assert_eq!(projectile.id, before.id);
            assert_eq!(projectile.pos, before.pos);
            assert_eq!(projectile.lifetime, before.lifetime);
            assert!((projectile.damage - 12. * ratio).abs() < 0.0001);
            assert!((projectile.cruise_speed - 200. * ratio).abs() < 0.0001);
            assert!((projectile.penetration - 2. * ratio).abs() < 0.0001);
        }
        assert!((world.projectiles[1].gun.unwrap().cooldown - 0.6 / ratio).abs() < 0.0001);
        assert_eq!(world.projectiles[2].damage, before[2].damage);
        assert_eq!(world.projectiles[2].vel, before[2].vel);
    }
}

#[cfg(test)]
mod important_event_regressions {
    use super::*;

    #[test]
    fn spammy_shot_events_cannot_erase_the_kill_record() {
        let mut world = World::new(WorldConfig::default(), tankyard_content::Content::builtin());
        for i in 0..512 {
            world.event(EventKind::Shot, V2::ZERO, 1, i, 0);
        }
        assert_eq!(world.events.len(), 512);
        world.event_detail(
            EventKind::Kill,
            V2::ZERO,
            1,
            50,
            0,
            Some(Elimination {
                victim: 2,
                name: "Target".into(),
                game_creator: false,
                server_badge: Default::default(),
            }),
        );
        assert_eq!(world.events.len(), 512);
        assert_eq!(
            world
                .events
                .iter()
                .filter(|e| matches!(e.kind, EventKind::Kill))
                .count(),
            1
        );
    }
}
