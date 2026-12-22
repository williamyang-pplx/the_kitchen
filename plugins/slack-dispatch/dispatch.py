#!/usr/bin/env python3
"""Private Slack dispatch. Run on the Services host, beside Kitchen's relay socket."""
from __future__ import annotations

import argparse
import fcntl
import functools
import json
import logging
import os
import random
import re
import secrets
import signal
import socket
import sqlite3
import sys
import threading
import time
import tomllib
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from typing import Literal

from slack_sdk import WebClient
from slack_sdk.errors import SlackApiError, SlackClientError
from slack_sdk.socket_mode import SocketModeClient
from slack_sdk.socket_mode.request import SocketModeRequest
from slack_sdk.socket_mode.response import SocketModeResponse

TS = re.compile(r"[0-9]{10}\.[0-9]{6}")  # Keep Slack's microseconds, including trailing zeros.
KITCHEN_ID = re.compile(r"[0-9a-f]{8}")
RECEIPT = re.compile(r"kd-[0-9a-f]{24}")
OWNER_ACTIONS = {"dispatch", "list", "status"}
LOG = logging.getLogger("slack-dispatch")


@dataclass(frozen=True)
class SenderGrant:
    principal: str
    actions: frozenset[str]
    workspaces: frozenset[str]
    observe_only: bool = False


@dataclass(frozen=True)
class DispatchIntent:
    principal: str
    action: str
    ts: str
    workspace: str | None = None
    prompt: str | None = None
    target_receipt: str | None = None
    work_key: str | None = None


@dataclass(frozen=True)
class DispatchConfig:
    team: str
    channel: str
    owner: str
    computer: str
    computer_app: str
    kitchen_app: str
    grants: dict[str, SenderGrant]
    routes: dict[str, str]
    since: str
    socket: Path
    db: Path
    observe: bool = True
    launch_ready: threading.Event = field(default_factory=threading.Event)
    notices_ready: threading.Event = field(default_factory=threading.Event)
    history_needed: threading.Event = field(default_factory=threading.Event)


def load_dispatch_config() -> DispatchConfig:
    home = Path.home()
    with (home / '.config/kitchen-slack-dispatch/config.toml').open('rb') as f:
        data = tomllib.load(f)
    routes = data.pop('routes')
    owner = data.pop('owner_grant')
    observers = data.pop('observers', {})
    path = Path(data.pop('socket'))
    if not path.is_absolute() or not TS.fullmatch(data['since']) or type(data.get('observe', True)) is not bool:
        raise ValueError('invalid socket, since or observe')
    for key, prefix in [('team', 'T'), ('channel', '[CG]'), ('owner', '[UW]'), ('computer', '[UW]'),
                        ('kitchen_app', 'A'), ('computer_app', 'A')]:
        if not re.fullmatch(prefix + '[A-Z0-9]+', data[key]):
            raise ValueError(f'invalid {key}')
    if data['computer'] == data['owner'] or data['kitchen_app'] == data['computer_app']:
        raise ValueError('conflicting Slack identities')
    ids = set(routes.values())
    if (len(ids) != len(routes) or any(not KITCHEN_ID.fullmatch(i) for i in ids)
            or any(not name.strip() or name != name.strip() or ':' in name or name in ids for name in routes)):
        raise ValueError('ambiguous workspace routes')
    if set(owner) != {'actions', 'workspaces'} or not all(isinstance(v, list) for v in owner.values()):
        raise ValueError('invalid owner grant')
    grant = SenderGrant('human:' + data['owner'], frozenset(owner['actions']), frozenset(owner['workspaces']))
    if not grant.actions <= OWNER_ACTIONS or not grant.workspaces <= ids:
        raise ValueError('unknown owner action or workspace')
    grants = {grant.principal: grant}
    apps, bots = {data['computer_app'], data['kitchen_app']}, set()
    for observer in observers.values():
        if set(observer) != {'app_id', 'bot_id'}:
            raise ValueError('observers cannot have permissions')
        app, bot = observer['app_id'], observer['bot_id']
        if (not re.fullmatch('A[A-Z0-9]+', app) or not re.fullmatch('B[A-Z0-9]+', bot)
                or app in apps or bot in bots):
            raise ValueError('invalid, duplicate or reserved observer identity')
        apps.add(app)
        bots.add(bot)
        key = f'bot:{app}:{bot}'
        grants[key] = SenderGrant(key, frozenset(), frozenset(), observe_only=True)
    return DispatchConfig(**data, grants=grants, routes=routes, socket=path,
                          db=home / '.local/state/kitchen-slack-dispatch/dispatch.sqlite3')


