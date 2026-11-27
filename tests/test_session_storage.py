#!/usr/bin/env python3
"""Session snapshot provenance and retention, without UI dependencies."""

import json
from pathlib import Path
import subprocess
import unittest

from test_compatibility import MASIL, Server

AGENT = MASIL.with_name('masil-agent')


class SessionStorage(unittest.TestCase):
    def test_policy_defaults_and_explicit_opt_out_are_independent(self):
        with Server(MASIL) as server:
            defaults = self.command(server, server.path, 'policy')
            self.assertEqual(defaults['restore'], 'agents')
            self.assertTrue(defaults['autosave'])
            server.run('set-option', '-g', '@masil-session-restore', 'off')
            disabled = self.command(server, server.path, 'policy')
            self.assertEqual(disabled['restore'], 'off')
            self.assertTrue(disabled['autosave'])
            server.run('set-option', '-g', '@masil-session-autosave', 'off')
            self.assertFalse(self.command(server, server.path, 'policy')['autosave'])
            server.run('set-option', '-g', '@masil-session-restore', 'typo')
            result = self.command(server, server.path, 'policy', check=False)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('unsupported @masil-session-restore', result.stderr)
            server.run('set-option', '-g', '@masil-session-restore', '')
            result = self.command(server, server.path, 'policy', check=False)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('unsupported @masil-session-restore', result.stderr)
            server.run('set-option', '-gu', '@masil-session-restore')
            server.run('set-option', '-g', '@masil-session-autosave', '')
            result = self.command(server, server.path, 'policy', check=False)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('unsupported @masil-session-autosave', result.stderr)

    def test_automatic_writer_observes_policy_changes_after_first_save(self):
        with Server(MASIL) as server:
            home = server.path
            self.command(server, home, 'save', '--auto')
            before = set(self.directory(home).glob('*.json'))
            server.run('select-pane', '-T', 'unsaved change')
            for policy in ['off', '', 'invalid']:
                server.run('set-option', '-g', '@masil-session-autosave', policy)
                result = self.command(server, home, 'save', '--auto', check=False)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(set(self.directory(home).glob('*.json')), before)
            server.run('set-option', '-g', '@masil-session-autosave', 'on')
            self.assertEqual(self.command(server, home, 'save', '--auto')['stage'], 'saved')

    def command(self, server, home, *args, check=True):
        env = dict(server.env, HOME=str(home))
        result = subprocess.run(
            [str(AGENT), 'session', '--socket', str(server.socket), *args],
            env=env, text=True, capture_output=True, timeout=15,
        )
        if not check:
            return result
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        return json.loads(result.stdout)

    @staticmethod
    def directory(home):
        return home / '.local/share/masil/sessions'

    def test_autosave_deduplicates_only_its_own_server(self):
        with Server(MASIL) as first, Server(MASIL) as second:
            home = first.path
            a = self.command(first, home, 'save', '--auto')
            b = self.command(second, home, 'save', '--auto')
            self.assertEqual(a['stage'], 'saved')
            self.assertEqual(b['stage'], 'saved')
            documents = [json.loads(p.read_text()) for p in self.directory(home).glob('*.json')]
            self.assertEqual(len(documents), 2)
            self.assertEqual({d['version'] for d in documents}, {2})
            self.assertEqual(len({d['source']['server_key'] for d in documents}), 2)
            again = self.command(first, home, 'save', '--auto')
            self.assertEqual(again['stage'], 'unchanged')
            # A symlink to the same socket does not create a third identity.
            alias = first.path / 'alias.sock'
            alias.symlink_to(first.socket)
            original = first.socket
            first.socket = alias
            try:
                self.assertEqual(self.command(first, home, 'save', '--auto')['stage'], 'unchanged')
            finally:
                first.socket = original

    def test_retention_preserves_other_servers_manual_and_legacy_snapshots(self):
        with Server(MASIL) as first, Server(MASIL) as second:
            home = first.path
            directory = self.directory(home)
            saved = self.command(first, home, 'save', '--auto')
            first_doc = json.loads((directory / (saved['snapshot'] + '.json')).read_text())
            saved = self.command(second, home, 'save', '--auto')
            other_doc = json.loads((directory / (saved['snapshot'] + '.json')).read_text())
            protected = []
            for index in range(23):
                for prefix, document, kind in [('01', first_doc, 'auto'),
                                                ('02', other_doc, 'auto'),
                                                ('03', first_doc, 'manual')]:
                    path = directory / f'202001{prefix}-000000-{index + 2}-{kind}.json'
                    doc = dict(document, kind=kind)
                    path.write_text(json.dumps(doc))
                    if prefix != '01':
                        protected.append(path)
            legacy = dict(first_doc, version=1)
            legacy.pop('source')
            legacy_path = directory / '20190101-000000-auto.json'
            legacy_path.write_text(json.dumps(legacy))
            protected.append(legacy_path)
            first.run('select-pane', '-T', 'changed snapshot')
            self.command(first, home, 'save', '--auto')
            self.assertTrue(all(p.is_file() for p in protected))
            owned = [json.loads(p.read_text()) for p in directory.glob('*-auto.json')]
            self.assertEqual(sum(d.get('source') == first_doc['source'] for d in owned), 20)

    def test_legacy_preview_and_invalid_provenance_are_distinct(self):
        with Server(MASIL) as server:
            home = server.path
            saved = self.command(server, home, 'save', '--auto')
            directory = self.directory(home)
            document = json.loads((directory / (saved['snapshot'] + '.json')).read_text())
            name = '20200101-000000-manual'
            path = directory / (name + '.json')
            legacy = dict(document, version=1)
            legacy.pop('source')
            path.write_text(json.dumps(legacy))
            self.command(server, home, 'preview', name)
            invalid = dict(document)
            invalid.pop('source')
            path.write_text(json.dumps(invalid))
            result = self.command(server, home, 'preview', name, check=False)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('valid server source', result.stderr)


if __name__ == '__main__':
    unittest.main()
