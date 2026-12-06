#!/usr/bin/env python3
"""Implicit workspace entry and explicit native-command boundaries."""

import contextlib
import fcntl
import json
import os
import pty
import struct
import subprocess
import sys
import termios
import unittest

from test_compatibility import MASIL, Server, wait_for


class ProductServer(Server):
    def run(self, *args, check=True, env=None):
        return subprocess.run(
            [self.binary, '-S', str(self.socket), *args],
            env=env or self.env, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, check=check, timeout=10,
        )


class ColdProductServer(ProductServer):
    def __enter__(self):
        return self

    def configure_helper(self, mode='empty', delay='0'):
        helper = self.path / 'fake-masil-agent'
        calls = self.path / 'helper-calls'
        helper.write_text(
            f'''#!{sys.executable}
import json
import os
import subprocess
import sys
import time

if len(sys.argv) != 5 or sys.argv[1:4] != ['session', 'startup', '--socket']:
    raise SystemExit(9)
with open({str(calls)!r}, 'a', encoding='utf-8') as output:
    output.write(json.dumps(sys.argv[1:]) + '\\n')
time.sleep(float(os.environ.get('MASIL_FAKE_DELAY', '0')))
mode = os.environ.get('MASIL_FAKE_MODE', 'empty')
socket = sys.argv[4]
if mode in ('restored', 'failure', 'malformed-id'):
    name = 'restored' if mode == 'restored' else 'partial'
    subprocess.run(
        [{str(MASIL)!r}, '-S', socket, 'new-session', '-d', '-s', name, '/bin/sh'],
        check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    session_id = subprocess.check_output(
        [{str(MASIL)!r}, '-S', socket, 'display-message', '-p', '-t', name,
         '#{{session_id}}'], text=True,
    ).strip()
if mode == 'restored':
    print(json.dumps({{'stage': 'restored', 'session_id': session_id,
                      'ignored': True}}))
elif mode == 'empty':
    print('{{"stage":"empty"}}')
elif mode == 'disabled':
    print('{{"stage":"disabled"}}')
elif mode == 'failure':
    print('{{"stage":"restored","session_id":' + json.dumps(session_id) + '}}')
    raise SystemExit(7)
elif mode == 'malformed-id':
    print('{{"stage":"restored","session_id":"not-a-session"}}')
elif mode == 'oversize':
    print('{{"stage":"empty","padding":"' + ('x' * 4096) + '"}}')
else:
    print('{{')
''',
            encoding='utf-8',
        )
        helper.chmod(0o755)
        (self.path / '.tmux.conf').write_text(
            f"set-option -g @masil-agent '{helper}'\n",
            encoding='utf-8',
        )
        self.env.update(MASIL_FAKE_MODE=mode, MASIL_FAKE_DELAY=delay)
        return calls

    def append_config(self, line):
        with (self.path / '.tmux.conf').open('a', encoding='utf-8') as config:
            config.write(line + '\n')


@contextlib.contextmanager
def client(server, *args):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 40, 120, 0, 0))
    child = subprocess.Popen(
        [server.binary, '-S', str(server.socket), *args],
        stdin=slave, stdout=slave, stderr=slave, env=server.env,
        start_new_session=True,
    )
    os.close(slave)
    try:
        wait_for(lambda: bool(client_sessions(server)))
        yield client_sessions(server)
    finally:
        if child.poll() is None:
            child.terminate()
        os.close(master)
        try:
            child.wait(timeout=3)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait(timeout=3)
        wait_for(lambda: not client_sessions(server))


def client_sessions(server):
    return server.run(
        'list-clients', '-F', '#{client_session}', check=False,
    ).stdout.strip()


def start_client(server, *args, width=120, height=40):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', height, width, 0, 0))
    child = subprocess.Popen(
        [server.binary, '-S', str(server.socket), *args],
        stdin=slave, stdout=slave, stderr=slave, env=server.env,
        start_new_session=True,
    )
    os.close(slave)
    return master, child


def stop_client(master, child):
    if child.poll() is None:
        child.terminate()
    os.close(master)
    try:
        child.wait(timeout=3)
    except subprocess.TimeoutExpired:
        child.kill()
        child.wait(timeout=3)