def identify_sender(cfg: DispatchConfig, team: str, message: dict) -> SenderGrant | None:
    """Verify the *sending* app, not the event wrapper's receiving api_app_id."""
    ts = message.get('ts')
    if (team != cfg.team or message.get('channel') != cfg.channel or message.get('type') != 'message'
            or message.get('channel_type', 'group') != 'group' or message.get('user_team', team) != team
            or not isinstance(ts, str) or not TS.fullmatch(ts) or ts <= cfg.since
            or message.get('thread_ts', ts) != ts or message.get('subtype') not in (None, 'bot_message')
            or any(message.get(k) for k in ('edited', 'hidden', 'attachments', 'files', 'is_ext_shared_channel'))):
        return None
    if any(k in message for k in ('bot_id', 'bot_profile', 'app_id')) or message.get('subtype'):
        profile = message.get('bot_profile') or {}
        bot = message.get('bot_id')
        app = message.get('app_id') or profile.get('app_id')
        if (not bot or not app or profile.get('app_id', app) != app or profile.get('id', bot) != bot
                or app in (cfg.computer_app, cfg.kitchen_app) or message.get('user') == cfg.computer):
            return None
        return cfg.grants.get(f'bot:{app}:{bot}')
    if (message.get('user') != cfg.owner or message.get('metadata')
            or any(b.get('block_id') == 'computer_send' for b in message.get('blocks', []))):
        return None
    return cfg.grants.get('human:' + cfg.owner)


def permitted_dispatch(cfg: DispatchConfig, principal: str, action: str, workspace: str | None) -> bool:
    grant = cfg.grants.get(principal)
    if not grant or grant.observe_only or principal != 'human:' + cfg.owner or action not in grant.actions:
        return False
    if action == 'dispatch':
        return workspace in grant.workspaces and workspace in cfg.routes.values()
    return action in ('list', 'status') and workspace is None


def parse_dispatch(cfg: DispatchConfig, team: str, message: dict) -> DispatchIntent | None:
    grant = identify_sender(cfg, team, message)
    text = message.get('text')
    if not grant or not isinstance(text, str):
        return None
    if grant.observe_only:
        if text.startswith('kitchen-review '):
            LOG.info('observed reviewer handoff (no launch)')
        return None
    prefix = f'<@{cfg.computer}> kitchen-dispatch '
    if not text.startswith(prefix):
        return None
    body = text[len(prefix):].strip()
    who, ts = grant.principal, message['ts']
    if body == 'list' and permitted_dispatch(cfg, who, 'list', None):
        return DispatchIntent(who, 'list', ts)
    if body.startswith('status ') and RECEIPT.fullmatch(body[7:]) and permitted_dispatch(cfg, who, 'status', None):
        return DispatchIntent(who, 'status', ts, target_receipt=body[7:])
    name, _, prompt = body.partition(':')
    ws = cfg.routes.get(name.strip(), name.strip())
    prompt = prompt.strip().replace('&lt;', '<').replace('&gt;', '>').replace('&amp;', '&')
    if permitted_dispatch(cfg, who, 'dispatch', ws) and prompt and '\0' not in prompt and len(prompt.encode()) <= 8192:
        return DispatchIntent(who, 'dispatch', ts, ws, prompt)
    return DispatchIntent(who, 'invalid', ts)


SCHEMA = """
CREATE TABLE inbox(
  team TEXT NOT NULL, channel TEXT NOT NULL, ts TEXT NOT NULL, receipt TEXT NOT NULL UNIQUE,
  principal TEXT NOT NULL, action TEXT NOT NULL, work_key TEXT, workspace TEXT,
  prompt TEXT, target_receipt TEXT, status TEXT NOT NULL,
  tab TEXT UNIQUE, reply TEXT, reply_at INTEGER, reason TEXT, created INTEGER NOT NULL,
  posted_ts TEXT, version INTEGER NOT NULL DEFAULT 1, posted_version INTEGER NOT NULL DEFAULT 0,
  retry_at INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(team, channel, ts)
);
CREATE UNIQUE INDEX one_automated_job ON inbox(team, channel, principal, action, work_key)
  WHERE work_key IS NOT NULL;
CREATE TABLE checkpoint(team TEXT, channel TEXT, owner TEXT, since TEXT, through_ts TEXT);
"""


