use tankyard_ai::{BotController, Difficulty};
use tankyard_core::{World, WorldConfig};

pub struct LocalSession {
    pub world: World,
    pub bots: BotController,
    pub bundle: tankyard_mods::GameBundle,
    pub mods: tankyard_core::modding::ModRuntime,
}

impl LocalSession {
    pub fn new(config: WorldConfig, bot_count: usize) -> Self {
        Self::with_mods(config, bot_count, tankyard_mods::LoadedMods::default())
            .expect("built-in session rules must be valid")
    }
    pub fn with_mods(
        mut config: WorldConfig,
        bot_count: usize,
        mut loaded: tankyard_mods::LoadedMods,
    ) -> Result<Self, String> {
        if !loaded.rules_override {
            loaded.bundle.rules = config.rules;
        }
        let mut ids = std::collections::HashSet::new();
        for behavior in &loaded.behaviors {
            if !ids.insert(&behavior.info.id) {
                return Err("duplicate behavior module".into());
            }
            if !loaded.bundle.mods.iter().any(|m| m.id == behavior.info.id) {
                loaded.bundle.mods.push(behavior.info.clone());
            }
            tankyard_mods::validate_hooks(&behavior.hooks, &loaded.bundle.content)?;
        }
        loaded.bundle.validate()?;
        if let Some(round) = loaded.scripted_round {
            config.mode = match round.teams {
                0 => tankyard_core::Mode::Ffa,
                2 => tankyard_core::Mode::TwoTeams,
                4 => tankyard_core::Mode::FourTeams,
                _ => return Err("scripted rounds use 0, 2, or 4 teams".into()),
            };
            config.scripted_round = true;
            config.scripted_respawns = round.manual_respawns;
        }
        let mut world = World::with_bundle(config, &loaded.bundle)?;
        for i in 0..bot_count.min(128) {
            world.add_player(&format!("Vector {:02}", i + 1), true);
        }
        // Script packs get a fresh sandboxed state every round.
        let mut mods = tankyard_core::modding::ModRuntime::new(&loaded);
        tankyard_lua::install(&mut mods, &loaded, world.config.seed)?;
        Ok(Self {
            world,
            bots: BotController::new(Difficulty::Normal),
            mods,
            bundle: loaded.bundle,
        })
    }
    pub fn install_plugin(
        &mut self,
        plugin: Box<dyn tankyard_core::modding::ServerPlugin>,
    ) -> Result<(), String> {
        let id = plugin.id().to_owned();
        let version = plugin.version().to_owned();
        if version.is_empty() || version.len() > 32 || version.chars().any(char::is_control) {
            return Err("invalid native plugin version".into());
        }
        let mut bundle = self.bundle.clone();
        bundle.mods.push(tankyard_mods::ModInfo {
            id,
            name: "Server extension".into(),
            version,
            behavior_digest: 0,
        });
        bundle.validate()?;
        self.mods.install(plugin)?;
        self.world.config.modded = true;
        self.bundle = bundle;
        Ok(())
    }
    pub fn step(&mut self) {
        if !self.world.bots_frozen {
            self.bots.update(&mut self.world);
        }
        let reported = self.mods.errors.len();
        self.world.step_with(|world| self.mods.before_step(world));
        self.mods.after_step(&mut self.world);
        for error in &self.mods.errors[reported..] {
            log::warn!("Mod {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overdrive_rally_owns_the_round_and_runs_the_authored_ui() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../mods/overdrive_rally");
        let pack = tankyard_mods::PackFiles::read(&path).unwrap();
        assert_eq!(
            tankyard_mods::scan::scan_pack(&pack).verdict(),
            tankyard_mods::scan::Verdict::Clean
        );
        let checked = tankyard_mods::PackSource::Reviewed {
            path,
            digest: pack.content_digest(),
        };
        let loaded = tankyard_lua::load_sources(&[checked]).unwrap();
        let mut game = LocalSession::with_mods(
            WorldConfig {
                mode: tankyard_core::Mode::BossRush,
                time_limit: 10.,
                target_count: 0,
                spawn_protection: 0.,
                dynamic_arena: false,
                ..WorldConfig::default()
            },
            0,
            loaded,
        )
        .unwrap();
        let pilot = game.world.add_player("Cyan", false);
        let friend = game.world.add_player("Violet", false);
        assert_eq!(game.world.config.mode, tankyard_core::Mode::TwoTeams);
        assert!(game.world.config.scripted_round && game.world.config.scripted_respawns);
        assert!(
            game.world.bosses.is_empty(),
            "the default Boss Rush must not start"
        );
        game.step();
        let first = game.world.hud_for(pilot);
        assert!(first.iter().any(|w| w.text.contains("KO: 1 | Sentinel")));
        let board = first.iter().find(|w| w.board.is_some()).unwrap();
        let foreign_toast = game
            .world
            .hud_for(friend)
            .into_iter()
            .find(|w| w.board.is_none())
            .unwrap();
        assert_ne!(
            foreign_toast.menu,
            first.iter().find(|w| w.board.is_none()).unwrap().menu
        );
        assert!(game.world.choose(pilot, board.menu, 3));
        game.world.tanks[0].health = -1.;
        for _ in 0..122 {
            game.step();
        }
        assert!(
            game.world.tanks[0].alive,
            "the scripted timer respawned the player, errors: {:?}",
            game.mods.errors,
        );
        assert!(
            game.world
                .hud_for(pilot)
                .iter()
                .any(|w| w.title == "Rally Rules")
        );
        for _ in 0..3500 {
            game.step();
        }
        assert_eq!(game.world.config.rules.movement_multiplier, 1.35);
        assert!(
            game.world
                .bosses
                .iter()
                .any(|boss| boss.kind == tankyard_core::BossKind::Sentinel)
        );
        for _ in 0..3600 {
            game.step();
        }
        assert!(game.world.match_state.finished);
        assert!(
            game.world
                .hud_for(pilot)
                .iter()
                .any(|w| w.title == "Round complete")
        );
        assert!(game.mods.errors.is_empty(), "{:?}", game.mods.errors);
        let restored = tankyard_protocol::decode_snapshot(
            &tankyard_protocol::encode_snapshot(&game.world.snapshot()).unwrap(),
        )
        .unwrap();
        assert!(restored.match_state.finished);
        assert_eq!(
            restored.config.mode_name.as_deref(),
            Some("Overdrive Rally")
        );
    }
    #[test]
    fn packs_without_rule_profiles_keep_the_configured_physics() {
        let mut config = WorldConfig::default();
        config.rules.movement_multiplier = 1.3;
        let mut loaded = tankyard_mods::LoadedMods::default();
        loaded.bundle.mods.push(tankyard_mods::ModInfo {
            id: "skin".into(),
            name: "Skin".into(),
            version: "1".into(),
            behavior_digest: 0,
        });
        let session = LocalSession::with_mods(config.clone(), 0, loaded.clone()).unwrap();
        assert_eq!(session.world.config.rules.movement_multiplier, 1.3);
        loaded.bundle.rules.movement_multiplier = 1.7;
        loaded.rules_override = true;
        let session = LocalSession::with_mods(config, 0, loaded).unwrap();
        assert_eq!(session.world.config.rules.movement_multiplier, 1.7);
    }
    #[test]
    fn round_start_effects_keep_victory_events_and_bot_controls_reach_physics() {
        let mut loaded = tankyard_mods::LoadedMods::default();
        let json = r#"{"id":"start","event":"round_start","actions":[{"type":"finish_round","team":null,"reason":"Finished"}]}"#;
        loaded.behaviors.push(tankyard_mods::LoadedMod {
            info: tankyard_mods::ModInfo {
                id: "ending".into(),
                name: "Ending".into(),
                version: "1".into(),
                behavior_digest: 0,
            },
            hooks: vec![serde_json::from_str(json).unwrap()],
            scripts: Default::default(),
        });
        let mut session = LocalSession::with_mods(
            WorldConfig {
                target_count: 0,
                ..Default::default()
            },
            1,
            loaded,
        )
        .unwrap();
        session.step();
        assert!(session.world.match_state.finished);
        assert!(
            session
                .world
                .events
                .iter()
                .any(|e| matches!(e.kind, tankyard_core::EventKind::Victory))
        );
        let mut loaded = tankyard_mods::LoadedMods::default();
        let json = r#"{"id":"drive","event":"tick","target":"alive_players","actions":[{"type":"control","movement":[1,0],"aim":0,"fire":false,"ability":false}]}"#;
        loaded.behaviors.push(tankyard_mods::LoadedMod {
            info: tankyard_mods::ModInfo {
                id: "drive".into(),
                name: "Drive".into(),
                version: "1".into(),
                behavior_digest: 0,
            },
            hooks: vec![serde_json::from_str(json).unwrap()],
            scripts: Default::default(),
        });
        let mut session = LocalSession::with_mods(
            WorldConfig {
                target_count: 0,
                ..Default::default()
            },
            1,
            loaded,
        )
        .unwrap();
        session.step();
        assert!(session.world.tanks[0].vel.x > 0.0);
        assert_eq!(session.world.tanks[0].vel.y, 0.0);
        assert!(!session.world.tanks[0].input.fire);
    }
}

#[cfg(test)]
mod shipped_mods {
    use super::*;

