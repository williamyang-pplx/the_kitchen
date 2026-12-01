-- Serval: `serval login` approves a device code in the browser and keeps the
-- login in <os.UserConfigDir>/serval: config.json names the active profile
-- (no file means "default"), profiles/<name>.json holds its tokens (RFC 3339
-- times, files 600). Access tokens last 24 h. Refreshing is a Connect RPC
-- that rotates the refresh token.
local S = {
  name = "serval",
  title = "Serval",
  login = "serval login",
  -- All a box gets. Never the refresh token: Serval rotates them, so a second
  -- user of the mac's chain would log the mac out. expires_at is unix s here
  -- (init.lua's usable() needs a number); MERGE_PY writes it back as RFC 3339.
  entry = { "access_token", "expires_at", "org_id", "org_name", "instance_url" },
}

-- "default" → "serval profile default"
function S.label(key)
  return "serval profile " .. tostring(key)
end

-- MAC_PY's stdin. The window is serval_refresh_minutes when set, else the
-- global refresh_minutes window init.lua passes.
function S.mac_input(config, window)
  local minutes = tonumber(config.serval_refresh_minutes)
  return { path = config.serval_dir, window = minutes and minutes * 60 or window }
end

-- Python, run on the mac with { path, window } on stdin (tests add api for a
-- fake server). Prints { missing = true } when the active profile has no file
-- or no access token, else { servers = [ row ] } with one row: key (the
-- profile name), expires_at (unix s), entry = { access_token, expires_at
-- (unix s), org_id, org_name, instance_url } while the token has a readable
-- expiry, refreshed (bool), error, login_active = false (Serval refused the
-- refresh token: a new `serval login` is needed).
-- With `window` seconds or less left, the token is refreshed as serval does
-- it, and the new tokens are written into the profile before anything else
-- can fail: the old refresh token is spent once the RPC answers. Only an
-- empty instance_url (api.us1.serval.com) is refreshed. If serval rotated the
-- refresh token meanwhile, serval's tokens win. Messages never carry a token:
-- only the HTTP status and Connect's code and message.
S.MAC_PY = [==[
import calendar, json, os, re, sys, tempfile, time, urllib.error, urllib.request

RPC = "/v1/svauth/svauth.user.SvUserAuthService/RefreshToken"
ENTRY = ("access_token", "expires_at", "org_id", "org_name", "instance_url")
NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]*")  # fullmatch: a safe file name
TIME = re.compile(r"(\d{4})-(\d\d)-(\d\d)[Tt](\d\d):(\d\d):(\d\d)(?:\.\d+)?(?:([Zz])|([+-])(\d\d):(\d\d))")

req = json.load(sys.stdin)
d = os.path.expanduser(req["path"])
api = req.get("api", "https://api.us1.serval.com")

class Refused(RuntimeError):
    pass

def parse_time(s):
    """RFC 3339 → unix s; 0 if absent or unreadable. Python 3.9's fromisoformat
    takes neither Z nor Go's 9-digit fractions, and the mac's serval may write
    a local offset."""
    m = TIME.fullmatch(s) if isinstance(s, str) else None
    if not m:
        return 0
    t = calendar.timegm(tuple(int(m.group(i)) for i in range(1, 7)) + (0, 0, 0))
    if m.group(8):
        off = int(m.group(9)) * 3600 + int(m.group(10)) * 60
        t -= off if m.group(8) == "+" else -off
    return t

def fmt_time(unix):
    """unix s → "2026-12-02T01:58:42Z", the form serval writes on a box."""
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(unix))

def load(path):
    """The profile at path. Raises ValueError for invalid JSON or a top level
    that is not an object."""
    with open(path) as f:
        p = json.load(f)
    if not isinstance(p, dict):
        raise ValueError("the profile is not an object")
    return p

def write(path, profile):
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(path), prefix=os.path.basename(path) + ".")
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "w") as f:
            json.dump(profile, f, indent=2)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, path)
    finally:
        if os.path.exists(tmp):
            os.unlink(tmp)