def enroll(cfg: DispatchConfig) -> None:
    """Only this explicit command may initialize a ledger or choose its history cutoff."""
    cfg.db.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    cfg.db.touch(mode=0o600, exist_ok=False)
    db = sqlite3.connect(cfg.db)
    try:
        with db:
            db.executescript('BEGIN;\n' + SCHEMA)
            db.execute('INSERT INTO checkpoint VALUES (?,?,?,?,?)',
                       (cfg.team, cfg.channel, cfg.owner, cfg.since, cfg.since))
    finally:
        db.close()


@contextmanager
def open_ledger(cfg: DispatchConfig) -> Iterator[sqlite3.Connection]:
    db = sqlite3.connect(cfg.db.as_uri() + '?mode=rw', uri=True, timeout=1)
    try:
        db.execute('PRAGMA synchronous=FULL')
        identity = db.execute('SELECT team,channel,owner,since FROM checkpoint').fetchone()
        if identity != (cfg.team, cfg.channel, cfg.owner, cfg.since):
            raise ValueError('installation changed; reconcile the ledger before starting')
        db.row_factory = sqlite3.Row
        with db:
            yield db
    finally:
        db.close()


def store_intent(db: sqlite3.Connection, cfg: DispatchConfig, intent: DispatchIntent) -> None:
    """A replay keeps its original thread. A separate automated repost gets a reference only."""
    db.execute('BEGIN IMMEDIATE')
    status = {'dispatch': 'queued', 'invalid': 'failed'}.get(intent.action, 'notice')
    key, target, prompt = intent.work_key, intent.target_receipt, intent.prompt
    if key is not None:
        previous = db.execute('SELECT receipt,workspace FROM inbox WHERE team=? AND channel=? AND principal=? '
                              'AND action=? AND work_key=?',
                              (cfg.team, cfg.channel, intent.principal, intent.action, key)).fetchone()
        if previous:
            if previous['workspace'] != intent.workspace:
                raise ValueError('conflicting automated route')
            key, target, prompt, status = None, previous['receipt'], None, 'duplicate'
    db.execute('INSERT INTO inbox(team,channel,ts,receipt,principal,action,work_key,workspace,prompt,target_receipt,status,created) '
               'VALUES (?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(team,channel,ts) DO NOTHING',
               (cfg.team, cfg.channel, intent.ts, 'kd-' + secrets.token_hex(12), intent.principal,
                intent.action, key, intent.workspace, prompt, target, status, int(time.time())))


def accept_message(cfg: DispatchConfig, team: str, message: dict) -> None:
    intent = parse_dispatch(cfg, team, message)
    if intent is None:
        return
    if cfg.observe:
        LOG.info('observed owner command: %s (no launch)', intent.action)
        return
    with open_ledger(cfg) as db:
        store_intent(db, cfg, intent)
    cfg.notices_ready.set()
    cfg.launch_ready.set()


def on_envelope(cfg: DispatchConfig, client: SocketModeClient, request: SocketModeRequest) -> None:
    payload = request.payload
    if (request.type == 'events_api' and payload.get('type') == 'event_callback'
            and payload.get('api_app_id') == cfg.kitchen_app and payload.get('team_id') == cfg.team
            and not payload.get('is_ext_shared_channel')):
        try:
            accept_message(cfg, cfg.team, payload['event'])
        except (sqlite3.Error, OSError, ValueError, KeyError, TypeError, AttributeError):
            LOG.error('Slack event not committed; scheduling history recovery')
            cfg.history_needed.set()
            return
    client.send_socket_mode_response(SocketModeResponse(envelope_id=request.envelope_id))


def watch_connection(cfg: DispatchConfig, raw: str) -> None:
    if not cfg.observe and json.loads(raw).get('type') == 'hello':
        cfg.history_needed.set()


