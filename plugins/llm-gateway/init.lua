-- llm-gateway: every interval_seconds, keep the llm-api gateway on `box`
-- reachable at 127.0.0.1:<port> on the mac and on every devbox with an open
-- workspace, so one OpenCode provider (baseURL http://127.0.0.1:<port>/…)
-- works on every host.
--
-- A pass:
--   1. starts `devbox resume` for each paused Services host, including `box`
--      if it is in Services. The next pass picks up newly running hosts;
--   2. on the box, starts `gateway` in tmux session `llm-gateway` unless
--      http://127.0.0.1:<port>/health answers;
--   3. on the mac and every other devbox that is up (a paused one is left
--      paused and skipped), starts `devbox forward <box> <port>` in tmux
--      session `llm-gateway-forward` unless /health answers there, and copies
--      the box's token_file there when it differs.
-- The forwards are ssh connections into the box, which the devbox platform
-- counts as activity, so they also keep the box from pausing for idleness.
-- The sessions run on each host's default tmux socket, not the kitchen's, so
-- they outlive the kitchen and a plugin reload; a pass only replaces one
-- whose /health stopped answering.
--
-- No pass runs in a dark wake: the mac sleeps again within seconds.
-- The token never reaches a log, a toast or the dashboard.

local M = {}

local util = require("kitchen.util")
local q, shell_path, why = util.q, util.shell_path, util.why
local warn = util.warner(true)

local GATEWAY_SESSION, FORWARD_SESSION = "llm-gateway", "llm-gateway-forward"
local LOG_DIR = '"$HOME/.local/state"'
local REMOTE_PATH = '$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin'

-- A script that runs `cmd` in tmux session `session`, logging to
-- ~/.local/state/<session>.log, unless /health on `port` answers. It prints
-- "up" or "started", or fails with the log's tail on stderr.
function M.ensure_sh(port, session, cmd)
  local log = LOG_DIR .. "/" .. session .. ".log"
  return table.concat({
    "health() { curl -sf -m 3 http://127.0.0.1:" .. math.floor(port) .. "/health >/dev/null; }",
    "if health; then echo up; exit 0; fi",
    "tmux kill-session -t " .. q(session) .. " 2>/dev/null",
    "mkdir -p " .. LOG_DIR,
    "tmux new-session -d -s " .. q(session) .. " " .. q("exec " .. cmd .. " >>" .. log .. " 2>&1") .. " || exit 1",
    "i=0; while [ $i -lt 30 ]; do sleep 0.5; health && { echo started; exit 0; }; i=$((i+1)); done",
    'echo "no answer on 127.0.0.1:' .. math.floor(port) .. ': $(tail -n 3 ' .. log .. ' 2>/dev/null | tr "\\n" " ")" >&2',
    "exit 1",
  }, "\n")
end

-- A script that writes its stdin to `path` (mode 600) when it differs;
-- prints "same" or "updated".
function M.token_sh(path)
  local p = shell_path(path)
  return "umask 077; t=$(cat); mkdir -p \"$(dirname " .. p .. ')"; '
    .. '[ "$(cat ' .. p .. ' 2>/dev/null)" = "$t" ] && echo same || { printf %s "$t" > ' .. p .. " && echo updated; }"
end

-- The hosts that get a forward: the mac and every devbox with an open
-- workspace, except `box` itself and boxes `status` (name → devbox status)
-- says are not up (a paused box refuses ssh); a host the list lacks is tried.
-- Returns them and how many were skipped.
function M.forward_hosts(workspaces, box, status)
  local hosts, skipped = { "local" }, 0
  for _, h in ipairs((util.hosts(workspaces))) do
    local st = status[h]
    if h == box then
      -- the gateway itself
    elseif st == nil or st == "running" or st == "degraded" then
      table.insert(hosts, h)
    else
      skipped = skipped + 1
    end
  end
  return hosts, skipped
end

local function run(host, sh, opts)
  local prefix = host == "local" and (kitchen.config.path or "") or REMOTE_PATH
  local spec = { host = host, sh = "export PATH=" .. prefix .. ':"$PATH"; ' .. sh, timeout = 60 }
  for k, v in pairs(opts or {}) do
    spec[k] = v
  end
  return kitchen.run_sync(spec)
end

-- name → status of every devbox (`devbox --json list`), or nil and why.
local function statuses()
  local res = run("local", "devbox --json list", { timeout = 30 })
  local ok, list = pcall(kitchen.json.decode, res.code == 0 and res.stdout or "")
  if not ok or type(list) ~= "table" then
    return nil, "devbox list: " .. why(res)
  end
  local status = {}
  for _, b in ipairs(list) do
    status[b.name] = b.status
  end
  return status
end

-- A resume can span several passes. Don't block the gateway or start a second
-- job for another workspace on the same host.
local resuming = {}
local function resume_services(workspaces, status)
  for _, ws in ipairs(workspaces) do
    local host = ws.host
    if ws.service and host ~= "local" and not resuming[host] then
      local key = "resume:" .. host
      if status[host] == "paused" then
        resuming[host] = true
        kitchen.run({
          host = "local", timeout = 600,
          sh = 'export PATH=' .. (kitchen.config.path or "") .. ':"$PATH"; devbox resume ' .. q(host) .. ' -y',
        }, function(r)
          resuming[host] = nil
          if r.code == 0 then
            warn(key, nil)
            kitchen.notify(kitchen.name .. ": resumed " .. host)
          else
            warn(key, "devbox resume " .. host .. ": " .. why(r))
          end
        end)
      elseif status[host] == "running" or status[host] == "degraded" then
        warn(key, nil)
      end
    end
  end
end

function M.pass()
  if util.in_dark_wake() then
    return { skipped = "dark wake" }
  end
  local c = kitchen.config
  local box, port = c.box, tonumber(c.port) or 8788
  local workspaces = kitchen.workspaces()
  local all, err = statuses()
  warn("list", err)
  if not all then
    return { skipped = "devbox list failed" }
  end
  resume_services(workspaces, all)
  local _, ws_of = util.hosts(workspaces)
  if not ws_of[box] then
    return { skipped = "no " .. box .. " workspace" }
  end
  local status = all[box]
  local stats, per_ws = { box = status or "unknown", gateway = "?", forwards = 0, failed = 0 }, {}
  if status ~= "running" and status ~= "degraded" then
    if resuming[box] then
      stats.box = "resuming"
    elseif status ~= "paused" then
      warn("box", box .. " is " .. stats.box)
    end
    return stats
  end
  warn("box", nil)

  local res = run(box, M.ensure_sh(port, GATEWAY_SESSION, c.gateway))
  if res.code ~= 0 then
    warn("gateway", "the gateway on " .. box .. " is down: " .. why(res))
    stats.gateway = "down"
    return stats
  end
  warn("gateway", nil)
  stats.gateway = res.stdout:match("%a+")
  local tok = run(box, "cat " .. shell_path(c.token_file))
  local token = tok.code == 0 and tok.stdout or nil
  warn("token", token == nil and ("can't read " .. c.token_file .. " on " .. box .. ": " .. why(tok)) or nil)

  local forward ="devbox forward " .. q(box) .. " " .. math.floor(port) .. " -y"
  local hosts, skipped = M.forward_hosts(workspaces, box, all)
  stats.paused = skipped
  for _, host in ipairs(hosts) do
    local row
    local r = run(host, M.ensure_sh(port, FORWARD_SESSION, forward))
    if r.code == 0 then
      stats.forwards = stats.forwards + 1
      row = { forward = r.stdout:match("%a+") }
      warn("forward:" .. host, nil)
    else
      stats.failed = stats.failed + 1
      row = { forward = "failed" }
      warn("forward:" .. host, "no forward to " .. box .. " on " .. host .. ": " .. why(r))
    end
    if token then
      local t = run(host, M.token_sh(c.token_file), { stdin = token })
      row.token = t.code == 0 and t.stdout:match("%a+") or "failed"
    end
    for _, id in ipairs(ws_of[host] or {}) do
      per_ws[id] = row
    end
  end
  return stats, per_ws
end

local interval = math.max(30, tonumber(kitchen.config.interval_seconds) or 60)
local timer = kitchen.every("pass", interval, M.pass, { desc = "resume Services devboxes and keep the llm-api gateway and its forwards up", first_delay = 15 })
kitchen.command("run", function()
  if not timer:run() then
    kitchen.notify(kitchen.name .. ": a pass is already running")
  end
end, { desc = "check the llm-api gateway and its forwards now" })

return M
