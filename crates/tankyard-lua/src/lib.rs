//! Sandboxed Luau behavior packs.
//!
//! Each pack runs in its own Luau state, recreated every round. Scripts see
//! only computation libraries and the `tankyard` API: no files, processes,
//! network, native code, bytecode or debug access. World data is lent to a
//! script for the duration of one event, and every change it requests passes
//! through the same validated command buffer as JSON hooks and native
//! extensions. Step, memory and command budgets stop runaway scripts;
//! a failing pack is disabled without applying its partial batch.
mod compat;
pub mod editor;
mod sandbox;

use mlua::{Function, Lua, LuaSerdeExt, Table, Value, Variadic};
use sandbox::Sandbox;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};
use tankyard_content::{ClassDef, Content, MapDef};
use tankyard_core::{
    EntityId, Tank, World, base_guard_team,
    modding::{Commands, HookEvent, ModRuntime, ServerPlugin},
};
use tankyard_mods::{
    Effect, GameRules, LoadedMods, ModInfo, ScriptDefinitions, ScriptPack, Trigger,
};

pub use sandbox::MEMORY_LIMIT;
/// Steps (loop iterations and calls) one event handler may run. The limits
/// kept LuaJIT's instruction counts, which only ever allowed less work.
pub const CALL_INSTRUCTIONS: u64 = 500_000;
/// Steps all of a pack's handlers may run in one simulation tick.
pub const TICK_INSTRUCTIONS: u64 = 1_000_000;
/// Steps for loading a pack's scripts.
pub const LOAD_INSTRUCTIONS: u64 = 20_000_000;
const MAX_QUERY_RESULTS: usize = 256;
const STAT_NAMES: [&str; tankyard_core::STAT_COUNT] = [
    "health",
    "regen",
    "body",
    "speed",
    "penetration",
    "damage",
    "reload",
    "movement",
    "recoil",
];
const PRELUDE: &str = include_str!("prelude.lua");

/// Load packs, running script packs' definition phase in the sandbox.
pub fn load(paths: &[PathBuf]) -> Result<LoadedMods, String> {
    tankyard_mods::load_with(paths, Some(&mut define))
}

pub fn load_sources(sources: &[tankyard_mods::PackSource]) -> Result<LoadedMods, String> {
    tankyard_mods::load_sources(sources, Some(&mut define))
}

/// Install a fresh script state for every script pack. Call once per round.
pub fn install(runtime: &mut ModRuntime, loaded: &LoadedMods, seed: u64) -> Result<(), String> {
    for behavior in loaded.behaviors.iter().filter(|b| !b.scripts.is_empty()) {
        let seed = seed ^ tankyard_mods::digest(behavior.info.id.as_bytes());
        runtime.install(Box::new(LuaPlugin::new(
            &behavior.info,
            &behavior.scripts,
            &loaded.bundle.content,
            seed,
        )?))?;
    }
    Ok(())
}

struct Script {
    sandbox: Sandbox,
    native: Table,
    host: Table,
    /// `host.tank`, which builds one tank's query table.
    tank: Function,
    interest: Arc<AtomicU32>,
}

impl Script {
    /// `defining` is true only while definitions are collected; the catalog
    /// copies stay readable in both phases so top-level code runs the same.
    fn new(
        info: &ModInfo,
        scripts: &ScriptPack,
        seed: u64,
        catalog: &Content,
        defining: bool,
    ) -> Result<Self, String> {
        let context = |e: mlua::Error| format!("{}: {}", info.id, clean_error(&e));
        let globals = sandbox::compile_globals(scripts.sources.values().map(String::as_str));
        let sandbox =
            Sandbox::new(seed, &globals, !defining).map_err(|e| format!("{}: {e}", info.id))?;
        sandbox
            .install_require(Arc::new(scripts.sources.clone()))
            .map_err(context)?;
        let lua = &sandbox.lua;
        install_catalog(lua, catalog).map_err(context)?;
        let native = lua.create_table().map_err(context)?;
        let interest = Arc::new(AtomicU32::new(0));
        let event_interest = interest.clone();
        native
            .raw_set(
                "listen",
                lua.create_function(move |_, (name, needed): (String, bool)| {
                    let trigger = Trigger::from_name(&name).ok_or_else(|| rt("unknown event"))?;
                    let bit = 1 << trigger_index(trigger);
                    if needed {
                        event_interest.fetch_or(bit, Ordering::Relaxed);
                    } else {
                        event_interest.fetch_and(!bit, Ordering::Relaxed);
                    }
                    Ok(())
                })
                .map_err(context)?,
            )
            .map_err(context)?;
        let triggers = lua.create_table().map_err(context)?;
        for trigger in Trigger::ALL {
            triggers.raw_set(trigger.name(), true).map_err(context)?;
        }
        sandbox.budget.begin(LOAD_INSTRUCTIONS);
        // The prelude is mostly thin wrappers; only the per-event dispatch
        // and the tank table constructor earn machine code.
        let prelude = sandbox
            .interpreted(|| {
                sandbox
                    .host_chunk("=tankyard", PRELUDE)
                    .set_environment(lua.globals())
                    .into_function()
            })
            .map_err(context)?;
        let host: Table = prelude
            .call((native.clone(), triggers, defining))
            .map_err(context)?;
        for entry in &scripts.entries {
            let source = scripts
                .sources
                .get(entry)
                .ok_or_else(|| format!("{}: missing script {entry}", info.id))?;
            sandbox.run(entry, source).map_err(context)?;
        }
        let tank: Function = host.get("tank").map_err(context)?;
        let dispatch: Function = host.get("dispatch").map_err(context)?;
        sandbox
            .compile_native(&[&tank, &dispatch])
            .map_err(context)?;
        Ok(Self {
            sandbox,
            native,
            host,
            tank,
            interest,
        })
    }
}

/// Copies of the current catalog, so packs can extend the existing tree.
fn install_catalog(lua: &Lua, content: &Content) -> mlua::Result<()> {
    let classes = Arc::new(content.classes.clone());
    let maps = Arc::new(tankyard_content::builtin_maps());
    let globals = lua.globals();
    globals.raw_set(
        "__tankyard_base_class",
        lua.create_function(move |lua, id: String| {
            match classes.iter().find(|class| class.id == id) {
                Some(class) => lua.to_value(class),
                None => Ok(Value::Nil),
            }
        })?,
    )?;
    globals.raw_set(
        "__tankyard_base_map",
        lua.create_function(
            move |lua, id: String| match maps.iter().find(|map| map.id == id) {
                Some(map) => lua.to_value(map),
                None => Ok(Value::Nil),
            },
        )?,
    )?;
    Ok(())
}

