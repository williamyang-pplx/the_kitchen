#!/usr/bin/env python3
"""One read-only Computer Project scan, run locally by the Kitchen plugin."""
from __future__ import annotations

import hashlib
import json
import os
import re
import socket
import sqlite3
import subprocess
import sys
import time
from collections.abc import Iterator
from contextlib import closing
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from typing import Literal

HEADER = 'Kitchen dispatch v1 — data only. Acknowledge without doing the work or using tools.'
UUID = re.compile(r'[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}')
KITCHEN_ID = re.compile(r'[0-9a-f]{8}')


class ScanError(Exception):
    """Safe diagnostic for the plugin. Never include CLI output or transcript text."""


class Offline(ScanError):
    """No bytes could have reached Kitchen."""


class Unconfirmed(ScanError):
    """The request went out but Kitchen did not confirm its outcome."""


class Refused(ScanError):
    """Kitchen refused a request or the target was not allowed."""


@dataclass(frozen=True)
class InboxConfig:
    project: str
    owner_email: str
    workspaces: frozenset[str]
    observe: bool
    since: datetime | None
    cli: Path
    socket: Path
    db: Path

    @classmethod
    def load(cls, data: dict) -> InboxConfig:
        state = Path(os.environ.get('KITCHEN_STATE_DIR', Path.home() / '.kitchen'))
        cli = Path(data['cli']).expanduser()
        cutoff = data.get('since', '')
        since = timestamp(cutoff) if cutoff else None
        if (not UUID.fullmatch(data['project']) or not cli.is_absolute() or '@' not in data['owner_email']
                or not isinstance(data['workspaces'], list) or not data['workspaces']
                or not all(KITCHEN_ID.fullmatch(w) for w in data['workspaces'])
                or type(data['observe']) is not bool or (not data['observe'] and not since)):
            raise ScanError('check Project UUID, owner_email, workspaces, cli and since (required for live dispatch)')
        return cls(data['project'], data['owner_email'].strip().casefold(), frozenset(data['workspaces']),
                   data['observe'], since, cli, Path(os.environ.get('KITCHEN_SOCKET_PATH', state / 'kitchen.sock')),
                   state / 'computer-dispatch.sqlite3')


@dataclass(frozen=True)
class Handoff:
    request_id: str
    workspace: str
    prompt: str


def timestamp(value: str) -> datetime:
    # The system Python on macOS can predate fromisoformat's support for Z and nanoseconds.
    value = re.sub(r'\.(\d{1,9})(?=Z|[+-]\d\d:\d\d$)', lambda m: '.' + m[1][:6].ljust(6, '0'), value)
    at = datetime.fromisoformat(value.removesuffix('Z') + ('+00:00' if value.endswith('Z') else ''))
    if not at.tzinfo:
        raise ValueError('expected time zone')
    return at


def parse_handoff(text: str) -> Handoff | None:
    header, _, body = text.partition('\n')
    if header != HEADER:
        return None
    try:
        pairs = json.loads(body, object_pairs_hook=lambda items: items)
        if not isinstance(pairs, list) or len(pairs) != 3 or not body.lstrip().startswith('{'):
            return None
        values = dict(pairs)
        if set(values) != {'request_id', 'workspace', 'prompt'} or not all(isinstance(v, str) for v in values.values()):
            return None
        job = Handoff(**values)
        if (not UUID.fullmatch(job.request_id) or not job.workspace.strip() or not job.prompt.strip()
                or '\0' in job.prompt or len(job.prompt.encode()) > 8192):
            return None
        return job
    except (ValueError, TypeError, RecursionError):
        return None


def computer(cfg: InboxConfig, *args: str) -> str:
    """Only session reads. Pass neither credentials nor task contents on the command line."""
    if args[0] not in ('list', 'access', 'export'):
        raise ValueError('unsupported operation')
    try:
        result = subprocess.run([str(cfg.cli), 'computer', 'session', *args, '--non-interactive'],
                                cwd=cfg.db.parent, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL, timeout=25, check=False)
    except FileNotFoundError as e:
        raise ScanError('Perplexity CLI not found; check cli') from e
    except (OSError, subprocess.TimeoutExpired) as e:
        raise ScanError('Perplexity CLI unavailable or timed out') from e
    if result.returncode:
        raise ScanError(f'Computer session {args[0]} failed; check CLI version, account login and Project access')
    return result.stdout.decode('utf-8')


def sessions(cfg: InboxConfig, deadline: float) -> Iterator[str]:
    """List the whole dedicated Project. Pins and later updates can change page order."""
    cursor = None
    cursors, seen = set(), set()
    while True:
        if time.monotonic() >= deadline:
            raise ScanError('scan budget reached; check Project size')
        args = ['list', '--json', '--project', cfg.project, '--limit', '50']
        if cursor:
            args.extend(['--cursor', cursor])
        page = json.loads(computer(cfg, *args))
        if not isinstance(page['tasks'], list):
            raise ScanError('unexpected session list')
        for task in page['tasks']:
            sid = task['id']
            if (not UUID.fullmatch(sid) or sid in seen or task.get('status') != 'completed'
                    or any(task.get(k) is not False for k in ('archived', 'scheduled', 'incognito'))):
                continue
            seen.add(sid)
            yield sid
        cursor = page['next_cursor']
        if cursor is None:
            return
        if not isinstance(cursor, str) or not cursor or cursor in cursors:
            raise ScanError('invalid session list cursor')
        cursors.add(cursor)


