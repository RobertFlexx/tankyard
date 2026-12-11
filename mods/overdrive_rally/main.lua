local goal, seconds = 5, 120
local points = {0, 0}
local teams = {"Cyan", "Red"}
local colors = {"#08b7d1", "#fa7777"}
local overdrive = false

tankyard.custom_round("Overdrive Rally", 2, true)
tankyard.set_rules({ respawn_seconds = 2 })

local function board()
  local left = math.max(0, seconds - tankyard.tick() // 60)
  tankyard.hud("scoreboard", {
    title = "OVERDRIVE RALLY", style = "card", align = "left", x = 0.03, y = 0.34,
    accent = overdrive and "#ffbd57" or "#08b7d1",
    board = {
      columns = 4, rows = 2, cell = 48, gap = 4,
      cells = {
        { kind = "meter", at = {0, 0}, span = {2, 1}, text = "CYAN " .. points[1],
          progress = math.min(1, points[1] / goal), color = colors[1] },
        { kind = "meter", at = {2, 0}, span = {2, 1}, text = "RED " .. points[2],
          progress = math.min(1, points[2] / goal), color = colors[2] },
        { kind = "screen", at = {0, 1}, span = {2, 1},
          text = string.format("%d:%02d", left // 60, left % 60) },
        { kind = "button", at = {2, 1}, span = {2, 1}, text = "Rules" },
      },
    },
  })
end

local function rules(player, opened)
  tankyard.toast("briefing", {
    title = opened and "Rally Rules" or "First to five points",
    text = opened and "1 for a tank KO, 2 for Sentinel. Overdrive at 1:00." or "Tank KO: 1 | Sentinel: 2",
    icon = "flag", accent = colors[1], duration = 8, y = 0.25,
  }, player)
end

local function score(player, amount)
  local tank = tankyard.tank(player)
  if not tank or not points[tank.team] or tankyard.arena().finished then return end
  local team = tank.team
  points[team] += amount
  tankyard.set_team_score(team, points[team])
  board()
  if points[team] >= goal then
    tankyard.finish_round(team, teams[team] .. " reached " .. goal .. " points")
  end
end

tankyard.on("spawn", function(event)
  local player = tankyard.tank(event.actor)
  if player and not player.bot and player.deaths == 0 then rules(player.id) end
end)

tankyard.on("round_start", function()
  tankyard.announce("First team to reach five points wins")
  board()
  tankyard.after(60 * 60, function()
    overdrive = true
    local profile = tankyard.rules()
    profile.movement_multiplier = 1.35
    profile.damage_multiplier = 1.15
    tankyard.set_match_rules(profile)
    tankyard.spawn_boss("Sentinel")
    tankyard.toast("overdrive", {
      title = "Overdrive",
      text = "Move faster and capture the Sentinel bonus.",
      icon = "bolt", accent = "#ffbd57", duration = 6,
    })
    board()
  end)
  tankyard.after(seconds * 60, function()
    local winner = points[1] ~= points[2] and (points[1] > points[2] and 1 or 2) or nil
    tankyard.finish_round(winner, "Time elapsed")
  end)
end)

tankyard.every(60, board)
tankyard.on("kill", function(event) score(event.actor, 1) end)
tankyard.on("boss_defeated", function(event) score(event.actor, 2) end)
tankyard.on("death", function(event)
  local player = event.actor
  tankyard.after(120, function() tankyard.respawn(player) end)
end)
tankyard.on("choice", function(event)
  if event.name == "scoreboard" and event.value == 4 then rules(event.actor, true) end
end)
tankyard.on("round_end", function()
  board()
  tankyard.toast("result", { title = "Round complete", text = "Thanks for playing", icon = "trophy" })
end)