def recover_history(cfg: DispatchConfig, web: WebClient) -> None:
    """Advance the watermark only after every page, never from a live event."""
    with open_ledger(cfg) as db:
        oldest = db.execute('SELECT through_ts FROM checkpoint').fetchone()[0]
    cursor, latest = None, None
    pages = []
    while True:
        page = web.conversations_history(channel=cfg.channel, oldest=oldest, latest=latest, inclusive=True,
                                         cursor=cursor, limit=100, include_all_metadata=True)
        messages = page['messages']
        if latest is None and messages:
            latest = messages[0]['ts']
        pages.append(messages)
        cursor = (page.get('response_metadata') or {}).get('next_cursor')
        if not cursor:
            if page.get('has_more'):
                raise ValueError('incomplete history')
            break
    if not latest:
        return
    if not TS.fullmatch(latest):
        raise ValueError('invalid history timestamp')
    if not any(m.get('ts') == oldest for m in pages[-1]):
        LOG.warning('history boundary unavailable; check for deleted or expired Slack messages')
    for page in reversed(pages):
        for message in reversed(page):
            accept_message(cfg, cfg.team, dict(message, channel=cfg.channel))
    with open_ledger(cfg) as db:
        db.execute('UPDATE checkpoint SET through_ts=max(through_ts,?)', (latest,))


class Offline(Exception):
    """Connect failed. No bytes could have reached Kitchen."""


class Unconfirmed(Exception):
    """A request may have reached Kitchen; never automatically repeat a create."""


class Refused(Exception):
    """Definite rejection with a safe, locally generated explanation."""


def kitchen_request(path: Path, method: Literal['workspace.list', 'tab.create'], params: dict) -> dict | list:
    request = json.dumps({'id': 1, 'method': method, 'params': params, 'caller': {}}).encode() + b'\n'
    with socket.socket(socket.AF_UNIX) as stream:
        stream.settimeout(5)
        try:
            stream.connect(str(path))
        except OSError as e:
            raise Offline from e
        try:
            stream.settimeout(600 if method == 'tab.create' else 5)
            stream.sendall(request)
            with stream.makefile('rb') as reader:
                line = reader.readline(8 << 20)
            if not line.endswith(b'\n'):
                raise Unconfirmed
            response = json.loads(line)
            if response.get('id') != 1:  # The relay emits id=0 on disconnect.
                raise Unconfirmed
            if response.get('ok') is False:
                raise Refused('Kitchen refused the request')
            result = response.get('result')
            if response.get('ok') is not True or not isinstance(result, list if method == 'workspace.list' else dict):
                raise Unconfirmed
            return result
        except (OSError, ValueError, AttributeError) as e:
            raise Unconfirmed from e


def resolve_dispatch(cfg: DispatchConfig, workspaces: list[dict], principal: str, workspace: str) -> str:
    grant = cfg.grants.get(principal)
    if not grant or grant.observe_only or workspace not in grant.workspaces:
        raise Refused('workspace not allowed')
    name = next((name for name, wid in cfg.routes.items() if wid == workspace), None)
    # Kitchen resolves numeric indexes first, then the first matching ID or name.
    matches = [w for w in workspaces if w.get('id') == workspace or w.get('name') in (workspace, name)
               or (workspace.isdigit() and int(workspace) == w.get('index'))]
    if not name or len(matches) != 1 or matches[0].get('id') != workspace or matches[0].get('name') != name:
        raise Refused('workspace missing, renamed or ambiguous')
    return name


def dispatch_prompt(prompt: str, receipt: str) -> str:
    return (f'[Kitchen dispatch {receipt}]\n\n{prompt}\n\n'
            'Return one short, safe plain-text answer to the original private Slack thread. '
            'Create the directory and write at most 2048 UTF-8 bytes to '
            '.kitchen/tabs/$KITCHEN_TAB_ID/slack-dispatch/reply.txt in your worktree, expanding the tab ID. '
            'Then run `kitchenctl plugin run slack-dispatch.reply`. Do not include secrets or post directly to Slack. '
            'The command starts delivery; it does not confirm Slack received the answer.')


def finish_launch(cfg: DispatchConfig, receipt: str, status: str, *, tab: str | None = None, reason: str | None = None) -> None:
    with open_ledger(cfg) as db:
        db.execute("UPDATE inbox SET status=?, tab=?, reason=?, prompt=NULL, version=version+1 "
                   "WHERE receipt=? AND status IN ('queued','creating','uncertain') AND status!=?",
                   (status, tab, reason, receipt, status))
    cfg.notices_ready.set()