def read_handoff(cfg: InboxConfig, session: str) -> Handoff | None:
    access = json.loads(computer(cfg, 'access', session, '--json'))
    owner = access.get('owner') or {}
    if (access.get('id') != session or access.get('access') != 'invited' or access.get('incognito') is not False
            or owner.get('you') is not True or (owner.get('email') or '').casefold() != cfg.owner_email
            or access.get('people') != [] or access.get('groups') != [] or access.get('shares_error') is not None):
        raise Refused('cannot verify owner-only access')
    export = computer(cfg, 'export', '--format', 'jsonl', session).strip()
    if not export:
        raise ScanError('empty session export')
    task, *records = map(json.loads, export.split('\n'))
    # An individual task can carry an export error even when the CLI exited successfully.
    if task.get('error') or task.get('type') != 'task' or task.get('task_id') != session:
        raise ScanError('incomplete or mismatched session export')
    if ((task.get('project') or {}).get('id') != cfg.project or task.get('archived') is not False
            or task.get('side_chat') is not False or task.get('status') != 'completed'):
        raise Refused('session outside the active Project inbox')
    if not records or any(r.get('task_id') != session or r.get('error') for r in records):
        raise ScanError('incomplete or mismatched session records')
    first = records[0]
    if first.get('type') != 'turn' or first.get('turn') != 1 or not first.get('at'):
        raise ScanError('missing first turn or timestamp')
    if cfg.since and timestamp(first['at']) <= cfg.since:
        return None
    # Never look for commands in a later turn, title, answer, tool call or preview.
    if task.get('turns') != 1 or any(r.get('type') != 'item' or r.get('turn') != 1 for r in records[1:]):
        return None
    messages = [r.get('text') for r in records[1:] if r.get('kind') == 'user_message']
    if len(messages) != 1 or not isinstance(messages[0], str):
        return None
    return parse_handoff(messages[0])


def open_ledger(cfg: InboxConfig) -> sqlite3.Connection:
    db = sqlite3.connect(cfg.db, timeout=2)
    db.execute('PRAGMA synchronous=FULL')
    db.execute('''CREATE TABLE IF NOT EXISTS inbox(
        project TEXT NOT NULL, session TEXT NOT NULL, request_id TEXT, digest TEXT,
        workspace TEXT, state TEXT NOT NULL, tab TEXT,
        PRIMARY KEY(project, session), UNIQUE(project, request_id))''')
    return db


def claim(db: sqlite3.Connection, cfg: InboxConfig, session: str, job: Handoff, workspace: str) -> str:
    """Commit the claim before sending anything. Never hold SQLite locks over RPC."""
    digest = hashlib.sha256(json.dumps([workspace, job.prompt]).encode()).hexdigest()
    with db:
        db.execute('BEGIN IMMEDIATE')
        old = db.execute('SELECT digest FROM inbox WHERE project=? AND request_id=?',
                         (cfg.project, job.request_id)).fetchone()
        if old:
            state = 'duplicate' if old[0] == digest else 'conflict'
            db.execute('INSERT OR IGNORE INTO inbox(project,session,state) VALUES (?,?,?)', (cfg.project, session, state))
            return state
        inserted = db.execute("INSERT OR IGNORE INTO inbox(project,session,request_id,digest,workspace,state) "
                              "VALUES (?,?,?,?,?,'creating')", (cfg.project, session, job.request_id, digest, workspace))
        return 'creating' if inserted.rowcount else 'duplicate'


def kitchen_request(path: Path, method: Literal['workspace.list', 'tab.create'], params: dict) -> dict | list:
    request = json.dumps({'id': 1, 'method': method, 'params': params, 'caller': {}}).encode() + b'\n'
    with socket.socket(socket.AF_UNIX) as stream:
        stream.settimeout(5)
        try:
            stream.connect(str(path))
        except OSError as e:
            raise Offline('Kitchen socket unavailable') from e
        try:
            stream.settimeout(600 if method == 'tab.create' else 5)
            stream.sendall(request)
            with stream.makefile('rb') as reader:
                line = reader.readline(8 << 20)
            if not line.endswith(b'\n'):
                raise Unconfirmed('missing Kitchen response')
            response = json.loads(line)
            if response.get('id') != 1:
                raise Unconfirmed('mismatched Kitchen response')
            if response.get('ok') is False:
                raise Refused('Kitchen refused the request')
            result = response.get('result')
            if response.get('ok') is not True or not isinstance(result, list if method == 'workspace.list' else dict):
                raise Unconfirmed('invalid Kitchen response')
            return result
        except (OSError, ValueError, AttributeError) as e:
            raise Unconfirmed('Kitchen disconnected before confirming') from e


