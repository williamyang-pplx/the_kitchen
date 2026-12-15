-- Python every source's scripts start with (S.MAC_PY = py .. [==[ … ]==]):
-- the common imports, Refused, write_json and http_json.
return [==[
import json, os, sys, tempfile, urllib.error, urllib.parse, urllib.request

class Refused(RuntimeError):
    """The server turned the request down (which answers count is the caller's call)."""

def write_json(path, obj, prefix=None, suffix="", end=""):
    """Replace path with obj as JSON (indent 2, then end): a temp file beside
    it (mode 600, named prefix...suffix; prefix defaults to "<file name>."),
    fsync, os.replace. The temp file goes if any step fails."""
    fd, tmp = tempfile.mkstemp(dir=os.path.dirname(path), prefix=prefix or os.path.basename(path) + ".", suffix=suffix)
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "w") as f:
            json.dump(obj, f, indent=2)
            f.write(end)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, path)
    finally:
        if os.path.exists(tmp):
            os.unlink(tmp)

def http_json(url, form=None, token=None):
    """GET url (POST form, urlencoded, when given; token as a Bearer) → the
    JSON answer. An HTTP error raises Refused (4xx) or RuntimeError (the
    rest) saying "HTTP <code> <error> <error_description>" from an OAuth
    error body: never a token."""
    data = urllib.parse.urlencode(form).encode() if form is not None else None
    headers = {"Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/x-www-form-urlencoded"
    if token:
        headers["Authorization"] = "Bearer " + token
    try:
        with urllib.request.urlopen(urllib.request.Request(url, data=data, headers=headers), timeout=20) as r:
            return json.load(r)
    except urllib.error.HTTPError as e:
        try:
            body = json.load(e)
        except ValueError:
            body = {}
        body = body if isinstance(body, dict) else {}
        detail = " ".join(str(body.get(k, "")) for k in ("error", "error_description")).strip()
        err = Refused if 400 <= e.code < 500 else RuntimeError
        raise err(("HTTP %d %s" % (e.code, detail)).strip())

]==]
