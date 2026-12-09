-- teammates: Perplexity Teammates and Computer ↔ kitchen sessions, through a
-- broker (PROTOCOL.md).
--
-- The first bundled plugin with its own script: a python bridge
-- (bin/bridge.py) holds the broker connection, because a long-poll with a
-- disk spool doesn't fit in Lua callbacks. This file turns the envelopes the
-- bridge delivers into kitchenctl calls (start, send, ask, read, cancel) and
-- posts the sessions' events back: state changes, the agent's reply when a
-- turn ends, closed tabs. Off until broker_url is set.

local proto = require("proto")
local util = require("kitchen.util")
local cfg = kitchen.config
local json = kitchen.json
local q = util.q

local POLL_S = 2 -- agent-state checks: deliveries, turn ends, closed tabs
local WAIT_S = 25 -- the bridge's long-poll (Computer's limits, PROTOCOL.md)
local ASK_TIMEOUT_S = 900
local CREATE_TIMEOUT_S = 300 -- tab.create makes a worktree, maybe over ssh
local DIRECTORY_S = 60 -- republish this often even when nothing changed
local QUIET_TOOL_S = 600 -- idle this long ends a turn whose last line is a tool call (an interrupt)

-- The plugin's folder: the host puts "<dir>/lua/?.lua" first on package.path.
local DIR = package.path:match("^(.-)/lua/%?%.lua")
local STATE_DIR = (os.getenv("KITCHEN_STATE_DIR") or (os.getenv("HOME") .. "/.kitchen")) .. "/teammates"
local STATE_FILE = STATE_DIR .. "/state.json"

local function enabled()
  return type(cfg.broker_url) == "string" and cfg.broker_url ~= ""
end

local function new_id(prefix)
  return ("%s_%08x%04x"):format(prefix, math.random(0, 0x7fffffff), math.random(0, 0xffff))
end

local function read_file(path)
  local f = io.open(path, "r")
  if not f then
    return nil
  end
  local text = f:read("a")
  f:close()
  return text
end

-- Loaded when the bridge first starts (see start_up), so an unconfigured
-- plugin, or one in a kitchen with no workspaces (the Rust tests), touches no files.
local state = nil

local function save()
  local tmp = STATE_FILE .. ".tmp"
  local f = io.open(tmp, "w")
  if not f then
    kitchen.log("teammates: can't write " .. tmp)
    return
  end
  f:write(json.encode(state))
  f:close()
  os.rename(tmp, STATE_FILE)
end

local bridge = { proc = nil, buf = "", connected = false, detail = "off", spooled = 0, dead = 0,
                 next_start = 0, backoff = 2, warned = false }
local last_directory, last_directory_at = nil, 0
local on_line -- forward: a line from the bridge
local render_dashboard -- forward: this plugin's dashboard sections

local function bridge_write(obj)
  return bridge.proc ~= nil and bridge.proc:write(json.encode(obj) .. "\n")
end

-- Queue `env` until the bridge says it is spooled (`posted`); a bridge restart
-- writes every unsent envelope again, and the broker drops repeated ids.
local function post(env)
  env.id = env.id or new_id("msg")
  table.insert(state.unsent, env)
  save()
  bridge_write({ op = "post", msg = env })
end

local function ack(id)
  bridge_write({ op = "ack", id = id })
end

local function fail(req, err)
  kitchen.log(("teammates: %s %s from %s: %s"):format(tostring(req.kind), tostring(req.id), tostring(req.from), err))
  post(proto.reply(req, "error", { request = req.id, error = err }))
end

-- Keep one bridge running while broker_url is set; restart it with backoff.
local start_up -- forward: load the state and report work a restart cut short