def reconcile_launch(cfg: DispatchConfig, receipt: str) -> None:
    with open_ledger(cfg) as db:
        row = db.execute('SELECT * FROM inbox WHERE receipt=?', (receipt,)).fetchone()
    ws = row['workspace']
    if permitted_dispatch(cfg, row['principal'], row['action'], ws):
        try:
            live = kitchen_request(cfg.socket, 'workspace.list', {})
            resolve_dispatch(cfg, live, row['principal'], ws)
            matches = [t['id'] for w in live if w['id'] == ws for t in w['tabs'] if t['title'] == receipt]
            if len(matches) == 1 and KITCHEN_ID.fullmatch(matches[0]):
                finish_launch(cfg, receipt, 'started', tab=matches[0])
                return
        except (Offline, Unconfirmed, Refused, KeyError, TypeError, AttributeError):
            pass
    finish_launch(cfg, receipt, 'uncertain')


def launch_one(cfg: DispatchConfig, row: sqlite3.Row) -> None:
    who, ws, receipt = row['principal'], row['workspace'], row['receipt']
    if not permitted_dispatch(cfg, who, row['action'], ws) or row['action'] != 'dispatch':
        finish_launch(cfg, receipt, 'failed', reason='permission withdrawn')
        return
    try:
        live = kitchen_request(cfg.socket, 'workspace.list', {})
        resolve_dispatch(cfg, live, who, ws)
    except Unconfirmed as e:
        raise Offline from e  # read-only probe
    except Refused as e:
        finish_launch(cfg, receipt, 'failed', reason=str(e))
        return
    with open_ledger(cfg) as db:
        if not db.execute("UPDATE inbox SET status='creating' WHERE receipt=? AND status='queued'", (receipt,)).rowcount:
            return
    try:
        tab = kitchen_request(cfg.socket, 'tab.create', {
            'workspace': ws, 'focus': False, 'title': receipt, 'prompt': dispatch_prompt(row['prompt'], receipt),
        })
        if tab.get('workspace') != ws or not isinstance(tab.get('id'), str) or not KITCHEN_ID.fullmatch(tab['id']):
            raise Unconfirmed
    except Offline:
        with open_ledger(cfg) as db:
            db.execute("UPDATE inbox SET status='queued' WHERE receipt=? AND status='creating'", (receipt,))
        raise
    except Unconfirmed:
        reconcile_launch(cfg, receipt)
    except Refused as e:
        finish_launch(cfg, receipt, 'failed', reason=str(e))
    else:
        finish_launch(cfg, receipt, 'started', tab=tab['id'])


def launch_pending(cfg: DispatchConfig, stop: threading.Event) -> None:
    backoff = 1
    while not stop.is_set():
        cfg.launch_ready.clear()
        with open_ledger(cfg) as db:
            row = db.execute("SELECT * FROM inbox WHERE status IN ('queued','creating') ORDER BY ts LIMIT 1").fetchone()
        if not row:
            cfg.launch_ready.wait()
            continue
        try:
            if row['status'] == 'creating':  # interrupted before recording the result
                reconcile_launch(cfg, row['receipt'])
            else:
                launch_one(cfg, row)
            backoff = 1
        except Offline:
            cfg.launch_ready.wait(random.uniform(0.8, 1) * backoff)
            backoff = min(30, backoff * 2)


def submit_reply(cfg: DispatchConfig, workspace: str, tab: str, text: str) -> None:
    if cfg.observe or not text.strip() or len(text.encode()) > 2048 or '\0' in text:
        raise ValueError('invalid reply or observation only')
    with open_ledger(cfg) as db:
        db.execute('BEGIN IMMEDIATE')
        row = db.execute("SELECT * FROM inbox WHERE workspace=? AND tab=? AND status='started' AND team=? AND channel=?",
                         (workspace, tab, cfg.team, cfg.channel)).fetchone()
        if not row or not permitted_dispatch(cfg, row['principal'], row['action'], workspace):
            raise ValueError('no matching active dispatch')
        if row['reply_at'] is not None:
            if row['reply'] == text:
                return
            raise ValueError('already answered')
        db.execute('UPDATE inbox SET reply=?, reply_at=?, version=version+1 WHERE receipt=?',
                   (text, int(time.time()), row['receipt']))


