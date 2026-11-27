#!/usr/bin/env python3
"""Implicit workspace entry and explicit native-command boundaries."""

import contextlib
import fcntl
import os
import pty
import struct
import subprocess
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
        wait_for(lambda: bool(server.text('list-clients', '-F', '#{client_session}').strip()))
        yield server.text('list-clients', '-F', '#{client_session}').strip()
    finally:
        if child.poll() is None:
            child.terminate()
        os.close(master)
        try:
            child.wait(timeout=3)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait(timeout=3)
        wait_for(lambda: not server.text('list-clients', '-F', '#{client_session}').strip())


class WorkspaceStartup(unittest.TestCase):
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