class WorkspaceStartup(unittest.TestCase):
    def test_cold_start_restores_reported_session(self):
        with ColdProductServer(MASIL) as server:
            calls = server.configure_helper('restored')
            with client(server) as selected:
                self.assertEqual(selected, 'restored')
                self.assertEqual(server.text(
                    'show-options', '-gv', '@masil-workspace-config-ready',
                ).strip(), 'on')
                self.assertEqual(len(calls.read_text(encoding='utf-8').splitlines()), 1)
            argv = json.loads(calls.read_text(encoding='utf-8'))
            self.assertEqual(argv, ['session', 'startup', '--socket', str(server.socket)])

    def test_cold_start_empty_coalesces_concurrent_clients(self):
        with ColdProductServer(MASIL) as server:
            calls = server.configure_helper('empty', '.25')
            clients = [start_client(server), start_client(server)]
            try:
                wait_for(lambda: len(client_sessions(server).splitlines()) == 2)
                selected = client_sessions(server).splitlines()
                self.assertEqual(len(set(selected)), 1)
                self.assertEqual(len(server.text('list-sessions').splitlines()), 1)
                self.assertEqual(len(calls.read_text(encoding='utf-8').splitlines()), 1)
            finally:
                for master, child in clients:
                    stop_client(master, child)

    def test_cold_start_failure_does_not_select_partial_restore(self):
        with ColdProductServer(MASIL) as server:
            calls = server.configure_helper('failure')
            with client(server) as selected:
                self.assertNotEqual(selected, 'partial')
                self.assertIn('partial', server.text(
                    'list-sessions', '-F', '#{session_name}').splitlines())
            self.assertEqual(len(calls.read_text(encoding='utf-8').splitlines()), 1)

    def test_disconnect_does_not_cancel_shared_helper(self):
        with ColdProductServer(MASIL) as server:
            calls = server.configure_helper('empty', '.35')
            first_master, first = start_client(server)
            wait_for(calls.exists)
            stop_client(first_master, first)
            with client(server) as selected:
                self.assertTrue(selected)
            self.assertEqual(len(calls.read_text(encoding='utf-8').splitlines()), 1)

    def test_first_client_can_disconnect_while_config_is_still_loading(self):
        with ColdProductServer(MASIL) as server:
            calls = server.configure_helper('empty')
            server.append_config('run-shell "sleep 1.5"')
            first_master, first = start_client(server)
            wait_for(lambda: server.run(
                'show-options', '-gv', '@masil-agent', check=False,
            ).stdout.strip() == str(server.path / 'fake-masil-agent'))
            first.terminate()
            os.close(first_master)
            try:
                with client(server) as selected:
                    self.assertTrue(selected)
            finally:
                first.wait(timeout=3)
            self.assertEqual(len(calls.read_text(encoding='utf-8').splitlines()), 1)

    def test_disabled_malformed_or_oversize_report_uses_native_fallback(self):
        for mode in ('disabled', 'malformed', 'malformed-id', 'oversize'):
            with self.subTest(mode=mode), ColdProductServer(MASIL) as server:
                server.configure_helper(mode)
                with client(server) as selected:
                    self.assertNotEqual(selected, 'partial')

    def test_final_user_config_can_opt_out_or_replace_default(self):
        cases = [
            ('set-option -g @masil-session-restore off', None),
            ("set-option -g @masil-session-restore ''", None),
            ('set-option -g @masil-session-restore invalid', None),
            ('set-option -g @masil-ui off', None),
            ("set-option -g @masil-agent ''", None),
            ('set-option -s default-client-command "new-session -s custom"', 'custom'),
        ]
        for config, expected in cases:
            with self.subTest(config=config), ColdProductServer(MASIL) as server:
                calls = server.configure_helper('restored')
                server.append_config(config)
                with client(server) as selected:
                    if expected is None:
                        self.assertNotEqual(selected, 'restored')
                    else:
                        self.assertEqual(selected, expected)
                self.assertFalse(calls.exists())

    def test_implicit_entry_reattaches_last_session_without_creating_one(self):
        with ProductServer(MASIL) as server:
            server.run('new-session', '-d', '-s', 'other', '/bin/sh')
            with client(server, 'attach-session', '-t', 'main'):
                pass
            before = server.text('list-panes', '-a', '-F', '#{pane_id}')
            with client(server) as selected:
                self.assertEqual(selected, 'main')
                self.assertEqual(server.text('list-panes', '-a', '-F', '#{pane_id}'), before)
            with client(server, 'attach-session', '-t', 'other'):
                pass
            server.run('set-option', '-g', '@masil-session-restore', 'layout')
            with client(server) as selected:
                self.assertEqual(selected, 'other')
                self.assertEqual(server.text('list-panes', '-a', '-F', '#{pane_id}'), before)

    def test_opt_out_and_invalid_policy_keep_native_new_session(self):
        for policy in ['off', '', 'invalid']:
            with self.subTest(policy=policy), ProductServer(MASIL) as server:
                server.run('set-option', '-g', '@masil-session-restore', policy)
                with client(server) as selected:
                    self.assertNotEqual(selected, 'main')
                    self.assertEqual(len(server.text('list-sessions').splitlines()), 2)

    def test_raw_client_explicit_command_and_custom_default_are_preserved(self):
        for args in [('-f', '/dev/null'), ('new-session', '-s', 'explicit')]:
            with self.subTest(args=args), ProductServer(MASIL) as server:
                with client(server, *args) as selected:
                    self.assertNotEqual(selected, 'main')
                    self.assertEqual(len(server.text('list-sessions').splitlines()), 2)
        with ProductServer(MASIL) as server:
            server.run('set-option', '-s', 'default-client-command', 'new-session -s custom')
            with client(server) as selected:
                self.assertEqual(selected, 'custom')

    def test_layer_off_and_missing_agent_keep_native_new_session(self):
        for option, value in [('@masil-ui', 'off'), ('@masil-agent', '')]:
            with self.subTest(option=option), ProductServer(MASIL) as server:
                server.run('set-option', '-g', option, value)
                with client(server) as selected:
                    self.assertNotEqual(selected, 'main')

    def test_control_client_and_raw_server_do_not_reattach_implicitly(self):
        with ProductServer(MASIL) as server:
            child = subprocess.Popen(
                [server.binary, '-S', str(server.socket), '-C'],
                env=server.env, stdin=subprocess.PIPE,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
            try:
                wait_for(lambda: len(server.text('list-sessions').splitlines()) == 2)
            finally:
                child.terminate()
                child.communicate(timeout=3)
        with Server(MASIL) as server:
            with client(server) as selected:
                self.assertNotEqual(selected, 'main')


if __name__ == '__main__':
    unittest.main()