local function ensure_bridge()
  if not enabled() or #kitchen.workspaces() == 0 then
    return false
  end
  if not state then
    start_up()
  end
  if bridge.proc then
    return true
  end
  if os.time() < bridge.next_start then
    return false
  end
  local started = os.time()
  bridge.buf, bridge.detail = "", "starting"
  bridge.proc = kitchen.spawn({
    sh = "export PATH=" .. cfg.path .. ':"$PATH"; exec python3 ' .. q(DIR .. "/bin/bridge.py")
      .. " --broker " .. q(cfg.broker_url) .. " --node " .. q(cfg.node)
      .. " --spool " .. q(STATE_DIR .. "/spool") .. " --token-command " .. q(cfg.token_command)
      .. " --wait " .. WAIT_S .. " --skill " .. q(DIR .. "/skill/SKILL.md"),
    on_stdout = function(chunk)
      bridge.buf = bridge.buf .. chunk
      while true do
        local line, rest = bridge.buf:match("^([^\n]*)\n(.*)$")
        if not line then
          break
        end
        bridge.buf = rest
        if line ~= "" then
          on_line(line)
        end
      end
    end,
    on_stderr = function(chunk)
      kitchen.log((chunk:gsub("%s+$", "")))
    end,
    on_exit = function(code)
      bridge.proc, bridge.connected = nil, false
      bridge.detail = "bridge exited (" .. tostring(code) .. ")"
      if os.time() - started > 60 then
        bridge.backoff = 2
      end
      bridge.next_start = os.time() + bridge.backoff
      bridge.backoff = math.min(bridge.backoff * 2, 60)
    end,
  })
  for _, env in ipairs(state.unsent) do
    bridge_write({ op = "post", msg = env })
  end
  last_directory = nil
  return true
end

-- `kitchenctl --json rpc <method> <params>` without blocking the plugin thread;
-- cb(result) or cb(nil, why). The tab ids are unset so tab.create adds no handoff note.
local function kctl(method, params, cb, timeout)
  kitchen.run({
    sh = "export PATH=" .. cfg.path .. ':"$PATH"; unset KITCHEN_TAB_ID KITCHEN_WORKSPACE_ID; exec kitchenctl --json rpc '
      .. q(method) .. " " .. q(json.encode(params)),
    timeout = timeout or 30,
  }, function(res)
    if res.code ~= 0 then
      cb(nil, util.why(res))
      return
    end
    local ok, v = pcall(json.decode, res.stdout)
    cb(ok and type(v) == "table" and v or {})
  end)
end

local function marker_of(sid)
  return sid:sub(1, 2) == "s_" and proto.MARKER:format(sid) or nil
end

-- Read the transcript of session `sid` (in tab `tab` of workspace `ws`); cb(parsed) or cb(nil, why).
local function read_transcript(sid, sess, tab, host, cb)
  local cached = sid:sub(1, 2) == "s_" and sess.claude_session or nil
  kitchen.run({ sh = proto.transcript_sh(tab.worktree, tab.id, cached, marker_of(sid)), host = host, timeout = 60 },
    function(res)
      if res.code ~= 0 then
        cb(nil, util.why(res))
        return
      end
      local t = proto.parse_transcript(res.stdout, json.decode)
      if t.claude_session and sid:sub(1, 2) == "s_" then
        sess.claude_session = t.claude_session
      end
      cb(t)
    end)
end

