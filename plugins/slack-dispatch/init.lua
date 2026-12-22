-- A tab supplies only the answer. The listener owns the Slack destination.
local M = {}
local q = require("kitchen.util").q
local cfg = kitchen.config

-- Open each component relative to the previous directory, without following
-- symlinks from the checkout. Don't block on a FIFO or read an unbounded file.
local reader = [[
import os, stat, sys
fd = os.open('.', os.O_RDONLY | os.O_DIRECTORY)
for name in ('.kitchen', 'tabs', sys.argv[1], 'slack-dispatch'):
    fd = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
fd = os.open('reply.txt', os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
if not stat.S_ISREG(os.fstat(fd).st_mode):
    sys.exit(1)
with os.fdopen(fd, 'rb') as f:
    data = f.read(2049)
if len(data) > 2048 or not data.decode('utf-8').strip():
    sys.exit(1)
sys.stdout.buffer.write(data)
]]

local function current(ctx)
  local listener, tab = false, false
  if not cfg.listener_host or cfg.listener_host == "" or cfg.listener_host == "local" then
    return false
  end
  for _, ws in ipairs(kitchen.workspaces()) do
    if ws.service and ws.host == cfg.listener_host then
      listener = true
    end
    if ws.id == ctx.workspace and ws.host == ctx.host then
      for _, t in ipairs(ws.tabs or {}) do
        if t.id == ctx.tab and t.worktree == ctx.worktree then
          tab = true
        end
      end
    end
  end
  return listener and tab
end

function M.read_reply(ctx, done)
  if not current(ctx) then
    return done(nil, "check the tab and listener_host Services workspace")
  end
  kitchen.run({ host = ctx.host, cwd = ctx.worktree, cmd = { "python3", "-I", "-c", reader, ctx.tab }, timeout = 30 }, function(r)
    if r.code ~= 0 or r.timed_out then
      return done(nil, "expected a plain UTF-8 reply.txt (1–2048 bytes) in this tab's slack-dispatch folder")
    end
    done(r.stdout)
  end)
end

function M.submit(ctx, text)
  if not current(ctx) then
    return kitchen.notify("slack-dispatch: tab or listener changed; reply kept", "warn")
  end
  kitchen.run({
    host = cfg.listener_host, timeout = 30, stdin = text,
    sh = 'exec "$HOME/.local/bin/kitchen-slack-dispatch" reply ' .. q(ctx.workspace) .. " " .. q(ctx.tab),
  }, function(r)
    if r.code == 0 and not r.timed_out then
      kitchen.notify("slack-dispatch: reply queued")
    else
      kitchen.notify("slack-dispatch: reply not confirmed; check the listener and retry reply.txt", "warn")
    end
  end)
end

kitchen.command("reply", function(ctx)
  M.read_reply(ctx, function(text, err)
    if not text then
      return kitchen.notify("slack-dispatch: " .. err, "warn")
    end
    M.submit(ctx, text)
  end)
end, { desc = "Return this dispatched tab's short answer", remote = true })

return M
