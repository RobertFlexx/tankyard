-- Tank Yard script API (version 2). Loaded before every pack script.
-- `native` is supplied by the host; world access exists only during events.
local native, triggers, defining = ...
local type, error, pairs, ipairs, tostring, floor = type, error, pairs, ipairs, tostring, math.floor

local tankyard = { api = 2, state = {} }
local handlers, timers, delayed = {}, {}, {}
local definitions = {
  classes = {}, maps = {}, textures = {}, rules = nil, mode_name = nil,
  menu = {}, theme = {}, text = {},
}

local function check(kind, value, call, what)
  if type(value) ~= kind then
    error(("tankyard.%s: %s must be a %s, got %s"):format(call, what, kind, type(value)), 3)
  end
  return value
end
local function optional(kind, value, call, what)
  if value ~= nil then check(kind, value, call, what) end
  return value
end

-- Events ------------------------------------------------------------------

function tankyard.on(event, handler)
  check("string", event, "on", "event")
  check("function", handler, "on", "handler")
  if not triggers[event] then
    error(("tankyard.on: unknown event %q"):format(event), 2)
  end
  local list = handlers[event]
  if not list then
    list = {}
    handlers[event] = list
    native.listen(event, true)
  end
  if #list >= 32 then error("tankyard.on: at most 32 handlers per event", 2) end
  list[#list + 1] = handler
end

function tankyard.every(ticks, handler)
  check("number", ticks, "every", "interval")
  check("function", handler, "every", "handler")
  ticks = floor(ticks)
  if not (ticks >= 1 and ticks <= 216000) then error("tankyard.every: interval must be 1..216000 ticks", 2) end
  if #timers + #delayed >= 64 then error("tankyard.every: at most 64 timers", 2) end
  timers[#timers + 1] = { ticks = ticks, handler = handler }
  native.listen("tick", true)
end

-- World queries -------------------------------------------------------------

local function read(call, ...)
  local reader = native.read
  if not reader then
    error(("tankyard.%s() is only available inside event handlers"):format(call), 3)
  end
  return reader(call, ...)
end

function tankyard.tick() return read("tick") end
function tankyard.time() return read("time") end
function tankyard.arena() return read("arena") end
function tankyard.rules() return read("rules") end
function tankyard.after(ticks, handler)
  check("number", ticks, "after", "delay")
  check("function", handler, "after", "handler")
  if not (ticks >= 1 and ticks <= 216000 and ticks == floor(ticks)) then
    error("tankyard.after: delay must be a whole number from 1 to 216000 ticks", 2)
  end
  if #timers + #delayed >= 64 then error("tankyard.after: at most 64 timers", 2) end
  local due = read("tick") + ticks
  local at = #delayed + 1
  while at > 1 and delayed[at - 1].due > due do at -= 1 end
  table.insert(delayed, at, { due = due, handler = handler })
  native.listen("tick", true)
end
function tankyard.tanks() return read("tanks") end
function tankyard.players() return read("players") end
function tankyard.tank(id) return read("tank", check("number", id, "tank", "id")) end
function tankyard.bosses() return read("bosses") end
function tankyard.walls() return read("walls") end
function tankyard.objectives() return read("objectives") end
function tankyard.classes() return read("classes") end
function tankyard.class(id) return read("class", check("string", id, "class", "class id")) end
function tankyard.base(team) return read("base", check("number", team, "base", "team")) end
function tankyard.shapes(x, y, radius)
  return read("shapes", check("number", x, "shapes", "x"), check("number", y, "shapes", "y"),
    check("number", radius, "shapes", "radius"))
end
-- Map logic: counters 1-8 and whether group 1-32 is shown.
function tankyard.map_counter(counter) return read("map_counter", check("number", counter, "map_counter", "counter")) end
function tankyard.map_group(group) return read("map_group", check("number", group, "map_group", "group")) end
-- Where motions have put group 1-32: offset, turn, opacity, size and tint.
function tankyard.map_pose(group) return read("map_pose", check("number", group, "map_pose", "group")) end
-- Where body group 1-32 has been pushed from its place and how fast it
-- slides, in world units; nil when the group isn't a body.
function tankyard.map_body(group) return read("map_body", check("number", group, "map_body", "group")) end
function tankyard.projectiles(x, y, radius)
  return read("projectiles", check("number", x, "projectiles", "x"),
    check("number", y, "projectiles", "y"), check("number", radius, "projectiles", "radius"))
end

-- Nearest living tank to a point, optionally excluding a team or an ID.
function tankyard.nearest(x, y, options)
  check("number", x, "nearest", "x")
  check("number", y, "nearest", "y")
  options = optional("table", options, "nearest", "options") or {}
  local best, best_distance = nil, math.huge
  for _, tank in ipairs(tankyard.tanks()) do
    if tank.alive and tank.id ~= options.exclude and (options.enemy_of == nil
        or tank.team == 0 or tank.team ~= options.enemy_of) and (options.team == nil
        or tank.team == options.team) and not (options.humans and tank.bot) then
      local dx, dy = tank.x - x, tank.y - y
      local distance = dx * dx + dy * dy
      if distance < best_distance then
        best, best_distance = tank, distance
      end
    end
  end
  return best, best and math.sqrt(best_distance) or nil
end

function tankyard.distance(a, b)
  check("table", a, "distance", "first point")
  check("table", b, "distance", "second point")
  local dx, dy = (a.x or 0) - (b.x or 0), (a.y or 0) - (b.y or 0)
  return math.sqrt(dx * dx + dy * dy)
end

-- Commands -------------------------------------------------------------------

local function emit(call, ...)
  local emitter = native.emit
  if not emitter then
    error(("tankyard.%s() is only available inside event handlers"):format(call), 3)
  end
  emitter(call, ...)
end
local function id(call, value) return check("number", value, call, "tank id") end
local function number(call, value, what) return check("number", value, call, what) end

function tankyard.heal(tank, amount) emit("heal", id("heal", tank), number("heal", amount, "amount")) end
function tankyard.damage(tank, amount) emit("damage", id("damage", tank), number("damage", amount, "amount")) end
function tankyard.kill(tank) emit("kill", id("kill", tank)) end
function tankyard.respawn(tank) emit("respawn", id("respawn", tank)) end
function tankyard.despawn(entity) emit("despawn", number("despawn", entity, "entity id")) end
function tankyard.set_match_rules(rules)
  emit("set_match_rules", check("table", rules, "set_match_rules", "rules"))
end
function tankyard.award(tank, xp, score)
  emit("award", id("award", tank), number("award", xp or 0, "xp"), number("award", score or 0, "score"))
end
function tankyard.set_class(tank, class) emit("set_class", id("set_class", tank), check("string", class, "set_class", "class id")) end
function tankyard.set_team(tank, team) emit("set_team", id("set_team", tank), number("set_team", team, "team")) end
function tankyard.set_level(tank, level) emit("set_level", id("set_level", tank), number("set_level", level, "level")) end
function tankyard.raise_stat(tank, stat)
  if type(stat) ~= "number" and type(stat) ~= "string" then
    error("tankyard.raise_stat: stat must be a number 1..9 or a stat name", 2)
  end
  emit("raise_stat", id("raise_stat", tank), stat)
end
function tankyard.set_scales(tank, scales)
  check("table", scales, "set_scales", "scales")
  emit("set_scales", id("set_scales", tank), scales.speed, scales.reload, scales.damage)
end
function tankyard.set_armor(tank, multiplier) emit("set_armor", id("set_armor", tank), number("set_armor", multiplier, "multiplier")) end
function tankyard.set_shield(tank, seconds) emit("set_shield", id("set_shield", tank), number("set_shield", seconds, "seconds")) end
function tankyard.set_protection(tank, seconds) emit("set_protection", id("set_protection", tank), number("set_protection", seconds, "seconds")) end
function tankyard.push(tank, vx, vy) emit("push", id("push", tank), number("push", vx, "x velocity"), number("push", vy, "y velocity")) end
function tankyard.set_velocity(tank, vx, vy)
  emit("set_velocity", id("set_velocity", tank), number("set_velocity", vx, "x velocity"), number("set_velocity", vy, "y velocity"))
end
function tankyard.teleport(tank, x, y) emit("teleport", id("teleport", tank), number("teleport", x, "x"), number("teleport", y, "y")) end
function tankyard.fire(tank, shot)
  shot = optional("table", shot, "fire", "shot") or {}
  emit("fire", id("fire", tank), shot.speed or 520, shot.damage or 20, shot.radius or 8,
    shot.lifetime or 2, shot.angle or 0)
end
function tankyard.control(tank, input)
  check("table", input, "control", "input")
  emit("control", id("control", tank), input.x or 0, input.y or 0, input.aim, input.fire == true,
    input.ability == true)
end
function tankyard.spawn_shape(x, y, shape)
  shape = optional("table", shape, "spawn_shape", "shape") or {}
  emit("spawn_shape", number("spawn_shape", x, "x"), number("spawn_shape", y, "y"),
    shape.sides or 4, shape.health or 60, shape.xp or 25)
end
function tankyard.spawn_boss(name) emit("spawn_boss", check("string", name, "spawn_boss", "boss name")) end
function tankyard.clear_projectiles(tank) emit("clear_projectiles", tank or 0) end
function tankyard.announce(text) emit("announce", tostring(text)) end
function tankyard.finish_round(team, reason)
  emit("finish_round", optional("number", team, "finish_round", "team") or 0,
    reason == nil and "Round over" or tostring(reason))
end
-- A color as "#rrggbb" or { r, g, b } (0-255), packed into one number.
local function packed_color(call, value, what)
  if value == nil then return nil end
  if type(value) == "string" then
    local hex = value:match("^#?(%x%x%x%x%x%x)$")
    if not hex then error(("tankyard.%s: %s must be \"#rrggbb\" or { r, g, b }"):format(call, what), 3) end
    return tonumber(hex, 16)
  end
  check("table", value, call, what)
  local packed = 0
  for index, key in ipairs({ "r", "g", "b" }) do
    local channel = value[index] or value[key]
    if type(channel) ~= "number" or channel < 0 or channel > 255 then
      error(("tankyard.%s: %s needs red, green and blue from 0 to 255"):format(call, what), 3)
    end
    packed = packed * 256 + math.floor(channel)
  end
  return packed
end
-- `board` with its cells' colors as "#rrggbb" or { r, g, b } turned into
-- the { r, g, b } lists maps write, copying only the cells with colors.
local function board_colors(board)
  if board == nil or type(board.cells) ~= "table" then return board end
  local copy, cells = {}, {}
  for key, value in pairs(board) do copy[key] = value end
  for index, cell in ipairs(board.cells) do
    if type(cell) == "table" and (cell.color ~= nil or cell.fill ~= nil) then
      local own = {}
      for key, value in pairs(cell) do own[key] = value end
      for _, key in ipairs({ "color", "fill" }) do
        local packed = packed_color("hud", cell[key], "a cell's " .. key)
        if packed then own[key] = { packed // 65536, packed // 256 % 256, packed % 256 } end
      end
      cell = own
    end
    cells[index] = cell
  end
  copy.cells = cells
  return copy
end
-- Map logic requests take effect at the start of the next tick.
function tankyard.map_signal(channel) emit("map_signal", number("map_signal", channel, "channel")) end
function tankyard.set_map_counter(counter, value)
  emit("set_map_counter", number("set_map_counter", counter, "counter"), number("set_map_counter", value, "value"))
end
function tankyard.add_map_counter(counter, value)
  emit("add_map_counter", number("add_map_counter", counter, "counter"), number("add_map_counter", value, "value"))
end
function tankyard.show_map_group(group, shown)
  if shown ~= nil and type(shown) ~= "boolean" then
    error("tankyard.show_map_group: shown must be true or false", 2)
  end
  emit("show_map_group", number("show_map_group", group, "group"), shown ~= false)
end
function tankyard.reset_map_triggers(group)
  emit("reset_map_triggers", number("reset_map_triggers", group or 0, "group"))
end
function tankyard.move_map_group(group, x, y, seconds, curve, mode)
  emit("move_map_group", number("move_map_group", group, "group"), number("move_map_group", x or 0, "x"),
    number("move_map_group", y or 0, "y"), number("move_map_group", seconds or 0, "seconds"), curve, mode)
end
function tankyard.turn_map_group(group, degrees, seconds, curve, mode)
  emit("turn_map_group", number("turn_map_group", group, "group"), number("turn_map_group", degrees, "degrees"),
    number("turn_map_group", seconds or 0, "seconds"), curve, mode)
end
function tankyard.fade_map_group(group, percent, seconds, curve, mode)
  emit("fade_map_group", number("fade_map_group", group, "group"), number("fade_map_group", percent, "percent"),
    number("fade_map_group", seconds or 0, "seconds"), curve, mode)
end
function tankyard.scale_map_group(group, percent, seconds, curve, mode)
  emit("scale_map_group", number("scale_map_group", group, "group"), number("scale_map_group", percent, "percent"),
    number("scale_map_group", seconds or 0, "seconds"), curve, mode)
end
-- color is "#rrggbb" or { r, g, b }; percent 0 clears the tint.
function tankyard.tint_map_group(group, color, percent, seconds, curve, mode)
  emit("tint_map_group", number("tint_map_group", group, "group"),
    packed_color("tint_map_group", color, "color") or 0xffffff,
    number("tint_map_group", percent or 100, "percent"), number("tint_map_group", seconds or 0, "seconds"),
    curve, mode)
end
-- style is "bob", "sway", "throb", "shake" or "orbit"; size 0 settles it and
-- a nil or 0 speed keeps the style's own pace.
function tankyard.animate_map_group(group, style, size, speed, seconds, curve, mode)
  emit("animate_map_group", number("animate_map_group", group, "group"),
    check("string", style, "animate_map_group", "style"), number("animate_map_group", size, "size"),
    number("animate_map_group", speed or 0, "speed"), number("animate_map_group", seconds or 0, "seconds"),
    curve, mode)
end
function tankyard.stop_map_group(group)
  emit("stop_map_group", number("stop_map_group", group, "group"))
end
-- Sends group 1-32 along the map's path (from 1), as a Play path trigger does.
function tankyard.play_map_path(group, path)
  emit("play_map_path", number("play_map_path", group, "group"), number("play_map_path", path, "path"))
end
-- Darkens the arena to percent (0-95) tinted color; 0 brings full light back.
function tankyard.set_map_lighting(percent, color, seconds, curve, mode)
  emit("set_map_lighting", number("set_map_lighting", percent, "percent"),
    packed_color("set_map_lighting", color, "color") or 0x080a1a,
    number("set_map_lighting", seconds or 0, "seconds"), curve, mode)
end
-- Pushes body group 1-32 at x, y world units a second.
function tankyard.shove_map_body(group, x, y)
  emit("shove_map_body", number("shove_map_body", group, "group"), number("shove_map_body", x or 0, "x"),
    number("shove_map_body", y or 0, "y"))
end
-- Throws a tank at x, y world units a second, as a launch pad does.
function tankyard.fling_tank(tank, x, y)
  emit("fling_tank", id("fling_tank", tank), number("fling_tank", x or 0, "x"), number("fling_tank", y or 0, "y"))
end
-- Shakes one player's view, or every player's without a tank.
function tankyard.shake_view(tank, percent, seconds)
  emit("shake_view", optional("number", tank, "shake_view", "tank id") or 0,
    number("shake_view", percent or 50, "percent"), number("shake_view", seconds or 0.5, "seconds"))
end
-- sound is one of the map sounds, such as "chime"; it plays at x, y.
function tankyard.play_sound(sound, x, y, percent)
  emit("play_sound", check("string", sound, "play_sound", "sound"), number("play_sound", x, "x"),
    number("play_sound", y, "y"), number("play_sound", percent or 100, "percent"))
end
function tankyard.set_score(tank, score) emit("set_score", id("set_score", tank), number("set_score", score, "score")) end
function tankyard.set_team_score(team, score)
  emit("set_team_score", number("set_team_score", team, "team"), number("set_team_score", score, "score"))
end

-- Show, change or (with a nil widget) remove a HUD widget, on one tank's
-- screen or, without a tank, on everyone's.
function tankyard.hud(widget_id, widget, tank)
  check("string", widget_id, "hud", "widget id")
  optional("number", tank, "hud", "tank id")
  if widget == nil then
    emit("hud", tank or 0, widget_id)
    return
  end
  check("table", widget, "hud", "widget")
  local text, title, choices = widget.text, widget.title, nil
  if widget.choices ~= nil then
    check("table", widget.choices, "hud", "choices")
    local list = {}
    for index, choice in ipairs(widget.choices) do
      -- Control characters, line breaks among them, become spaces.
      list[index] = (check("string", choice, "hud", "each choice"):gsub("%c", " "))
    end
    choices = table.concat(list, "\n")
  end
  -- pin is a tank id to float over that tank, or { x, y } (or
  -- { x = ..., y = ... }) to float over that spot in the arena.
  local pin_x, pin_y, pin_tank, pin_group
  if type(widget.pin) == "table" then
    pin_x = number("hud", widget.pin.x or widget.pin[1], "pin x")
    pin_y = number("hud", widget.pin.y or widget.pin[2], "pin y")
    pin_group = optional("number", widget.pin.group, "hud", "pin group")
  elseif widget.pin ~= nil then
    pin_tank = id("hud", widget.pin)
  end
  emit("hud", tank or 0, widget_id, text ~= nil and tostring(text) or "",
    optional("number", widget.x, "hud", "x"), optional("number", widget.y, "hud", "y"),
    optional("string", widget.align, "hud", "align"), optional("number", widget.size, "hud", "size"),
    packed_color("hud", widget.color, "color"), optional("number", widget.progress, "hud", "progress"),
    packed_color("hud", widget.bar_color, "bar_color"), optional("number", widget.width, "hud", "width"),
    optional("string", widget.style, "hud", "style"), title ~= nil and tostring(title) or "",
    optional("string", widget.icon, "hud", "icon"), packed_color("hud", widget.panel, "panel"),
    optional("number", widget.opacity, "hud", "opacity"), packed_color("hud", widget.accent, "accent"),
    optional("string", widget.enter, "hud", "enter"), optional("boolean", widget.pulse, "hud", "pulse"),
    optional("number", widget.segments, "hud", "segments"), choices, pin_x, pin_y, pin_tank,
    optional("boolean", widget.point, "hud", "point"), optional("string", widget.layout, "hud", "layout"),
    optional("boolean", widget.glow, "hud", "glow"), pin_group,
    optional("string", widget.shape, "hud", "shape"), optional("string", widget.border, "hud", "border"),
    optional("string", widget.fill, "hud", "fill"), packed_color("hud", widget.fill_color, "fill_color"),
    optional("string", widget.lettering, "hud", "lettering"), optional("boolean", widget.caps, "hud", "caps"),
    packed_color("hud", widget.title_color, "title_color"),
    optional("string", widget.bar_style, "hud", "bar_style"),
    optional("string", widget.buttons, "hud", "buttons"),
    board_colors(optional("table", widget.board, "hud", "board")),
    optional("number", widget.duration, "hud", "duration"))
end

-- A timed screen card. Players can drag it by its grip.
function tankyard.toast(widget_id, widget, tank)
  if widget == nil then return tankyard.hud(widget_id, nil, tank) end
  check("table", widget, "toast", "widget")
  if widget.pin ~= nil then error("tankyard.toast: toasts stay on the screen", 2) end
  local card = table.clone(widget)
  card.style = "card"
  card.y = card.y or 0.28
  card.duration = card.duration or 5
  tankyard.hud(widget_id, card, tank)
end

-- Definitions (load phase only; ignored while a round is running) ------------

local function define(call, list, value, limit)
  check("table", value, call, "definition")
  if defining then
    if #list >= limit then error(("tankyard.%s: too many definitions"):format(call), 3) end
    list[#list + 1] = value
  end
  return value
end
function tankyard.define_class(class) return define("define_class", definitions.classes, class, 1024) end
function tankyard.define_map(map) return define("define_map", definitions.maps, map, 256) end
function tankyard.texture(texture_id, file)
  check("string", texture_id, "texture", "texture id")
  check("string", file, "texture", "file")
  if defining then
    if #definitions.textures >= 16 then error("tankyard.texture: at most 16 textures", 2) end
    definitions.textures[#definitions.textures + 1] = { id = texture_id, file = file }
  end
  return texture_id
end
function tankyard.set_rules(rules)
  check("table", rules, "set_rules", "rules")
  if defining then definitions.rules = rules end
end
function tankyard.mode_name(name)
  check("string", name, "mode_name", "name")
  if defining then definitions.mode_name = name end
end
function tankyard.custom_round(name, teams, manual_respawns)
  check("string", name, "custom_round", "name")
  teams = optional("number", teams, "custom_round", "teams") or 0
  manual_respawns = optional("boolean", manual_respawns, "custom_round", "manual respawns") or false
  if teams ~= 0 and teams ~= 2 and teams ~= 4 then
    error("tankyard.custom_round: choose 0, 2, or 4 teams", 2)
  end
  if defining then
    definitions.mode_name = name
    definitions.scripted_round = { teams = teams, manual_respawns = manual_respawns }
  end
end

-- The main menu, interface colors and wording on the player's machine. Later
-- calls add to earlier ones.
local function merge(call, target, value)
  check("table", value, call, "settings")
  if defining then
    for key, setting in pairs(value) do target[key] = setting end
  end
end
function tankyard.menu(menu) merge("menu", definitions.menu, menu) end
function tankyard.theme(theme) merge("theme", definitions.theme, theme) end
function tankyard.text(text) merge("text", definitions.text, text) end

-- Editable copies of the catalog the pack loads into (built-in plus earlier packs).
local base_class, base_map = __tankyard_base_class, __tankyard_base_map
__tankyard_base_class, __tankyard_base_map = nil, nil
function tankyard.base_class(class_id)
  return base_class(check("string", class_id, "base_class", "class id"))
end
function tankyard.base_map(map_id)
  return base_map(check("string", map_id, "base_map", "map id"))
end

tankyard.stats = { "health", "regen", "body", "speed", "penetration", "damage", "reload", "movement", "recoil" }

-- Host side ------------------------------------------------------------------

local host = {}
function host.dispatch(event_name, event)
  local list = handlers[event_name]
  if list then
    for index = 1, #list do list[index](event) end
  end
  if event_name == "tick" then
    local tick = event.tick
    for index = 1, #timers do
      local timer = timers[index]
      if tick % timer.ticks == 0 then timer.handler(tick) end
    end
    while delayed[1] and delayed[1].due <= tick do
      table.remove(delayed, 1).handler(tick)
    end
    if #timers == 0 and #delayed == 0 and not handlers.tick then
      native.listen("tick", false)
    end
  end
end
function host.definitions() return definitions end
-- One tank's query table. A constructor with constant keys builds it far
-- faster than the host setting each field.
function host.tank(id, name, class, team, x, y, vx, vy, aim, radius, health, max_health,
    level, xp, score, kills, deaths, alive, bot, points, shield, protection, speed_scale,
    reload_scale, damage_scale, in_base, s1, s2, s3, s4, s5, s6, s7, s8, s9, pocket)
  return {
    id = id, name = name, class = class, team = team, x = x, y = y, vx = vx, vy = vy,
    aim = aim, radius = radius, health = health, max_health = max_health, level = level,
    xp = xp, score = score, kills = kills, deaths = deaths, alive = alive, bot = bot,
    points = points, shield = shield, protection = protection, speed_scale = speed_scale,
    reload_scale = reload_scale, damage_scale = damage_scale, in_base = in_base, pocket = pocket,
    stats = { s1, s2, s3, s4, s5, s6, s7, s8, s9 },
  }
end

_G.tankyard = tankyard
return host
