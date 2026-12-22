-- The Project is the queue. One local pass on the Mac, including after wake.
local cfg = kitchen.config
if not cfg.project or cfg.project == "" or not cfg.owner_email or cfg.owner_email == "" or #(cfg.workspaces or {}) == 0 then
  return {}
end

local util = require("kitchen.util")
local warn = util.warner(true)
local dir = package.path:match("^(.-)/lua/%?%.lua")

local function pass()
  if #kitchen.workspaces() == 0 or util.in_dark_wake() then
    return { skipped = "no workspaces or dark wake" }
  end
  local res = kitchen.run_sync({
    host = "local", cmd = { "/usr/bin/python3", "-I", dir .. "/dispatch.py" },
    stdin = kitchen.json.encode(cfg), timeout = 720,
  })
  local ok, stats = pcall(kitchen.json.decode, res.stdout)
  if not ok or type(stats) ~= "table" or res.code ~= 0 then
    warn("pass", res.timed_out and "scan timed out; check the tab before retrying" or "could not run dispatch.py")
    return { error = "scan failed" }
  end
  warn("pass", stats.error)
  warn("uncertain", stats.uncertain > 0 and "unconfirmed start; check the dispatch ledger and tabs" or nil)
  if stats.started > 0 then
    kitchen.notify("Computer: opened " .. stats.started .. " Kitchen tab(s)")
  end
  if stats.failed > 0 then
    kitchen.notify("Computer: " .. stats.failed .. " dispatch(es) refused; check the local ledger", "warn")
  end
  return stats
end

local timer = kitchen.every("pass", math.max(15, tonumber(cfg.interval_seconds) or 30), pass,
  { first_delay = 2, desc = "Read the private Computer inbox" })
kitchen.command("run", function()
  if not timer:run() then
    kitchen.notify("Computer: a scan is already running")
  end
end, { desc = "Check the Computer inbox now" })

return {}
