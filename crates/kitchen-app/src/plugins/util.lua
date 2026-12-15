-- kitchen.util: small helpers the bundled plugins share.
local M = {}

-- `s` as one single-quoted shell word.
function M.q(s)
  return "'" .. tostring(s):gsub("'", "'\\''") .. "'"
end

-- A config path → a shell word: a leading ~ becomes "$HOME", and it's
-- double-quoted so it can't split (`$`, `"`, `\` and backquotes escaped).
function M.shell_path(p)
  local home, rest = "", p
  if p == "~" or p:sub(1, 2) == "~/" then
    home, rest = "$HOME", p:sub(2)
  end
  return '"' .. home .. rest:gsub('[%$"\\`]', "\\%0") .. '"'
end

-- KiB → "1.9G", "512M", "40K".
function M.human(k)
  if k >= 1024 * 1024 then
    return string.format("%.1fG", k / 1024 / 1024)
  elseif k >= 1024 then
    return string.format("%.0fM", k / 1024)
  end
  return string.format("%.0fK", k)
end

function M.basename(path)
  return path:match("[^/]+$") or path
end

-- kitchen.run_sync with kitchen.config.path on the PATH: kitchenctl and
-- claude live there when the kitchen was started from Finder (minimal PATH).
function M.sh(spec)
  spec.sh = "export PATH=" .. (kitchen.config.path or "") .. ':"$PATH"; ' .. spec.sh
  return kitchen.run_sync(spec)
end

-- A failed job's reason, for logs and toasts: stderr only, one line, at most
-- 200 characters. Never stdout: the token syncs' jobs print secrets there.
function M.why(res)
  if res.timed_out then
    return "timed out"
  end
  local text = (res.stderr or ""):gsub("%s+", " "):match("^%s*(.-)%s*$")
  if text == "" then
    text = "exit " .. tostring(res.code)
  end
  return text:sub(1, 200)
end

-- A failed job's reason where stdout holds no secrets: stderr, else stdout,
-- on one line; with `max`, only its last `max` characters (a long output
-- ends with why it stopped).
function M.why_with_stdout(res, max)
  if res.timed_out then
    return "timed out"
  end
  local text = (res.stderr ~= "" and res.stderr or res.stdout or ""):gsub("%s+", " ")
  if max and #text > max then
    return "..." .. text:sub(-max)
  end
  return text
end

-- warn, warned for problems that stand across timer runs: warn(key, msg)
-- logs msg and toasts "<plugin>: msg" once while it stands (again when the
-- message changes, with `again_on_change`); warn(key, nil) clears it.
-- warned: key → the standing message.
function M.warner(again_on_change)
  local warned = {}
  local function warn(key, msg)
    if msg == nil then
      warned[key] = nil
    elseif warned[key] == nil or (again_on_change and warned[key] ~= msg) then
      warned[key] = msg
      kitchen.log(msg)
      kitchen.notify(kitchen.name .. ": " .. msg, "warn")
    end
  end
  return warn, warned
end

-- The distinct devbox hosts of `workspaces` (kitchen.workspaces()), in
-- first-seen order, and host → list of workspace ids (for per-workspace
-- dashboard stats). "local" workspaces are skipped.
function M.hosts(workspaces)
  local hosts, ws_of = {}, {}
  for _, ws in ipairs(workspaces or {}) do
    local h = ws.host
    if h and h ~= "local" then
      if not ws_of[h] then
        ws_of[h] = {}
        table.insert(hosts, h)
      end
      table.insert(ws_of[h], ws.id)
    end
  end
  return hosts, ws_of
end

-- Whether `pmset -g systemstate` (exit `code`, `stdout`) says the mac is in a
-- dark wake: a few seconds awake with the lid closed, no display ("Current
-- System Capabilities are: CPU Network", no Graphics), and then back to
-- sleep. False when the output can't be read, so a pmset change can't stop
-- every refresh.
function M.dark_wake(code, stdout)
  local caps = code == 0 and (stdout or ""):match("Current System Capabilities are:([^\r\n]*)") or nil
  return caps ~= nil and not caps:find("Graphics", 1, true)
end

-- Whether the mac is in a dark wake now (M.dark_wake of `pmset -g systemstate`).
function M.in_dark_wake()
  local res = kitchen.run_sync({ host = "local", timeout = 10, cmd = { "pmset", "-g", "systemstate" } })
  return M.dark_wake(res.code, res.stdout)
end

-- Run push(host), which raises on failure, on each of `hosts`, counting
-- stats.pushed and stats.failed and logging failures. per_ws (workspace id →
-- dashboard row; ws_of from M.hosts) gets { pushed = n } for each host's
-- workspaces, or { failed = "<last error>" } once a push there failed. Call
-- it once per payload with the same stats and per_ws to add them up.
function M.push_hosts(hosts, ws_of, push, stats, per_ws)
  for _, host in ipairs(hosts) do
    local ok, err = pcall(push, host)
    local row = per_ws[ws_of[host][1]] or {}
    if ok then
      stats.pushed = stats.pushed + 1
      if not row.failed then
        row.pushed = (row.pushed or 0) + 1
      end
    else
      stats.failed = stats.failed + 1
      kitchen.log("[" .. host .. "]", err)
      row = { failed = tostring(err):sub(1, 120) }
    end
    for _, id in ipairs(ws_of[host]) do
      per_ws[id] = row
    end
  end
end

-- A `pass` timer every config.interval_minutes (default opts.minutes) that
-- returns pass(manual)'s stats, and a `run` command for a pass now (manual =
-- true; while a pass runs it toasts opts.busy, by default "<plugin>: a pass
-- is already running"). Returns the timer.
-- opts = { pass, minutes, desc, first_delay, run_desc, busy }
function M.schedule(opts)
  local manual = false -- the next pass was asked for with <plugin>.run
  -- The kitchen runs it on schedule and never starts one while another runs.
  local timer = kitchen.every("pass", math.max(1, tonumber(kitchen.config.interval_minutes) or opts.minutes) * 60, function()
    local was_manual = manual
    manual = false
    return opts.pass(was_manual)
  end, { desc = opts.desc, first_delay = opts.first_delay })

  kitchen.command("run", function()
    manual = true
    if not timer:run() then
      manual = false
      kitchen.notify(opts.busy or (kitchen.name .. ": a pass is already running"))
    end
  end, { desc = opts.run_desc })
  return timer
end

-- The token syncs' schedule: M.schedule every 5 minutes by default, and a
-- `new-hosts` poll that starts a pass within 10 s of a devbox workspace
-- opening, not at the next pass: a tab opened there before the tokens would
-- come up logged out. Each host counts once per load (so a box that can't be
-- reached doesn't start a pass every tick), and a reload counts every host as
-- new.
-- opts = { pass, desc, run_desc, first_delay }
function M.sync_schedule(opts)
  local tried = {} -- host → true once a pass of this load has started with it
  local timer = M.schedule {
    minutes = 5,
    desc = opts.desc,
    first_delay = opts.first_delay,
    run_desc = opts.run_desc,
    pass = function(was_manual)
      for _, host in ipairs((M.hosts(kitchen.workspaces()))) do
        tried[host] = true
      end
      return opts.pass(was_manual)
    end,
  }

  kitchen.every("new-hosts", 10, function()
    for _, host in ipairs((M.hosts(kitchen.workspaces()))) do
      if not tried[host] then
        timer:run() -- false while a pass runs; then the next tick asks again
        return { new_host = host }
      end
    end
    return {}
  end, { desc = "start a pass when a devbox workspace opens", first_delay = opts.first_delay + 15 }) -- after the first pass
end

return M
