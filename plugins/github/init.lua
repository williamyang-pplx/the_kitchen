-- github: review a PR in the tab you're in. Paste its link into ⌘⇧P: the PR
-- head is checked out detached in <repo>-kitchen-pr-<N> (no tab, no agent)
-- and the tab's viewer shows its diff against the PR's base, with the PR's
-- review comments under their lines; ⌘M … ⌘Enter posts a comment (or a
-- reply, on a line that has one) to the PR. Each PR viewed gets a ⌘⇧P entry
-- (github.pr_<N>) to show it again; github.own_changes shows the tab's own
-- worktree again. ⌥S lists the PRs in the tab's $KITCHEN_PRS_FILE, one
-- section per stack, then the PRs opened in the tab with ⌘⇧P; an open PR's
-- row has a check once its code owners approved it, and GitHub's yellow
-- merge-queue icon while it is in a merge queue (GitHub's, or Trunk's).
-- Atop the viewer's file list, the PR's reviewers and their state (a team's
-- members, whom to ping, on hover), the required checks that block its merge
-- (first, while it is queued, where it is in the queue), its labels, a
-- comment bubble on each changed file with unresolved review threads (not
-- outdated; their number when there are 2 or more), a Description row (the PR's description) and a Comments row below it (⌥K
-- from the first file: its thread, comments and review summaries), rendered
-- as on GitHub; the thread is re-read every 15 s while either is shown. ⌘M there posts to
-- the thread; \ap, \aa and \au fill the box with an Atlantis command, and
-- the box suggests each project's plan / apply from Atlantis's latest
-- comments. Comments draw as GitHub's cards (pictures, roles, Atlantis
-- status, reactions as their emoji; a comment's smiley or a pill reacts).
-- On a highlighted review thread (one under the cursor's line), x resolves
-- it, u unresolves it and yy copies its link; yy also copies a Comments-page
-- entry's link. ⌘⇧L picks a label to add to or remove from the shown PR, and
-- ⌘⇧O opens it in Chrome, keeping the kitchen in front (both: in the ⌥S
-- menu, the row under the cursor). The menu's query asks every row only
-- what a row shows, and the file list's details only for the PR on screen:
-- 1 GraphQL point even for 40 PRs. When GitHub refuses a call for a rate
-- limit, the reads it does on its own (the menu, the Comments poll) pause
-- for 2 minutes, doubling up to 30 while the refusals go on; a reply saying
-- fewer than 1,000 points are left pauses them for 2 minutes too.

local M = {}

-- Re-read a PR's comments when a file opens and they're older than this.
local REFRESH = 60
-- Re-list a repo's labels for ⌘⇧L when the list is older than this.
local LABELS_REFRESH = 600

-- The PRs whose worktrees the viewer has shown, by "<host>:<worktree path>"
-- (a repo can be a workspace both here and on a devbox). A tab's own
-- worktree is in it while ⌥S last found it live, with the PR's `branch`.
local prs = {} -- key → { slug, n, branch, where, threads, at, files = {path → file}, drafts = {path → items}, posts, watch_until }

-- PRs opened with ⌘⇧P, by tab id: { [tab] = { n, … } } (in memory; a reload forgets them).
local viewed = {}

-- "https://github.com/o/r/pull/12/changes", "github.com/o/r/pull/12", "o/r#12"
function M.parse(text)
  local owner, repo, n = text:match("github%.com/([%w_.-]+)/([%w_.-]+)/pull/(%d+)")
  if not owner then
    owner, repo, n = text:match("^%s*([%w_.-]+)/([%w_.-]+)#(%d+)%s*$")
  end
  if owner then
    return owner .. "/" .. repo, tonumber(n)
  end
end

local q = require("kitchen.util").q

local function why(res)
  local text = (res.stderr or "") .. " " .. (res.stdout or "")
  return (text:gsub("%s+", " "):gsub("^ ", ""):gsub(" $", ""))
end

-- GitHub's rate limits ------------------------------------------------------

-- Every gh call on this mac, the agents' on the devboxes too, spends one
-- per-user budget. While GitHub refuses it for a rate limit, the reads the
-- kitchen does on its own (the PR menu, the Comments page's poll) pause: for
-- BACKOFF seconds after the first refusal, twice as long after each refusal
-- that follows a pause, up to BACKOFF_MAX. Any call that works ends the
-- pause. A reply that says fewer than LOW_BUDGET points are left pauses
-- them too, for SLOW seconds, before GitHub ever refuses. What you do
-- yourself (open, post, label, react) still asks GitHub.
local BACKOFF = 120
local BACKOFF_MAX = 1800
local LOW_BUDGET = 1000
local SLOW = 120
local limit = { till = 0, wait = 0 } -- paused until os.time() `till`; the pause's length

-- Whether gh's result `res` is GitHub refusing a call for a rate limit
-- (GraphQL's or REST's, primary or secondary).
function M.rate_limited(res)
  return res.code ~= 0 and why(res):lower():find("rate limit", 1, true) ~= nil
end

-- Whether background reads are paused at `now`.
function M.paused(now)
  return now < limit.till
end

-- What GitHub answered at `now`: a rate-limit refusal starts the pause, or
-- doubles it when it came after the last one ended (a refusal of a call
-- made before the pause started changes nothing), and says so; a call that
-- worked ends it.
function M.note_limit(res, now)
  if M.rate_limited(res) then
    if now < limit.till then
      return
    end
    limit.wait = math.min(limit.wait > 0 and limit.wait * 2 or BACKOFF, BACKOFF_MAX)
    limit.till = now + limit.wait
    kitchen.notify("GitHub rate limit: the kitchen stops reading PRs until " .. os.date("%H:%M", limit.till), "warn")
  elseif res.code == 0 then
    limit.till, limit.wait = 0, 0
  end
end

-- What a reply's `rateLimit` said is left (`remaining`, or nil) at `now`:
-- under LOW_BUDGET, background reads pause for SLOW seconds (the rate-limit
-- pause, without its toast or doubling). Called after M.note_limit, which
-- ends a pause on any answer that worked.
function M.note_budget(remaining, now)
  if type(remaining) == "number" and remaining < LOW_BUDGET then
    limit.till = math.max(limit.till, now + SLOW)
  end
end

-- Run gh with `args` on this mac; `cb` gets its result. With
-- `opts.background` (a read the kitchen does on its own), while rate-limit
-- reads are paused it isn't run: `cb` gets { code = 1, paused = true }.
local function gh(args, cb, opts)
  if opts and opts.background and M.paused(os.time()) then
    return cb({ code = 1, stdout = "", stderr = "", paused = true })
  end
  local quoted = {}
  for i, a in ipairs(args) do
    quoted[i] = q(a)
  end
  local sh = "export PATH=" .. (kitchen.config.path or "") .. ':"$PATH"; gh ' .. table.concat(quoted, " ")
  kitchen.run({ sh = sh, host = "local", timeout = 30 }, function(res)
    M.note_limit(res, os.time())
    cb(res)
  end)
end

local function basename(path)
  return (path:gsub("/+$", ""):match("[^/]+$"))
end

-- The PR whose view `f` ({host, worktree}: a viewer file or ctx.viewer) is
-- in: its worktree is <repo>-kitchen-pr-<N> beside a GitHub workspace's repo
-- on the same host (rebuilt from the name, so it survives a plugin reload),
-- or a tab's worktree ⌥S found live (forgotten on a reload until ⌥S).
function M.pr_of(f)
  local key = f.host .. ":" .. f.worktree
  if prs[key] then
    return prs[key]
  end
  local repo, n = basename(f.worktree):match("^(.+)%-kitchen%-pr%-(%d+)$")
  for _, w in ipairs(repo and kitchen.workspaces() or {}) do
    if w.host == f.host and w.github_slug and basename(w.repo_path) == repo then
      prs[key] = { slug = w.github_slug, n = tonumber(n), where = { host = f.host, worktree = f.worktree }, files = {}, drafts = {}, posts = {} }
      return prs[key]
    end
  end
end

-- The kitchen.view spec that shows PR `n` (gh's `info`) in tab `tab`: its
-- head detached in <repo>-kitchen-pr-<n>, diffed against its base. An open
-- PR's base is its base branch (`dflt` if gh names none). A merged or closed
-- PR's is the commit GitHub froze as its base (`baseRefOid`), so it shows the
-- diff it had on GitHub: its parent in a stack may since have been squashed
-- into main, and its base branch deleted. With the commits GitHub reports
-- (`headRefOid`, `baseRefOid`) the fetch is skipped when they are already here.
function M.view(tab, n, info, dflt)
  local rev = "refs/kitchen/pr/" .. n
  local spec = { tab = tab, rev = rev, name = "kitchen-pr-" .. n, fetch = { "+refs/pull/" .. n .. "/head:" .. rev } }
  local base_have
  if info.state ~= "OPEN" and info.baseRefOid then
    table.insert(spec.fetch, info.baseRefOid)
    spec.base = info.baseRefOid
    base_have = { rev = info.baseRefOid, commit = info.baseRefOid }
  else
    local b = info.baseRefName or dflt
    table.insert(spec.fetch, "+refs/heads/" .. b .. ":refs/remotes/origin/" .. b)
    spec.base = "origin/" .. b
    base_have = info.baseRefName and info.baseRefOid and { rev = "refs/remotes/origin/" .. b, commit = info.baseRefOid }
  end
  if info.headRefOid and base_have then
    spec.have = { { rev = rev, commit = info.headRefOid }, base_have }
  end
  return spec
end

local open

-- Show PR `slug#n` in tab `tab` of workspace `ws`, and add it to ⌘⇧P.
local function show(ws, tab, slug, n)
  kitchen.notify("opening " .. slug .. "#" .. n .. "…")
  viewed[tab] = viewed[tab] or {}
  if not M.contains(viewed[tab], n) then
    table.insert(viewed[tab], n)
  end
  gh({ "pr", "view", tostring(n), "-R", slug, "--json", "title,baseRefName,baseRefOid,headRefOid,state" }, function(res)
    local ok, info = pcall(kitchen.json.decode, res.code == 0 and res.stdout or "")
    if not (ok and type(info) == "table") then
      return kitchen.notify("couldn't read " .. slug .. "#" .. n .. ": " .. why(res), "error")
    end
    kitchen.view(M.view(tab, n, info, ws.default_branch or "main"))
    -- (picked from another tab, `open` checks that tab's repo again)
    local title = (info.title or "") ~= "" and info.title or ("PR #" .. n)
    kitchen.command("pr_" .. n, function(ctx)
      open({ text = slug .. "#" .. n, workspace = ctx.workspace, tab = ctx.tab })
    end, { desc = slug .. "#" .. n .. " " .. title })
  end)
end

-- A link typed into ⌘⇧P: ev = { text, workspace, tab, … } (the tab it was typed in).
function open(ev)
  local slug, n = M.parse(ev.text)
  if not slug then
    if ev.text:find("github%.com/") then
      kitchen.notify("not a pull request link: " .. ev.text, "warn")
    end
    return
  end
  for _, w in ipairs(kitchen.workspaces()) do
    if w.id == ev.workspace then
      if not (w.github_slug and w.github_slug:lower() == slug:lower()) then
        return kitchen.notify(slug .. "#" .. n .. " is in another repo: open it from a tab of a " .. slug .. " workspace", "error")
      end
      return show(w, ev.tab, slug, n)
    end
  end
end
kitchen.on("open", open)

-- The PR menu (⌥S) ----------------------------------------------------

function M.contains(list, x)
  for _, y in ipairs(list) do
    if y == x then
      return true
    end
  end
  return false
end

-- PR numbers in `lines` (the tab's PR list) that belong to `slug`: "123",
-- "#123", a PR link or "o/r#123". Others are skipped; first occurrence wins.
function M.list(lines, slug)
  local out = {}
  for _, line in ipairs(lines or {}) do
    local n = tonumber(line:match("^%s*#?(%d+)%s*$"))
    if not n then
      local s, m = M.parse(line)
      n = s and s:lower() == slug:lower() and m or nil
    end
    if n and not M.contains(out, n) then
      table.insert(out, n)
    end
  end
  return out
end

-- What a menu row shows: title, state, branches, +/−, the approval check
-- (the owners status or the review decision) and whether it is merging
-- (its queue entry, or a running Trunk check).
local ROW_FIELDS = "number title url state isDraft headRefName headRefOid baseRefName baseRefOid additions deletions reviewDecision"
  .. " mergeQueueEntry { state position estimatedTimeToMerge enqueuer { login } }"
local ROW_ROLLUP = "statusCheckRollup { contexts(first: 100) { nodes { ... on CheckRun { name status } } } }"

-- What the file list shows for the PR on screen: its description (M.description
-- reads its url, title, author, branches and +/−), review threads, labels,
-- reviewers (a team's members), and every check with whether it is required
-- (M.gates, which needs its state for M.merging). The team members are what
-- made asking this of every row cost 10 points for 40 PRs; for one it costs 1.
local DETAIL_FIELDS = "number title url body state isDraft baseRefName headRefName additions deletions author { login }"
  .. " mergeQueueEntry { state position estimatedTimeToMerge enqueuer { login } }"
  .. " reviewThreads(first: 100) { nodes { isResolved isOutdated path } }"
  .. " labels(first: 30) { nodes { name color description } }"
  .. " reviewRequests(first: 20) { nodes { asCodeOwner requestedReviewer {"
  .. " ... on User { login name } ... on Team { slug members(first: 100) { nodes { login name } } } } } }"
  .. " latestOpinionatedReviews(first: 20) { nodes { state author { login } } }"

local function named(s)
  return s ~= "" and s or nil
end

-- The commit status (on a PR's last commit) that says whether its code
-- owners approved it; unset or "": GitHub's review decision says.
local OWNERS = named(kitchen.config.owners_status)

local function gql_string(s)
  return '"' .. (s:gsub('[\\"]', "\\%0")) .. '"'
end

-- Every check on the last commit, and whether branch protection requires it
-- for PR %d (M.gates).
local ROLLUP = "statusCheckRollup { contexts(first: 100) { nodes {"
  .. " ... on CheckRun { name status conclusion isRequired(pullRequestNumber: %d) }"
  .. " ... on StatusContext { context state description isRequired(pullRequestNumber: %d) } } } }"

-- One GraphQL query for PRs `ns` of `slug`: each a light row aliased p<N>,
-- and, for `shown` (the PR on screen, or nil), its details aliased d<N>;
-- then what is left of the GraphQL budget. 1 point even for 40 PRs.
function M.query(slug, ns, shown)
  local owner, name = slug:match("^([^/]+)/(.+)$")
  local status = OWNERS and "status { owners: context(name: " .. gql_string(OWNERS) .. ") { state } } " or ""
  local parts = {}
  for _, n in ipairs(ns) do
    table.insert(parts, ("p%d: pullRequest(number: %d) { %s commits(last: 1) { nodes { commit { %s%s } } } }"):format(n, n, ROW_FIELDS, status, ROW_ROLLUP))
  end
  if shown then
    table.insert(parts, ("d%d: pullRequest(number: %d) { %s commits(last: 1) { nodes { commit { %s } } } }"):format(shown, shown, DETAIL_FIELDS, ROLLUP:format(shown, shown)))
  end
  return ('query { repository(owner: "%s", name: "%s") { %s } rateLimit { remaining } }'):format(owner, name, table.concat(parts, " "))
end

-- The check run a Trunk merge queue keeps running while the PR is in it,
-- e.g. "Trunk Merge Queue (main)" (ppl-ai/agi has no GitHub merge queue).
local QUEUE_CHECK = "^Trunk Merge Queue"

-- Whether context `c` (a check run or a commit status) is a merge queue's
-- own check. A commit status has no `name`.
local function is_queue_check(c)
  return (c.name or ""):find(QUEUE_CHECK) ~= nil
end

-- A check run's or commit status's state as a check's, as GitHub draws it:
-- passed (or skipped) done, failed failed, in progress running, and not
-- started yet (queued, waiting, or gone stale) queued. A pending commit
-- status has only its description to say it runs: Buildkite's "Build #12
-- started" (after "Build #12 scheduled"), "Stellar Code Review is running";
-- any other pending one is queued.
local function status_runs(c)
  local d = (c.description or ""):lower()
  return d:find("%f[%a]started%f[%A]") ~= nil or d:find("%f[%a]running%f[%A]") ~= nil or d:find("in progress", 1, true) ~= nil
end

local function gate_state(c)
  if c.status then -- a check run
    if c.status == "IN_PROGRESS" then
      return "running"
    elseif c.status ~= "COMPLETED" then
      return "queued"
    elseif ({ SUCCESS = true, NEUTRAL = true, SKIPPED = true })[c.conclusion or ""] then
      return "done"
    end
    return c.conclusion == "STALE" and "queued" or "failed"
  end
  if c.state == "SUCCESS" then
    return "done"
  elseif c.state == "PENDING" then
    return status_runs(c) and "running" or "queued"
  end
  return c.state == "EXPECTED" and "queued" or "failed"
end

-- The check runs and statuses on PR `p`'s last commit (GraphQL nodes).
local function contexts(p)
  local last = p.commits and p.commits.nodes and p.commits.nodes[1]
  local rollup = last and last.commit and last.commit.statusCheckRollup
  return rollup and rollup.contexts and rollup.contexts.nodes or {}
end

-- How GitHub's merge queue entry states read on the Checks row.
local QUEUE_STATES = {
  AWAITING_CHECKS = "queue checks running",
  MERGEABLE = "about to merge",
  LOCKED = "about to merge",
  UNMERGEABLE = "the queue can't merge it",
}

-- Trunk runs its queue check only on the submitted stack's tip.
local function trunk_check(p)
  for _, c in ipairs(contexts(p)) do
    if is_queue_check(c) and c.status ~= "COMPLETED" then
      return c.name
    end
  end
end

-- Whether open PR `p` (a GraphQL node) is in a merge queue, as its Checks
-- row: { label, note }, or nil. GitHub's queue gives its state, its place
-- ("#2 in the queue" while QUEUED), and in `note` who queued it and the
-- time left; Trunk's only says the PR is in its queue, its check's name in
-- `note`.
function M.merging(p)
  if p.state ~= "OPEN" then
    return nil
  end
  local e = p.mergeQueueEntry
  if type(e) == "table" then
    local where = e.state == "QUEUED" and e.position and ("#" .. e.position .. " in the queue") or QUEUE_STATES[e.state] or "in the queue"
    local note = {}
    if type(e.enqueuer) == "table" and e.enqueuer.login then
      table.insert(note, "queued by @" .. e.enqueuer.login)
    end
    if type(e.estimatedTimeToMerge) == "number" then
      table.insert(note, ("about %d min left"):format(math.ceil(e.estimatedTimeToMerge / 60)))
    end
    return { label = "merging · " .. where, note = table.concat(note, " · ") }
  end
  local check = trunk_check(p)
  if check then
    return { label = "merging · in the Trunk queue", note = check }
  end
  return nil
end

-- Drops a merge queue's own checks from `list`.
local function without_queue(list)
  local out = {}
  for _, c in ipairs(list) do
    if not is_queue_check(c) then
      table.insert(out, c)
    end
  end
  return out
end

-- The checks that keep open PR `p` (a GraphQL node) from merging, for the
-- viewer's file list: first, while it is in a merge queue, a merging row
-- (M.merging); then the required ones that failed, then those running,
-- then those queued, each { state, label = its name, note = its description }. Once
-- they all passed, one done row says so. A repo that requires no check
-- counts every check as required. A queue's own check is never one of them
-- (but a required one still means the repo requires checks).
function M.gates(p)
  local all = contexts(p)
  local required = {}
  for _, c in ipairs(all) do
    if c.isRequired then
      table.insert(required, c)
    end
  end
  local kind = "required "
  if #required == 0 then
    required, kind = all, ""
  end
  required = without_queue(required)
  local out = {}
  for _, state in ipairs({ "failed", "running", "queued" }) do
    for _, c in ipairs(required) do
      if gate_state(c) == state then
        table.insert(out, { state = state, label = c.name or c.context or "?", note = c.description or "" })
      end
    end
  end
  if #out == 0 and #required > 0 then
    local n = #required
    out[1] = { state = "done", label = (n == 1 and "the " .. kind .. "check" or "all " .. n .. " " .. kind .. "checks") .. " passed", note = "" }
  end
  local m = M.merging(p)
  if m then
    table.insert(out, 1, { state = "merging", label = m.label, note = m.note })
  end
  return out
end

-- How a reviewer is shown: "Paul Fryzel" (their GitHub name), else "@paulfryzel".
local function person(u)
  return (u.name or "") ~= "" and u.name or "@" .. u.login
end

-- The reviewers of PR `p` (a GraphQL node), as GitHub's Reviewers box lists
-- them, for the viewer's file list: { state, name, status, members }. The
-- teams and people asked to review wait (a team with its members, the
-- author left out, so you know whom to ping), then who approved (done) and
-- who asked for changes (needed).
function M.reviewers(p)
  local author = p.author and p.author.login
  local out = {}
  for _, r in ipairs(p.reviewRequests and p.reviewRequests.nodes or {}) do
    local rv = r.requestedReviewer or {}
    local status = "requested" .. (r.asCodeOwner and " · code owner" or "")
    if rv.slug then
      local members = {}
      for _, u in ipairs(rv.members and rv.members.nodes or {}) do
        if u.login ~= author then
          table.insert(members, person(u))
        end
      end
      table.insert(out, { state = "waiting", name = rv.slug, team = true, status = status, members = members })
    elseif rv.login then
      table.insert(out, { state = "waiting", name = "@" .. rv.login, status = status, members = {} })
    end
  end
  for _, rv in ipairs(p.latestOpinionatedReviews and p.latestOpinionatedReviews.nodes or {}) do
    local state = ({ APPROVED = "done", CHANGES_REQUESTED = "needed" })[rv.state]
    if state and rv.author and rv.author.login then
      local status = state == "done" and "approved" or "changes requested"
      table.insert(out, { state = state, name = "@" .. rv.author.login, status = status, members = {} })
    end
  end
  return out
end

-- Whether open PR `p` (a GraphQL node) has its code owners' approval: the
-- owners status passed, else GitHub's review decision is APPROVED.
function M.approved(p)
  if p.state ~= "OPEN" then
    return false
  end
  local last = p.commits and p.commits.nodes and p.commits.nodes[1]
  local owners = last and last.commit and last.commit.status and last.commit.status.owners
  if owners then
    return owners.state == "SUCCESS"
  end
  return p.reviewDecision == "APPROVED"
end

-- The labels of PR `p` (a GraphQL node, or gh's --json labels), A–Z, for
-- the viewer's file list: { name, color = "#rrggbb", description }.
function M.labels(p)
  local list = p.labels and (p.labels.nodes or p.labels) or {}
  local out = {}
  for _, l in ipairs(list) do
    if l.name then
      local color = (l.color or "") ~= "" and "#" .. l.color or ""
      table.insert(out, { name = l.name, color = color, description = l.description or "" })
    end
  end
  table.sort(out, function(a, b)
    return a.name:lower() < b.name:lower()
  end)
  return out
end

-- The unresolved, current review threads of PR `p` (a GraphQL node) per
-- file, for the bubbles on the viewer's changed files: { path, count }.
function M.unresolved(p)
  local t = p.reviewThreads
  local count = {}
  for _, n in ipairs(type(t) == "table" and t.nodes or {}) do
    if type(n.path) == "string" and n.isResolved ~= true and n.isOutdated ~= true then
      count[n.path] = (count[n.path] or 0) + 1
    end
  end
  local out = {}
  for path, n in pairs(count) do
    table.insert(out, { path = path, count = n })
  end
  return out
end

-- One menu row for PR `p` (a GraphQL node) under `section`, with its state
-- (open, draft, merging, merged, closed: the menu draws GitHub's icon for it), its
-- page (for ⌘⇧O), M.approved, M.reviewers, M.gates, M.unresolved and M.description. The open PR whose head is `branch` (checked out in the tab's worktree) is live:
-- that worktree against its parent (remember_live maps it to the PR, for its
-- review comments and ⌘M); every other PR is M.view's kitchen-pr-<N> checkout.
function M.is_live(p, branch)
  return p.state == "OPEN" and p.headRefName == branch
end

local function row(tab, p, d, section, place, branch, dflt)
  local live = M.is_live(p, branch)
  local detail = { p.baseRefName .. " ← " .. p.headRefName, ("+%d −%d"):format(p.additions or 0, p.deletions or 0) }
  if place then
    table.insert(detail, 1, place)
  end
  if live then
    table.insert(detail, "live")
  end
  local state = p.state == "OPEN" and (p.isDraft and "draft" or M.merging(p) and "merging" or "open") or (p.state or ""):lower()
  local view = live and { base = "origin/" .. p.baseRefName } or M.view(tab, p.number, p, dflt)
  view.tab = nil
  -- The file list's details (the PR's, as last fetched; none: empty).
  local x = d or {}
  return {
    section = section,
    label = "#" .. p.number .. " " .. (p.title or ""),
    detail = table.concat(detail, " · "),
    state = state ~= "" and state or nil,
    url = p.url,
    approved = M.approved(p),
    reviewers = p.state == "OPEN" and M.reviewers(x) or {},
    gates = p.state == "OPEN" and M.gates(x) or {},
    labels = M.labels(x),
    comments = M.unresolved(x),
    description = d and M.description(d) or nil,
    view = view,
  }
end

-- Trunk queues a stack up to the branch named in its check. Only mark
-- parents if the whole path to that branch is known, never a sibling.
local function queued_parents(listed, heads)
  local queued = {}
  for _, tip in ipairs(listed) do
    local check = tip.state == "OPEN" and not tip.isDraft and trunk_check(tip)
    local target = check and check:match("^Trunk Merge Queue %((.+)%)$")
    if target and tip.baseRefName ~= target then
      local path, p = {}, tip
      while p.baseRefName ~= target do
        local parent = heads[p.baseRefName]
        if type(parent) ~= "table" or parent.state ~= "OPEN" or parent.isDraft or path[parent.number] then
          break
        end
        if p.baseRefOid and parent.headRefOid and p.baseRefOid ~= parent.headRefOid then
          break
        end
        path[parent.number] = true
        p = parent
      end
      if p.baseRefName == target then
        for n in pairs(path) do
          queued[n] = true
        end
      end
    end
  end
  return queued
end

-- Menu entries: the stacks among `listed` (GraphQL nodes, in list order),
-- then `reviewing`. A stack is the PRs linked base → head, bottom first,
-- children in list order, under "<bottom base> ← <bottom head>"; stacks come
-- in the order of their first PR in the list. A cycle is cut where the walk
-- meets a PR it placed. `details`: each PR's details by number (the
-- on-screen PR's fresh, the others as last seen; nil: none); a PR without
-- any has no reviewers, checks, labels, comments or description.
function M.entries(tab, listed, reviewing, branch, dflt, details)
  details = details or {}
  local heads, children, order = {}, {}, {}
  for i, p in ipairs(listed) do
    -- Duplicate heads still connect the section but can't identify a unique parent.
    heads[p.headRefName] = heads[p.headRefName] and true or p
    children[p.baseRefName] = children[p.baseRefName] or {}
    table.insert(children[p.baseRefName], p)
    order[p.number] = i
  end
  local placed, stacks = {}, {}
  local function walk(root)
    local stack = {}
    local function go(p)
      if placed[p.number] then
        return
      end
      placed[p.number] = true
      table.insert(stack, p)
      for _, c in ipairs(children[p.headRefName] or {}) do
        go(c)
      end
    end
    go(root)
    table.insert(stacks, stack)
  end
  for _, p in ipairs(listed) do
    if not heads[p.baseRefName] then
      walk(p)
    end
  end
  for _, p in ipairs(listed) do
    if not placed[p.number] then
      walk(p) -- a cycle: no PR of it is a root
    end
  end
  local function first(stack)
    local min = math.huge
    for _, p in ipairs(stack) do
      min = math.min(min, order[p.number])
    end
    return min
  end
  table.sort(stacks, function(a, b)
    return first(a) < first(b)
  end)
  local queued = queued_parents(listed, heads)
  local out = {}
  for _, stack in ipairs(stacks) do
    local section = stack[1].baseRefName .. " ← " .. stack[1].headRefName
    for i, p in ipairs(stack) do
      local entry = row(tab, p, details[p.number], section, i .. "/" .. #stack, branch, dflt)
      if queued[p.number] then
        entry.state = "merging"
      end
      table.insert(out, entry)
    end
  end
  for _, p in ipairs(reviewing) do
    table.insert(out, row(tab, p, details[p.number], "Reviewing", nil, nil, dflt))
  end
  return out
end

-- Map the tab's worktree (`ev`, the views event) to its live PR among
-- `listed`, so ⌘M there posts to it and its comments show; drop a mapping
-- the worktree has left.
function M.remember_live(ev, slug, listed)
  if not (ev.host and ev.worktree) then
    return
  end
  local key = ev.host .. ":" .. ev.worktree
  local n
  for _, p in ipairs(listed) do
    if M.is_live(p, ev.branch) then
      n = p.number
      break
    end
  end
  local old = prs[key]
  if old and old.n == n and old.slug == slug then
    return
  end
  for _, file in pairs(old and old.files or {}) do
    kitchen.comments.clear(file)
  end
  prs[key] = n and { slug = slug, n = n, branch = ev.branch, where = { host = ev.host, worktree = ev.worktree }, files = {}, drafts = {}, posts = {} } or nil
end

-- Per tab: the last views event (to fetch its menu again after ⌘⇧L) and the
-- number of its newest menu query; an answer to an older query is dropped.
local asked = {} -- tab → { ev, seq }

-- Per tab: the last menu GitHub gave, sent again while it refuses us.
local last_menu = {} -- tab → entries

-- The details of each PR seen, by "<slug>#<n>": what its row shows until it
-- is on screen again (only the PR on screen has its details read).
local details_seen = {}

-- The PR number on screen in `ev` (a views event) for `slug`: a
-- <repo>-kitchen-pr-<N> checkout, or the tab's own worktree's live PR once
-- remember_live knows it; nil otherwise. (refresh_menu replays the last
-- event, whose viewer may since have moved on.)
function M.shown(ev, slug)
  local pr = type(ev.viewer) == "table" and ev.viewer.worktree and ev.host and M.pr_of({ host = ev.host, worktree = ev.viewer.worktree })
  return pr and pr.slug:lower() == slug:lower() and pr.n or nil
end

-- ⌥S: the tab's PR list, plus its ⌘⇧P PRs, into kitchen.views. Every path
-- ends in kitchen.views, so the menu stops saying "loading PRs…", unless a
-- newer query for the tab has started. While GitHub's rate limit pauses
-- reads (or refuses this one), the tab keeps its last menu. Every row is
-- read light; the PR on screen also gets its details (M.query). `force`: a
-- refresh you caused (a label, a comment), asked even while reads pause.
local function menu(ev, force)
  local seq = (asked[ev.tab] and asked[ev.tab].seq or 0) + 1
  asked[ev.tab] = { ev = ev, seq = seq }
  local function done(entries)
    if asked[ev.tab].seq ~= seq then
      return
    end
    last_menu[ev.tab] = entries
    kitchen.views({ tab = ev.tab, entries = entries })
  end
  local ws
  for _, w in ipairs(kitchen.workspaces()) do
    if w.id == ev.workspace then
      ws = w
    end
  end
  if not (ws and ws.github_slug) then
    return done({})
  end
  local slug = ws.github_slug
  local ns = M.list(ev.prs, slug)
  local rv = {}
  for _, n in ipairs(viewed[ev.tab] or {}) do
    if not M.contains(ns, n) then
      table.insert(rv, n)
    end
  end
  local all = {}
  for _, list in ipairs({ ns, rv }) do
    for _, n in ipairs(list) do
      table.insert(all, n)
    end
  end
  if #all == 0 then
    return done({})
  end
  local shown = M.shown(ev, slug)
  gh({ "api", "graphql", "-f", "query=" .. M.query(slug, all, shown) }, function(res)
    if res.paused or M.rate_limited(res) then
      return done(last_menu[ev.tab] or {})
    end
    -- gh exits 1 when one alias fails (a wrong number) but still prints the rest.
    local ok, body = pcall(kitchen.json.decode, res.stdout or "")
    local repo = ok and type(body) == "table" and type(body.data) == "table" and body.data.repository
    if type(repo) ~= "table" then
      kitchen.notify("couldn't read the tab's PRs: " .. why(res), "warn")
      return done({})
    end
    local function nodes(list)
      local out = {}
      for _, n in ipairs(list) do
        local p = repo["p" .. n]
        if type(p) == "table" then
          table.insert(out, p)
        end
      end
      return out
    end
    M.note_budget(type(body.data.rateLimit) == "table" and body.data.rateLimit.remaining or nil, os.time())
    if shown and type(repo["d" .. shown]) == "table" then
      details_seen[slug .. "#" .. shown] = repo["d" .. shown]
    end
    local details = {}
    for _, n in ipairs(all) do
      details[n] = details_seen[slug .. "#" .. n]
    end
    local listed = nodes(ns)
    M.remember_live(ev, slug, listed)
    done(M.entries(ev.tab, listed, nodes(rv), ev.branch, ws.default_branch or "main", details))
    -- The tab's own worktree is on screen and this answer just named its
    -- live PR: ask again now for its details, not at the next refresh.
    if not shown and M.shown(ev, slug) and asked[ev.tab].seq == seq then
      menu(ev, true)
    end
  end, { background = not force })
end
kitchen.on("views", menu)

-- Ask for tab `tab`'s menu again (after a label or a comment changed what
-- it shows), when it was asked for before.
local function refresh_menu(tab)
  if tab and asked[tab] then
    menu(asked[tab].ev, true)
  end
end

-- Review comments ---------------------------------------------------------

-- A PR's comments as the viewer draws them ---------------------------------

-- A JSON null (`kitchen.json.null`) as nil.
local function val(v)
  if v == kitchen.json.null then
    return nil
  end
  return v
end

-- The nodes of GraphQL connection `c` (or none).
local function nodes(c)
  return type(val(c)) == "table" and type(val(c.nodes)) == "table" and c.nodes or {}
end

-- GitHub's reactions, in its picker's order, and what they draw.
local REACTIONS = {
  { key = "THUMBS_UP", emoji = "👍" },
  { key = "THUMBS_DOWN", emoji = "👎" },
  { key = "LAUGH", emoji = "😄" },
  { key = "HOORAY", emoji = "🎉" },
  { key = "CONFUSED", emoji = "😕" },
  { key = "HEART", emoji = "❤️" },
  { key = "ROCKET", emoji = "🚀" },
  { key = "EYES", emoji = "👀" },
}
kitchen.reactions(REACTIONS)

-- Author associations as GitHub labels them.
local ASSOCIATIONS = {
  OWNER = "Owner",
  MEMBER = "Member",
  COLLABORATOR = "Collaborator",
  CONTRIBUTOR = "Contributor",
  FIRST_TIME_CONTRIBUTOR = "First-time contributor",
  FIRST_TIMER = "First-time contributor",
}

local ACTOR = "__typename login avatarUrl(size: 80)"
-- Reactions: only whether anyone gave each one, and whether you did. Who
-- reacted is left out: asking for the first reactors of every comment in
-- 100 review threads × 100 comments made GitHub price the query at 103 of
-- the 5,000 points an hour; without them it costs 1.
local POST = "id databaseId url author { " .. ACTOR .. " } authorAssociation body"
  .. " reactionGroups { content viewerHasReacted reactors { totalCount } }"

-- The GraphQL query for PR `n` of `slug`: who you are, its author, its
-- thread (the last 100 comments and reviews) and its review threads (the
-- first 100, each with its first 100 comments), with authors, roles and
-- reactions; then what is left of the GraphQL budget.
function M.thread_query(slug, n)
  local owner, name = slug:match("^([^/]+)/(.+)$")
  return "query { viewer { login avatarUrl(size: 80) } repository(owner: " .. gql_string(owner) .. ", name: " .. gql_string(name) .. ") {"
    .. " pullRequest(number: " .. n .. ") { author { login }"
    .. " comments(last: 100) { nodes { " .. POST .. " createdAt } }"
    .. " reviews(last: 100) { nodes { " .. POST .. " state submittedAt } }"
    .. " reviewThreads(first: 100) { nodes { id isResolved isOutdated path line originalLine startLine originalStartLine diffSide subjectType"
    .. " comments(first: 100) { nodes { " .. POST .. " createdAt } } } } } }"
    .. " rateLimit { remaining } }"
end

-- GraphQL actor `a` as a card's author: name, picture, bot.
function M.author(a)
  a = val(a)
  if type(a) ~= "table" then
    return { name = "ghost" }
  end
  return { name = a.login or "?", avatar = val(a.avatarUrl), bot = a.__typename == "Bot" }
end

-- GraphQL reaction groups as pills: GitHub's order, only those someone gave.
function M.reactions(groups)
  local by = {}
  for _, g in ipairs(val(groups) or {}) do
    by[g.content] = g
  end
  local out = {}
  for _, r in ipairs(REACTIONS) do
    local g = by[r.key]
    local reactors = g and val(g.reactors)
    if reactors and (reactors.totalCount or 0) > 0 then
      table.insert(out, { emoji = r.emoji, key = r.key, mine = val(g.viewerHasReacted) == true })
    end
  end
  return out
end

-- The status label an Atlantis comment's `projects` (M.atlantis_comment) get.
function M.status_label(projects)
  local seen = {}
  for _, p in ipairs(projects) do
    seen[p.state] = true
  end
  if seen["apply failed"] then
    return { text = "apply failed", tone = "danger" }
  elseif seen["plan failed"] then
    return { text = "plan failed", tone = "danger" }
  elseif seen["planned"] then
    return { text = "plan ready", tone = "success" }
  elseif seen["applied"] then
    return { text = "applied", tone = "success" }
  end
  return { text = "no changes" }
end

-- A post's labels: Author (the PR's), its association, and an Atlantis
-- comment's status.
function M.post_labels(node, pr_author)
  local out = {}
  local a = val(node.author)
  if type(a) == "table" and a.login == pr_author then
    table.insert(out, { text = "Author" })
  end
  local assoc = ASSOCIATIONS[val(node.authorAssociation) or ""]
  if assoc then
    table.insert(out, { text = assoc })
  end
  local projects = M.atlantis_comment(((val(node.body) or ""):gsub("\r\n", "\n")))
  if projects and #projects > 0 then
    table.insert(out, M.status_label(projects))
  end
  return out
end

-- GraphQL comment or review `node` as a card's post: author, time `at`,
-- `verb`, labels, reactions, and its node id to react with.
function M.post_of(node, verb, at, pr_author)
  return {
    author = M.author(node.author),
    at = val(at),
    verb = verb,
    labels = M.post_labels(node, pr_author),
    reactions = M.reactions(node.reactionGroups),
    react = val(node.id),
    url = val(node.url),
  }
end

-- How a review's state reads, and its badge.
local REVIEWS = {
  APPROVED = { "approved these changes", "approved" },
  CHANGES_REQUESTED = { "requested changes", "changes_requested" },
  COMMENTED = { "reviewed", "commented" },
  DISMISSED = { "dismissed a review", "dismissed" },
}

-- PR node `p`'s thread as kitchen.conversation entries, oldest first: its
-- comments and the reviews that have text.
function M.conversation(p)
  local pr_author = val(p.author) and p.author.login
  local all = {}
  for _, c in ipairs(nodes(p.comments)) do
    local e = M.post_of(c, "commented", c.createdAt, pr_author)
    e.id, e.body = c.id, ((val(c.body) or ""):gsub("\r\n", "\n"))
    table.insert(all, e)
  end
  for _, r in ipairs(nodes(p.reviews)) do
    local how = REVIEWS[r.state]
    if how and (val(r.body) or ""):find("%S") then
      local e = M.post_of(r, how[1], r.submittedAt, pr_author)
      e.id, e.body, e.review = r.id, r.body:gsub("\r\n", "\n"), how[2]
      table.insert(all, e)
    end
  end
  table.sort(all, function(a, b)
    if (a.at or "") ~= (b.at or "") then
      return (a.at or "") < (b.at or "")
    end
    return a.id < b.id
  end)
  return all
end

-- Review threads `threads` (GraphQL nodes) on `path` as kitchen.comments
-- items: one card per thread, headed by the lines it is on and labelled
-- Outdated / Resolved (those start collapsed), a row per comment; `slug`
-- for the #12 / @al / SHA links. Its id (the first comment's) is what a
-- reply goes to.
function M.items(threads, path, slug, pr_author)
  local out = {}
  for _, t in ipairs(threads or {}) do
    local list = nodes(t.comments)
    local root = list[1]
    if t.path == path and root then
      local outdated = t.isOutdated == true
      local line, last = val(t.line), val(t.line) or val(t.originalLine)
      local first = val(t.startLine) or val(t.originalStartLine)
      local sign = t.diffSide == "LEFT" and "-" or "+"
      local heading = (t.subjectType == "FILE" or not last) and "Comment on the file"
        or (first and first ~= last) and ("Comment on lines " .. sign .. first .. " to " .. sign .. last)
        or ("Comment on line " .. sign .. last)
      local tags = {}
      if outdated then
        table.insert(tags, { text = "Outdated", tone = "attention" })
      end
      if t.isResolved == true then
        table.insert(tags, { text = "Resolved", tone = "success" })
      end
      local item = M.post_of(root, nil, root.createdAt, pr_author)
      item.id = tostring(root.databaseId)
      item.line = (not outdated) and line or nil
      item.side = t.diffSide == "LEFT" and "old" or "new"
      item.title = "@" .. item.author.name .. " · " .. heading
      item.body = ((val(root.body) or ""):gsub("\r\n", "\n"))
      item.repo, item.dim, item.heading, item.tags = slug, outdated or t.isResolved == true, heading, tags
      item.collapsed = outdated or t.isResolved == true
      item.resolved = t.isResolved == true
      item.replies = {}
      for i = 2, #list do
        local r = M.post_of(list[i], nil, list[i].createdAt, pr_author)
        r.title, r.body = "@" .. r.author.name, ((val(list[i].body) or ""):gsub("\r\n", "\n"))
        table.insert(item.replies, r)
      end
      table.insert(out, item)
    end
  end
  return out
end

-- The gh api arguments that post `ev` (a viewer comment) at commit `sha`.
-- `file_level`: as a comment on the whole file (for lines outside the diff).
function M.post_args(slug, n, ev, sha, file_level)
  local args = { "api", "-X", "POST", "repos/" .. slug .. "/pulls/" .. n .. "/comments", "-f", "commit_id=" .. sha, "-f", "path=" .. ev.path }
  local function add(...)
    for _, a in ipairs({ ... }) do
      table.insert(args, a)
    end
  end
  if file_level then
    local quote = (ev.quote or ""):match("[^\n]*")
    add("-f", "subject_type=file", "-f", "body=**L" .. ev.line .. "**: `" .. quote .. "`\n\n" .. ev.text)
    return args
  end
  local side = function(s)
    return s == "old" and "LEFT" or "RIGHT"
  end
  add("-f", "body=" .. ev.text, "-F", "line=" .. ev.line, "-f", "side=" .. side(ev.side))
  if ev.start_line and not (ev.start_line == ev.line and ev.start_side == ev.side) then
    add("-F", "start_line=" .. ev.start_line, "-f", "start_side=" .. side(ev.start_side))
  end
  return args
end

local function render(pr)
  for path, file in pairs(pr.files) do
    local items = pr.review_threads and M.items(pr.review_threads, path, pr.slug, pr.author) or {}
    for _, d in ipairs(pr.drafts[path] or {}) do
      table.insert(items, d)
    end
    kitchen.comments.set(file, items)
  end
end

kitchen.on("file_opened", function(ev)
  local pr = M.pr_of(ev.file)
  if not pr then
    return
  end
  pr.files[ev.file.path] = ev.file
  render(pr)
  if not pr.review_threads or os.time() - (pr.at or 0) >= REFRESH then
    M.fetch(pr)
  end
end)

kitchen.on("comment", function(ev)
  local pr = M.pr_of(ev.file)
  if not pr then
    kitchen.notify("comments go to GitHub PRs: paste a PR link into ⌘⇧P to view one", "warn")
    return
  end
  if ev.conversation then
    return M.post(pr, ev.text)
  end
  pr.files[ev.path] = ev.file
  local draft = { line = ev.line, side = ev.side, title = "posting to #" .. pr.n .. "…", body = ev.text, repo = pr.slug, dim = true }
  pr.drafts[ev.path] = pr.drafts[ev.path] or {}
  table.insert(pr.drafts[ev.path], draft)
  render(pr)
  local function done(res)
    if res.code == 0 then
      for i, d in ipairs(pr.drafts[ev.path]) do
        if d == draft then
          table.remove(pr.drafts[ev.path], i)
          break
        end
      end
      kitchen.notify("comment posted to " .. pr.slug .. "#" .. pr.n)
      M.fetch(pr)
      refresh_menu(ev.tab and ev.tab.tab)
    else
      draft.title, draft.dim = "⚠ not posted: " .. why(res) .. " (⌘M to try again)", false
      kitchen.notify("comment not posted: " .. why(res), "error")
      render(pr)
    end
  end
  if ev.reply_to then
    gh({ "api", "-X", "POST", "repos/" .. pr.slug .. "/pulls/" .. pr.n .. "/comments/" .. ev.reply_to .. "/replies", "-f", "body=" .. ev.text }, done)
    return
  end
  -- Lines are relative to the commit the tab shows, which may be behind the PR.
  kitchen.run({ cmd = { "git", "rev-parse", "HEAD", "--abbrev-ref", "HEAD" }, host = ev.file.host, cwd = ev.file.worktree, timeout = 15 }, function(head)
    local sha, branch = (head.code == 0 and head.stdout or ""):match("^(%x+)%s+(%S+)")
    if not sha or not ev.line then
      done({ code = 1, stderr = "can't tell the tab's commit" })
      return
    end
    -- A tab's own worktree may have switched branch since ⌥S saw it live.
    if pr.branch and branch ~= pr.branch then
      done({ code = 1, stderr = "the worktree is on " .. branch .. " now, not #" .. pr.n .. "'s " .. pr.branch .. "; reopen ⌥S" })
      return
    end
    gh(M.post_args(pr.slug, pr.n, ev, sha), function(res)
      -- GitHub only takes line comments inside the diff's hunks.
      if res.code ~= 0 and why(res):find("422") then
        gh(M.post_args(pr.slug, pr.n, ev, sha, true), done)
      else
        done(res)
      end
    end)
  end)
end)

kitchen.command("refresh_comments", function(ctx)
  local pr = ctx.viewer and M.pr_of({ host = ctx.host, worktree = ctx.viewer.worktree })
  if pr then
    M.fetch(pr)
  else
    kitchen.notify("the viewer isn't showing a PR", "warn")
  end
end, { desc = "re-read the shown PR's comments from GitHub" })

kitchen.command("own_changes", function(ctx)
  kitchen.view({ tab = ctx.tab })
end, { desc = "show this tab's own worktree in its viewer again" })

-- The Comments page ---------------------------------------------------

-- While a PR's description or comments are on screen, and for WATCH seconds after a
-- post from the kitchen (Atlantis answers minutes later), its thread is
-- re-read every POLL seconds.
local POLL = 15
local WATCH = 300

-- GitHub's "2026-12-04T17:03:11Z" in this mac's time: "2026-12-04 12:03".
function M.when(iso)
  local y, mo, d, h, mi, sec = (iso or ""):match("^(%d+)-(%d+)-(%d+)T(%d+):(%d+):(%d+)")
  if not y then
    return iso or ""
  end
  local utc = os.time({ year = y, month = mo, day = d, hour = h, min = mi, sec = sec })
  local offset = os.time() - os.time(os.date("!*t"))
  return os.date("%Y-%m-%d %H:%M", utc + offset)
end

-- An Atlantis comment's projects: { key, flags, state, detail } each, in
-- order, or nil for any other comment. It is one project ("Ran Plan for
-- dir: `x` workspace: `default`") or several, each under a "### 1. …"
-- heading. `flags` pick the project in a command ("-p name", or "-d dir"
-- and "-w ws" off the default workspace); `state` is planned, no changes,
-- plan failed, applied or apply failed.
function M.atlantis_comment(body)
  local kind, head = body:match("^%s*Ran (%a+) for ([^\n]*)")
  if not (kind == "Plan" or kind == "Apply") then
    return nil
  end
  -- Several projects: one "### 1. <project>" heading each, up to the next
  -- heading ("### Plan Summary" after the last).
  local heads, from = {}, 1
  while true do
    local s, e, id = body:find("\n###%s*%d+%.%s*([^\n]*)", from)
    if not s then
      break
    end
    table.insert(heads, { s = s, e = e, id = id })
    from = e + 1
  end
  local sections = {}
  for i, h in ipairs(heads) do
    local text = body:sub(h.e + 1, heads[i + 1] and heads[i + 1].s - 1 or #body)
    local other = text:find("\n###")
    table.insert(sections, { id = h.id, text = other and text:sub(1, other - 1) or text })
  end
  if #heads == 0 then
    sections[1] = { id = head, text = body }
  end
  local out = {}
  for _, sec in ipairs(sections) do
    local project, dir, ws = sec.id:match("project: `([^`]+)`"), sec.id:match("dir: `([^`]+)`"), sec.id:match("workspace: `([^`]+)`")
    if project or dir then
      local flags = project and ("-p " .. project) or ("-d " .. dir .. ((ws and ws ~= "default") and (" -w " .. ws) or ""))
      local t, state, detail = sec.text
      if kind == "Plan" then
        local add, change, destroy = t:match("Plan: (%d+) to add, (%d+) to change, (%d+) to destroy")
        if t:find("Plan Error") or t:find("Plan Failed") then
          state, detail = "plan failed", "plan failed"
        elseif add then
          state, detail = "planned", "+" .. add .. " ~" .. change .. " −" .. destroy
        elseif t:find("No changes%.") then
          state, detail = "no changes", "no changes"
        else
          state, detail = "planned", "planned"
        end
      else
        if t:find("Apply Error") or t:find("Apply Failed") then
          state, detail = "apply failed", "apply failed"
        else
          state, detail = "applied", "applied"
        end
      end
      table.insert(out, { key = project or (dir .. ":" .. (ws or "default")), flags = flags, state = state, detail = detail })
    end
  end
  return out
end

-- Each project's latest Atlantis state from `comments` (oldest first, as gh
-- lists them): { key, flags, state, detail, at }, in the order Atlantis
-- first named them. nil when Atlantis never commented.
function M.atlantis(comments)
  local by_key, order = {}, nil
  for _, c in ipairs(comments or {}) do
    local projects = M.atlantis_comment(((val(c.body) or ""):gsub("\r\n", "\n")))
    for _, p in ipairs(projects or {}) do
      order = order or {}
      if not by_key[p.key] then
        table.insert(order, p.key)
      end
      p.at = M.when(c.created_at or c.createdAt):sub(12)
      by_key[p.key] = p
    end
  end
  if not order then
    return nil
  end
  local out = {}
  for _, k in ipairs(order) do
    table.insert(out, by_key[k])
  end
  return out
end

-- The comment box's suggestions for Atlantis `projects` (M.atlantis): first
-- the applies, projects with a plan to apply (or a failed apply) before the
-- rest, then "atlantis apply" for all of them; then the plans, failed ones
-- first; then "atlantis unlock". Done projects are dimmed. Nil `projects`
-- (Atlantis never commented): none.
function M.suggestions(projects)
  if not projects then
    return {}
  end
  local out = {}
  local function add(text, p, dim)
    table.insert(out, { text = text, detail = p and (p.detail .. " · " .. p.at) or "", dim = dim or false })
  end
  local open = 0
  for _, pass in ipairs({ true, false }) do
    for _, p in ipairs(projects) do
      local todo = p.state == "planned" or p.state == "apply failed"
      if todo == pass then
        add("atlantis apply " .. p.flags, p, not todo)
        open = open + (todo and 1 or 0)
      end
    end
  end
  table.insert(out, { text = "atlantis apply", detail = open .. (open == 1 and " plan to apply" or " plans to apply"), dim = open == 0 })
  table.insert(out, { text = "atlantis plan", detail = "every project", dim = false })
  for _, pass in ipairs({ true, false }) do
    for _, p in ipairs(projects) do
      if (p.state == "plan failed") == pass then
        add("atlantis plan " .. p.flags, p, false)
      end
    end
  end
  table.insert(out, { text = "atlantis unlock", detail = "drop the PR's locks", dim = false })
  return out
end

-- Hand `pr`'s thread (pr.thread, from the last fetch) and the posts still
-- going to it to its viewers.
local function show_conversation(pr)
  if not pr.where then
    return
  end
  local entries = {}
  for _, e in ipairs(pr.thread or {}) do
    table.insert(entries, e)
  end
  for _, d in ipairs(pr.posts) do
    if not d.posted then
      table.insert(entries, d)
    end
  end
  kitchen.conversation.set(pr.where, { repo = pr.slug, entries = entries, suggestions = pr.suggestions or {} })
end

-- Re-read `pr`'s comments (thread, reviews, review threads) in one
-- GraphQL query and show them: its files' threads and its Comments page.
-- While GitHub's rate limit pauses reads, what is shown stays.
function M.fetch(pr)
  if pr.fetching then
    pr.again = true
    return
  end
  pr.fetching = true
  gh({ "api", "graphql", "-f", "query=" .. M.thread_query(pr.slug, pr.n) }, function(res)
    pr.fetching = false
    if res.paused or M.rate_limited(res) then
      pr.again = false
      return
    end
    local ok, body = pcall(kitchen.json.decode, res.stdout or "")
    local data = ok and type(body) == "table" and type(val(body.data)) == "table" and body.data
    local p = data and type(val(data.repository)) == "table" and val(data.repository.pullRequest)
    if type(p) ~= "table" then
      -- Said once, not every POLL seconds while offline.
      if not pr.failed then
        kitchen.notify("couldn't read #" .. pr.n .. "'s comments: " .. why(res), "warn")
      end
      pr.failed = true
    else
      pr.failed, pr.at = false, os.time()
      M.note_budget(type(val(data.rateLimit)) == "table" and data.rateLimit.remaining or nil, pr.at)
      pr.viewer = val(data.viewer)
      pr.author = val(p.author) and p.author.login
      pr.review_threads = nodes(p.reviewThreads)
      pr.thread = M.conversation(p)
      pr.suggestions = M.suggestions(M.atlantis(nodes(p.comments)))
      -- Posted comments are in the thread now.
      for i = #pr.posts, 1, -1 do
        if pr.posts[i].posted then
          table.remove(pr.posts, i)
        end
      end
      render(pr)
      show_conversation(pr)
    end
    if pr.again then
      pr.again = false
      M.fetch(pr)
    end
  end, { background = true })
end

kitchen.on("react", function(ev)
  local pr = ev.file and M.pr_of(ev.file)
  if not (pr and ev.target and ev.key) then
    return
  end
  local field = ev.add and "addReaction" or "removeReaction"
  local q = "mutation($s: ID!, $c: ReactionContent!) { " .. field .. "(input: { subjectId: $s, content: $c }) { clientMutationId } }"
  gh({ "api", "graphql", "-f", "query=" .. q, "-f", "s=" .. ev.target, "-f", "c=" .. ev.key }, function(res)
    if res.code ~= 0 then
      kitchen.notify("reaction not " .. (ev.add and "added" or "removed") .. ": " .. why(res), "error")
    end
    M.fetch(pr)
  end)
end)

-- The review thread among `threads` whose first comment has databaseId `id`
-- (a comment item's id).
function M.thread_of(threads, id)
  for _, t in ipairs(threads or {}) do
    local root = nodes(t.comments)[1]
    if root and tostring(root.databaseId) == id then
      return t
    end
  end
end

-- The gh arguments that resolve (or, `resolve` false, unresolve) review
-- thread `thread_id`.
function M.resolve_args(thread_id, resolve)
  local field = resolve and "resolveReviewThread" or "unresolveReviewThread"
  local q = "mutation($t: ID!) { " .. field .. "(input: { threadId: $t }) { thread { isResolved } } }"
  return { "api", "graphql", "-f", "query=" .. q, "-f", "t=" .. thread_id }
end

-- x / u on a review thread: it shows resolved (collapsed) or unresolved at
-- once, then changes on GitHub; a refusal puts it back. The fetch at the end
-- is what makes the screen right, even if another fetch replaced the threads
-- meanwhile.
kitchen.on("resolve", function(ev)
  local pr = ev.file and M.pr_of(ev.file)
  local t = pr and M.thread_of(pr.review_threads, ev.id)
  if not (t and val(t.id)) then
    return
  end
  local was = t.isResolved
  t.isResolved = ev.resolve
  render(pr)
  gh(M.resolve_args(t.id, ev.resolve), function(res)
    if res.code ~= 0 then
      local now = M.thread_of(pr.review_threads, ev.id)
      if now then
        now.isResolved = was
      end
      render(pr)
      kitchen.notify("not " .. (ev.resolve and "resolved" or "unresolved") .. ": " .. why(res), "error")
    end
    M.fetch(pr)
    refresh_menu(ev.tab and ev.tab.tab)
  end)
end)

-- Post `text` to `pr`'s thread: a faded "posting…" entry until the thread
-- is read again; a failed post stays, so the text isn't lost.
function M.post(pr, text)
  local me = pr.viewer and { name = pr.viewer.login, avatar = val(pr.viewer.avatarUrl) } or nil
  local post = { id = "post-" .. os.time() .. "-" .. #pr.posts, title = "_posting to #" .. pr.n .. "…_", body = text, author = me,
    verb = "is posting…", labels = { { text = "posting", tone = "attention" } } }
  table.insert(pr.posts, post)
  show_conversation(pr)
  gh({ "api", "-X", "POST", "repos/" .. pr.slug .. "/issues/" .. pr.n .. "/comments", "-f", "body=" .. text }, function(res)
    if res.code == 0 then
      post.posted = true
      pr.watch_until = os.time() + WATCH
      kitchen.notify("comment posted to " .. pr.slug .. "#" .. pr.n)
      M.fetch(pr)
    else
      post.title = "⚠ not posted: " .. why(res)
      post.verb, post.labels = "couldn't post", { { text = "not posted: " .. why(res), tone = "danger" } }
      kitchen.notify("comment not posted: " .. why(res), "error")
      show_conversation(pr)
    end
  end)
end

kitchen.on("conversation", function(ev)
  local pr = ev.open and M.pr_of(ev)
  if pr then
    M.fetch(pr)
  end
end)

kitchen.every("conversation", POLL, function()
  local now, polled = os.time(), {}
  for _, v in ipairs(kitchen.conversation.showing()) do
    local pr = M.pr_of(v)
    if pr then
      polled[pr] = true
      M.fetch(pr)
    end
  end
  for _, pr in pairs(prs) do
    if not polled[pr] and (pr.watch_until or 0) > now then
      M.fetch(pr)
    end
  end
  return M.paused(now) and { rate_limited_until = os.date("%H:%M", limit.till) } or {}
end, { desc = "re-read the thread of the PR on screen (and of one just commented on)" })

-- \ap, \aa, \au: the shown PR's comment box, filled with an Atlantis
-- command. It never posts: pick a project from the suggestions, ⌘Enter.
local function atlantis(text)
  return function(ctx)
    if not (ctx.viewer and M.pr_of({ host = ctx.host, worktree = ctx.viewer.worktree })) then
      return kitchen.notify("the viewer isn't showing a PR", "warn")
    end
    kitchen.conversation.compose(ctx.tab, text)
  end
end
kitchen.command("atlantis_plan", atlantis("atlantis plan "), { desc = "Atlantis: the PR's comment box with “atlantis plan” (pick a project; ⌘Enter posts)" })
kitchen.command("atlantis_apply", atlantis("atlantis apply "), { desc = "Atlantis: the PR's comment box with “atlantis apply” (pick a project; ⌘Enter posts)" })
kitchen.command("atlantis_unlock", atlantis("atlantis unlock"), { desc = "Atlantis: the PR's comment box with “atlantis unlock” (⌘Enter posts)" })
kitchen.keymap("viewer", "<leader>ap", "github.atlantis_plan")
kitchen.keymap("viewer", "<leader>aa", "github.atlantis_apply")
kitchen.keymap("viewer", "<leader>au", "github.atlantis_unlock")

-- The PR description ------------------------------------------------------

-- The description page for PR `info` (a GraphQL node): title, a line of
-- facts, then the body. The Description page shows it, rendered
-- as GitHub does in the workspace's repo (its #12, @al and SHAs linked).
function M.description(info)
  local state = info.isDraft and "draft" or (info.state or ""):lower()
  local facts = {
    "**#" .. info.number .. "**",
    info.author and info.author.login and ("@" .. info.author.login) or nil,
    state ~= "" and state or nil,
    info.baseRefName and info.headRefName and ("`" .. info.baseRefName .. "` ← `" .. info.headRefName .. "`") or nil,
    info.additions and ("+" .. info.additions .. " −" .. (info.deletions or 0)) or nil,
  }
  local line = {}
  for i = 1, 5 do
    if facts[i] then
      table.insert(line, facts[i])
    end
  end
  local body = (info.body or ""):gsub("\r\n", "\n")
  if not body:find("%S") then
    body = "_No description provided._"
  end
  local url = info.url and ("\n\n[" .. info.url .. "](" .. info.url .. ")") or ""
  return "# " .. (info.title or ("PR #" .. info.number)) .. "\n\n" .. table.concat(line, " · ") .. url .. "\n\n---\n\n" .. body .. "\n"
end

-- Opening a PR on GitHub (⌘⇧O) ---------------------------------------------

-- The PR the viewer shows: cb(slug, ref), `ref` its number when the viewer
-- shows its kitchen-pr-<N> checkout, else the branch checked out in the
-- viewer's worktree (gh finds its PR).
local function shown_pr(ctx, cb)
  local pr = M.pr_of({ host = ctx.host, worktree = ctx.viewer.worktree })
  if pr then
    return cb(pr.slug, pr.n)
  end
  local slug
  for _, w in ipairs(kitchen.workspaces()) do
    if w.id == ctx.workspace then
      slug = w.github_slug
    end
  end
  if not slug then
    return kitchen.notify("this workspace isn't a GitHub repo", "warn")
  end
  kitchen.run({ cmd = { "git", "symbolic-ref", "--short", "-q", "HEAD" }, host = ctx.host, cwd = ctx.viewer.worktree, timeout = 15 }, function(r)
    local branch = r.code == 0 and r.stdout:match("%S+")
    if not branch then
      return kitchen.notify("the viewer isn't showing a PR or a branch", "warn")
    end
    cb(slug, branch)
  end)
end

-- Opens argv[1] in a new tab of Chrome's front window and keeps the app that
-- was in front there. Chrome brings itself to the front whenever it loads a
-- URL, scripted or not, and can do so twice as the tab opens, so after the
-- first hand-back it keeps watching for another second.
local NEW_TAB = [[
on run argv
  tell application "System Events" to set frontApp to first process whose frontmost is true
  tell application "Google Chrome"
    if (count of windows) = 0 then make new window
    make new tab at end of tabs of window 1 with properties {URL:item 1 of argv}
  end tell
  tell application "System Events"
    set lost to 0
    repeat with i from 1 to 60
      if not (frontmost of frontApp) then
        set frontmost of frontApp to true
        if lost is 0 then set lost to i
      end if
      if lost > 0 and i - lost >= 20 then exit repeat
      delay 0.05
    end repeat
  end tell
end run]]

-- Open `url` in Chrome on this mac (devbox tabs too), keeping the kitchen in
-- front; else in the default browser.
local function browse(url)
  local sh = "osascript -e " .. q(NEW_TAB) .. " " .. q(url) .. " >/dev/null 2>&1 || open " .. q(url)
  kitchen.run({ sh = sh, host = "local", timeout = 15 }, function(res)
    if res.code ~= 0 then
      kitchen.notify("couldn't open " .. url .. ": " .. why(res), "error")
    end
  end)
end

-- ⌘⇧O: the PR on GitHub, in Chrome. In the ⌥S menu, the row under the
-- cursor; else the PR the viewer shows.
kitchen.command("open_in_browser", function(ctx)
  local v = ctx.viewer
  if not v then
    return
  end
  if v.menu then
    if not v.menu.url then
      return kitchen.notify("that row isn't a PR", "warn")
    end
    return browse(v.menu.url)
  end
  shown_pr(ctx, function(slug, ref)
    if type(ref) == "number" then
      return browse("https://github.com/" .. slug .. "/pull/" .. ref)
    end
    gh({ "pr", "view", ref, "-R", slug, "--json", "url", "--jq", ".url" }, function(res)
      local url = res.code == 0 and res.stdout:match("%S+")
      if not url then
        return kitchen.notify("no PR for " .. ref .. ": " .. why(res), "warn")
      end
      browse(url)
    end)
  end)
end, { desc = "open the shown PR on GitHub in Chrome (in the ⌥S menu: the row under the cursor)" })

kitchen.keymap("cmd+shift+o", "github.open_in_browser", { when = "viewer" })

-- Labels (⌘⇧L) -------------------------------------------------------------

-- Each repo's labels, by lowercase slug: { at = os.time(), list = M.labels
-- shape } (in memory; a reload forgets them).
local repo_labels = {}

-- The repo's labels, listed again after LABELS_REFRESH: cb(list), or cb(nil)
-- after a toast.
local function labels_of(slug, cb)
  local key = slug:lower()
  local known = repo_labels[key]
  if known and os.time() - known.at < LABELS_REFRESH then
    return cb(known.list)
  end
  gh({ "label", "list", "-R", slug, "--limit", "1000", "--json", "name,color,description" }, function(res)
    local ok, list = pcall(kitchen.json.decode, res.stdout or "")
    if res.code ~= 0 or not ok or type(list) ~= "table" then
      kitchen.notify("couldn't list " .. slug .. "'s labels: " .. why(res), "warn")
      return cb(nil)
    end
    repo_labels[key] = { at = os.time(), list = M.labels({ labels = list }) }
    cb(repo_labels[key].list)
  end)
end

-- The ⌘⇧L picker's rows for a PR with labels `current` (M.labels shape),
-- the `favorites` (names) and the repo's labels `all`: its own labels
-- checked, then the favorites it lacks, then the rest A–Z, each once.
-- Returns the items for kitchen.pick and, parallel, the label each names.
function M.label_items(current, favorites, all)
  local by_name, seen, items, labels = {}, {}, {}, {}
  for _, l in ipairs(all) do
    by_name[l.name] = l
  end
  local function add(l, checked)
    if seen[l.name] then
      return
    end
    seen[l.name] = true
    table.insert(items, { label = l.name, detail = l.description, checked = checked, color = named(l.color) })
    table.insert(labels, l)
  end
  for _, l in ipairs(current) do
    add(l, true)
  end
  for _, name in ipairs(favorites) do
    if by_name[name] then
      add(by_name[name], false)
    end
  end
  for _, l in ipairs(all) do
    add(l, false)
  end
  return items, labels
end

-- `s` for a URL path segment: every byte outside A–Z a–z 0–9 . _ ~ - as %XX.
local function path_segment(s)
  return (s:gsub("[^%w._~-]", function(c)
    return ("%%%02X"):format(c:byte())
  end))
end

-- The REST call that adds (`on`) or removes `name` on PR `n` of `slug`.
-- (`gh pr edit --add-label` loads project fields over GraphQL and has
-- broken on that across gh releases; the issues API takes any label.)
function M.label_args(slug, n, name, on)
  local path = "repos/" .. slug .. "/issues/" .. n .. "/labels"
  if on then
    return { "api", "-X", "POST", path, "-f", "labels[]=" .. name, "--silent" }
  end
  return { "api", "-X", "DELETE", path .. "/" .. path_segment(name), "--silent" }
end

-- The PR ⌘⇧L works on: cb(slug, ref) — in the ⌥S menu, the row under the
-- cursor (`ref` its number); else the PR the viewer shows (see shown_pr).
local function label_target(ctx, cb)
  local menu_row = ctx.viewer.menu
  if menu_row then
    local slug, n = M.parse(menu_row.url or "")
    if not n then
      return kitchen.notify("that row isn't a PR", "warn")
    end
    return cb(slug, n)
  end
  shown_pr(ctx, cb)
end

-- ⌘⇧L: pick a label to add to or remove from the PR — in the ⌥S menu, the
-- row under the cursor; else the PR the viewer shows. Once GitHub has it,
-- the tab's menu is fetched again, so the file list's labels follow.
kitchen.command("labels", function(ctx)
  if not ctx.viewer then
    return
  end
  label_target(ctx, function(slug, ref)
    gh({ "pr", "view", tostring(ref), "-R", slug, "--json", "number,labels" }, function(res)
      local ok, info = pcall(kitchen.json.decode, res.stdout or "")
      if res.code ~= 0 or not ok or type(info) ~= "table" or not info.number then
        return kitchen.notify("no PR for " .. ref .. ": " .. why(res), "warn")
      end
      local n = info.number
      labels_of(slug, function(all)
        if not all then
          return
        end
        local items, labels = M.label_items(M.labels(info), kitchen.config.favorite_labels or {}, all)
        kitchen.pick({ title = "Labels · #" .. n, items = items }, function(i)
          if not i then
            return
          end
          local name, on = labels[i].name, not items[i].checked
          gh(M.label_args(slug, n, name, on), function(r)
            if r.code ~= 0 then
              return kitchen.notify("couldn't " .. (on and "add " or "remove ") .. name .. ": " .. why(r), "error")
            end
            kitchen.notify("#" .. n .. (on and " +" or " −") .. name)
            refresh_menu(ctx.tab)
          end)
        end)
      end)
    end)
  end)
end, { desc = "add or remove a label on the shown PR (in the ⌥S menu: the row under the cursor)" })

kitchen.keymap("cmd+shift+l", "github.labels", { when = "viewer" })

return M
