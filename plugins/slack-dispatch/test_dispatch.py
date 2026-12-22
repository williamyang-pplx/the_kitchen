"""Offline tests: real Slack envelope types, SQLite, and a disposable Kitchen socket."""
import json
import os
import socket
import sqlite3
import tempfile
import threading
import unittest
from concurrent.futures import ThreadPoolExecutor
from dataclasses import replace
from pathlib import Path
from unittest.mock import Mock, patch

import dispatch as d

WS = '23b54c63'
TAB = 'abc12345'
LIVE = [{'id': WS, 'name': 'Investigations', 'index': 2, 'tabs': []}]
PREFIX = '<@UCOMPUTER> kitchen-dispatch '
CONFIG = '''
team = "T1"
channel = "C1"
owner = "U1"
computer = "UCOMPUTER"
computer_app = "ACOMPUTER"
kitchen_app = "AKITCHEN"
since = "1700000000.000000"
socket = "{socket}"
[routes]
Investigations = "23b54c63"
[owner_grant]
actions = ["dispatch", "list", "status"]
workspaces = ["23b54c63"]
[observers.reviewer]
app_id = "AREVIEW"
bot_id = "BREVIEW"
'''


def message(n=1, command='Investigations: find x: y', **changes):
    return dict({'type': 'message', 'channel': 'C1', 'user': 'U1', 'ts': f'1700000000.{n:06}',
                 'text': PREFIX + command}, **changes)


def envelope(event, **changes):
    payload = dict({'type': 'event_callback', 'team_id': 'T1', 'api_app_id': 'AKITCHEN', 'event': event}, **changes)
    return d.SocketModeRequest(type='events_api', envelope_id='env', payload=payload)


class DispatchTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)
        self.config = self.home / '.config/kitchen-slack-dispatch/config.toml'
        self.config.parent.mkdir(parents=True)
        self.config.write_text(CONFIG.format(socket=self.home / 'k.sock'))
        self.enterContext(patch.dict(os.environ, HOME=tmp.name))
        cfg = d.load_dispatch_config()
        self.assertTrue(cfg.observe)
        self.cfg = replace(cfg, observe=False)
        d.enroll(self.cfg)

    def rows(self):
        with d.open_ledger(self.cfg) as db:
            return db.execute('SELECT * FROM inbox ORDER BY ts').fetchall()

    def accept(self, *args, **kwargs):
        d.accept_message(self.cfg, 'T1', message(*args, **kwargs))

    def test_private_owner_only(self):
        for changes in [{'channel': 'C2'}, {'channel_type': 'mpim'}, {'user_team': 'T2'}, {'user': 'U2'},
                        {'bot_id': 'BKITCHEN'}, {'app_id': 'ACOMPUTER'},
                        {'metadata': {'event_type': 'computer_send'}}, {'blocks': [{'block_id': 'computer_send'}]},
                        {'thread_ts': '1700000000.000000'}, {'hidden': True}, {'edited': {'user': 'U1'}},
                        {'subtype': 'message_changed'}, {'text': 'quote ' + PREFIX + 'Investigations: hi'},
                        {'ts': self.cfg.since}, {'files': [{}]}, {'attachments': [{}]}, {'type': 'reaction_added'}]:
            self.accept(**changes)
        for changes in [{'team_id': 'T2'}, {'api_app_id': 'AOTHER'}, {'is_ext_shared_channel': True}]:
            d.on_envelope(self.cfg, Mock(), envelope(message(), **changes))
        d.accept_message(replace(self.cfg, observe=True), 'T1', message())
        self.assertFalse(self.rows())
        for n, cmd in enumerate(['1: hi', 'missing: hi', 'Investigations:', 'Investigations: ' + 'λ' * 4097], 1):
            self.accept(n, cmd)
        self.assertEqual([r['status'] for r in self.rows()], ['failed'] * 4)
        self.accept(5, WS + ': find &lt;x&gt; &amp; y')
        self.assertEqual(self.rows()[-1]['prompt'], 'find <x> & y')

    def test_teammate_identity_and_grant_isolation(self):
        candidate = message(user='UBOT', bot_id='BREVIEW', bot_profile={'app_id': 'AREVIEW'},
                            text='kitchen-review owner/repo#7 ' + 'a' * 40)
        with self.assertLogs(d.LOG, level='INFO') as logs:
            for fields in [{}, {'bot_id': 'BOTHER'}, {'app_id': 'ACOMPUTER'}, {'bot_profile': {}},
                           {'app_id': 'AKITCHEN'}, {'user': 'U1', 'text': PREFIX + 'Investigations: hi'}]:
                d.accept_message(self.cfg, 'T1', {**candidate, **fields})
            web = Mock()
            web.conversations_history.return_value = {'messages': [candidate, message(0)]}
            d.recover_history(self.cfg, web)
        self.assertEqual(len(logs.output), 2)
        self.assertFalse(self.rows())
        self.config.write_text(self.config.read_text() + 'actions = ["dispatch"]\n')
        with self.assertRaises(ValueError):
            d.load_dispatch_config()
        self.accept()
        revoked = replace(self.cfg, grants={})
        with patch.object(d, 'kitchen_request') as rpc:
            d.launch_one(revoked, self.rows()[0])
            rpc.assert_not_called()
        self.assertEqual(self.rows()[0]['status'], 'failed')

    def test_automated_work_key_contract(self):
        job = d.DispatchIntent('bot:AREVIEW:BREVIEW', 'review', message()['ts'], WS, work_key='repo#5:sha1')
        for n, intent in enumerate([job, job, replace(job, work_key='repo#5:sha2'), replace(job, principal='bot:A2:B2')], 1):
            with d.open_ledger(self.cfg) as db:
                d.store_intent(db, self.cfg, replace(intent, ts=message(n)['ts']))
        with d.open_ledger(self.cfg) as db:
            d.store_intent(db, self.cfg, job)
        one, alias, new, other = self.rows()
        self.assertEqual((alias['status'], alias['target_receipt']), ('duplicate', one['receipt']))
        self.assertEqual([new['target_receipt'], other['target_receipt']], [None, None])
        with self.assertRaises(ValueError), d.open_ledger(self.cfg) as db:
            d.store_intent(db, self.cfg, replace(job, ts=message(5)['ts'], workspace='ffffffff'))
        self.accept(6)
        self.accept(7)
        self.assertEqual(len(self.rows()), 6)

    def test_live_replay_and_history_overlap(self):
        client = Mock()
        client.send_socket_mode_response.side_effect = lambda ack: self.assertEqual(self.rows()[0]['status'], 'queued')
        with ThreadPoolExecutor(max_workers=4) as pool:
            list(pool.map(lambda _: d.on_envelope(self.cfg, client, envelope(message())), range(6)))
        self.assertEqual(client.send_socket_mode_response.call_count, 6)
        web = Mock()
        web.conversations_history.side_effect = [
            {'messages': [message(2)], 'response_metadata': {'next_cursor': 'page2'}},
            {'messages': [message(thread_ts=message()['ts']), message(0)]},
        ]
        d.recover_history(self.cfg, web)
        self.assertEqual(len(self.rows()), 2)
        self.assertEqual(web.conversations_history.call_args.kwargs['cursor'], 'page2')
        web.conversations_history.side_effect = [{'messages': [message(3)], 'has_more': True}]
        with self.assertRaises(ValueError):
            d.recover_history(self.cfg, web)
        with d.open_ledger(self.cfg) as db:
            self.assertEqual(db.execute('SELECT through_ts FROM checkpoint').fetchone()[0], message(2)['ts'])
        d.watch_connection(self.cfg, '{"type":"hello"}')
        self.assertTrue(self.cfg.history_needed.is_set())
        self.cfg.history_needed.clear()
        with patch.object(d, 'store_intent', side_effect=sqlite3.OperationalError), self.assertLogs(d.LOG):
            d.on_envelope(self.cfg, client, envelope(message(4)))
        self.assertTrue(self.cfg.history_needed.is_set())
        self.assertEqual(client.send_socket_mode_response.call_count, 6)

    def test_enrollment_is_explicit(self):
        with self.assertRaises(FileExistsError):
            d.enroll(self.cfg)
        with self.assertRaises(ValueError):
            d.accept_message(replace(self.cfg, since=message(0)['ts'].replace('1700', '1600')), 'T1', message())
        self.cfg.db.unlink()
        with self.assertRaises(sqlite3.OperationalError):
            self.accept()
        self.assertFalse(self.cfg.db.exists())

    def relay(self, *responses):
        listener = self.enterContext(socket.socket(socket.AF_UNIX))
        listener.settimeout(3)
        listener.bind(str(self.cfg.socket))
        listener.listen()
        requests = []

        def serve():
            for response in responses:
                with listener.accept()[0] as conn, conn.makefile('rb') as f:
                    requests.append(json.loads(f.readline()))
                    if response:
                        conn.sendall(json.dumps(response).encode() + b'\n')

        thread = threading.Thread(target=serve, daemon=True)
        thread.start()
        self.addCleanup(thread.join, 3)
        return requests

    def test_sleep_and_reconnect(self):
        self.accept()
        row = self.rows()[0]
        with self.assertRaises(d.Offline):
            d.launch_one(self.cfg, row)
        self.assertEqual(self.rows()[0]['status'], 'queued')
        requests = self.relay({'id': 1, 'ok': True, 'result': LIVE},
                              {'id': 1, 'ok': True, 'result': {'workspace': WS, 'id': TAB}})
        d.launch_one(self.cfg, row)
        self.assertEqual([r['method'] for r in requests], ['workspace.list', 'tab.create'])
        self.assertEqual(requests[1]['caller'], {})
        self.assertEqual(requests[1]['params'], {'workspace': WS, 'title': row['receipt'], 'focus': False,
                                                 'prompt': d.dispatch_prompt('find x: y', row['receipt'])})
        self.assertEqual(self.rows()[0]['tab'], TAB)

    def test_lost_create(self):
        self.accept()
        self.accept(2)
        ok = {'id': 1, 'ok': True, 'result': LIVE}
        requests = self.relay(ok, {'id': 0, 'ok': False}, ok, ok, None, ok)
        for row in self.rows():
            d.launch_one(self.cfg, row)
        self.assertEqual([r['method'] for r in requests].count('tab.create'), 2)
        self.assertEqual([r['status'] for r in self.rows()], ['uncertain', 'uncertain'])
        self.assertTrue(all(r['prompt'] is None for r in self.rows()))

    def test_interrupted_create_reconciles_by_title(self):
        self.accept()
        with d.open_ledger(self.cfg) as db:
            db.execute("UPDATE inbox SET status='creating'")
        receipt = self.rows()[0]['receipt']
        tab = {'id': TAB, 'title': receipt}
        with patch.object(d, 'kitchen_request', return_value=[dict(LIVE[0], tabs=[tab])]) as rpc:
            d.reconcile_launch(self.cfg, receipt)
            rpc.assert_called_once_with(self.cfg.socket, 'workspace.list', {})
        self.assertEqual(self.rows()[0]['tab'], TAB)

    def test_status_recovers_a_late_tab_without_relaunch(self):
        self.accept()
        receipt = self.rows()[0]['receipt']
        d.finish_launch(self.cfg, receipt, 'uncertain')
        self.accept(2, 'status ' + receipt)
        tab = {'id': TAB, 'title': receipt}
        web = Mock()
        web.chat_postMessage.return_value = {'ts': '1700000005.000003'}
        with patch.object(d, 'kitchen_request', return_value=[dict(LIVE[0], tabs=[tab])]) as rpc:
            d.send_notice(self.cfg, web, self.rows()[1])
            rpc.assert_called_once_with(self.cfg.socket, 'workspace.list', {})
        self.assertIn(TAB, web.chat_postMessage.call_args.kwargs['text'])
        self.assertEqual(self.rows()[0]['status'], 'started')

    def test_pre_send_and_workspace_refusals(self):
        self.accept()
        with patch.object(d, 'kitchen_request', side_effect=[LIVE, d.Offline]), self.assertRaises(d.Offline):
            d.launch_one(self.cfg, self.rows()[0])
        self.assertEqual(self.rows()[0]['status'], 'queued')
        for n, live in enumerate([[], [dict(LIVE[0], name='new')], LIVE + LIVE, LIVE + [{'id': 'other', 'name': WS}]], 1):
            self.accept(n)
            with patch.object(d, 'kitchen_request', return_value=live) as rpc:
                d.launch_one(self.cfg, self.rows()[-1])
                self.assertEqual(rpc.call_count, 1)
            self.assertEqual(self.rows()[-1]['status'], 'failed')

    def test_thread_receipts_and_reply(self):
        self.accept()
        web = Mock()
        web.chat_postMessage.return_value = {'ts': '1700000005.000002'}
        receipt = self.rows()[0]['receipt']
        d.finish_launch(self.cfg, receipt, 'started', tab=TAB)
        d.send_notice(self.cfg, web, self.rows()[0])
        first = web.chat_postMessage.call_args.kwargs
        self.assertIn('Queued', first['text'])
        self.assertEqual(first['thread_ts'], message()['ts'])
        started = self.rows()[0]
        self.assertEqual(started['posted_version'], 1)
        for cfg, tab in [(self.cfg, '12345678'), (replace(self.cfg, grants={}), TAB)]:
            with self.assertRaises(ValueError):
                d.submit_reply(cfg, WS, tab, 'no')
        for _ in range(2):
            d.submit_reply(self.cfg, WS, TAB, 'pong <@U2>')
        with self.assertRaises(ValueError):
            d.submit_reply(self.cfg, WS, TAB, 'different')
        d.send_notice(self.cfg, web, started)
        self.assertEqual(self.rows()[0]['posted_version'], 2)
        d.send_notice(self.cfg, web, self.rows()[0])
        update = web.chat_update.call_args.kwargs
        self.assertEqual(update['ts'], '1700000005.000002')
        self.assertIn('pong &lt;@U2&gt;', update['text'])
        self.assertEqual(self.rows()[0]['posted_version'], 3)
        self.accept(2, 'status ' + receipt)
        with d.open_ledger(self.cfg) as db:
            self.assertIn('pong', d.receipt_text(self.cfg, db, self.rows()[1]))
        self.accept(3, 'list')
        with patch.object(d, 'kitchen_request', return_value=LIVE + [{'id': 'other', 'name': 'Secret'}]):
            d.send_notice(self.cfg, web, self.rows()[2])
        self.assertNotIn('Secret', web.chat_postMessage.call_args.kwargs['text'])

    def test_notification_failures_never_repeat_create(self):
        self.accept()
        web = Mock()
        error = d.SlackApiError('rate limit', Mock(status_code=429, headers={'Retry-After': '23'}))
        self.assertEqual(d.slack_delay(error), 23)
        stop = threading.Event()

        def fail(**kwargs):
            stop.set()
            raise d.SlackApiError('not authorized', Mock(status_code=403))

        web.chat_postMessage.side_effect = fail
        with self.assertLogs(d.LOG):
            d.deliver_notices(self.cfg, web, stop)
        self.assertEqual(self.rows()[0]['retry_at'], -1)
        self.assertEqual(self.rows()[0]['status'], 'queued')


if __name__ == '__main__':
    unittest.main()