def directory_text(cfg: DispatchConfig, principal: str) -> str:
    routes = [(name, ws) for name, ws in cfg.routes.items() if ws in cfg.grants[principal].workspaces]
    try:
        live = kitchen_request(cfg.socket, 'workspace.list', {})
    except (Offline, Unconfirmed, Refused):
        return 'Configured (unverified): ' + (', '.join(f'{n} ({w})' for n, w in routes) or 'none')
    names = []
    for name, ws in routes:
        try:
            resolve_dispatch(cfg, live, principal, ws)
        except Refused:
            continue
        names.append(f'{name} ({ws})')
    return 'Available: ' + (', '.join(names) or 'none')


def receipt_text(cfg: DispatchConfig, db: sqlite3.Connection, row: sqlite3.Row) -> str:
    who, action = row['principal'], row['action']
    if action == 'invalid':
        return 'Use kitchen-dispatch list, status <receipt>, or Workspace: <prompt> (up to 8 KiB).'
    if not permitted_dispatch(cfg, who, action, row['workspace']):
        return f"{row['receipt']} · Access withdrawn · check Kitchen"
    if row['status'] == 'duplicate':
        return f"Already requested · {row['target_receipt']}"
    if action == 'status':
        row = db.execute("SELECT * FROM inbox WHERE team=? AND channel=? AND receipt=? AND action='dispatch'",
                         (cfg.team, cfg.channel, row['target_receipt'])).fetchone()
        if (not row or row['workspace'] not in cfg.grants[who].workspaces
                or (who != 'human:' + cfg.owner and who != row['principal'])
                or not permitted_dispatch(cfg, row['principal'], row['action'], row['workspace'])):
            return 'Receipt unavailable'
    label = next(name for name, wid in cfg.routes.items() if wid == row['workspace'])
    detail = {'queued': 'Queued', 'creating': 'Queued', 'uncertain': 'Start unconfirmed; check Kitchen before retrying',
              'failed': f"Failed: {row['reason']}", 'started': f"Started · tab {row['tab']}"}[row['status']]
    if action == 'dispatch' and not row['posted_ts']:
        detail = 'Queued'
    elif row['reply_at'] is not None:
        detail += '\nReply: ' + (row['reply'] or '(expired)')
    return f"{label} · {row['receipt']} · {detail}"


def send_notice(cfg: DispatchConfig, web: WebClient, row: sqlite3.Row) -> None:
    # A lost create may have completed while the relay was down. A status query
    # gets one more read-only chance to bind it, never another tab.create.
    if row['action'] == 'status' and permitted_dispatch(cfg, row['principal'], 'status', None):
        with open_ledger(cfg) as db:
            target = db.execute("SELECT receipt FROM inbox WHERE receipt=? AND principal=? AND status='uncertain'",
                                (row['target_receipt'], row['principal'])).fetchone()
        if target:
            reconcile_launch(cfg, target['receipt'])
    if row['action'] == 'list' and permitted_dispatch(cfg, row['principal'], 'list', None):
        text = directory_text(cfg, row['principal'])
    else:
        with open_ledger(cfg) as db:
            text = receipt_text(cfg, db, row)
    content = ('Kitchen · ' + text)[:3000]
    kwargs = {
        'channel': cfg.channel, 'blocks': [{'type': 'section', 'text': {'type': 'plain_text', 'text': content}}],
        'text': content.replace('&', '&amp;').replace('<', '&lt;').replace('>', '&gt;'),
        'mrkdwn': False, 'parse': 'none', 'link_names': False, 'unfurl_links': False, 'unfurl_media': False,
    }
    ts, version = row['posted_ts'], row['version']
    if ts:
        web.chat_update(ts=ts, **kwargs)
    else:
        ts = web.chat_postMessage(thread_ts=row['ts'], **kwargs)['ts']
        version = 1  # A quick launch or reply can already be waiting behind the first queued post.
    with open_ledger(cfg) as db:
        db.execute('UPDATE inbox SET posted_ts=?, posted_version=?, retry_at=0 WHERE receipt=?',
                   (ts, version, row['receipt']))


def slack_delay(error: Exception) -> int:
    """A negative delay parks a permanent error until the operator restarts the listener."""
    if isinstance(error, SlackApiError):
        if error.response.status_code == 429:
            return max(1, int(error.response.headers.get('Retry-After', 60)))
        if error.response.status_code < 500 and error.response.get('error') not in ('internal_error', 'request_timeout'):
            return -1
    return 10