def active():
    """The active profile name: config.json's active_profile, else "default"."""
    try:
        with open(os.path.join(d, "config.json")) as f:
            cfg = json.load(f)
    except FileNotFoundError:
        return "default"
    name = (cfg.get("active_profile") if isinstance(cfg, dict) else None) or "default"
    if not isinstance(name, str) or not NAME.fullmatch(name):
        sys.exit("config.json: active_profile is not a profile name")
    return name

def refresh(token):
    """POST the RPC; → authTokenInfo. Raises Refused for HTTP 400/401/403 with
    a Connect error body (Serval answers a bad refresh token with 403
    permission_denied invalid_grant), RuntimeError for anything else (5xx, a
    proxy's 403, the network), which the next pass retries."""
    body = json.dumps({"refreshToken": token}).encode()
    headers = {"Content-Type": "application/json", "Connect-Protocol-Version": "1"}
    try:
        with urllib.request.urlopen(urllib.request.Request(api + RPC, data=body, headers=headers), timeout=20) as r:
            info = json.load(r)["authTokenInfo"]
    except urllib.error.HTTPError as e:
        try:
            err = json.load(e)
        except ValueError:
            err = None
        connect = isinstance(err, dict) and "code" in err
        err = err if isinstance(err, dict) else {}
        msg = ("HTTP %d %s %s" % (e.code, str(err.get("code", ""))[:40], str(err.get("message", ""))[:80])).strip()
        raise (Refused if connect and e.code in (400, 401, 403) else RuntimeError)(" ".join(msg.split()))
    if not isinstance(info, dict) or not info.get("accessToken"):
        raise RuntimeError("the refresh answer has no access token")
    return info

def new_expiry(info, now):
    """authTokenInfo → unix s: expiresAt (protojson may send int64 as a
    string), else now + expiresIn, else now + 3600 so the next pass refreshes
    again."""
    for v, base in ((info.get("expiresAt"), 0), (info.get("expiresIn"), now)):
        try:
            if v:
                return base + int(v)
        except (TypeError, ValueError):
            pass
    return now + 3600

name = active()
path = os.path.join(d, "profiles", name + ".json")
try:
    p = load(path)
except FileNotFoundError:
    p = {}
except ValueError as e:
    sys.exit("profiles/%s.json: %s" % (name, e))
if not p.get("access_token"):
    print(json.dumps({"missing": True}))
    sys.exit(0)

row = {"key": name}
now = int(time.time())
exp = parse_time(p.get("expires_at"))
rt = p.get("refresh_token")
if exp == 0:
    row["error"] = "unreadable expires_at"
elif exp - now <= req["window"]:
    if p.get("instance_url"):
        row["error"] = "unsupported instance_url"
    elif not rt:
        row["error"] = "no refresh token"
    else:
        try:
            info = refresh(rt)
            fields = {
                "access_token": info["accessToken"],
                "refresh_token": info.get("refreshToken") or rt,
                "expires_at": fmt_time(new_expiry(info, now)),
                "stored_at": fmt_time(now),
            }
            # Re-read: serval may have refreshed meanwhile. If it rotated the
            # refresh token, its tokens win; anything else it changed stays.
            try:
                latest = load(path)
            except (OSError, ValueError):
                latest = p
            if latest.get("refresh_token") == rt:
                p = dict(latest, **fields)
                row["refreshed"] = True
                try:
                    write(path, p)
                except OSError as e:
                    row["error"] = ("refreshed but not stored: %s" % e.strerror)[:200]
            else:
                p = latest
        except Refused as e:
            try:
                latest = load(path)
                if latest.get("refresh_token") != rt:  # serval rotated it meanwhile
                    p = latest
                else:
                    row["error"] = str(e)[:200]
                    row["login_active"] = False
            except (OSError, ValueError):
                row["error"] = "profile changed during refresh"
        except Exception as e:
            row["error"] = str(e)[:200]