    #[test]
    fn effects_tutorial_map_animates_stops_chimes_and_launches() {
        use tankyard_core::{EventKind, Mode, V2, map_point, sound_of};

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../mods/effects_lab");
        let loaded = tankyard_lua::load(&[path]).unwrap();
        let mut session = LocalSession::with_mods(
            WorldConfig {
                map: "effects_lab".into(),
                mode: Mode::Sandbox,
                target_count: 0,
                spawn_protection: 0.,
                dynamic_arena: false,
                ..Default::default()
            },
            0,
            loaded,
        )
        .unwrap();
        let player = session.world.add_player("Visitor", false);
        for _ in 0..80 {
            session.step();
        }
        assert!(session.world.group_poses().wobble(1)[1].abs() > 1.);
        assert!(session.world.group_poses().sway(1).abs() > 1.);

        let visit = |session: &mut LocalSession, point| {
            let pos = map_point(&session.world.config, point);
            let tank = session
                .world
                .tanks
                .iter_mut()
                .find(|t| t.id == player)
                .unwrap();
            tank.pos = pos;
            tank.vel = V2::ZERO;
        };
        visit(&mut session, [0.14, 0.68]);
        session.step();
        let held = (
            session.world.group_poses().wobble(1),
            session.world.group_poses().sway(1),
        );
        for _ in 0..60 {
            session.step();
        }
        assert_eq!(session.world.group_poses().wobble(1), held.0);
        assert_eq!(session.world.group_poses().sway(1), held.1);

        visit(&mut session, [0.54, 0.66]);
        let mut chimes = 0;
        let mut flashed = false;
        let mut shook = false;
        let mut grew = false;
        for _ in 0..210 {
            session.step();
            grew |= session.world.group_poses().scale(2) >= 1.39;
            flashed |= session.world.group_poses().tint(3).1 > 0.1;
            for event in &session.world.events {
                if matches!(event.kind, EventKind::MapSound) {
                    let (sound, volume) = sound_of(event.value).unwrap();
                    assert_eq!(sound, tankyard_content::MapSound::Chime);
                    assert!((volume - 0.8).abs() < 0.01);
                    chimes += 1;
                }
                shook |= matches!(event.kind, EventKind::MapShake) && event.subject == player;
            }
        }
        assert!(grew && flashed && shook);
        assert_eq!(chimes, 2, "the outward and return arrivals each chime once");
        assert!((session.world.group_poses().scale(2) - 1.).abs() < 0.001);
        assert_eq!(session.world.group_poses().wobble(1), held.0);

        visit(&mut session, [0.82, 0.70]);
        session.step();
        let tank = session.world.tanks.iter().find(|t| t.id == player).unwrap();
        assert!(tank.vel.x > 100. && tank.vel.y < -100., "{:?}", tank.vel);
        assert!(session.mods.errors.is_empty());
    }