fn define(
    info: &ModInfo,
    scripts: &ScriptPack,
    content: &Content,
) -> Result<ScriptDefinitions, String> {
    let script = Script::new(info, scripts, 0, content, true)?;
    let lua = &script.sandbox.lua;
    let fail = |what: &str, e: mlua::Error| format!("{}: {what}: {}", info.id, clean_error(&e));
    let table: Table = script
        .host
        .get::<Function>("definitions")
        .and_then(|f| f.call(()))
        .map_err(|e| fail("definitions", e))?;
    let mut result = ScriptDefinitions::default();
    let classes: Table = table.get("classes").map_err(|e| fail("classes", e))?;
    for (index, value) in classes.sequence_values::<Value>().enumerate() {
        let value = value.map_err(|e| fail("classes", e))?;
        let class: ClassDef = lua
            .from_value(value)
            .map_err(|e| fail(&format!("define_class #{}", index + 1), e))?;
        result.classes.push(class);
    }
    let maps: Table = table.get("maps").map_err(|e| fail("maps", e))?;
    for (index, value) in maps.sequence_values::<Value>().enumerate() {
        let value = value.map_err(|e| fail("maps", e))?;
        let map: MapDef = lua
            .from_value(value)
            .map_err(|e| fail(&format!("define_map #{}", index + 1), e))?;
        result.maps.push(map);
    }
    let rules: Value = table.get("rules").map_err(|e| fail("rules", e))?;
    if !rules.is_nil() {
        let rules: GameRules = lua.from_value(rules).map_err(|e| fail("set_rules", e))?;
        rules.validate().map_err(|e| format!("{}: {e}", info.id))?;
        result.rules = Some(rules);
    }
    result.mode_name = table.get("mode_name").map_err(|e| fail("mode_name", e))?;
    let scripted_round: Value = table
        .get("scripted_round")
        .map_err(|e| fail("custom_round", e))?;
    if !scripted_round.is_nil() {
        result.scripted_round = Some(
            lua.from_value(scripted_round)
                .map_err(|e| fail("custom_round", e))?,
        );
    }
    let section = |name: &str| -> Result<Value, String> {
        let value: Table = table.get(name).map_err(|e| fail(name, e))?;
        // An empty table reads as a map, whichever shape the field expects.
        Ok(if value.is_empty() {
            Value::Nil
        } else {
            Value::Table(value)
        })
    };
    if let Value::Table(menu) = section("menu")? {
        result.presentation.menu = lua
            .from_value(Value::Table(menu))
            .map_err(|e| fail("menu", e))?;
    }
    if let Value::Table(theme) = section("theme")? {
        result.presentation.theme = lua
            .from_value(Value::Table(theme))
            .map_err(|e| fail("theme", e))?;
    }
    if let Value::Table(text) = section("text")? {
        result.presentation.text = lua
            .from_value(Value::Table(text))
            .map_err(|e| fail("text", e))?;
    }
    let textures: Table = table.get("textures").map_err(|e| fail("textures", e))?;
    for value in textures.sequence_values::<Table>() {
        let texture = value.map_err(|e| fail("textures", e))?;
        let id: String = texture.get("id").map_err(|e| fail("texture", e))?;
        let file: String = texture.get("file").map_err(|e| fail("texture", e))?;
        let bytes = scripts.images.get(&file).ok_or_else(|| {
            format!(
                "{}: texture file {file} is not an image or model in this pack",
                info.id
            )
        })?;
        let files = |name: &str| scripts.images.get(name).cloned();
        result.textures.push(
            tankyard_mods::decode_texture(&id, &file, bytes, &files)
                .map_err(|e| format!("{}: {file}: {e}", info.id))?,
        );
    }
    Ok(result)
}

/// A pack's runtime state for one round.
pub struct LuaPlugin {
    id: String,
    version: String,
    script: Script,
    dispatch: Function,
    tick: u64,
    tick_used: u64,
}

impl LuaPlugin {
    pub fn new(
        info: &ModInfo,
        scripts: &ScriptPack,
        catalog: &Content,
        seed: u64,
    ) -> Result<Self, String> {
        let script = Script::new(info, scripts, seed, catalog, false)?;
        let fail = |e: mlua::Error| format!("{}: {}", info.id, clean_error(&e));
        let dispatch: Function = script.host.get("dispatch").map_err(fail)?;
        Ok(Self {
            id: info.id.clone(),
            version: info.version.clone(),
            script,
            dispatch,
            tick: u64::MAX,
            tick_used: 0,
        })
    }
}

fn trigger_index(trigger: Trigger) -> usize {
    Trigger::ALL
        .iter()
        .position(|candidate| *candidate == trigger)
        .unwrap_or(0)
}

impl ServerPlugin for LuaPlugin {
    fn id(&self) -> &str {
        &self.id
    }
    fn version(&self) -> &str {
        &self.version
    }
    fn handles(&self, trigger: Trigger) -> bool {
        self.script.interest.load(Ordering::Relaxed) & (1 << trigger_index(trigger)) != 0
    }
    fn drain_log(&mut self) -> Vec<String> {
        self.script.sandbox.drain_log()
    }
    fn on_event(
        &mut self,
        world: &World,
        event: HookEvent,
        commands: &mut Commands,
    ) -> Result<(), String> {
        if world.tick != self.tick {
            self.tick = world.tick;
            self.tick_used = 0;
        }
        let remaining = TICK_INSTRUCTIONS.saturating_sub(self.tick_used);
        if remaining == 0 {
            return Err("script exceeded its per-tick instruction budget".into());
        }
        let budget = self.script.sandbox.budget.clone();
        budget.begin(remaining.min(CALL_INSTRUCTIONS));
        let lua = &self.script.sandbox.lua;
        let native = &self.script.native;
        let dispatch = &self.dispatch;
        let tank = &self.script.tank;
        let result = lua.scope(|scope| {
            let read = scope.create_function(
                move |lua, (op, a, b, c): (String, Value, Value, Value)| {
                    read(lua, world, tank, &op, &a, &b, &c)
                },
            )?;
            let emit =
                scope.create_function_mut(|lua, (op, args): (String, Variadic<Value>)| {
                    let (actor, effect) = emit(lua, world, &op, &args)?;
                    commands
                        .push(actor, effect)
                        .map_err(mlua::Error::RuntimeError)
                })?;
            native.raw_set("read", read)?;
            native.raw_set("emit", emit)?;
            let event_table = lua.create_table_with_capacity(0, 7)?;
            event_table.raw_set("type", event.trigger.name())?;
            event_table.raw_set("actor", lua_id(event.actor))?;
            event_table.raw_set("target", lua_id(event.target))?;
            event_table.raw_set("value", event.value)?;
            event_table.raw_set("x", event.position.x)?;
            event_table.raw_set("y", event.position.y)?;
            event_table.raw_set("tick", event.tick as f64)?;
            if event.trigger == Trigger::MapEvent
                && let Some(raised) = world.map_events.get(event.value as usize)
            {
                let tanks = lua.create_table_with_capacity(raised.tanks.len().min(256), 0)?;
                for (index, id) in raised.tanks.iter().take(256).enumerate() {
                    tanks.raw_set(index + 1, lua_id(*id))?;
                }
                event_table.raw_set("name", raised.name.as_str())?;
                event_table.raw_set("tanks", tanks)?;
                event_table.raw_set("value", raised.trigger + 1)?;
            }
            if event.trigger == Trigger::Choice
                && let Some(pick) = world.hud_picks.get(event.value as usize)
            {
                event_table.raw_set("name", pick.widget.as_str())?;
                event_table.raw_set("value", i64::from(pick.option) + 1)?;
            }
            if matches!(event.trigger, Trigger::BossSpawn | Trigger::BossDefeated)
                && let Some(kind) = tankyard_core::BossKind::EVERY
                    .into_iter()
                    .find(|kind| *kind as u32 == event.value as u32)
            {
                event_table.raw_set("name", kind.name())?;
            }
            let outcome = dispatch.call::<()>((event.trigger.name(), event_table));
            native.raw_set("read", Value::Nil)?;
            native.raw_set("emit", Value::Nil)?;
            outcome
        });
        self.tick_used = self.tick_used.saturating_add(budget.used());
        if let Some(reason) = budget.reason() {
            return Err(reason);
        }
        result.map_err(|e| clean_error(&e))
    }
}

