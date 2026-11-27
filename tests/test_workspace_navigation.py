#!/usr/bin/env python3
"""Public native Go To coverage: membership inventory and real palette focus."""
import json
import os
from pathlib import Path
import subprocess
import shutil
import sys
import unittest

from test_compatibility import MASIL, ROOT, Server, wait_for
from test_workspace_startup import start_client, stop_client

AGENT = ROOT / 'bin/masil-agent'


class WorkspaceNavigation(unittest.TestCase):
    def setUp(self):
        self.server = Server(MASIL)
        self.server.__enter__()
        self.addCleanup(self.server.__exit__)

    def cli(self, *args):
        result = subprocess.run([str(AGENT), 'agent', '--socket', str(self.server.socket), *args],
                                env=self.server.env, capture_output=True, text=True, timeout=15)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr, '')
        return json.loads(result.stdout)

    def test_locate_preserves_links_and_renamed_membership_without_writes(self):
        server = self.server
        server.run('new-session', '-d', '-s', '서울')
        server.run('link-window', '-s', 'main:0', '-t', '서울:7')
        server.run('link-window', '-s', 'main:0', '-t', '서울:8')
        before = self.cli('locate', '--limit', '200')
        shared = server.text('display-message', '-p', '-t', 'main:0', '#{pane_id}').strip()
        rows = [row for row in before['memberships'] if row['pane_id'] == shared]
        self.assertEqual(len(rows), 3)
        self.assertEqual(len({row['window_link_id'] for row in rows}), 3)
        self.assertEqual(len({row['window_id'] for row in rows}), 1)
        selected = next(row for row in rows if row['window_index'] == '7')
        server.run('move-window', '-s', '서울:7', '-t', '서울:9')
        server.run('rename-session', '-t', '서울', 'renamed')
        after = self.cli('locate', '--limit', '200')
        moved = next(row for row in after['memberships']
                     if row['window_link_id'] == selected['window_link_id'])
        for key in ('session_id', 'window_id', 'pane_id', 'boot', 'generation'):
            self.assertEqual(moved[key], selected[key])
        self.assertEqual(moved['window_index'], '9')
        self.assertEqual(moved['session'], 'renamed')
        self.assertEqual(self.cli('locate', 'no-such-workspace')['memberships'], [])
        self.assertFalse((server.path / '.local/state/masil/worktrees').exists())

    def test_native_fallback_refuses_zoom_hook_before_exact_focus(self):
        server = self.server
        # A compatibility core without the action ledger. Keep the real core
        # for layouts and hooks, but suppress its advertised ledger capability.
        directory = server.path / 'compat'
        directory.mkdir()
        shutil.copy2(AGENT, directory / 'masil-agent')
        wrapper = directory / 'masil'
        wrapper.write_text(f'#!{sys.executable}\nimport os,sys\n'
                           f'real={str(MASIL)!r}\n'
                           'args=[a.replace("#{masil_core_actions}", "") for a in sys.argv[1:]]\n'
                           'os.execv(real,[real,*args])\n')
        wrapper.chmod(0o700)
        server.run('new-session', '-d', '-s', 'hook-target')
        master, child = start_client(server, 'attach-session', '-t', 'main')
        self.addCleanup(stop_client, master, child)
        os.set_blocking(master, False)
        wait_for(lambda: server.text('list-clients', '-F', '#{client_name}').strip())
        client = server.text('list-clients', '-F', '#{client_name}').strip()
        pane = server.text('split-window', '-P', '-F', '#{pane_id}', '-t', 'main:0',
                           str(directory / 'masil-agent'), 'agent', '--socket', str(server.socket),
                           '--client', client, 'ui', '--compact', '--lang', 'en').strip()
        boot, generation = server.text('display-message', '-p', '-t', pane,
                                       '#{masil_core_boot_id} #{masil_pty_generation}').split()
        for key, value in {'@masil-sidebar-owned': '1', '@masil-sidebar-core-boot': boot,
                           '@masil-sidebar-manager': str(server.socket.resolve()).encode().hex(),
                           '@masil-sidebar-pty-generation': generation}.items():
            server.run('set-option', '-p', '-t', pane, key, value)
        server.run('resize-pane', '-Z', '-t', pane)
        server.run('set-hook', '-g', 'after-resize-pane', 'set-option -g @test-hook-ran yes')
        def screen():
            try:
                while os.read(master, 65536):
                    pass
            except BlockingIOError:
                pass
            return server.text('capture-pane', '-p', '-t', pane)
        wait_for(lambda: 'Agent' in screen(), timeout=10)
        server.run('send-keys', '-t', pane, '-l', ':')
        wait_for(lambda: 'Type to find' in screen(), timeout=5)
        server.run('send-keys', '-t', pane, '-l', 'hook-target')
        wait_for(lambda: 'hook-target' in screen() and 'Session' in screen(), timeout=5)
        server.run('send-keys', '-t', pane, 'Enter')
        try:
            wait_for(lambda: 'requires core focus' in screen(), timeout=10)
        except AssertionError:
            self.fail(screen())
        self.assertEqual(server.text('list-clients', '-F', '#{session_name}').strip(), 'main')
        self.assertEqual(server.text('display-message', '-p', '-t', pane,
                                     '#{pane_zoomed_flag}').strip(), '1')
        self.assertNotEqual(server.run('show-options', '-gv', '@test-hook-ran', check=False).returncode, 0)

    def test_palette_focuses_the_selected_session_membership(self):
        server = self.server
        server.run('new-session', '-d', '-s', 'chosen-workspace')
        server.run('link-window', '-s', 'main:0', '-t', 'chosen-workspace:7')
        server.run('select-window', '-t', 'chosen-workspace:7')
        master, child = start_client(server, 'attach-session', '-t', 'main')
        self.addCleanup(stop_client, master, child)
        os.set_blocking(master, False)
        def drain():
            try:
                while os.read(master, 65536):
                    pass
            except BlockingIOError:
                pass
        wait_for(lambda: server.text('list-clients', '-F', '#{client_name}').strip())
        client = server.text('list-clients', '-F', '#{client_name}').strip()
        pane = server.text('new-window', '-P', '-F', '#{pane_id}', '-t', 'main', '-n', 'desk',
                           str(AGENT), 'agent', '--socket', str(server.socket),
                           '--client', client, 'ui', '--lang', 'en').strip()
        def screen():
            drain()
            return server.text('capture-pane', '-p', '-t', pane)
        wait_for(lambda: 'Disconnected' not in screen() and 'Agent' in screen(), timeout=10)
        server.run('send-keys', '-t', pane, '-l', ':')
        wait_for(lambda: 'Type to find' in screen(), timeout=5)
        server.run('send-keys', '-t', pane, '-l', 'chosen-workspace')
        wait_for(lambda: 'chosen-workspace' in screen() and 'Session' in screen(), timeout=5)
        server.run('send-keys', '-t', pane, 'Enter')
        def focused():
            drain()
            return server.text('list-clients', '-F', '#{session_name}:#{window_index}').strip()
        try:
            wait_for(lambda: focused() == 'chosen-workspace:7', timeout=10)
        except AssertionError:
            self.fail(focused() + '\n' + screen())
        self.assertFalse((server.path / '.local/state/masil/worktrees').exists())


if __name__ == '__main__':
    unittest.main(verbosity=2)