    /// Every pack in the repository loads together and runs a full bot match
    /// without a script error.
    #[test]
    fn bundled_packs_load_together_and_run_cleanly() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../mods");
        let mut paths: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.join("mod.json").is_file())
            .collect();
        paths.sort();
        assert!(paths.len() >= 5, "{paths:?}");
        for path in &paths {
            let pack = tankyard_mods::PackFiles::read(path).unwrap();
            let report = tankyard_mods::scan::scan_pack(&pack);
            assert_eq!(
                report.verdict(),
                tankyard_mods::scan::Verdict::Clean,
                "{}: {:?}",
                path.display(),
                report.findings
            );
        }
        let loaded = tankyard_lua::load(&paths).unwrap();
        assert!(loaded.bundle.content.class("sprinkler").is_some());
        // The last pack that names a mode wins; any of them may be last.
        assert!(loaded.bundle.mode_name.is_some());
        for mode in [tankyard_core::Mode::Ffa, tankyard_core::Mode::TwoTeams] {
            let mut session = LocalSession::with_mods(
                WorldConfig {
                    mode,
                    target_count: 60,
                    ..Default::default()
                },
                10,
                loaded.clone(),
            )
            .unwrap();
            for _ in 0..(60 * 50) {
                session.step();
            }
            assert!(session.mods.errors.is_empty(), "{:?}", session.mods.errors);
            assert!(
                session
                    .world
                    .targets
                    .iter()
                    .any(|t| t.kind == tankyard_core::TargetKind::Custom(6)),
                "gravity wells seeded hexagons"
            );
        }
    }
}
