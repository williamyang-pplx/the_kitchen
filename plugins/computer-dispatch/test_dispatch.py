"""Fixture Computer CLI, disposable SQLite ledger and local Kitchen socket."""
import json
import os
import socket
import tempfile
import threading
import unittest
from contextlib import closing
from dataclasses import replace
from pathlib import Path
from unittest.mock import patch

import dispatch as d

PROJECT = '11111111-1111-4111-8111-111111111111'
SID = '22222222-2222-4222-8222-222222222222'
SID2 = '33333333-3333-4333-8333-333333333333'
KEY = '44444444-4444-4444-8444-444444444444'
WS = '23b54c63'
TAB = 'aabbccdd'
EMAIL = 'owner@example.org'
LIVE = [{'id': WS, 'index': 1, 'name': 'Investigations', 'tabs': []}]
REQUEST = {'request_id': KEY, 'workspace': 'Investigations', 'prompt': 'Investigate: x & y. Report only.'}
TEXT = d.HEADER + '\n' + json.dumps(REQUEST)
TASK = {'id': SID, 'archived': False, 'incognito': False, 'scheduled': False, 'status': 'completed'}
ACCESS = {'id': SID, 'owner': {'you': True, 'email': EMAIL}, 'access': 'invited', 'people': [], 'groups': [],
          'incognito': False, 'shares_error': None}
HEADER = {'type': 'task', 'task_id': SID, 'project': {'id': PROJECT}, 'archived': False,
          'side_chat': False, 'turns': 1, 'status': 'completed'}
TURN = {'type': 'turn', 'turn': 1, 'task_id': SID, 'at': '2026-12-22T10:01:00.123456789Z'}
ITEM = {'type': 'item', 'task_id': SID, 'kind': 'user_message', 'turn': 1, 'text': TEXT}


def transcript(*rows):
    return '\n'.join(map(json.dumps, rows)) + '\n'


def config(home):
    return {'project': PROJECT, 'owner_email': EMAIL, 'workspaces': [WS], 'cli': str(home / 'perplexity'),
            'since': '2026-12-22T10:00:00Z', 'observe': False}


def fixture_cli(home):
    cli = home / 'perplexity'
    cli.write_text('''#!/usr/bin/env python3
import sys, json
from pathlib import Path
home = Path(__file__).parent
args = sys.argv[1:]
with (home / 'calls').open('a') as f:
    print(json.dumps(args), file=f)
assert args[:2] == ['computer','session'] and args[-1] == '--non-interactive'
assert args[2] in ('list', 'access', 'export')
print((home / args[2]).read_text())
''')
    cli.chmod(0o700)
    (home / 'list').write_text(json.dumps({'tasks': [TASK], 'next_cursor': None}))
    (home / 'access').write_text(json.dumps(ACCESS))
    (home / 'export').write_text(transcript(HEADER, TURN, ITEM))


class ProjectDispatchTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)
        env = patch.dict(os.environ, KITCHEN_STATE_DIR=tmp.name, KITCHEN_SOCKET_PATH=str(self.home / 's'))
        env.start()
        self.addCleanup(env.stop)
        self.cfg = d.InboxConfig.load(config(self.home))
        self.job = d.parse_handoff(TEXT)
        self.db = d.open_ledger(self.cfg)
        self.addCleanup(self.db.close)

    def test_strict_first_message(self):
        self.assertEqual(self.job, d.Handoff(KEY, 'Investigations', REQUEST['prompt']))
        for text in ['quote ' + TEXT, TEXT + ' trailing', TEXT[:-1] + ',"prompt":"other"}',
                     d.HEADER + '\n' + json.dumps([list(p) for p in REQUEST.items()]),
                     d.HEADER + '\n' + json.dumps(dict(REQUEST, sender='owner')),
                     d.HEADER + '\n' + json.dumps(dict(REQUEST, prompt='λ' * 4097))]:
            self.assertIsNone(d.parse_handoff(text))
        for rows in [(HEADER, TURN, dict(ITEM, kind='answer_markdown')),
                     (HEADER, TURN, dict(ITEM, text='other'), dict(ITEM, turn=2)),
                     (HEADER, TURN, ITEM, ITEM), (HEADER, dict(TURN, at='2026-12-22T10:00:00Z'), ITEM)]:
            with patch.object(d, 'computer', side_effect=[json.dumps(ACCESS), transcript(*rows)]):
                self.assertIsNone(d.read_handoff(self.cfg, SID))

    def test_project_pagination(self):
        pages = [{'tasks': [dict(TASK, status='running'), dict(TASK, scheduled=True)], 'next_cursor': 'next'},
                 {'tasks': [TASK, TASK, dict(TASK, id=SID2, archived=True)], 'next_cursor': None}]
        with patch.object(d, 'computer', side_effect=list(map(json.dumps, pages))) as cli:
            self.assertEqual(list(d.sessions(self.cfg, float('inf'))), [SID])
            self.assertEqual(cli.call_args.args[-2:], ('--cursor', 'next'))
        with patch.object(d, 'computer', return_value=json.dumps(pages[0])), self.assertRaises(d.ScanError):
            list(d.sessions(self.cfg, float('inf')))

    def test_owner_only(self):
        for patch_data in [{'id': SID2}, {'owner': None}, {'owner': {'email': EMAIL, 'you': False}},
                           {'owner': {'email': 'other@example.org', 'you': True}}, {'access': 'project'},
                           {'access': 'public'}, {'groups': None}, {'groups': [{}]}, {'people': [{}]},
                           {'incognito': True}, {'shares_error': 'denied'}]:
            with patch.object(d, 'computer', return_value=json.dumps({**ACCESS, **patch_data})) as cli:
                with self.assertRaises(d.Refused):
                    d.read_handoff(self.cfg, SID)
                self.assertEqual(cli.call_count, 1)
        for change in [{'project': None}, {'project': {'id': SID2}}, {'task_id': SID2}, {'archived': True},
                       {'side_chat': True}, {'error': 'unreadable'}, {'status': 'running'}]:
            export = transcript({**HEADER, **change}, TURN, ITEM)
            with patch.object(d, 'computer', side_effect=[json.dumps(ACCESS), export]), self.assertRaises(d.ScanError):
                d.read_handoff(self.cfg, SID)

    def test_unreadable_export_does_not_consume_request(self):
        stats = {'started': 0}
        with patch.object(d, 'sessions', return_value=[SID]), patch.object(d, 'kitchen_request', return_value=LIVE), \
                patch.object(d, 'computer', side_effect=[json.dumps(ACCESS), transcript(dict(HEADER, error='unread'))]):
            d.scan(self.cfg, stats)
        self.assertIn('incomplete', stats['error'])
        self.assertFalse(self.db.execute('SELECT * FROM inbox').fetchall())

    def test_dedup_and_recovery(self):
        with patch.object(d, 'kitchen_request', side_effect=d.Unconfirmed):
            self.assertEqual(d.launch_one(self.cfg, self.db, SID, self.job, WS), 'uncertain')
        with closing(d.open_ledger(self.cfg)) as db, patch.object(d, 'kitchen_request') as rpc:
            self.assertEqual(d.launch_one(self.cfg, db, SID2, self.job, WS), 'duplicate')
            self.assertEqual(d.launch_one(self.cfg, db, PROJECT, replace(self.job, prompt='new'), WS), 'conflict')
            rpc.assert_not_called()
            self.assertEqual(d.reconcile_launch(self.cfg, db, LIVE), 0)
            tabs = [{'title': 'kd-' + KEY, 'id': TAB}]
            self.assertEqual(d.reconcile_launch(self.cfg, db, [dict(LIVE[0], tabs=tabs)]), 1)
            self.assertEqual(db.execute('SELECT state,tab FROM inbox WHERE session=?', (SID,)).fetchone(), ('started', TAB))

    def test_offline_before_send(self):
        with self.assertRaises(d.Offline):
            d.launch_one(self.cfg, self.db, SID, self.job, WS)
        self.assertFalse(self.db.execute('SELECT * FROM inbox').fetchall())
        self.assertEqual(d.claim(self.db, self.cfg, SID, self.job, WS), 'creating')
        d.reconcile_launch(self.cfg, self.db, LIVE)
        self.assertEqual(self.db.execute('SELECT state FROM inbox').fetchone()[0], 'uncertain')

    def test_observation_and_routing(self):
        self.assertEqual(d.resolve_dispatch(self.cfg, LIVE, WS), WS)
        for live in [[], LIVE * 2, LIVE + [{'id': TAB, 'index': 2, 'name': WS}], [dict(LIVE[0], id=TAB)]]:
            with self.assertRaises(d.Refused):
                d.resolve_dispatch(self.cfg, live, 'Investigations')
        with self.assertRaises(d.ScanError):
            d.InboxConfig.load(dict(config(self.home), since=''))
        with patch.object(d, 'sessions', return_value=[SID]), patch.object(d, 'read_handoff', return_value=self.job), \
                patch.object(d, 'kitchen_request', return_value=LIVE) as rpc:
            stats = {'eligible': 0}
            d.scan(replace(self.cfg, observe=True, db=self.home / 'unused'), stats)
            self.assertEqual(stats['eligible'], 1)
            self.assertFalse((self.home / 'unused').exists())
            rpc.assert_called_once_with(self.cfg.socket, 'workspace.list', {})

    def test_cli_to_socket_and_replay(self):
        fixture_cli(self.home)
        calls = []
        with socket.socket(socket.AF_UNIX) as server:
            server.bind(str(self.cfg.socket))
            server.settimeout(5)
            server.listen()

            def serve():
                for _ in range(4):
                    with server.accept()[0] as conn, conn.makefile('rb') as reader:
                        req = json.loads(reader.readline())
                        calls.append(req)
                        result = LIVE if req['method'] == 'workspace.list' else {'id': TAB, 'workspace': WS}
                        conn.sendall((json.dumps({'id': 1, 'ok': True, 'result': result}) + '\n').encode())

            worker = threading.Thread(target=serve, daemon=True)
            worker.start()
            stats = {'started': 0}
            d.scan(self.cfg, stats)
            d.scan(self.cfg, stats)
            worker.join(timeout=5)
        self.assertEqual(stats['started'], 1)
        self.assertEqual([c['params'] for c in calls if c['method'] == 'tab.create'],
                         [{'workspace': WS, 'title': 'kd-' + KEY, 'focus': False, 'prompt': REQUEST['prompt']}])
        cli = [json.loads(line) for line in (self.home / 'calls').read_text().splitlines()]
        self.assertEqual([c[2] for c in cli], ['list', 'access', 'export', 'list'])
        self.assertIn(PROJECT, cli[0])
        self.assertIn('jsonl', cli[2])
        self.assertNotIn(REQUEST['prompt'].encode(), self.cfg.db.read_bytes())


if __name__ == '__main__':
    unittest.main()