row["expires_at"] = parse_time(p.get("expires_at"))
if row["expires_at"] > 0 and p.get("access_token"):
    row["entry"] = {k: p.get(k) or "" for k in ENTRY}
    row["entry"]["expires_at"] = row["expires_at"]
print(json.dumps({"servers": [row]}))
]==]

-- Python, run on a box with { servers = [ { key, entry } ] } on stdin, that
-- writes each profile into serval's directory there ($XDG_CONFIG_HOME, else
-- ~/.config, then serval/, as Go's os.UserConfigDir; serval/ and profiles/
-- created mode 700). A key that is not a safe profile name, or a profile that
-- is not a JSON object, exits 1 before writing. A profile is written only
-- when the pushed token lasts longer than the box's; an entry with no expiry
-- is skipped. When the box's profile has the same non-empty org_id, its other
-- keys and its refresh token stay, so a box that logged in itself carries on
-- while the mac sleeps; otherwise refresh_token is "". config.json is created
-- only when it is missing and a profile was written; an existing one is never
-- touched. Prints "updated <key>" for each profile it changed. Nothing
-- changed: no file is touched.
S.MERGE_PY = [==[
import calendar, json, os, re, sys, tempfile, time

NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]*")
TIME = re.compile(r"(\d{4})-(\d\d)-(\d\d)[Tt](\d\d):(\d\d):(\d\d)(?:\.\d+)?(?:([Zz])|([+-])(\d\d):(\d\d))")

want = json.load(sys.stdin)["servers"]
d = os.path.join(os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config"), "serval")
profiles = os.path.join(d, "profiles")

def parse_time(s):
    m = TIME.fullmatch(s) if isinstance(s, str) else None
    if not m:
        return 0
    t = calendar.timegm(tuple(int(m.group(i)) for i in range(1, 7)) + (0, 0, 0))
    if m.group(8):
        off = int(m.group(9)) * 3600 + int(m.group(10)) * 60
        t -= off if m.group(8) == "+" else -off
    return t

def fmt_time(unix):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(unix))

def write(path, obj):
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(path), prefix=os.path.basename(path) + ".")
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "w") as f:
            json.dump(obj, f, indent=2)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, path)
    finally:
        if os.path.exists(tmp):
            os.unlink(tmp)

now = int(time.time())
changed = []
for s in want:
    key, entry = s["key"], s["entry"]
    if not isinstance(key, str) or not NAME.fullmatch(key):
        sys.exit("bad profile name")
    exp = int(entry.get("expires_at") or 0)
    if exp <= 0:
        continue
    path = os.path.join(profiles, key + ".json")
    try:
        with open(path) as f:
            cur = json.load(f)
    except FileNotFoundError:
        cur = {}
    except ValueError:
        sys.exit("profiles/%s.json is not JSON" % key)
    if not isinstance(cur, dict):
        sys.exit("profiles/%s.json: the top level is not an object" % key)
    if cur.get("access_token") and parse_time(cur.get("expires_at")) >= exp:
        continue
    fields = {
        "instance_url": entry.get("instance_url") or "",
        "org_id": entry.get("org_id") or "",
        "org_name": entry.get("org_name") or "",
        "access_token": entry["access_token"],
        "expires_at": fmt_time(exp),
        "stored_at": fmt_time(now),
    }
    if fields["org_id"] and cur.get("org_id") == fields["org_id"]:
        new = dict(cur, **fields)
    else:
        new = dict(fields, refresh_token="")
    # makedirs gives the mode to the leaf only.
    os.makedirs(d, 0o700, exist_ok=True)
    os.makedirs(profiles, 0o700, exist_ok=True)
    write(path, new)
    changed.append(key)
    print("updated", key)

config = os.path.join(d, "config.json")
if changed and not os.path.exists(config):
    write(config, {"active_profile": changed[0]})
]==]

return S