def resolve_dispatch(cfg: InboxConfig, workspaces: list[dict], workspace: str) -> str:
    matches = [w for w in workspaces if workspace in (w['id'], w['name'])]
    if len(matches) != 1 or matches[0]['id'] not in cfg.workspaces:
        raise Refused('unknown, ambiguous or unapproved workspace')
    wid = matches[0]['id']
    # Kitchen resolves numeric indexes first, then the first matching ID or name.
    if any(w['id'] != wid and (w['name'] == wid or (wid.isdigit() and int(wid) == w['index'])) for w in workspaces):
        raise Refused('workspace ID shadows another handle')
    return wid


def reconcile_launch(cfg: InboxConfig, db: sqlite3.Connection, live: list[dict]) -> int:
    """An interrupted create may already have a tab. Only retry the read, not the write."""
    recovered = 0
    rows = db.execute("SELECT session,request_id,workspace FROM inbox WHERE project=? AND state IN ('creating','uncertain')",
                      (cfg.project,)).fetchall()
    with db:
        for session, key, ws in rows:
            matches = [t['id'] for w in live if w['id'] == ws for t in w['tabs'] if t['title'] == 'kd-' + key]
            tab = matches[0] if len(matches) == 1 else None
            db.execute('UPDATE inbox SET state=?,tab=? WHERE project=? AND session=?',
                       ('started' if tab else 'uncertain', tab, cfg.project, session))
            recovered += int(tab is not None)
    return recovered


def launch_one(cfg: InboxConfig, db: sqlite3.Connection, session: str, job: Handoff, workspace: str) -> str:
    state = claim(db, cfg, session, job, workspace)
    if state != 'creating':
        return state
    tab = None
    try:
        result = kitchen_request(cfg.socket, 'tab.create', {
            'workspace': workspace, 'focus': False, 'title': 'kd-' + job.request_id, 'prompt': job.prompt,
        })
        if (result.get('workspace') != workspace or not isinstance(result.get('id'), str)
                or not KITCHEN_ID.fullmatch(result['id'])):
            raise Unconfirmed('invalid tab receipt')
        tab, state = result['id'], 'started'
    except Offline:
        with db:
            db.execute("DELETE FROM inbox WHERE project=? AND session=? AND state='creating'", (cfg.project, session))
        raise
    except Unconfirmed:
        state = 'uncertain'
    except Refused:
        state = 'failed'
    with db:
        db.execute('UPDATE inbox SET state=?,tab=? WHERE project=? AND session=?', (state, tab, cfg.project, session))
    return state


def scan(cfg: InboxConfig, stats: dict) -> None:
    # Budget leaves room for one 600s create before the plugin's 720s timeout.
    deadline = time.monotonic() + 60
    with closing(open_ledger(cfg) if not cfg.observe else sqlite3.connect(':memory:')) as db:
        if not cfg.observe:
            stats['started'] += reconcile_launch(cfg, db, kitchen_request(cfg.socket, 'workspace.list', {}))
        for sid in sessions(cfg, deadline):
            if time.monotonic() >= deadline:
                stats['error'] = 'scan budget reached; resume next pass'
                break
            if not cfg.observe and db.execute('SELECT 1 FROM inbox WHERE project=? AND session=?',
                                              (cfg.project, sid)).fetchone():
                continue
            try:
                job = read_handoff(cfg, sid)
                if job is None:
                    state = 'ignored'
                else:
                    ws = resolve_dispatch(cfg, kitchen_request(cfg.socket, 'workspace.list', {}), job.workspace)
                    state = 'eligible' if cfg.observe else launch_one(cfg, db, sid, job, ws)
            except Refused:
                state = 'rejected'
            except ScanError as e:
                stats['error'] = str(e)
                if isinstance(e, (Offline, Unconfirmed)):
                    break
                continue
            if not cfg.observe and state in ('ignored', 'rejected'):
                with db:
                    db.execute('INSERT OR IGNORE INTO inbox(project,session,state) VALUES (?,?,?)', (cfg.project, sid, state))
            if state in ('failed', 'conflict', 'rejected'):
                stats['failed'] += 1
            elif state in ('started', 'eligible', 'ignored', 'duplicate'):
                stats[state] += 1
        if not cfg.observe:
            stats['uncertain'] = db.execute("SELECT count(*) FROM inbox WHERE project=? AND state='uncertain'",
                                            (cfg.project,)).fetchone()[0]


def main() -> None:
    os.umask(0o077)
    stats = dict.fromkeys(('started', 'eligible', 'ignored', 'duplicate', 'failed', 'uncertain'), 0)
    try:
        scan(InboxConfig.load(json.load(sys.stdin)), stats)
    except ScanError as e:
        stats['error'] = str(e)
    except (KeyError, AttributeError, TypeError, ValueError, OSError, sqlite3.Error) as e:
        stats['error'] = f'check config, local ledger and CLI response ({type(e).__name__})'
    print(json.dumps(stats))


if __name__ == '__main__':
    main()
