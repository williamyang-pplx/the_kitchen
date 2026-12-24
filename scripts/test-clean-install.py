#!/usr/bin/env python3
"""Exercise a hidden Kitchen in a clean home, with Git, tmux and fake agents.

Run after `cargo build -p kitchen-app -p kitchenctl`. Pass a directory to retain
screenshots. The app and CLI must come from the same build.
"""

import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager


BIN = Path(__file__).resolve().parents[1] / 'target/debug'
TMUX = shutil.which('tmux')
SHOTS = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else None


def eventually(check, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if check():
            return
        time.sleep(0.1)
    raise AssertionError(f'Condition at line {check.__code__.co_firstlineno} did not become true')


class Fixture:
    def __init__(self, root):
        self.root = root
        self.bin = root / 'bin'
        self.home = root / 'home'
        self.state = self.home / '.kitchen'
        self.socket = self.state / 'kitchen.sock'
        self.settings = self.state / 'settings.toml'
        self.bin.mkdir()
        (self.state / 'plugins').mkdir(parents=True)
        self.env = dict(HOME=str(self.home), PATH=f'{self.bin}:{BIN}:/usr/bin:/bin:/usr/sbin:/sbin',
                        SHELL='/bin/sh', LANG='en_US.UTF-8', TERM='xterm-256color',
                        KITCHEN_HIDDEN='1', KITCHEN_STATE_DIR=str(self.state), KITCHEN_SOCKET_PATH=str(self.socket),
                        GIT_CONFIG_GLOBAL='/dev/null', GIT_CONFIG_NOSYSTEM='1', TMUX_TMPDIR=str(root))
        (self.bin / 'tmux').symlink_to(TMUX)
        # tmux's login shell may reset PATH. Keep all tabs on the fixture toolchain.
        self.run(TMUX, '-L', 'kitchen', '-f', '/dev/null', 'new-session', '-d', '-s', 'holder', '/bin/sh')
        self.run(TMUX, '-L', 'kitchen', 'set', '-g', 'default-command', 'exec /bin/sh -i')

    def run(self, *args, cwd=None, fail=False, text=''):
        p = subprocess.run(args, cwd=cwd or self.root, env=self.env, text=True, input=text,
                           capture_output=True, timeout=30)
        assert (p.returncode != 0) == fail, (args, p.returncode, p.stderr, p.stdout)
        return p.stderr if fail else p.stdout.strip()

    def ctl(self, *args, **kw):
        result = self.run(BIN / 'kitchenctl', '--json', *args, **kw)
        return result if kw.get('fail') else json.loads(result)

    def comment(self, message):
        self.ctl('plan', 'open')
        time.sleep(0.45)
        for keys in ['<cmd-m>', message, '<cmd-enter>']:
            self.ctl('debug', 'keys', keys)
            time.sleep(0.15)
        eventually(lambda: any(c['body'] == message for c in self.ctl('plan', 'comments')))
        self.ctl('debug', 'keys', '<cmd-enter>')
        time.sleep(0.45)

    def shot(self, name):
        if SHOTS:
            SHOTS.mkdir(parents=True, exist_ok=True)
            time.sleep(0.6)
            self.ctl('debug', 'screenshot', SHOTS / (name + '.png'))

    def tool(self, name, body):
        path = self.bin / name
        path.write_text('#!/bin/sh\nset -e\n' + body + '\n')
        path.chmod(0o755)

    @contextmanager
    def app(self):
        self.socket.unlink(missing_ok=True)
        log = self.root / 'app.log'
        with log.open('w') as out:
            app = subprocess.Popen([BIN / 'kitchen-app'], env=self.env, cwd=self.home, stdout=out, stderr=out)
            try:
                eventually(lambda: self.socket.exists())
                assert self.ctl('ping')['pong']
                yield
            except Exception:
                print(log.read_text()[-2000:], file=sys.stderr)
                raise
            finally:
                app.terminate()
                app.wait(timeout=10)

    def git(self, repo, *args):
        return self.run('git', '-C', repo, '-c', 'user.name=Fixture', '-c', 'user.email=test@example.org', *args)

    def stop(self):
        self.run(TMUX, '-L', 'kitchen', 'kill-server')


def clean(f):
    repo = f.root / 'local project'
    sub = repo / 'src'
    sub.mkdir(parents=True)
    f.git(repo, 'init', '-q', '-b', 'trunk')
    with f.app():
        assert f.ctl('plugin', 'list') == []
        f.shot('clean')
        ws = f.ctl('workspace', 'new', '--repo', '.', cwd=sub)
        assert ws['repo_path'] == str(repo)
        f.ctl('workspace', 'bootstrap')
        assert not (f.home / '.bazelrc').exists()
        assert not (f.home / '.claude').exists()
        assert not any(h['installed'] for h in f.ctl('harness', 'list'))
        assert 'disabled' in f.ctl('slack', 'read-thread', 'bad', fail=True)
        for option in ['--task', '--prompt']:
            assert 'agent' in f.ctl('tab', 'new', option, 'test', fail=True)
        (f.bin / 'tmux').unlink()
        assert 'tmux' in f.ctl('tab', 'new', '--title', 'topic', fail=True)
        (f.bin / 'tmux').symlink_to(TMUX)
        assert len(f.ctl('worktree', 'list')) == 1
        main = f.ctl('tab', 'new', '--read')
        plan = Path(main['plan_file'])
        plan.parent.mkdir(parents=True, exist_ok=True)
        plan.write_text('# My plan\n')
        assert not f.git(repo, 'status', '--porcelain')
        assert f.ctl('tab', 'list')[0].get('harness') is None
        f.comment('keep this local')
        assert f.ctl('plan', 'comments')[0]['state'] == 'open'
        assert 'keep this local' not in f.ctl('tab', 'read-screen')['text']
        f.ctl('debug', 'keys', '<cmd-esc>')
        time.sleep(0.15)
        (sub / 'demo.py').write_text('def hello():\n    return 1\n')
        f.git(repo, 'add', '.')
        f.ctl('debug', 'keys', '<cmd-period>')
        f.shot('unborn')
        f.git(repo, 'commit', '-qm', 'first')
        f.git(repo, 'branch', 'local-feature')
        assert f.ctl('tab', 'new', '--branch', 'local-feature')['branch'] == 'local-feature'
        tab = f.ctl('tab', 'new', '--title', 'topic')
        assert tab['branch'] == 'topic'
        wt = Path(tab['worktree'])
        (wt / 'src/demo.py').write_text('def hello():\n    return 2\n')
        f.git(wt, 'commit', '-qam', 'local change')
        f.ctl('tab', 'send', '--enter', 'echo "$KITCHEN_DIFF_BASE" > "$HOME/base"')
        eventually(lambda: (f.home / 'base').exists())
        assert (f.home / 'base').read_text().strip() == f.git(repo, 'rev-parse', 'HEAD')
        f.ctl('debug', 'keys', '<cmd-period>')
        f.shot('committed')
        f.ctl('decor', 'set', 'src/demo.py', '--ns', 'example', '--host', 'local', '--worktree', str(wt),
              '--items', '[{"line":1,"message":"from outside Kitchen"}]')
        f.ctl('debug', 'keys', '<cmd-shift-p>')
        f.shot('empty-palette')
        f.ctl('debug', 'keys', '<esc>')
        # Add a user's own plugin, override its config and exercise the live command.
        plug = f.state / 'plugins/hello'
        plug.mkdir()
        (f.state / 'plugins.toml').write_text('[hello]\ngreeting="custom"\n')
        (plug / 'init.lua').write_text('kitchen.command("greet", function(ctx) print(kitchen.config.greeting, ctx.tab) end)\n'
                                      'kitchen.on("dashboard", function() end)\n')
        (plug / 'plugin.toml').write_text('name="hello"\napi=21\n[config]\ngreeting="default"\n')
        eventually(lambda: any('hello.greet' in p['commands'] for p in f.ctl('plugin', 'list')))
        f.ctl('plugin', 'run', 'hello.greet')
        logs = f.state / 'logs/plugins/hello.log'
        eventually(lambda: logs.exists() and 'custom' in logs.read_text() and tab['id'] in logs.read_text())
        f.shot('extension')
        shutil.rmtree(plug)
        eventually(lambda: not f.ctl('plugin', 'list'))
        assert not f.settings.exists()
    with f.app():
        assert f.ctl('identify')['focused']['tab'] == tab['id']
        f.ctl('debug', 'keys', '<cmd-period>')
        f.shot('restored')
    print('PASS clean home, main checkout, preflight, local Git, restart and plugin hot-load/removal')


def independent_agent(f):
    # A single installed agent, no dotfiles and no planning skill.
    f.tool('claude', '''printf '%s\\n' "$@" > "$HOME/generic-plan"
exec cat''')
    with f.app():
        f.ctl('workspace', 'bootstrap')
        tab = f.ctl('tab', 'new', '--task', 'support a local workflow')
        eventually(lambda: (f.home / 'generic-plan').exists() and tab['plan_file'] in (f.home / 'generic-plan').read_text())
        message = (f.home / 'generic-plan').read_text()
        assert 'Plan this task: support a local workflow' in message and 'low-level-plan' not in message
        assert tab['plan_file'] in message
        assert f.ctl('tab', 'list')[-1]['harness'] == 'claude'
        f.ctl('harness', 'use', 'opencode')
        before = f.ctl('worktree', 'list')
        assert 'not found' in f.ctl('tab', 'new', '--prompt', 'explicitly unavailable', fail=True)
        assert before == f.ctl('worktree', 'list')
        f.ctl('harness', 'use', 'auto')
        (f.bin / 'claude').unlink()
        f.tool('opencode', 'echo failed > "$HOME/tried"; exit 7')
        failed = f.ctl('tab', 'new', '--title', 'unsent', '--prompt', 'recover this message')
        eventually(lambda: 'Prompt saved at' in f.ctl('tab', 'read-screen')['text'])
        assert f.ctl('tab', 'list')[-1]['harness'] == 'opencode'
        assert any(p.read_text() == 'recover this message' for p in (Path(failed['worktree']) / '.kitchen').glob('prompt-*.md'))
        Path(failed['plan_file']).write_text('# Preserved plan')
        f.comment('agent has exited')
        assert f.ctl('plan', 'comments')[0]['state'] == 'open'
        assert 'agent has exited' not in f.ctl('tab', 'read-screen')['text']
    print('PASS single-agent discovery, generic task, explicit choice, failed launch and saved prompt')


def configured(f):
    repo = f.root / 'clone'
    f.run('git', 'clone', '-q', f.root / 'local project', repo)
    dot = f.home / 'Documents/dotfiles'
    for path in ['skills/dev/design/SKILL.md', 'opencode/plugins/example.ts', 'bazelrc', 'kitchen/instructions.md']:
        (dot / path).parent.mkdir(parents=True, exist_ok=True)
        (dot / path).write_text('Fixture convention')
    f.settings.write_text('default_harness="opencode"\nbranch_prefix="william/"\nviewer_default_dirs=["src"]\n'
                          'planning_skill="design"\nlarge_repo_optimizations=true\nsummary_model="haiku"\n'
                          'dotfiles_local="~/Documents/dotfiles"\nslack_read_enabled=true\nslack_self_user_id="U01234567"\n')
    f.tool('opencode', '''echo "$@" > "$HOME/oc-args"
if [ -n "$KITCHEN_PROMPT_FILE" ]; then cat "$KITCHEN_PROMPT_FILE" > "$HOME/oc-prompt"; fi
exec cat''')
    f.tool('claude', '''if [ "$1" = -p ]; then echo attempt >> "$HOME/attempts"; exit 1; fi
printf '%s\\n' "$@" > "$HOME/claude-args"
exec cat''')
    with f.app():
        f.ctl('workspace', 'new', '--repo', repo)
        f.ctl('workspace', 'bootstrap')
        eventually(lambda: len(f.ctl('worktree', 'list')) == 3)
        assert f.git(repo, 'config', '--local', 'core.untrackedCache') == 'true'
        for folder in ['.claude', '.codex', '.config/opencode']:
            assert (f.home / folder / 'skills/design').is_symlink()
        assert (f.home / '.config/opencode/plugins/example.ts').is_symlink()
        assert (f.home / '.bazelrc').read_text().count('try-import') == 1
        guide = f.ctl('guide')['content']
        assert guide.count('Fixture convention') == 1 and 'William' not in guide
        assert guide.strip() == f.run(BIN / 'kitchenctl', 'guide')
        tab = f.ctl('tab', 'new', '--title', 'custom plan', '--task', 'test me')
        assert tab['branch'] == 'william/custom-plan'
        prompt = f.home / 'oc-prompt'
        eventually(lambda: prompt.exists() and prompt.read_text().startswith('Use the skill design test me'))
        assert 'Fixture convention' in (Path(tab['plan_file']).parent / 'opencode-guide.md').read_text()
        Path(tab['plan_file']).write_text('# Draft')
        f.comment('please revise')
        eventually(lambda: f.ctl('plan', 'comments')[0]['state'] == 'sent')
        assert 'please revise' in f.ctl('tab', 'read-screen')['text']
        f.ctl('viewer', 'open', 'src/demo.py')
        time.sleep(0.6)
        f.ctl('debug', 'keys', '<cmd-o>')
        eventually(lambda: (f.home / 'attempts').exists())
        time.sleep(0.8)
        assert (f.home / 'attempts').read_text().splitlines() == ['attempt']
        f.shot('bounded-error')
        second = f.ctl('tab', 'new', '--read', '--harness', 'claude', '--prompt', 'direct handoff', '--no-focus')
        args = f.home / 'claude-args'
        eventually(lambda: args.exists() and args.read_text().endswith('direct handoff\n'))
        assert f.ctl('identify')['focused']['tab'] == tab['id']
        assert second['worktree'] == str(repo)
        assert not f.git(repo, 'status', '--porcelain')
        f.ctl('harness', 'use', 'auto')
        assert 'slack_self_user_id' in f.settings.read_text()
        assert f.ctl('tab', 'list')[0]['harness'] == 'opencode'
    print('PASS opted-in setup, guide, skill, OpenCode/Claude handoffs, spares, bounded summary errors')


if __name__ == '__main__':
    assert TMUX and (BIN / 'kitchen-app').exists() and (BIN / 'kitchenctl').exists()
    # Keep Unix socket paths short on macOS.
    with tempfile.TemporaryDirectory(prefix='kitchen-', dir='/tmp') as tmp:
        fixture = Fixture(Path(tmp).resolve())
        try:
            clean(fixture)
            independent_agent(fixture)
            configured(fixture)
        finally:
            fixture.stop()