def deliver_notices(cfg: DispatchConfig, web: WebClient, stop: threading.Event) -> None:
    next_cleanup = 0
    while not stop.is_set():
        cfg.notices_ready.clear()
        now = int(time.time())
        with open_ledger(cfg) as db:
            if now >= next_cleanup:
                db.execute('UPDATE inbox SET reply=NULL WHERE reply IS NOT NULL AND reply_at<? AND posted_version=version',
                           (now - 7 * 86400,))
                next_cleanup = now + 3600
            row = db.execute('SELECT * FROM inbox WHERE posted_version<version AND retry_at BETWEEN 0 AND ? '
                             'ORDER BY posted_version, ts LIMIT 1', (now,)).fetchone()
        if not row:
            cfg.notices_ready.wait(2)  # A reply can also be submitted by another process.
            continue
        try:
            send_notice(cfg, web, row)
        except (SlackClientError, OSError) as e:
            delay = slack_delay(e)
            LOG.error('Slack notification failed for %s; %s', row['receipt'], 'parked until restart' if delay < 0 else 'retrying')
            with open_ledger(cfg) as db:
                db.execute('UPDATE inbox SET retry_at=? WHERE receipt=?',
                           (int(time.time()) + delay if delay > 0 else -1, row['receipt']))
            if delay > 0:
                stop.wait(delay)


def history_worker(cfg: DispatchConfig, web: WebClient, stop: threading.Event) -> None:
    while not stop.is_set():
        cfg.history_needed.wait()
        if stop.is_set():
            return
        cfg.history_needed.clear()
        try:
            recover_history(cfg, web)
        except (SlackClientError, OSError, ValueError, sqlite3.Error) as e:
            delay = slack_delay(e)
            LOG.error('Slack history incomplete; %s', 'check app access' if delay < 0 else 'retrying')
            if delay > 0 and not stop.wait(delay):
                cfg.history_needed.set()


def listen(cfg: DispatchConfig) -> None:
    web = WebClient(token=os.environ['SLACK_BOT_TOKEN'], timeout=15, retry_handlers=[])
    if web.auth_test()['team_id'] != cfg.team:
        raise ValueError('wrong Slack team')
    if not cfg.observe:
        with open_ledger(cfg) as db:
            db.execute('UPDATE inbox SET retry_at=0 WHERE retry_at=-1')
    stop = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: stop.set())
    client = SocketModeClient(app_token=os.environ['SLACK_APP_TOKEN'], web_client=web,
                              on_message_listeners=[functools.partial(watch_connection, cfg)])
    client.socket_mode_request_listeners.append(functools.partial(on_envelope, cfg))
    workers = [] if cfg.observe else [threading.Thread(target=fn, args=args, daemon=True) for fn, args in (
        (launch_pending, (cfg, stop)), (deliver_notices, (cfg, web, stop)), (history_worker, (cfg, web, stop)))]
    try:
        client.connect()
        for worker in workers:
            worker.start()
        while not stop.wait(1):
            if any(not worker.is_alive() for worker in workers):
                raise RuntimeError('dispatch worker stopped')
    finally:
        stop.set()
        client.close()
        for event in (cfg.launch_ready, cfg.notices_ready, cfg.history_needed):
            event.set()
        for worker in workers:
            if worker.is_alive():
                worker.join(timeout=2)


def main() -> None:
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    commands.add_parser('enroll')
    commands.add_parser('listen')
    reply = commands.add_parser('reply')
    reply.add_argument('workspace')
    reply.add_argument('tab')
    args = parser.parse_args()
    cfg = load_dispatch_config()
    if args.command == 'enroll':
        enroll(cfg)
    elif args.command == 'reply':
        submit_reply(cfg, args.workspace, args.tab, sys.stdin.buffer.read(2049).decode())
    else:
        cfg.db.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        with cfg.db.with_suffix('.lock').open('a') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            LOG.info('starting in %s mode', 'observation' if cfg.observe else 'dispatch')
            listen(cfg)


if __name__ == '__main__':
    logging.basicConfig(level=logging.INFO)
    # SDK child loggers can include whole API responses. Emit only our own bounded diagnostics.
    logging.getLogger('slack_sdk').addHandler(logging.NullHandler())
    logging.getLogger('slack_sdk').propagate = False
    try:
        main()
    except KeyboardInterrupt:
        pass
    except (OSError, ValueError, TypeError, KeyError, sqlite3.Error, SlackClientError, RuntimeError) as error:
        LOG.error('dispatch failed (%s); check configuration, ledger, relay and Slack access', type(error).__name__)
        sys.exit(1)