-- Session `sid` is idle and armed: post its reply when its turn is really over.
local checking = {}
local function check_turn(sid)
  local sess = state.sessions[sid]
  local tab, ws = proto.find_tab(kitchen.workspaces(), sess.tab)
  if checking[sid] or not tab then
    return
  end
  checking[sid] = true
  read_transcript(sid, sess, tab, ws.host, function(t, why)
    checking[sid] = nil
    sess = state.sessions[sid]
    if not sess or not sess.armed then
      return
    end
    if not t then
      kitchen.log("teammates: transcript of " .. sid .. ": " .. why)
      return
    end
    local idle_for = os.time() - (sess.idle_since or os.time())
    local reply = t.reply
    local new = reply ~= nil and reply.uuid ~= sess.last_reply and reply.text ~= ""
    if new and (not reply.pending_tool or idle_for >= QUIET_TOOL_S) then
      sess.last_reply, sess.armed = reply.uuid, false
      if sess.reply_to then
        post(proto.event(sess, sid, "turn", { text = reply.text, prs = t.prs }))
      end
      save()
    elseif not new and idle_for >= proto.QUIET_TURN_S then
      sess.armed = false -- nothing came of it (the message didn't start a turn)
      save()
    end
  end)
end

-- A read-only fork of the session answers req.body.question.
local function run_ask(req, r)
  local function done(err, text)
    state.inflight[req.id] = nil
    if err then
      fail(req, err)
    else
      post(proto.reply(req, "answer", { request = req.id, text = text }))
    end
    save()
  end
  local tab = proto.find_tab(kitchen.workspaces(), r.tab)
  if not tab then
    return done("the tab is gone")
  end
  read_transcript(r.sid, r.sess, tab, r.host, function(t, why)
    if not t or not t.claude_session then
      return done("no Claude Code session found in that tab" .. (why and (": " .. why) or ""))
    end
    local argv, stdin = proto.ask_job(t.claude_session, (req.body or {}).question or "")
    local words = {}
    for _, a in ipairs(argv) do
      words[#words + 1] = q(a)
    end
    local path = r.host == "local" and (cfg.path .. ":") or ""
    kitchen.run({
      sh = "export PATH=" .. path .. '"$HOME/.local/bin:$PATH"; exec ' .. table.concat(words, " "),
      host = r.host, cwd = r.worktree, stdin = stdin, timeout = ASK_TIMEOUT_S,
    }, function(res)
      if res.code ~= 0 then
        done("the question failed: " .. util.why(res))
      else
        done(nil, (res.stdout:gsub("%s+$", "")))
      end
    end)
  end)
end

local function first_line(text, n)
  local line = (text or ""):match("^%s*([^\n]*)") or ""
  return #line > n and (line:sub(1, n - 1) .. "…") or line
end

local function start_session(env)
  local body = env.body or {}
  local sid = body.session
  local ws_id = (env.to or ""):match("^kitchen/[^/]+/(.+)$")
  local function refuse(err)
    fail(env, err)
    proto.mark_seen(state, env.id)
    save()
    ack(env.id)
  end
  if type(sid) ~= "string" or not sid:match("^s_%w+$") then
    return refuse("bad session id")
  end
  if state.sessions[sid] then
    return ack(env.id) -- a redelivery; startup reports a start a restart cut short
  end
  local workspaces = kitchen.workspaces()
  local ok, why = proto.allowed("start", env.from, nil, nil, ws_id, cfg, state, workspaces)
  if not ok then
    return refuse(why)
  end
  if body.branch and body.main_checkout then
    return refuse("branch and main_checkout don't go together")
  end
  local before = {}
  for _, ws in ipairs(workspaces) do
    for _, t in ipairs(ws.tabs or {}) do
      before[t.id] = true
    end
  end
  local sess = { status = "creating", start_id = env.id, workspace = ws_id, origin = proto.root(env.from),
                 reply_to = proto.root(env.reply_to or env.from), thread = env.thread }
  state.sessions[sid] = sess
  proto.mark_seen(state, env.id)
  save()
  kctl("tab.create", {
    workspace = ws_id, prompt = proto.start_prompt(env, sid), focus = false,
    title = "⇄ " .. first_line(body.title or body.prompt, 40), branch = body.branch,
    main_checkout = body.main_checkout and true or nil,
  }, function(r, err)
    if not r or not r.id then
      state.sessions[sid] = nil
      fail(env, "could not start the session: " .. (err or "no tab"))
    elseif before[r.id] then
      state.sessions[sid] = nil -- tab.create reopened a tab already on that branch
      fail(env, "branch " .. tostring(body.branch) .. " is already open in a kitchen tab")
    else
      local ws = proto.workspace(cfg, kitchen.workspaces(), ws_id)
      sess.status, sess.tab, sess.worktree, sess.branch = "running", r.id, r.worktree, r.branch
      sess.host, sess.armed, sess.missing, sess.idle_since = ws and ws.host or "local", true, 0, os.time()
      post(proto.event(sess, sid, "started", { tab = r.id, worktree = r.worktree, branch = r.branch, host = sess.host }))
    end
    save()
    ack(env.id)
  end, CREATE_TIMEOUT_S)
end

-- One envelope from the broker. Its id is marked seen in the save that
-- persists its effect, then acked; a redelivery of a seen id is only acked.
local function on_deliver(env)
  if type(env) ~= "table" or not env.id then
    return
  end
  if proto.seen(state, env.id) then
    return ack(env.id)
  end
  local kind, body = env.kind, env.body or {}
  local function finish()
    proto.mark_seen(state, env.id)
    save()
    ack(env.id)
  end
  if kind == "start" then
    return start_session(env)
  end
  local workspaces = kitchen.workspaces()
  local r = proto.resolve(state, workspaces, cfg, proto.sid(env.to or ""))
  if not r then
    fail(env, "no such session: it was closed, or its workspace isn't shared with teammates")
    return finish()
  end
  local ok, why = proto.allowed(kind, env.from, r.sess, r.tab, r.workspace, cfg, state, workspaces)
  if not ok then
    fail(env, why)
    return finish()
  end
  if kind == "send" then
    r.sess.reply_to, r.sess.thread = proto.root(env.reply_to or env.from), env.thread
    table.insert(state.pending, { env = env, sid = r.sid, sending = false,
                                  force_at = body.interrupt and (os.time() + 1) or 0 })
    if body.interrupt then
      kctl("tab.send_key", { tab = r.tab, keys = { "Escape" } }, function() end)
    end
    return finish()
  elseif kind == "ask" then
    state.inflight[env.id] = { id = env.id, kind = env.kind, from = env.from, to = env.to, thread = env.thread }
    finish()
    return run_ask(env, r)
  elseif kind == "read" then
    kctl("tab.read_screen", { tab = r.tab, scrollback = math.floor(tonumber(body.scrollback) or 200) }, function(res, err)
      if not res then
        fail(env, "could not read the screen: " .. err)
      else
        post(proto.reply(env, "answer", { request = env.id, text = res.text or "" }))
      end
    end)
    return finish()
  elseif kind == "cancel" then
    kctl("tab.send_key", { tab = r.tab, keys = { "Escape" } }, function(res, err)
      if not res then
        fail(env, "could not stop the turn: " .. err)
      else
        post(proto.reply(env, "answer", { request = env.id, text = "stopped" }))
      end
    end)
    return finish()
  end
  fail(env, "unknown kind " .. tostring(kind))
  finish()
end

on_line = function(line)
  local ok, m = pcall(json.decode, line)
  if not ok or type(m) ~= "table" then
    kitchen.log("teammates: a bridge line that isn't JSON")
    return
  end
  if m.op == "deliver" then
    local fine, err = pcall(on_deliver, m.msg)
    if not fine then
      kitchen.log("teammates: delivering " .. tostring((m.msg or {}).id) .. ": " .. tostring(err))
    end
  elseif m.op == "posted" then
    for i, env in ipairs(state.unsent) do
      if env.id == m.id then
        table.remove(state.unsent, i)
        save()
        break
      end
    end
  elseif m.op == "status" then
    bridge.connected, bridge.detail = m.connected == true, tostring(m.detail or "")
    bridge.spooled, bridge.dead = tonumber(m.spooled) or 0, tonumber(m.dead) or 0
    if bridge.detail:sub(1, 4) == "auth" then
      if not bridge.warned then
        bridge.warned = true
        kitchen.notify("teammates: the broker refused this kitchen's token (" .. bridge.detail .. ")", "warn")
      end
    elseif bridge.connected then
      bridge.warned = false
    end
  end
end

-- Type a pending message into its session.
local function deliver(e)
  local sess = state.sessions[e.sid]
  e.sending = true
  kctl("tab.send", { tab = sess.tab, text = proto.wrap(e.env, e.sid), enter = true }, function(r, err)
    e.sending = false
    if not r then
      kitchen.log("teammates: delivering to " .. e.sid .. ": " .. err)
      return
    end
    for i, x in ipairs(state.pending) do
      if x == e then
        table.remove(state.pending, i)
        break
      end
    end
    sess.armed, sess.idle_since = true, os.time()
    save()
  end)
end

-- The directory (the bridge adds the skill), when it changed or every DIRECTORY_S.
local function publish_directory()
  if not bridge.proc then
    return
  end
  local d = json.encode(proto.directory(cfg, state, kitchen.workspaces(), cfg.node))
  if d ~= last_directory or os.time() - last_directory_at >= DIRECTORY_S then
    if bridge.proc:write('{"op":"directory","directory":' .. d .. "}\n") then
      last_directory, last_directory_at = d, os.time()
    end
  end
end

local function on_closed(sid)
  local sess = state.sessions[sid]
  if sess.reply_to then
    post(proto.event(sess, sid, "closed", {}))
  end
  state.sessions[sid] = nil
  for i = #state.pending, 1, -1 do
    if state.pending[i].sid == sid then
      table.remove(state.pending, i)
    end
  end
end

kitchen.every("poll", POLL_S, function()
  ensure_bridge()
  if not state then
    return {}
  end
  local changed = false
  for _, a in ipairs(proto.transitions(state, kitchen.workspaces(), os.time())) do
    changed = true
    local sid = a.sid or a.entry.sid
    local sess = state.sessions[sid]
    if a.kind == "state" and sess.reply_to then
      if a.state == "needs-you" then
        kctl("tab.read_screen", { tab = sess.tab, scrollback = 40 }, function(r)
          post(proto.event(sess, sid, "state", { state = a.state, screen = r and r.text or nil }))
        end)
      else
        post(proto.event(sess, sid, "state", { state = a.state }))
      end
    elseif a.kind == "turn" then
      check_turn(sid)
    elseif a.kind == "closed" then
      on_closed(sid)
    elseif a.kind == "deliver" then
      deliver(a.entry)
    end
  end
  if changed then
    save()
  end
  publish_directory()
  for _, ws_id in ipairs(kitchen.dashboard.showing()) do
    render_dashboard(ws_id)
  end
  local running = 0
  for sid in pairs(state.sessions) do
    if sid:sub(1, 2) == "s_" then
      running = running + 1
    end
  end
  return { sessions = running, pending = #state.pending, unsent = #state.unsent }
end, { desc = "teammates: deliver messages, report turns, publish the directory", first_delay = 3 })

kitchen.command("share", function(ctx)
  if not state then
    kitchen.notify("teammates: off (broker_url is not set)", "warn")
    return
  end
  if not ctx.tab then
    kitchen.notify("teammates: run this in a tab", "warn")
    return
  end
  state.shared[ctx.tab] = (not state.shared[ctx.tab]) or nil
  save()
  kitchen.notify(state.shared[ctx.tab] and "teammates may now send to this tab"
    or "this tab is read-only for teammates again")
end, { desc = "let teammates send to this tab (toggle)" })

-- A kitchen agent's messages: post every file in its tab's teammates outbox.
-- `to:` names the teammate; without it the message goes to whoever the
-- session reports to. Posted files move to outbox/sent/, and
-- outbox/last-result.txt says what happened (the agent sees no toast).
kitchen.command("send", function(ctx)
  local workspaces = kitchen.workspaces()
  local tab, ws = proto.find_tab(workspaces, ctx.tab or "")
  local function result(text, level)
    kitchen.notify("teammates: " .. text, level)
    if tab then
      kitchen.run({ sh = "mkdir -p " .. q(proto.outbox_dir(tab.worktree, tab.id)) .. " && printf '%s\\n' "
        .. q(text) .. " > " .. q(proto.outbox_dir(tab.worktree, tab.id) .. "/last-result.txt"), host = ws.host })
    end
  end
  if not tab then
    kitchen.notify("teammates: run this from a kitchen tab", "warn")
    return
  end
  if not state then
    return result("off: broker_url is not set", "warn")
  end
  if not select(2, proto.workspace(cfg, workspaces, ws.id)) then
    return result("workspace " .. ws.name .. " is not shared with teammates", "warn")
  end
  local dir = proto.outbox_dir(tab.worktree, tab.id)
  kitchen.run({ sh = proto.outbox_sh(tab.worktree, tab.id), host = ws.host, timeout = 30 }, function(res)
    if res.code ~= 0 then
      return result("could not read the outbox: " .. util.why(res), "error")
    end
    local r = proto.resolve(state, kitchen.workspaces(), cfg, proto.tab_sid(state, tab.id))
    if not r then
      return result("this tab is gone", "error")
    end
    local sent, problems = {}, {}
    for _, f in ipairs(proto.split_outbox(res.stdout)) do
      local m, err = proto.parse_outbox(f.text)
      local to = m and proto.root(m.to or r.sess.reply_to or "")
      if not m then
        problems[#problems + 1] = f.name .. ": " .. err
      elseif to == "" then
        problems[#problems + 1] = f.name .. ": no recipient: add a 'to: agent/<name>' line, then '---'"
      else
        -- The tab's agent wrote first, so that teammate may answer it.
        r.sess.origin = r.sess.origin or to
        r.sess.reply_to = r.sess.reply_to or to
        local thread = m.thread or (to == r.sess.reply_to and r.sess.thread or nil)
        post({ from = "session/" .. r.sid, to = to, thread = thread, kind = "message", body = { text = m.text } })
        sent[#sent + 1] = f.name
      end
    end
    save()
    if #sent > 0 then
      local words = {}
      for _, name in ipairs(sent) do
        words[#words + 1] = q(name)
      end
      kitchen.run({ sh = "cd " .. q(dir) .. " && mkdir -p sent && mv -f -- " .. table.concat(words, " ") .. " sent/",
                    host = ws.host })
    end
    if #sent == 0 and #problems == 0 then
      return result("the outbox is empty (" .. dir .. ")", "warn")
    end
    local text = ("sent %d message%s"):format(#sent, #sent == 1 and "" or "s")
    if #problems > 0 then
      text = text .. "; kept " .. table.concat(problems, "; ")
    end
    result(text, #problems > 0 and "warn" or "info")
  end)
end, { desc = "send this tab's teammates outbox", remote = true })

-- Dashboard: the broker link and this workspace's teammate sessions.
local shown = {} -- ws id → what was last drawn
render_dashboard = function(ws_id)
  if not state then
    return
  end
  local workspaces = kitchen.workspaces()
  local ws, opted = proto.workspace(cfg, workspaces, ws_id)
  if not ws then
    return
  end
  local link = { title = "Teammates", note = opted and "this workspace is shared" or "this workspace is not shared",
    rows = {
      { label = "broker", value = bridge.connected and "connected" or bridge.detail, mark = not bridge.connected },
      { label = "waiting to send", value = tostring(bridge.spooled + #state.unsent) },
    } }
  if bridge.dead > 0 then
    table.insert(link.rows, { label = "rejected by the broker", value = tostring(bridge.dead), mark = true })
  end
  local sections = { link }
  local rows = {}
  for _, t in ipairs(ws.tabs or {}) do
    local sid = proto.tab_sid(state, t.id)
    local sess = state.sessions[sid]
    if sess and (sess.origin or sess.reply_to) or state.shared[t.id] then
      local who = sess and (sess.origin or sess.reply_to) or "shared"
      rows[#rows + 1] = { label = t.title, value = who .. " · " .. (t.agent_state or "no report yet"),
                          mark = t.agent_state == "needs-you" }
    end
  end
  if #rows > 0 then
    sections[#sections + 1] = { title = "Teammate sessions", rows = rows }
  end
  local key = json.encode(sections)
  if shown[ws_id] ~= key then
    shown[ws_id] = key
    kitchen.dashboard.set(ws_id, sections)
  end
end

kitchen.on("dashboard", function(ev)
  if ev.open then
    shown[ev.workspace] = nil
    render_dashboard(ev.workspace)
  end
end)

start_up = function()
  kitchen.run_sync({ sh = "mkdir -p " .. q(STATE_DIR) })
  state = proto.decode_state(read_file(STATE_FILE), json.decode)
  -- Work a restart cut short: report it, so the teammate can retry.
  for id, req in pairs(state.inflight) do
    fail(req, "interrupted by a kitchen restart; ask again")
    state.inflight[id] = nil
  end
  for sid, sess in pairs(state.sessions) do
    if sess.status == "creating" then
      post({ from = "kitchen/" .. cfg.node, to = sess.reply_to, thread = sess.thread, kind = "error",
             body = { request = sess.start_id, error = "the start was interrupted by a kitchen restart; "
               .. "a tab may exist; start again" } })
      state.sessions[sid] = nil
    end
  end
  for _, e in ipairs(state.pending) do
    e.sending = false
  end
  save()
end

kitchen.on("stop", function()
  if state then
    save()
  end
  if bridge.proc then
    bridge.proc:close() -- stdin EOF: the bridge exits; the host kills it after 0.5 s
  end
end)

return proto
