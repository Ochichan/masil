#!/usr/bin/env python3
"""Explicit close persistence, scoped identities and graceful shutdown."""
import json
import os
from pathlib import Path
import sqlite3
import socket
import signal
import subprocess
import sys
import unittest

from test_compatibility import MASIL, wait_for
from test_workspace_startup import ProductServer

AGENT = MASIL.with_name('masil-agent')


def closure_recorded(server, kind, target):
    directory = server.path / '.local/state/masil/operations'
    for path in directory.glob('*.sqlite3'):
        with sqlite3.connect(f'file:{path}?mode=ro', uri=True) as db:
            if not db.execute("SELECT 1 FROM sqlite_master WHERE name='workspace_closures'").fetchone():
                continue
            if db.execute('SELECT 1 FROM workspace_closures WHERE kind=? AND target=?',
                          (kind, target)).fetchone():
                return True
    return False


def server_alive(server):
    # A stale socket pathname can remain after the server has exited.
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(.1)
        try:
            client.connect(str(server.socket))
            return True
        except (ConnectionRefusedError, FileNotFoundError):
            return False
        except TimeoutError:
            return True


class WorkspaceClosures(unittest.TestCase):
    def setUp(self):
        self.server = ProductServer(MASIL)
        (self.server.path / '.tmux.conf').write_text(
            'set -s exit-empty off\nset -g @masil-session-autosave off\n')
        self.server.__enter__()
        self.addCleanup(self.server.__exit__)

    def session(self, *args):
        result = subprocess.run([str(AGENT), 'session', '--socket', str(self.server.socket), *args],
                                env=self.server.env, text=True, capture_output=True, timeout=35)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def save(self):
        return self.session('save')['snapshot']

    def closed(self, kind, target):
        return closure_recorded(self.server, kind, target)

    def restart(self):
        self.server.run('kill-server', check=False)
        wait_for(lambda: not self.alive(), timeout=5)
        self.server.run('start-server')
        return self.session('startup')

    def alive(self):
        return server_alive(self.server)

    def test_explicit_pane_close_keeps_other_panes_and_does_not_return(self):
        pane = self.server.text('split-window', '-d', '-P', '-F', '#{pane_id}', '/bin/sh').strip()
        self.save()
        self.server.run('kill-pane', '-t', pane)
        wait_for(lambda: self.closed('pane', pane), timeout=5)
        self.assertEqual(self.restart()['stage'], 'restored')
        self.assertEqual(len(self.server.text('list-panes', '-a').splitlines()), 1)

    def test_closed_restored_pane_is_excluded_before_any_new_snapshot(self):
        self.server.run('split-window', '-d', '/bin/sh')
        self.save()
        self.assertEqual(self.restart()['stage'], 'restored')
        panes = self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines()
        self.server.run('kill-pane', '-t', panes[-1])
        wait_for(lambda: self.closed('pane', panes[-1]), timeout=5)
        self.assertEqual(self.restart()['stage'], 'restored')
        self.assertEqual(len(self.server.text('list-panes', '-a').splitlines()), 1)

    def test_last_session_close_waits_for_record_and_stays_empty(self):
        identity = self.server.text('display-message', '-p', '#{session_id}').strip()
        self.save()
        self.server.run('set-option', '-s', 'exit-empty', 'on')
        self.server.run('kill-session', '-t', 'main')
        wait_for(lambda: not self.alive(), timeout=5)
        self.assertTrue(self.closed('session', identity))
        self.assertEqual(self.restart()['stage'], 'empty')

    def test_shutdown_preserves_snapshot_without_permanent_closures(self):
        self.save()
        self.assertEqual(self.restart()['stage'], 'restored')
        self.assertEqual(len(self.server.text('list-sessions').splitlines()), 1)
        directory = self.server.path / '.local/state/masil/operations'
        for path in directory.glob('*.sqlite3'):
            with sqlite3.connect(path) as db:
                self.assertEqual(db.execute('SELECT count(*) FROM workspace_closures').fetchone()[0], 0)

    def test_session_delete_keeps_a_window_linked_to_another_session(self):
        self.server.run('new-session', '-d', '-s', 'other', '/bin/sh')
        self.server.run('link-window', '-s', 'main:0', '-t', 'other:1')
        identity = self.server.text('display-message', '-p', '-t', 'main:', '#{session_id}').strip()
        self.save()
        self.server.run('kill-session', '-t', 'main')
        wait_for(lambda: self.closed('session', identity), timeout=5)
        self.assertEqual(self.restart()['stage'], 'restored')
        self.assertEqual(self.server.text('list-sessions', '-F', '#{session_name}').strip(), 'other')
        self.assertEqual(len(self.server.text('list-windows', '-t', 'other').splitlines()), 2)

    def test_unlink_only_excludes_the_requested_link(self):
        self.server.run('new-session', '-d', '-s', 'other', '/bin/sh')
        self.server.run('link-window', '-s', 'main:0', '-t', 'other:1')
        token = self.server.text('display-message', '-p', '-t', 'other:1',
                                 '#{session_id}:#{window_id}:#{window_index}').strip()
        self.save()
        self.server.run('unlink-window', '-t', 'other:1')
        wait_for(lambda: self.closed('link', token), timeout=5)
        self.assertEqual(self.restart()['stage'], 'restored')
        self.assertEqual(len(self.server.text('list-windows', '-a').splitlines()), 2)

    def test_explicit_window_close_excludes_all_its_panes(self):
        window = self.server.text('new-window', '-d', '-P', '-F', '#{window_id}', '/bin/sh').strip()
        self.server.run('split-window', '-d', '-t', window, '/bin/sh')
        self.save()
        self.server.run('kill-window', '-t', window)
        wait_for(lambda: self.closed('window', window), timeout=5)
        self.assertEqual(self.restart()['stage'], 'restored')
        self.assertEqual(len(self.server.text('list-windows', '-a').splitlines()), 1)

    def test_moved_then_deleted_panes_do_not_return_to_old_session(self):
        self.server.run('new-window', '-d', '-t', 'main:1', '/bin/sh')
        self.server.run('new-session', '-d', '-s', 'other', '/bin/sh')
        moved = self.server.text('display-message', '-p', '-t', 'main:0', '#{pane_id}').strip()
        self.save()
        self.server.run('move-window', '-s', 'main:0', '-t', 'other:1')
        self.server.run('kill-session', '-t', 'other')
        wait_for(lambda: self.closed('pane', moved), timeout=5)
        self.assertEqual(self.restart()['stage'], 'restored')
        self.assertEqual(len(self.server.text('list-panes', '-a').splitlines()), 1)

    def test_relinked_window_in_a_newer_snapshot_survives_old_close(self):
        self.server.run('new-session', '-d', '-s', 'other', '/bin/sh')
        self.server.run('link-window', '-s', 'main:0', '-t', 'other:1')
        token = self.server.text('display-message', '-p', '-t', 'other:1',
                                 '#{session_id}:#{window_id}:#{window_index}').strip()
        self.save()
        self.server.run('unlink-window', '-t', 'other:1')
        wait_for(lambda: self.closed('link', token), timeout=5)
        self.server.run('link-window', '-s', 'main:0', '-t', 'other:1')
        self.save()
        self.assertEqual(self.restart()['stage'], 'restored')
        self.assertEqual(len(self.server.text('list-windows', '-a').splitlines()), 3)

    def test_moved_out_work_survives_deletion_of_its_old_session(self):
        self.server.run('select-pane', '-T', 'surviving-moved-work')
        self.server.run('new-window', '-d', '-t', 'main:1', '/bin/sh')
        self.server.run('new-session', '-d', '-s', 'other', '/bin/sh')
        self.save()
        self.assertEqual(self.restart()['stage'], 'restored')
        self.server.run('move-window', '-s', 'main:0', '-t', 'other:1')
        identity = self.server.text('display-message', '-p', '-t', 'main:', '#{session_id}').strip()
        self.server.run('kill-session', '-t', 'main')
        wait_for(lambda: self.closed('session', identity), timeout=5)
        self.assertEqual(self.restart()['stage'], 'restored')
        self.assertIn('surviving-moved-work', self.server.text('list-panes', '-a', '-F', '#{pane_title}'))
        self.assertEqual(len(self.server.text('list-panes', '-a').splitlines()), 2)

    def test_moved_out_pane_survives_deletion_of_its_old_window(self):
        pane = self.server.text('split-window', '-d', '-P', '-F', '#{pane_id}', '/bin/sh').strip()
        self.server.run('select-pane', '-t', pane, '-T', 'surviving-pane')
        self.server.run('new-window', '-d', '-t', 'main:1', '/bin/sh')
        self.save()
        self.server.run('join-pane', '-d', '-s', pane, '-t', 'main:1')
        window = self.server.text('display-message', '-p', '-t', 'main:0', '#{window_id}').strip()
        self.server.run('kill-window', '-t', 'main:0')
        wait_for(lambda: self.closed('window', window), timeout=5)
        self.assertEqual(self.restart()['stage'], 'restored')
        self.assertIn('surviving-pane', self.server.text('list-panes', '-a', '-F', '#{pane_title}'))
        self.assertEqual(len(self.server.text('list-panes', '-a').splitlines()), 2)

    def test_reindexed_shared_link_does_not_return_after_unlink(self):
        self.server.run('new-session', '-d', '-s', 'other', '/bin/sh')
        self.server.run('link-window', '-s', 'main:0', '-t', 'other:1')
        identity = self.server.text('display-message', '-p', '-t', 'other:1',
                                    '#{masil_workspace_link_id}:#{pane_id}').strip()
        self.save()
        self.server.run('move-window', '-s', 'other:1', '-t', 'other:2')
        self.assertEqual(self.server.text('display-message', '-p', '-t', 'other:2',
                                          '#{masil_workspace_link_id}:#{pane_id}').strip(), identity)
        self.server.run('unlink-window', '-t', 'other:2')
        wait_for(lambda: self.closed('linkpane', identity), timeout=5)
        self.assertEqual(self.restart()['stage'], 'restored')
        self.assertEqual(len(self.server.text('list-windows', '-a').splitlines()), 2)

    def test_group_move_preserves_peer_link_identity_before_close(self):
        self.server.run('new-window', '-d', '-t', 'main:1', '/bin/sh')
        self.server.run('new-session', '-d', '-s', 'grouped', '-t', 'main')
        identity = self.server.text('display-message', '-p', '-t', 'grouped:0',
                                    '#{masil_workspace_link_id}:#{pane_id}').strip()
        self.save()
        self.server.run('move-window', '-s', 'main:0', '-t', 'main:2')
        self.assertEqual(self.server.text('display-message', '-p', '-t', 'grouped:2',
                                          '#{masil_workspace_link_id}:#{pane_id}').strip(), identity)
        self.server.run('kill-session', '-t', 'grouped')
        wait_for(lambda: self.closed('linkpane', identity), timeout=5)
        self.assertEqual(self.restart()['stage'], 'restored')
        self.assertEqual(self.server.text('list-sessions', '-F', '#{session_name}').strip(), 'main')

    def test_swapped_link_identity_follows_its_window(self):
        self.server.run('new-session', '-d', '-s', 'other', '/bin/sh')
        self.server.run('new-session', '-d', '-s', 'shared', '/bin/sh')
        self.server.run('link-window', '-s', 'other:0', '-t', 'shared:1')
        identity = self.server.text('display-message', '-p', '-t', 'other:0',
                                    '#{masil_workspace_link_id}:#{pane_id}').strip()
        self.save()
        self.server.run('swap-window', '-s', 'main:0', '-t', 'other:0')
        self.assertEqual(self.server.text('display-message', '-p', '-t', 'main:0',
                                          '#{masil_workspace_link_id}:#{pane_id}').strip(), identity)
        self.server.run('kill-session', '-t', 'main')
        wait_for(lambda: self.closed('linkpane', identity), timeout=5)
        self.assertEqual(self.restart()['stage'], 'restored')
        self.assertEqual(len(self.server.text('list-windows', '-a').splitlines()), 3)

    def test_grouped_unlink_records_every_affected_session(self):
        self.server.run('new-window', '-d', '-t', 'main:1', '/bin/sh')
        self.server.run('new-session', '-d', '-s', 'grouped', '-t', 'main')
        token = self.server.text('display-message', '-p', '-t', 'grouped:0',
                                 '#{session_id}:#{window_id}:#{window_index}').strip()
        self.save()
        self.server.run('unlink-window', '-k', '-t', 'main:0')
        wait_for(lambda: self.closed('link', token), timeout=5)
        self.assertEqual(self.restart()['stage'], 'restored')
        self.assertEqual(len(self.server.text('list-windows', '-a').splitlines()), 2)

    def test_close_batch_rejects_invalid_targets_atomically(self):
        boot = self.server.text('display-message', '-p', '#{masil_core_boot_id}').strip()
        result = subprocess.run([str(AGENT), 'session', 'record-close', '--socket',
                                 str(self.server.socket), boot, 'pane', '%0', '1', 'link', '$0:@1', '2'],
                                env=self.server.env, text=True, capture_output=True, timeout=5)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(self.closed('pane', '%0'))

    def test_another_boot_cannot_close_a_reused_pane_id(self):
        self.save()
        self.session('record-close', 'aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa', 'pane', '%0', '1')
        self.assertEqual(self.restart()['stage'], 'restored')
        self.assertEqual(len(self.server.text('list-panes', '-a').splitlines()), 1)

    def test_final_session_waits_for_multiple_close_batches(self):
        for _ in range(63):
            self.server.run('new-pane', '-dE', '-t', 'main:')
        panes = self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines()
        self.save()
        self.server.run('set-option', '-s', 'exit-empty', 'on')
        self.server.run('kill-session', '-t', 'main')
        wait_for(lambda: not self.alive(), timeout=10)
        self.assertTrue(all(self.closed('pane', pane) for pane in panes))
        self.assertEqual(self.restart()['stage'], 'empty')

    def test_failed_record_helper_retries_once_and_reports_failure(self):
        calls = self.server.path / 'close-helper-calls'
        helper = self.server.path / 'close helper'
        helper.write_text(f'#!{sys.executable}\n'
                          'import sys\n'
                          f'with open({str(calls)!r}, "a") as out: out.write(repr(sys.argv[1:]) + "\\n")\n'
                          'raise SystemExit(3)\n')
        helper.chmod(0o755)
        pane = self.server.text('split-window', '-d', '-P', '-F', '#{pane_id}', '/bin/sh').strip()
        self.server.run('set-option', '-g', '@masil-agent', str(helper))
        self.server.run('kill-pane', '-t', pane)
        wait_for(lambda: bool(self.server.run('show-options', '-gqv',
                                              '@masil-workspace-close-error').stdout), timeout=5)
        self.assertEqual(len(calls.read_text().splitlines()), 2)

    def test_timeout_kills_stubborn_helper_group_before_retry(self):
        pids_file = self.server.path / 'helper-pids'
        helper = self.server.path / 'stubborn-helper'
        child_code = 'import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(120)'
        helper.write_text(f'#!{sys.executable}\n'
                          'import os,signal,subprocess,sys,time\n'
                          'signal.signal(signal.SIGTERM, signal.SIG_IGN)\n'
                          f'child = subprocess.Popen([sys.executable, "-c", {child_code!r}])\n'
                          f'open({str(pids_file)!r}, "w").write(f"{{os.getpid()}} {{child.pid}}")\n'
                          'time.sleep(120)\n')
        helper.chmod(0o755)
        pane = self.server.text('split-window', '-d', '-P', '-F', '#{pane_id}', '/bin/sh').strip()
        self.server.run('set-option', '-g', '@masil-agent', str(helper))
        self.server.run('kill-pane', '-t', pane)
        wait_for(pids_file.exists, timeout=5)
        parent, child = map(int, pids_file.read_text().split())
        self.assertEqual(os.getpgid(parent), parent)
        self.assertEqual(os.getpgid(child), parent)
        def cleanup():
            try:
                if os.getpgid(parent) == parent:
                    os.killpg(parent, signal.SIGKILL)
            except ProcessLookupError:
                pass
        self.addCleanup(cleanup)
        # After timeout the same immutable record is retried by the real helper.
        self.server.run('set-option', '-g', '@masil-agent', str(AGENT))
        wait_for(lambda: self.closed('pane', pane), timeout=52)
        for pid in [parent, child]:
            state = subprocess.run(['ps', '-p', str(pid), '-o', 'stat='],
                                   text=True, capture_output=True).stdout.strip()
            self.assertTrue(not state or state.startswith('Z'), (pid, state))


if __name__ == '__main__':
    unittest.main()