/// Entity IDs are exact in Lua numbers; reserved owners read as zero.
fn lua_id(id: EntityId) -> f64 {
    if id >= (1 << 53) { 0. } else { id as f64 }
}

fn clean_error(error: &mlua::Error) -> String {
    let mut text = match error {
        mlua::Error::CallbackError { cause, .. } => return clean_error(cause),
        mlua::Error::WithContext { cause, .. } => return clean_error(cause),
        other => other.to_string(),
    };
    if let Some(at) = text.find("\nstack traceback:") {
        text.truncate(at);
    }
    let text: String = text
        .replace("runtime error: ", "")
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(400)
        .collect();
    text.replace('\n', " ")
}

fn rt(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

fn number(value: Option<&Value>, what: &str) -> mlua::Result<f64> {
    match value {
        Some(Value::Number(n)) if n.is_finite() => Ok(*n),
        Some(Value::Integer(n)) => Ok(*n as f64),
        _ => Err(rt(format!("{what} must be a finite number"))),
    }
}
fn optional_number(value: Option<&Value>, what: &str) -> mlua::Result<Option<f64>> {
    match value {
        None | Some(Value::Nil) => Ok(None),
        value => number(value, what).map(Some),
    }
}
fn entity(value: Option<&Value>) -> mlua::Result<EntityId> {
    let id = number(value, "tank id")?;
    if id < 0. || id.fract() != 0. || id >= (1_u64 << 53) as f64 {
        return Err(rt("tank id must be a whole number"));
    }
    Ok(id as EntityId)
}
fn count(value: Option<&Value>, what: &str, limit: f64) -> mlua::Result<u32> {
    let n = number(value, what)?;
    if !(0. ..=limit).contains(&n) {
        return Err(rt(format!("{what} must be between 0 and {limit}")));
    }
    Ok(n.floor() as u32)
}
fn text(value: Option<&Value>, limit: usize) -> String {
    let raw = match value {
        Some(Value::String(s)) => s.to_string_lossy(),
        _ => String::new(),
    };
    let clean: String = raw.chars().filter(|c| !c.is_control()).collect();
    let mut out = String::new();
    for c in clean.trim().chars() {
        if out.len() + c.len_utf8() > limit {
            break;
        }
        out.push(c);
    }
    if out.is_empty() { "…".into() } else { out }
}

fn normalized(world: &World, x: f64, y: f64) -> mlua::Result<[f32; 2]> {
    let position = [
        (x / f64::from(world.config.width)) as f32,
        (y / f64::from(world.config.height)) as f32,
    ];
    if position.iter().all(|v| (0.0..=1.0).contains(v)) {
        Ok(position)
    } else {
        Err(rt("position is outside the arena"))
    }
}

fn find_tank(world: &World, id: EntityId) -> Option<&Tank> {
    world.tanks.iter().find(|tank| tank.id == id)
}

fn emit(lua: &Lua, world: &World, op: &str, args: &[Value]) -> mlua::Result<(EntityId, Effect)> {
    let arg = |index: usize| args.get(index);
    let f = |index: usize, what: &str| number(arg(index), what).map(|v| v as f32);
    Ok(match op {
        "heal" => (
            entity(arg(0))?,
            Effect::Heal {
                amount: f(1, "amount")?,
            },
        ),
        "damage" => (
            entity(arg(0))?,
            Effect::Damage {
                amount: f(1, "amount")?,
            },
        ),
        "kill" => (entity(arg(0))?, Effect::Kill),
        "respawn" => (entity(arg(0))?, Effect::Respawn),
        "despawn" => (
            0,
            Effect::Despawn {
                entity: entity(arg(0))?,
            },
        ),
        "set_match_rules" => (
            0,
            Effect::SetMatchRules {
                rules: lua.from_value(arg(0).cloned().unwrap_or(Value::Nil))?,
            },
        ),
        "award" => (
            entity(arg(0))?,
            Effect::Award {
                xp: count(arg(1), "xp", 1_000_000.)?,
                score: count(arg(2), "score", 1_000_000.)?,
            },
        ),
        "set_class" => (
            entity(arg(0))?,
            Effect::SetClass {
                class: text(arg(1), 48),
            },
        ),
        "set_team" => (
            entity(arg(0))?,
            Effect::SetTeam {
                team: count(arg(1), "team", 4.)? as u8,
            },
        ),
        "set_level" => (
            entity(arg(0))?,
            Effect::SetLevel {
                level: count(arg(1), "level", 255.)? as u8,
            },
        ),
        "raise_stat" => {
            let stat = match arg(1) {
                Some(Value::String(name)) => {
                    let name = name.to_string_lossy();
                    STAT_NAMES
                        .iter()
                        .position(|candidate| *candidate == name)
                        .ok_or_else(|| rt(format!("unknown stat {name:?}")))?
                }
                value => {
                    let index = count(value, "stat", STAT_NAMES.len() as f64)? as usize;
                    if index == 0 {
                        return Err(rt("stats are numbered 1 to 9"));
                    }
                    index - 1
                }
            };
            (entity(arg(0))?, Effect::RaiseStat { stat: stat as u8 })
        }
        "set_scales" => {
            let id = entity(arg(0))?;
            let tank = find_tank(world, id);
            let current = |value: Option<f64>, fallback: f32| value.map_or(fallback, |v| v as f32);
            (
                id,
                Effect::SetScales {
                    speed: current(
                        optional_number(arg(1), "speed")?,
                        tank.map_or(1., |t| t.speed_scale),
                    ),
                    reload: current(
                        optional_number(arg(2), "reload")?,
                        tank.map_or(1., |t| t.reload_scale),
                    ),
                    damage: current(
                        optional_number(arg(3), "damage")?,
                        tank.map_or(1., |t| t.damage_scale),
                    ),
                },
            )
        }
        "set_armor" => (
            entity(arg(0))?,
            Effect::SetArmor {
                multiplier: f(1, "multiplier")?,
            },
        ),
        "set_shield" => (
            entity(arg(0))?,
            Effect::SetShield {
                seconds: f(1, "seconds")?,
            },
        ),
        "set_protection" => (
            entity(arg(0))?,
            Effect::SetProtection {
                seconds: f(1, "seconds")?,
            },
        ),
        "push" => (
            entity(arg(0))?,
            Effect::Impulse {
                velocity: [f(1, "x velocity")?, f(2, "y velocity")?],
            },
        ),
        "set_velocity" => (
            entity(arg(0))?,
            Effect::SetVelocity {
                velocity: [f(1, "x velocity")?, f(2, "y velocity")?],
            },
        ),
        "teleport" => (
            entity(arg(0))?,
            Effect::Teleport {
                position: normalized(world, number(arg(1), "x")?, number(arg(2), "y")?)?,
            },
        ),
        "fire" => (
            entity(arg(0))?,
            Effect::Fire {
                speed: f(1, "speed")?,
                damage: f(2, "damage")?,
                radius: f(3, "radius")?,
                lifetime: f(4, "lifetime")?,
                angle: f(5, "angle")?,
            },
        ),
        "control" => {
            let id = entity(arg(0))?;
            let movement = tankyard_core::V2::new(f(1, "x")?, f(2, "y")?).clamp_length(1.);
            let aim = match optional_number(arg(3), "aim")? {
                Some(aim) => aim as f32,
                None => find_tank(world, id).map_or(0., |t| t.aim),
            };
            let flag = |index: usize| matches!(arg(index), Some(Value::Boolean(true)));
            (
                id,
                Effect::Control {
                    movement: [movement.x, movement.y],
                    aim: (aim + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU)
                        - std::f32::consts::PI,
                    fire: flag(4),
                    ability: flag(5),
                },
            )
        }
        "spawn_shape" => (
            0,
            Effect::SpawnTarget {
                position: normalized(world, number(arg(0), "x")?, number(arg(1), "y")?)?,
                sides: count(arg(2), "sides", 12.)? as u8,
                health: f(3, "health")?,
                xp: count(arg(4), "xp", 1_000_000.)?,
            },
        ),
        "spawn_boss" => (
            0,
            Effect::SpawnBoss {
                boss: text(arg(0), 48),
            },
        ),
        "clear_projectiles" => (
            match arg(0) {
                Some(Value::Nil) | None => 0,
                value => entity(value)?,
            },
            Effect::ClearProjectiles,
        ),
        "announce" => (
            0,
            Effect::Announce {
                message: text(arg(0), 160),
            },
        ),
        "finish_round" => {
            let team = count(arg(0), "team", 4.)? as u8;
            (
                0,
                Effect::FinishRound {
                    team: (team > 0).then_some(team),
                    reason: text(arg(1), 160),
                },
            )
        }
        "set_score" => (
            entity(arg(0))?,
            Effect::SetScore {
                score: count(arg(1), "score", 1_000_000_000.)?,
            },
        ),
        "set_team_score" => (
            0,
            Effect::SetTeamScore {
                team: count(arg(0), "team", 4.)? as u8,
                score: count(arg(1), "score", 1_000_000.)?,
            },
        ),
        "hud" => (
            match arg(0) {
                Some(Value::Integer(0)) => 0,
                Some(Value::Number(n)) if *n == 0. => 0,
                value => entity(value)?,
            },
            hud(args)?,
        ),
        "map_signal" => (
            0,
            Effect::MapSignal {
                channel: whole(arg(0), "channel", 1, tankyard_content::MAP_CHANNELS.into())? as u8,
            },
        ),
        "set_map_counter" | "add_map_counter" => (
            0,
            Effect::MapCounter {
                counter: whole(arg(0), "counter", 1, tankyard_content::MAP_COUNTERS.into())? as u8,
                value: whole(
                    arg(1),
                    "value",
                    -tankyard_content::COUNTER_LIMIT,
                    tankyard_content::COUNTER_LIMIT,
                )?,
                add: op == "add_map_counter",
            },
        ),
        "show_map_group" => (
            0,
            Effect::MapGroup {
                group: whole(arg(0), "group", 1, tankyard_content::MAP_GROUPS.into())? as u8,
                shown: !matches!(arg(1), Some(Value::Boolean(false))),
            },
        ),
        "reset_map_triggers" => (
            0,
            Effect::MapReset {
                group: whole(arg(0), "group", 0, tankyard_content::MAP_GROUPS.into())? as u8,
            },
        ),
        "move_map_group" | "turn_map_group" | "fade_map_group" | "scale_map_group" => {
            use tankyard_content::{TRAVEL_LIMIT, TURN_LIMIT, TWEEN_SECONDS, TriggerAction};
            let group = whole(arg(0), "group", 1, tankyard_content::MAP_GROUPS.into())? as u8;
            let within = |index: usize, what: &str, lo: f64, hi: f64| {
                let n = number(arg(index), what)?;
                if !(lo..=hi).contains(&n) {
                    return Err(rt(format!("{what} must be between {lo} and {hi}")));
                }
                Ok(n as f32)
            };
            let travel = f64::from(TRAVEL_LIMIT);
            let (action, value, rest) = match op {
                "move_map_group" => (
                    TriggerAction::Place,
                    [
                        within(1, "x", -travel, travel)?,
                        within(2, "y", -travel, travel)?,
                    ],
                    3,
                ),
                "turn_map_group" => (
                    TriggerAction::Turn,
                    [
                        within(1, "degrees", -f64::from(TURN_LIMIT), f64::from(TURN_LIMIT))?,
                        0.,
                    ],
                    2,
                ),
                "scale_map_group" => (
                    TriggerAction::Scale,
                    [
                        within(
                            1,
                            "percent",
                            0.,
                            f64::from(tankyard_content::SCALE_LIMIT) * 100.,
                        )?,
                        0.,
                    ],
                    2,
                ),
                _ => (
                    TriggerAction::Fade,
                    [within(1, "percent", 0., 100.)?, 0.],
                    2,
                ),
            };
            (
                0,
                Effect::MapMotion {
                    group,
                    action,
                    value,
                    seconds: within(rest, "seconds", 0., f64::from(TWEEN_SECONDS))?,
                    easing: easing(arg(rest + 1), arg(rest + 2))?,
                },
            )
        }
        "tint_map_group" => {
            let packed = whole(arg(1), "color", 0, 0xff_ffff)? as u32;
            (
                0,
                Effect::MapTint {
                    group: whole(arg(0), "group", 1, tankyard_content::MAP_GROUPS.into())? as u8,
                    color: [(packed >> 16) as u8, (packed >> 8) as u8, packed as u8],
                    percent: ranged(arg(2), "percent", 0., 100.)?,
                    seconds: ranged(arg(3), "seconds", 0., tankyard_content::TWEEN_SECONDS)?,
                    easing: easing(arg(4), arg(5))?,
                },
            )
        }
        "animate_map_group" => {
            use tankyard_content::AnimateStyle;
            let style = match arg(1) {
                Some(Value::String(s)) => {
                    let name = s.to_string_lossy();
                    AnimateStyle::ALL
                        .into_iter()
                        .find(|style| style.name().eq_ignore_ascii_case(&name))
                        .ok_or_else(|| {
                            rt(format!(
                                "unknown animation {name:?}; use bob, sway, throb, shake or orbit"
                            ))
                        })?
                }
                _ => return Err(rt("style must be a string")),
            };
            (
                0,
                Effect::MapAnimate {
                    group: whole(arg(0), "group", 1, tankyard_content::MAP_GROUPS.into())? as u8,
                    style,
                    size: ranged(arg(2), "size", 0., style.limit() as f32)?,
                    speed: ranged(arg(3), "speed", 0., tankyard_content::ANIMATE_SPEED)?,
                    seconds: ranged(arg(4), "seconds", 0., tankyard_content::TWEEN_SECONDS)?,
                    easing: easing(arg(5), arg(6))?,
                },
            )
        }
        "play_map_path" => (
            0,
            Effect::MapPath {
                group: whole(arg(0), "group", 1, tankyard_content::MAP_GROUPS.into())? as u8,
                path: whole(arg(1), "path", 1, tankyard_content::MAP_PATHS as i32)? as u8,
            },
        ),
        "set_map_lighting" => {
            let packed = whole(arg(1), "color", 0, 0xff_ffff)? as u32;
            (
                0,
                Effect::MapLight {
                    darkness: ranged(
                        arg(0),
                        "darkness",
                        0.,
                        tankyard_content::DARKNESS_LIMIT * 100.,
                    )?,
                    color: [(packed >> 16) as u8, (packed >> 8) as u8, packed as u8],
                    seconds: ranged(arg(2), "seconds", 0., tankyard_content::TWEEN_SECONDS)?,
                    easing: easing(arg(3), arg(4))?,
                },
            )
        }
        "shove_map_body" => {
            let limit = tankyard_content::SHOVE_LIMIT as f32;
            (
                0,
                Effect::MapShove {
                    group: whole(arg(0), "group", 1, tankyard_content::MAP_GROUPS.into())? as u8,
                    velocity: [
                        ranged(arg(1), "x speed", -limit, limit)?,
                        ranged(arg(2), "y speed", -limit, limit)?,
                    ],
                },
            )
        }
        "fling_tank" => {
            let limit = tankyard_content::FLING_LIMIT as f32;
            (
                entity(arg(0))?,
                Effect::Fling {
                    velocity: [
                        ranged(arg(1), "x speed", -limit, limit)?,
                        ranged(arg(2), "y speed", -limit, limit)?,
                    ],
                },
            )
        }
        "stop_map_group" => (
            0,
            Effect::MapStop {
                group: whole(arg(0), "group", 1, tankyard_content::MAP_GROUPS.into())? as u8,
            },
        ),
        "shake_view" => (
            match arg(0) {
                Some(Value::Integer(0)) => 0,
                Some(Value::Number(n)) if *n == 0. => 0,
                value => entity(value)?,
            },
            Effect::ShakeView {
                percent: ranged(arg(1), "percent", 1., 100.)?,
                seconds: ranged(arg(2), "seconds", 0.1, tankyard_content::SHAKE_SECONDS)?,
            },
        ),
        "play_sound" => {
            use tankyard_content::MapSound;
            let sound = match arg(0) {
                Some(Value::String(s)) => {
                    let name = s.to_string_lossy();
                    MapSound::ALL
                        .into_iter()
                        .find(|sound| {
                            sound.name().eq_ignore_ascii_case(&name)
                                || sound.id().eq_ignore_ascii_case(&name)
                        })
                        .ok_or_else(|| {
                            rt(format!(
                                "unknown sound {name:?}; use {}",
                                MapSound::ALL.map(MapSound::id).join(", ")
                            ))
                        })?
                }
                _ => return Err(rt("sound must be a string")),
            };
            (
                0,
                Effect::PlaySound {
                    sound,
                    at: normalized(world, number(arg(1), "x")?, number(arg(2), "y")?)?,
                    percent: ranged(arg(3), "percent", 1., 100.)?,
                },
            )
        }
        _ => return Err(rt(format!("unknown command {op:?}"))),
    })
}

/// A finite number from `lo` to `hi`.
fn ranged(value: Option<&Value>, what: &str, lo: f32, hi: f32) -> mlua::Result<f32> {
    let n = number(value, what)?;
    if !n.is_finite() || n < f64::from(lo) || n > f64::from(hi) {
        return Err(rt(format!("{what} must be between {lo} and {hi}")));
    }
    Ok(n as f32)
}

/// An easing curve and mode by name, such as "sine" and "in_out".
fn easing(curve: Option<&Value>, mode: Option<&Value>) -> mlua::Result<tankyard_content::Easing> {
    use tankyard_content::{Curve, EaseMode};
    let name = |value: Option<&Value>| match value {
        Some(Value::String(s)) => Some(s.to_string_lossy().to_ascii_lowercase()),
        _ => None,
    };
    let curve = match name(curve) {
        None => Curve::default(),
        Some(text) => Curve::ALL
            .into_iter()
            .find(|c| c.name().eq_ignore_ascii_case(&text))
            .ok_or_else(|| rt(format!("unknown curve {text:?}")))?,
    };
    let mode = match name(mode).as_deref() {
        None | Some("in_out") => EaseMode::InOut,
        Some("in") => EaseMode::In,
        Some("out") => EaseMode::Out,
        Some("out_in") => EaseMode::OutIn,
        Some(other) => {
            return Err(rt(format!(
                "unknown ease mode {other:?}; use in, out, in_out or out_in"
            )));
        }
    };
    Ok(tankyard_content::Easing { curve, mode })
}

/// A whole number from `lo` to `hi`.
fn whole(value: Option<&Value>, what: &str, lo: i32, hi: i32) -> mlua::Result<i32> {
    let n = number(value, what)?;
    if n.fract() != 0. || n < f64::from(lo) || n > f64::from(hi) {
        return Err(rt(format!(
            "{what} must be a whole number from {lo} to {hi}"
        )));
    }
    Ok(n as i32)
}

/// `tankyard.hud`'s arguments: tank, id, then the widget's fields (or none
/// to remove it).
fn hud(args: &[Value]) -> mlua::Result<Effect> {
    let arg = |index: usize| args.get(index);
    let id = match arg(1) {
        Some(Value::String(id)) => id.to_string_lossy(),
        _ => return Err(rt("tankyard.hud: widget id must be a string")),
    };
    if !tankyard_mods::identifier(&id) {
        return Err(rt(
            "tankyard.hud: widget ids use 1 to 48 lowercase letters, digits and underscores",
        ));
    }
    if args.len() <= 2 {
        return Ok(Effect::Hud {
            id,
            widget: None,
            duration: None,
        });
    }
    let words = |index: usize, max: usize| match arg(index) {
        Some(Value::String(s)) => tankyard_mods::clip_text(s.to_string_lossy().trim(), max),
        _ => String::new(),
    };
    let clipped = words(2, tankyard_mods::HUD_TEXT);
    let title = words(12, tankyard_mods::HUD_TITLE);
    let field = |index: usize, what: &str, default: f32, low: f32, high: f32| {
        let value = optional_number(arg(index), what)?.map_or(default, |v| v as f32);
        if (low..=high).contains(&value) {
            Ok(value)
        } else {
            Err(rt(format!(
                "tankyard.hud: {what} must be between {low} and {high}"
            )))
        }
    };
    let color = |index: usize| {
        optional_number(arg(index), "color").map(|value| {
            value.map(|packed| {
                let packed = packed as u32;
                [(packed >> 16) as u8, (packed >> 8) as u8, packed as u8]
            })
        })
    };
    let align = match arg(5) {
        Some(Value::String(align)) => match &*align.to_string_lossy() {
            "left" => tankyard_mods::HudAlign::Left,
            "center" => tankyard_mods::HudAlign::Center,
            "right" => tankyard_mods::HudAlign::Right,
            _ => {
                return Err(rt(
                    "tankyard.hud: align must be \"left\", \"center\" or \"right\"",
                ));
            }
        },
        _ => tankyard_mods::HudAlign::Center,
    };
    let progress = match optional_number(arg(8), "progress")? {
        Some(p) if (0. ..=1.).contains(&p) => Some(p as f32),
        Some(_) => return Err(rt("tankyard.hud: progress must be between 0 and 1")),
        None => None,
    };
    /// One of `options` by its id, or the first without a value.
    fn named<T: Copy>(
        value: Option<&Value>,
        what: &str,
        options: &[T],
        id: fn(T) -> &'static str,
    ) -> mlua::Result<T> {
        let Some(Value::String(name)) = value else {
            return Ok(options[0]);
        };
        let name = name.to_string_lossy();
        options
            .iter()
            .copied()
            .find(|o| id(*o) == name)
            .ok_or_else(|| {
                let ids: Vec<_> = options.iter().map(|o| format!("{:?}", id(*o))).collect();
                rt(format!(
                    "tankyard.hud: {what} must be one of {}",
                    ids.join(", ")
                ))
            })
    }
    // One line per choice; an empty list is no choices.
    let choices: Vec<String> = match arg(20) {
        Some(Value::String(list)) if !list.as_bytes().is_empty() => list
            .to_string_lossy()
            .split('\n')
            .map(|choice| {
                let plain: String = choice.chars().filter(|c| !c.is_control()).collect();
                plain.trim().to_owned()
            })
            .collect(),
        _ => Vec::new(),
    };
    if choices.len() > tankyard_mods::HUD_CHOICES
        || choices
            .iter()
            .any(|c| c.is_empty() || c.len() > tankyard_mods::HUD_CHOICE)
    {
        return Err(rt(format!(
            "tankyard.hud: up to {} choices of 1 to {} bytes",
            tankyard_mods::HUD_CHOICES,
            tankyard_mods::HUD_CHOICE
        )));
    }
    // A board is a table of the fields maps write: columns, rows, cell,
    // gap and cells.
    let board = match arg(37) {
        Some(table @ Value::Table(_)) => {
            let board = <tankyard_mods::HudBoard as serde::Deserialize>::deserialize(
                mlua::serde::Deserializer::new(table.clone()),
            )
            .map_err(|error| rt(format!("tankyard.hud: board: {error}")))?;
            if !board.valid() {
                return Err(rt(format!(
                    "tankyard.hud: a board has 1 to {side} columns and rows and up to {cells} \
                     cells, each inside it with text of up to {text} bytes",
                    side = tankyard_mods::HUD_BOARD_SIDE,
                    cells = tankyard_mods::HUD_CELLS,
                    text = tankyard_mods::HUD_CELL_TEXT,
                )));
            }
            if !clipped.is_empty() || progress.is_some() || !choices.is_empty() {
                return Err(rt(
                    "tankyard.hud: a board shows its title and cells: leave out text, progress and choices",
                ));
            }
            Some(board)
        }
        _ => None,
    };
    if clipped.is_empty()
        && title.is_empty()
        && progress.is_none()
        && choices.is_empty()
        && board.is_none()
    {
        return Err(rt(
            "tankyard.hud: a widget needs text, a title, progress, choices or a board",
        ));
    }
    let segments = field(
        19,
        "segments",
        0.,
        0.,
        f32::from(tankyard_mods::HUD_SEGMENTS),
    )?;
    if segments.fract() != 0. {
        return Err(rt("tankyard.hud: segments must be a whole number"));
    }
    // The prelude passes a spot as x and y, or a tank as its id.
    let pin = match (
        optional_number(arg(21), "pin x")?,
        optional_number(arg(22), "pin y")?,
        arg(23).filter(|value| !value.is_nil()),
    ) {
        (Some(x), Some(y), None) => {
            let reach = f64::from(tankyard_mods::HUD_REACH);
            if !(-reach..=reach).contains(&x) || !(-reach..=reach).contains(&y) {
                return Err(rt(format!(
                    "tankyard.hud: pin x and y must be between -{reach} and {reach}"
                )));
            }
            let at = [x as f32, y as f32];
            match optional_number(arg(27), "pin group")? {
                None => tankyard_mods::HudPin::World(at),
                Some(group) if group.fract() == 0. && (1. ..=32.).contains(&group) => {
                    tankyard_mods::HudPin::Group {
                        id: group as u8,
                        at,
                    }
                }
                _ => return Err(rt("tankyard.hud: pin group must be a whole number 1..32")),
            }
        }
        (None, None, Some(tank)) => match entity(Some(tank)) {
            Ok(id) if id != 0 => tankyard_mods::HudPin::Tank(id),
            _ => return Err(rt("tankyard.hud: pin must be a tank id or { x, y }")),
        },
        (None, None, None) => tankyard_mods::HudPin::Screen,
        _ => return Err(rt("tankyard.hud: pin must be a tank id or { x, y }")),
    };
    Ok(Effect::Hud {
        id,
        duration: optional_number(arg(38), "duration")?.map(|value| value as f32),
        widget: Some(tankyard_mods::HudWidget {
            text: clipped,
            x: field(3, "x", 0.5, 0., 1.)?,
            y: field(4, "y", 0.2, 0., 1.)?,
            align,
            size: field(6, "size", 18., 10., 48.)?,
            color: color(7)?,
            progress,
            bar_color: color(9)?,
            width: field(10, "width", 0.2, 0.02, 1.)?,
            style: named(
                arg(11),
                "style",
                &tankyard_mods::HudStyle::ALL,
                tankyard_mods::HudStyle::id,
            )?,
            title,
            icon: named(
                arg(13),
                "icon",
                &tankyard_mods::HudIcon::ALL,
                tankyard_mods::HudIcon::id,
            )?,
            panel: color(14)?,
            opacity: field(15, "opacity", 0.85, 0., 1.)?,
            accent: color(16)?,
            enter: match arg(17) {
                None | Some(Value::Nil) => tankyard_mods::HudEnter::Fade,
                value => named(
                    value,
                    "enter",
                    &tankyard_mods::HudEnter::ALL,
                    tankyard_mods::HudEnter::id,
                )?,
            },
            pulse: matches!(arg(18), Some(Value::Boolean(true))),
            segments: segments as u8,
            choices,
            menu: 0,
            pin,
            point: matches!(arg(24), Some(Value::Boolean(true))),
            layout: named(
                arg(25),
                "layout",
                &tankyard_mods::HudLayout::ALL,
                tankyard_mods::HudLayout::id,
            )?,
            glow: matches!(arg(26), Some(Value::Boolean(true))),
            shape: named(
                arg(28),
                "shape",
                &tankyard_mods::HudShape::ALL,
                tankyard_mods::HudShape::id,
            )?,
            border: named(
                arg(29),
                "border",
                &tankyard_mods::HudBorder::ALL,
                tankyard_mods::HudBorder::id,
            )?,
            fill: named(
                arg(30),
                "fill",
                &tankyard_mods::HudFill::ALL,
                tankyard_mods::HudFill::id,
            )?,
            fill_color: color(31)?,
            lettering: named(
                arg(32),
                "lettering",
                &tankyard_mods::HudLettering::ALL,
                tankyard_mods::HudLettering::id,
            )?,
            caps: matches!(arg(33), Some(Value::Boolean(true))),
            title_color: color(34)?,
            bar_style: named(
                arg(35),
                "bar_style",
                &tankyard_mods::HudBar::ALL,
                tankyard_mods::HudBar::id,
            )?,
            buttons: named(
                arg(36),
                "buttons",
                &tankyard_mods::HudButtons::ALL,
                tankyard_mods::HudButtons::id,
            )?,
            board,
        }),
    })
}

fn tank_table(lua: &Lua, world: &World, make: &Function, tank: &Tank) -> mlua::Result<Table> {
    let mut args = Vec::with_capacity(27 + tankyard_core::STAT_COUNT);
    args.extend([
        Value::Number(lua_id(tank.id)),
        Value::String(lua.create_string(&tank.name)?),
        Value::String(lua.create_string(&tank.class)?),
        Value::Integer(tank.team.into()),
    ]);
    args.extend(
        [
            tank.pos.x,
            tank.pos.y,
            tank.vel.x,
            tank.vel.y,
            tank.aim,
            tank.radius,
            tank.health,
            tank.max_health,
        ]
        .map(|v| Value::Number(v.into())),
    );
    args.extend([
        Value::Integer(tank.level.into()),
        Value::Number(tank.xp as f64),
        Value::Number(tank.score as f64),
        Value::Number(tank.kills as f64),
        Value::Number(tank.deaths as f64),
        Value::Boolean(tank.alive),
        Value::Boolean(tank.bot),
        Value::Number(tank.points as f64),
    ]);
    args.extend(
        [
            tank.shield,
            tank.protection,
            tank.speed_scale,
            tank.reload_scale,
            tank.damage_scale,
        ]
        .map(|v| Value::Number(v.into())),
    );
    args.push(Value::Boolean(world.config.base_protected(
        tank.team,
        tank.pos,
        tank.radius,
    )));
    args.extend(tank.stats.iter().map(|v| Value::Number(f64::from(*v))));
    args.push(Value::Number(tank.pocket.into()));
    make.call(mlua::MultiValue::from_vec(args))
}

fn rect_table(lua: &Lua, rect: tankyard_core::Rect) -> mlua::Result<Table> {
    let t = lua.create_table_with_capacity(0, 4)?;
    t.raw_set("x", rect.x)?;
    t.raw_set("y", rect.y)?;
    t.raw_set("w", rect.w)?;
    t.raw_set("h", rect.h)?;
    Ok(t)
}

fn read(
    lua: &Lua,
    world: &World,
    make_tank: &Function,
    op: &str,
    a: &Value,
    b: &Value,
    c: &Value,
) -> mlua::Result<Value> {
    let list = |capacity: usize| lua.create_table_with_capacity(capacity.min(4096), 0);
    Ok(match op {
        "tick" => Value::Number(world.tick as f64),
        "time" => Value::Number(f64::from(world.match_state.elapsed)),
        "rules" => lua.to_value(&world.config.rules)?,
        "map_counter" => {
            let counter = whole(Some(a), "counter", 1, tankyard_content::MAP_COUNTERS.into())?;
            Value::Integer(world.match_state.counters[counter as usize - 1].into())
        }
        "map_group" => {
            let group = whole(Some(a), "group", 1, tankyard_content::MAP_GROUPS.into())?;
            let bit = tankyard_content::MapDef::group_bit(group as u8);
            Value::Boolean(world.match_state.hidden_groups & bit == 0)
        }
        "map_pose" => {
            let group = whole(Some(a), "group", 1, tankyard_content::MAP_GROUPS.into())? as u8;
            let poses = world.group_poses();
            let [x, y] = poses.offset(group);
            let (color, strength) = poses.tint(group);
            let t = lua.create_table_with_capacity(0, 7)?;
            t.raw_set("x", x)?;
            t.raw_set("y", y)?;
            t.raw_set("angle", poses.turn(group))?;
            t.raw_set("opacity", poses.opacity(group) * 100.)?;
            t.raw_set("scale", poses.scale(group) * 100.)?;
            let tint = lua.create_table_with_capacity(3, 0)?;
            for (index, channel) in color.into_iter().enumerate() {
                tint.raw_set(index + 1, (channel * 255.).round())?;
            }
            t.raw_set("tint", tint)?;
            t.raw_set("tint_strength", strength * 100.)?;
            Value::Table(t)
        }
        "map_body" => {
            let group = whole(Some(a), "group", 1, tankyard_content::MAP_GROUPS.into())? as u8;
            match world.body_state(group) {
                Some(state) => {
                    let t = lua.create_table_with_capacity(0, 4)?;
                    t.raw_set("x", state.offset.x)?;
                    t.raw_set("y", state.offset.y)?;
                    t.raw_set("vx", state.velocity.x)?;
                    t.raw_set("vy", state.velocity.y)?;
                    Value::Table(t)
                }
                None => Value::Nil,
            }
        }
        "arena" => {
            let t = lua.create_table()?;
            t.raw_set("width", world.config.width)?;
            t.raw_set("height", world.config.height)?;
            t.raw_set("mode", world.config.mode.name())?;
            t.raw_set(
                "name",
                world
                    .config
                    .mode_name
                    .as_deref()
                    .unwrap_or(world.config.mode.name()),
            )?;
            t.raw_set("scripted", world.config.scripted_round)?;
            t.raw_set("mode_key", format!("{:?}", world.config.mode))?;
            t.raw_set("teams", world.config.mode.teams())?;
            t.raw_set("map", world.config.map.as_str())?;
            t.raw_set("round", world.match_state.round)?;
            t.raw_set("elapsed", world.match_state.elapsed)?;
            t.raw_set("finished", world.match_state.finished)?;
            t.raw_set("winner", world.match_state.winner)?;
            let scores = list(4)?;
            for (index, score) in world.match_state.scores.iter().enumerate() {
                scores.raw_set(index + 1, *score)?;
            }
            t.raw_set("scores", scores)?;
            t.raw_set("bounds", rect_table(lua, world.config.bounds())?)?;
            Value::Table(t)
        }
        "tanks" | "players" => {
            let humans = op == "players";
            let t = list(world.tanks.len())?;
            let mut index = 0;
            for tank in world.tanks.iter().filter(|tank| !humans || !tank.bot) {
                index += 1;
                t.raw_set(index, tank_table(lua, world, make_tank, tank)?)?;
            }
            Value::Table(t)
        }
        "tank" => {
            let id = entity(Some(a))?;
            match find_tank(world, id) {
                Some(tank) => Value::Table(tank_table(lua, world, make_tank, tank)?),
                None => Value::Nil,
            }
        }
        "bosses" => {
            let t = list(world.bosses.len())?;
            for (index, boss) in world.bosses.iter().enumerate() {
                let b = lua.create_table()?;
                b.raw_set("id", lua_id(boss.id))?;
                b.raw_set("kind", boss.kind.name())?;
                b.raw_set("x", boss.pos.x)?;
                b.raw_set("y", boss.pos.y)?;
                b.raw_set("radius", boss.radius)?;
                b.raw_set("health", boss.health)?;
                b.raw_set("max_health", boss.max_health)?;
                b.raw_set("team", boss.team)?;
                t.raw_set(index + 1, b)?;
            }
            Value::Table(t)
        }
        "walls" => {
            let t = list(world.walls.len())?;
            for (index, wall) in world.walls.iter().take(4096).enumerate() {
                t.raw_set(index + 1, rect_table(lua, *wall)?)?;
            }
            Value::Table(t)
        }
        "objectives" => {
            let t = list(world.objectives.len())?;
            for (index, objective) in world.objectives.iter().enumerate() {
                let o = lua.create_table()?;
                o.raw_set("id", lua_id(objective.id))?;
                o.raw_set("x", objective.pos.x)?;
                o.raw_set("y", objective.pos.y)?;
                o.raw_set("radius", objective.radius)?;
                o.raw_set("team", objective.team)?;
                o.raw_set("progress", objective.progress)?;
                o.raw_set("contested", objective.contested)?;
                o.raw_set("carrier", objective.carrier.map_or(0., lua_id))?;
                t.raw_set(index + 1, o)?;
            }
            Value::Table(t)
        }
        "classes" => {
            let t = list(world.content.classes.len())?;
            for (index, class) in world.content.classes.iter().enumerate() {
                t.raw_set(index + 1, class.id.as_str())?;
            }
            Value::Table(t)
        }
        "class" => {
            let Value::String(id) = a else {
                return Err(rt("class id must be a string"));
            };
            let id = id.to_string_lossy();
            match world.content.class(&id) {
                Some(class) => {
                    let t = lua.create_table()?;
                    t.raw_set("id", class.id.as_str())?;
                    t.raw_set("name", class.name.as_str())?;
                    t.raw_set("tier", class.tier)?;
                    t.raw_set("level", class.min_level)?;
                    t.raw_set("ability", class.ability.name())?;
                    t.raw_set("description", class.description.as_str())?;
                    t.raw_set("drones", class.has_drones())?;
                    let upgrades = list(class.upgrades.len())?;
                    for (index, next) in class.upgrades.iter().enumerate() {
                        upgrades.raw_set(index + 1, next.as_str())?;
                    }
                    t.raw_set("upgrades", upgrades)?;
                    let parents = list(class.parents.len())?;
                    for (index, parent) in class.parents.iter().enumerate() {
                        parents.raw_set(index + 1, parent.as_str())?;
                    }
                    t.raw_set("parents", parents)?;
                    Value::Table(t)
                }
                None => Value::Nil,
            }
        }
        "base" => {
            let team = count(Some(a), "team", 4.)? as u8;
            match world.config.team_base(team) {
                Some(base) => Value::Table(rect_table(lua, base)?),
                None => Value::Nil,
            }
        }
        "shapes" | "projectiles" => {
            let (x, y, radius) = (
                number(Some(a), "x")? as f32,
                number(Some(b), "y")? as f32,
                number(Some(c), "radius")? as f32,
            );
            let center = tankyard_core::V2::new(x, y);
            let reach = radius.clamp(0., 5000.).powi(2);
            let t = list(32)?;
            let mut index = 0;
            if op == "shapes" {
                for shape in world
                    .targets
                    .iter()
                    .filter(|s| s.health > 0. && (s.pos - center).length_squared() <= reach)
                    .take(MAX_QUERY_RESULTS)
                {
                    index += 1;
                    let s = lua.create_table()?;
                    s.raw_set("id", lua_id(shape.id))?;
                    s.raw_set("x", shape.pos.x)?;
                    s.raw_set("y", shape.pos.y)?;
                    s.raw_set("radius", shape.radius)?;
                    s.raw_set("health", shape.health)?;
                    s.raw_set("max_health", shape.max_health)?;
                    s.raw_set("sides", tankyard_core::target_sides(shape.kind))?;
                    s.raw_set("xp", shape.xp)?;
                    t.raw_set(index, s)?;
                }
            } else {
                for shot in world
                    .projectiles
                    .iter()
                    .filter(|p| p.lifetime > 0. && (p.pos - center).length_squared() <= reach)
                    .take(MAX_QUERY_RESULTS)
                {
                    index += 1;
                    let p = lua.create_table()?;
                    p.raw_set("id", lua_id(shot.id))?;
                    p.raw_set("owner", lua_id(shot.owner))?;
                    p.raw_set("guardian", base_guard_team(shot.owner).is_some())?;
                    p.raw_set("team", shot.team)?;
                    p.raw_set("kind", format!("{:?}", shot.kind))?;
                    p.raw_set("x", shot.pos.x)?;
                    p.raw_set("y", shot.pos.y)?;
                    p.raw_set("vx", shot.vel.x)?;
                    p.raw_set("vy", shot.vel.y)?;
                    p.raw_set("radius", shot.radius)?;
                    p.raw_set("damage", shot.damage)?;
                    p.raw_set("lifetime", shot.lifetime)?;
                    t.raw_set(index, p)?;
                }
            }
            Value::Table(t)
        }
        _ => return Err(rt(format!("unknown query {op:?}"))),
    })
}

#[cfg(test)]
mod tests;
