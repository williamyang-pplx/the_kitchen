-- teammates/proto: the plugin's pure logic (no kitchen.* side effects), so the
-- Rust tests can load it with a stub `kitchen`. init.lua does the I/O.

local M = {}

-- Tools a session.ask fork may not use, as kitchen-core's ask.rs READ_ONLY.
M.READ_ONLY = "Edit Write NotebookEdit"
-- Put before a question to a fork of a session (after ask.rs SIDE_QUESTION).
M.SIDE_QUESTION = "[A side question from a Perplexity teammate, asked in a fork of this session. "
  .. "Your session will not see it. Answer the question, then stop: do not go on with your task, "
  .. "and do not change any files.]\n\n"
M.SEEN_MAX = 500
-- Polls a tab must be missing from a non-empty workspace list before it counts as closed.
M.CLOSED_AFTER = 5
-- Idle this long (s) counts as a finished turn even when the last reply line is a tool call.
M.QUIET_TURN_S = 30
-- How far back in a transcript to look (bytes), as kitchen-core's trace.rs MODEL_TAIL.
M.TRANSCRIPT_TAIL = 4000000

local function starts(s, prefix)
  return type(s) == "string" and s:sub(1, #prefix) == prefix
end

-- "agent/teammates/task_1" → "agent/teammates"; other addresses unchanged.
function M.root(addr)
  if starts(addr, "agent/") then
    return addr:match("^(agent/[^/]+)") or addr
  end
  return addr
end

-- "session/s_1" → "s_1"; a bare id passes through.
function M.sid(addr)
  if starts(addr, "session/") then
    return addr:sub(#"session/" + 1)
  end
  return addr
end

-- `s` as one single-quoted shell word.
local function q(s)
  return "'" .. tostring(s):gsub("'", "'\\''") .. "'"
end

function M.new_state()
  return { sessions = {}, shared = {}, pending = {}, inflight = {}, unsent = {}, seen = {} }
end

-- state.json text → state; bad or missing text gives an empty state.
function M.decode_state(text, decode)
  local s = M.new_state()
  if not text or text == "" then
    return s
  end
  local ok, got = pcall(decode, text)
  if not ok or type(got) ~= "table" then
    return s
  end
  for k in pairs(s) do
    if type(got[k]) == "table" then
      s[k] = got[k]
    end
  end
  return s
end

function M.seen(state, id)
  for _, v in ipairs(state.seen) do
    if v == id then
      return true
    end
  end
  return false
end

-- Call in the save that persists the message's effect.
function M.mark_seen(state, id)
  table.insert(state.seen, id)
  while #state.seen > M.SEEN_MAX do
    table.remove(state.seen, 1)
  end
end

-- The workspace in `workspaces` (kitchen.workspaces()) with this id, and whether
-- cfg.workspaces names it (by id or name).
function M.workspace(cfg, workspaces, ws_id)
  for _, ws in ipairs(workspaces or {}) do
    if ws.id == ws_id then
      for _, w in ipairs(cfg.workspaces or {}) do
        if w == ws.id or w == ws.name then
          return ws, true
        end
      end
      return ws, false
    end
  end
  return nil, false
end

-- The tab with this id and its workspace.
function M.find_tab(workspaces, tab_id)
  for _, ws in ipairs(workspaces or {}) do
    for _, t in ipairs(ws.tabs or {}) do
      if t.id == tab_id then
        return t, ws
      end
    end
  end
end

-- Whether `from` may do `op` ("start" | "send" | "ask" | "read" | "cancel") on a
-- session (`sess`, maybe nil) in tab `tab` of workspace `ws_id`. true, or false and why.
function M.allowed(op, from, sess, tab, ws_id, cfg, state, workspaces)
  local ws, opted = M.workspace(cfg, workspaces, ws_id)
  if not ws then
    return false, "unknown workspace " .. tostring(ws_id)
  end
  if not opted then
    return false, "workspace " .. ws.name .. " is not shared with teammates"
  end
  if op == "start" or op == "ask" or op == "read" then
    return true
  end
  if op == "send" or op == "cancel" then
    if sess and sess.origin and M.root(from) == sess.origin then
      return true
    end
    if tab and state.shared[tab] then
      return true
    end
    return false, "this session is read-only for " .. M.root(from)
  end
  return false, "unknown request " .. tostring(op)
end

local function header(env, sid)
  return ("[kitchen · message from %s · session %s · thread %s]"):format(env.from or "?", sid, env.thread or "?")
end

-- How a session's agent writes to the teammate before its turn ends.
M.REPLY_NOTE = "\n\n(Your reply goes back to the teammate when this turn ends. To write to it sooner, "
  .. "put the text in .kitchen/tabs/$KITCHEN_TAB_ID/teammates/outbox/<name>.md and run "
  .. "`kitchenctl plugin run teammates.send`.)"

-- The text typed into a session for a `send`.
function M.wrap(env, sid)
  return header(env, sid) .. "\n" .. ((env.body or {}).text or "") .. M.REPLY_NOTE
end

M.MARKER = "[kitchen session %s]"

-- The first prompt of a session a teammate started: the header, the marker that
-- finds its transcript, then the prompt.
function M.start_prompt(env, sid)
  return header(env, sid) .. "\n" .. M.MARKER:format(sid) .. "\n\n" .. ((env.body or {}).prompt or "") .. M.REPLY_NOTE
end

-- A running session record (s_ while running; t_ entries always).
local function live(sid, sess)
  return sess.tab and (starts(sid, "t_") or sess.status == "running")
end

-- What to do after a poll of kitchen.workspaces() at time `now` (s). Updates
-- each session's last_state, idle_since and missing; returns a list of actions:
--   { kind = "state", sid, state }    the agent's state changed (nil is unknown, never idle)
--   { kind = "turn", sid }            idle and armed: read its transcript
--   { kind = "closed", sid }          its tab is gone (CLOSED_AFTER polls of a non-empty list)
--   { kind = "deliver", entry }       a pending send whose agent's turn is over (or force_at passed)
function M.transitions(state, workspaces, now)
  local actions = {}
  local nonempty = #(workspaces or {}) > 0
  local busy = {} -- sid → a deliver is going or chosen this poll
  for _, e in ipairs(state.pending) do
    if e.sending then
      busy[e.sid] = true
    end
  end
  local sids = {}
  for sid in pairs(state.sessions) do
    table.insert(sids, sid)
  end
  table.sort(sids)
  for _, sid in ipairs(sids) do
    local sess = state.sessions[sid]
    if live(sid, sess) then
      local tab = M.find_tab(workspaces, sess.tab)
      if not tab then
        if nonempty then
          sess.missing = (sess.missing or 0) + 1
          if sess.missing == M.CLOSED_AFTER then
            table.insert(actions, { kind = "closed", sid = sid })
          end
        end
      else
        sess.missing = 0
        local st = tab.agent_state
        if st ~= nil and st ~= sess.last_state then
          sess.last_state = st
          if st == "idle" then
            sess.idle_since = now
          end
          table.insert(actions, { kind = "state", sid = sid, state = st })
        end
        if st == "idle" and sess.armed then
          table.insert(actions, { kind = "turn", sid = sid })
        end
      end
    end
  end
  for _, e in ipairs(state.pending) do
    local sess = state.sessions[e.sid]
    if not e.sending and not busy[e.sid] and sess and live(e.sid, sess) then
      local tab = M.find_tab(workspaces, sess.tab)
      local forced = (e.force_at or 0) > 0 and now >= e.force_at
      if tab and (forced or (tab.agent_state == "idle" and not sess.armed)) then
        busy[e.sid] = true
        table.insert(actions, { kind = "deliver", entry = e })
      end
    end
  end
  return actions
end

-- worktree → Claude Code's project folder name: every character that isn't an
-- ASCII letter or digit becomes "-" (kitchen-core trace.rs project_dir_name).
function M.project_dir(worktree)
  local w = worktree:gsub("/+$", "")
  local out = {}
  for _, c in utf8.codes(w) do
    local ch = utf8.char(c)
    out[#out + 1] = ch:match("^[%w]$") and c < 128 and ch or "-"
  end
  return table.concat(out)
end

-- Shell, run on the tab's host, printing the transcript's id, the assistant
-- lines of its tail, then "<<prs>>" and the tab's prs file. Finds the
-- transcript by claude_session, else by the marker, else the newest one. The
-- leading * in the folder glob covers macOS's /private prefix on /var and /tmp.
function M.transcript_sh(worktree, tab, claude_session, marker)
  local dir = '"$HOME"/.claude/projects/*' .. q(M.project_dir(worktree))
  return table.concat({
    'f=""',
    ("sid=%s; mark=%s"):format(q(claude_session or ""), q(marker or "")),
    '[ -n "$sid" ] && f=$(ls ' .. dir .. '/"$sid".jsonl 2>/dev/null | head -1)',
    '[ -z "$f" ] && [ -n "$mark" ] && f=$(grep -lF -- "$mark" ' .. dir .. "/*.jsonl 2>/dev/null | head -1)",
    '[ -z "$f" ] && f=$(ls -t ' .. dir .. "/*.jsonl 2>/dev/null | head -1)",
    'if [ -n "$f" ]; then basename "$f" .jsonl; tail -c ' .. M.TRANSCRIPT_TAIL
      .. ' "$f" | grep -F \'"type":"assistant"\' | tail -n 400; else echo; fi',
    "echo '<<prs>>'",
    "cat " .. q(worktree .. "/.kitchen/tabs/" .. tab .. "/prs") .. " 2>/dev/null",
    "true",
  }, "\n")
end

-- transcript_sh's output → { claude_session, reply = { uuid, text, pending_tool } | nil, prs }.
-- The reply is the last non-sidechain assistant message with text (its text
-- blocks joined); pending_tool says the last assistant line is a tool call.
function M.parse_transcript(out, decode)
  local head, prs_text = out:match("^(.-)\n?<<prs>>\n?(.*)$")
  head = head or out
  local lines = {}
  for line in (head .. "\n"):gmatch("([^\n]*)\n") do
    lines[#lines + 1] = line
  end
  local result = { claude_session = nil, reply = nil, prs = {} }
  local first = (lines[1] or ""):match("^%s*(.-)%s*$")
  if first ~= "" then
    result.claude_session = first
  end
  local entries = {}
  for i = 2, #lines do
    local ok, e = pcall(decode, lines[i])
    if ok and type(e) == "table" and e.type == "assistant" and e.isSidechain ~= true and type(e.message) == "table" then
      entries[#entries + 1] = e
    end
  end
  local last_text_id, last_uuid, pending_tool
  for _, e in ipairs(entries) do
    local has_text, has_tool = false, false
    for _, block in ipairs(type(e.message.content) == "table" and e.message.content or {}) do
      if block.type == "text" and type(block.text) == "string" and block.text ~= "" then
        has_text = true
      elseif block.type == "tool_use" then
        has_tool = true
      end
    end
    if has_text then
      last_text_id, last_uuid = e.message.id or e.uuid, e.uuid
    end
    pending_tool = has_tool
  end
  if last_text_id then
    local parts = {}
    for _, e in ipairs(entries) do
      if (e.message.id or e.uuid) == last_text_id then
        for _, block in ipairs(type(e.message.content) == "table" and e.message.content or {}) do
          if block.type == "text" and type(block.text) == "string" then
            parts[#parts + 1] = block.text
          end
        end
        last_uuid = e.uuid or last_uuid
      end
    end
    result.reply = { uuid = last_uuid, text = table.concat(parts, "\n\n"), pending_tool = pending_tool or false }
  end
  for line in (prs_text or ""):gmatch("[^\n]+") do
    local pr = line:match("^%s*(.-)%s*$")
    if pr ~= "" then
      result.prs[#result.prs + 1] = pr
    end
  end
  return result
end

-- argv and stdin for a read-only fork of `claude_session` answering `question`.
-- The question goes on stdin, never argv (a leading "-" would read as a flag).
function M.ask_job(claude_session, question)
  return {
    "claude", "-p", "--output-format", "text", "--disallowedTools", M.READ_ONLY,
    "--resume", claude_session, "--fork-session", "--no-session-persistence",
  }, M.SIDE_QUESTION .. question
end

-- The s_ session running in a tab, else "t_<tab>".
function M.tab_sid(state, tab)
  for sid, sess in pairs(state.sessions) do
    if starts(sid, "s_") and sess.tab == tab and sess.status == "running" then
      return sid
    end
  end
  return "t_" .. tab
end

-- The directory the plugin publishes: opted-in workspaces and their tabs.
function M.directory(cfg, state, workspaces, node)
  local out = { node = node, workspaces = {} }
  for _, ws in ipairs(workspaces or {}) do
    local _, opted = M.workspace(cfg, workspaces, ws.id)
    if opted then
      local sessions = {}
      for _, t in ipairs(ws.tabs or {}) do
        local sid = M.tab_sid(state, t.id)
        local sess = state.sessions[sid]
        local access = "read"
        if state.shared[t.id] then
          access = "shared"
        elseif sess and sess.origin then
          access = "owner"
        end
        sessions[#sessions + 1] = {
          session = sid, tab = t.id, title = t.title, state = t.agent_state, branch = t.branch,
          origin = sess and sess.origin or nil, access = access,
        }
      end
      out.workspaces[#out.workspaces + 1] = {
        id = ws.id, name = ws.name, repo = ws.repo_path, host = ws.host, sessions = sessions,
      }
    end
  end
  return out
end

-- sid → { sid, tab, workspace, host, worktree, sess } for a running s_ session
-- or a t_<tab> of a live tab in an opted-in workspace (its record is created on
-- demand; the caller saves). nil when there is none.
function M.resolve(state, workspaces, cfg, sid)
  if starts(sid, "s_") then
    local sess = state.sessions[sid]
    if not sess or sess.status ~= "running" then
      return nil
    end
    local tab, ws = M.find_tab(workspaces, sess.tab)
    if not tab then
      return nil
    end
    return { sid = sid, tab = tab.id, workspace = ws.id, host = ws.host, worktree = tab.worktree, sess = sess }
  end
  if starts(sid, "t_") then
    local tab, ws = M.find_tab(workspaces, sid:sub(3))
    if not tab or not select(2, M.workspace(cfg, workspaces, ws.id)) then
      return nil
    end
    local owner = M.tab_sid(state, tab.id)
    if owner ~= sid then
      return M.resolve(state, workspaces, cfg, owner)
    end
    local sess = state.sessions[sid]
    if not sess then
      sess = { tab = tab.id }
      state.sessions[sid] = sess
    end
    sess.workspace, sess.host, sess.worktree = ws.id, ws.host, tab.worktree
    return { sid = sid, tab = tab.id, workspace = ws.id, host = ws.host, worktree = tab.worktree, sess = sess }
  end
  return nil
end

-- A reply to request `req` (to its sender, on its thread). `from` is the
-- address the request was sent to.
function M.reply(req, kind, body, id)
  return { id = id, from = req.to, to = M.root(req.from), thread = req.thread, kind = kind, body = body }
end

-- An event of session `sid`, to whoever it reports to.
function M.event(sess, sid, kind, body, id)
  return { id = id, from = "session/" .. sid, to = sess.reply_to, thread = sess.thread, kind = kind, body = body }
end

-- An outbox file → { to = "agent/…" | nil, thread = id | nil, text }, or nil and why.
-- Optional header lines ("to: agent/teammates", "thread: thr_…") end at a "---" line.
function M.parse_outbox(text)
  local head, body = text:match("^(.-)\n%-%-%-[ \t]*\n(.*)$")
  local m = { text = body or text }
  if head then
    for line in (head .. "\n"):gmatch("([^\n]*)\n") do
      local key, value = line:match("^%s*(%a+)%s*:%s*(.-)%s*$")
      if key == "to" then
        m.to = value
      elseif key == "thread" then
        m.thread = value
      elseif line:match("%S") then
        return nil, "header lines are 'to:' and 'thread:', then a '---' line"
      end
    end
  end
  m.text = m.text:gsub("^%s+", ""):gsub("%s+$", "")
  if m.text == "" then
    return nil, "the message is empty"
  end
  if m.to and not m.to:match("^agent/[%w._-]+") then
    return nil, "to: must be an agent/<name> address"
  end
  return m
end

-- Shell printing each file in the tab's outbox as "<<file NAME>>" + its text,
-- oldest first (sent/, last-result.txt and *.tmp skipped).
function M.outbox_sh(worktree, tab)
  return table.concat({
    "cd " .. q(M.outbox_dir(worktree, tab)) .. " 2>/dev/null || exit 0",
    "ls -1tr | while IFS= read -r f; do",
    '  [ -f "$f" ] || continue',
    '  case "$f" in last-result.txt|*.tmp) continue ;; esac',
    "  printf '<<file %s>>\\n' \"$f\"; cat -- \"$f\"; printf '\\n'",
    "done",
  }, "\n")
end

function M.outbox_dir(worktree, tab)
  return worktree .. "/.kitchen/tabs/" .. tab .. "/teammates/outbox"
end

-- outbox_sh's output → { { name, text }, … }.
function M.split_outbox(out)
  local s, marks, pos = "\n" .. out, {}, 1
  while true do
    local a, b, name = s:find("\n<<file ([^\n]-)>>\n", pos)
    if not a then
      break
    end
    marks[#marks + 1] = { a = a, b = b, name = name }
    pos = b + 1
  end
  local files = {}
  for i, m in ipairs(marks) do
    local stop = marks[i + 1] and (marks[i + 1].a - 1) or #s
    files[#files + 1] = { name = m.name, text = s:sub(m.b + 1, stop) }
  end
  return files
end

return M
