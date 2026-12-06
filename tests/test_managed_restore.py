#!/usr/bin/env python3
"""Crash-safe native agent snapshot and restore behavior."""

import fcntl
import json
import os
from pathlib import Path
import stat
import subprocess
import unittest

from test_compatibility import MASIL, Server, wait_for
from test_managed_agents import AGENT, ManagedAgents as _ManagedAgents
from test_workspace_closures import closure_recorded, server_alive
from test_workspace_startup import start_client, stop_client, client_sessions


class ManagedRestore(_ManagedAgents):
    # This file uses the shared fixture without rerunning its own test cases.
    test_discovery_launch_rename_explain_read_and_draft = None
    test_delivery_wait_and_shared_seen_do_not_approve = None
    test_stale_run_reports_and_respawn_are_rejected = None
    test_wait_stops_on_removal_and_arguments_are_literal = None
    test_failed_launch_and_duplicate_name_do_not_add_panes = None
    test_new_foreground_job_in_same_pane_is_a_new_agent_run = None
    test_return_to_idle_is_attention_without_a_success_claim = None
    test_python_versioned_foreground_wrapper_is_discovered = None
    test_relative_socket_launch_uses_original_server_after_cwd_change = None
    test_osc_progress_overrides_idle_screen_and_resets = None
    test_prompt_delivers_once_and_retries_use_receipts = None
    test_prompt_rejects_control_keys_multiline_without_bracketing_and_input_off = None
    test_pending_prompt_never_resubmits = None

    def report_session(self, name, session):
        agent = self.cli('get', name)
        self.cli('report', '--pane', agent['pane_id'], '--run', agent['run'],
                 '--sequence', '1', '--state', 'idle', '--session', session)
        return self.cli('get', name)

    def close_and_wait(self, name):
        self.cli('close', name)
        wait_for(lambda: all(agent['name'] != name for agent in self.cli('list')['agents']), 4)

    def snapshot(self, name='agents.json'):
        return self.server.path / name

    def session_cli(self, *args, check=True):
        result = subprocess.run(
            [str(AGENT), 'session', '--socket', str(self.server.socket), *args],
            env=self.env, text=True, capture_output=True, timeout=20,
        )
        if not check:
            return result
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        return json.loads(result.stdout)

    def workspace_slot(self, *args):
        self.start('builder', *(['--', *args] if args else []))
        self.report_session('builder', 'workspace-native-session')
        saved = self.session_cli('save', '--auto')['snapshot']
        slot = self.session_cli('slots', saved)['slots'][0]
        self.close_and_wait('builder')
        return saved, slot

    def reserve_slot(self, slot):
        pane = self.server.text('new-pane', '-d', '-E', '-t', 'main:', '-P',
                                '-F', '#{pane_id}').strip()
        self.server.run('set-option', '-p', '-t', pane, '@masil-restore-slot', slot['restore_slot'])
        generation = self.server.text('display-message', '-p', '-t', pane,
                                      '#{masil_pty_generation}').strip()
        return pane, generation

    def conversation(self):
        entry = self.session_cli('conversations')['conversations'][0]
        args = [entry['snapshot'], entry['digest'], str(entry['index'])]
        return args, self.session_cli('conversation', *args)

    def provider_history(self, reference='provider-native-session'):
        path = self.server.path / '.codex/sessions/2026/11/27/rollout.jsonl'
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps({'type': 'session_meta', 'payload': {
            'id': reference, 'cwd': str(self.server.path), 'title': '- 한글 review'}}) + '\n')
        return path

    def test_provider_history_is_explicit_readonly_and_resumes_through_durable_admission(self):
        path = self.provider_history()
        before = path.read_bytes()
        panes = self.server.text('list-panes', '-a', '-F', '#{pane_id}')
        self.assertEqual(self.session_cli('conversations')['conversations'], [])
        found = self.session_cli('provider-conversations', 'codex', 'ㅎㄱ review')
        self.assertEqual(found['source'], 'codex')
        self.assertEqual(found['scanned_snapshots'], 1)
        self.assertEqual(len(found['conversations']), 1)
        claude = self.server.path / '.claude/projects/project/claude-history.jsonl'
        claude.parent.mkdir(parents=True)
        claude.write_text(json.dumps({'type': 'user', 'sessionId': 'claude-history',
            'cwd': str(self.server.path), 'message': {'content': 'previous Claude work'}}) + '\n')
        other = self.session_cli('provider-conversations', 'claude', 'Claude')
        self.assertEqual(other['source'], 'claude')
        self.assertEqual(other['conversations'][0]['session_ref'], 'claude-history')
        entry = found['conversations'][0]
        args = [entry['snapshot'], entry['digest'], str(entry['index'])]
        detail = self.session_cli('conversation', *args)
        self.assertEqual(detail['reason'], 'provider_history_found')
        self.session_cli('copy-conversation', *args)
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id}'), panes)
        self.assertEqual(path.read_bytes(), before)
        resumed = self.session_cli('resume-conversation', *args, detail['boot'], detail['operation_id'])
        self.assertEqual(resumed['stage'], 'process_started', resumed)
        self.assertFalse(resumed['native_session_verified'])
        wait_for(lambda: self.cli('get', entry['name'])['process'] == 'running', 4)
        agent = self.cli('get', entry['name'])
        self.session_cli('resume-conversation', *args, detail['boot'], detail['operation_id'])
        self.assertEqual(self.cli('get', entry['name'])['run'], agent['run'])
        self.assertEqual(len(self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines()), 2)
        self.assertEqual(path.read_bytes(), before)

    def test_provider_history_selection_refuses_changed_deleted_and_unsafe_sources(self):
        path = self.provider_history()
        entry = self.session_cli('provider-conversations', 'codex')['conversations'][0]
        args = [entry['snapshot'], entry['digest'], '0']
        detail = self.session_cli('conversation', *args)
        before = self.server.text('list-panes', '-a', '-F', '#{pane_id}')
        path.write_text(path.read_text() + '\n')
        refused = self.session_cli('resume-conversation', *args, detail['boot'], detail['operation_id'], check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn('identity_mismatch', refused.stderr)
        path.unlink()
        missing = self.session_cli('conversation', *args, check=False)
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn('target_absent', missing.stderr)
        unsafe = 'provider.codex.' + b'../outside.jsonl'.hex()
        rejected = self.session_cli('conversation', unsafe, entry['digest'], '0', check=False)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn('invalid_argument', rejected.stderr)
        unsupported = self.session_cli('provider-conversations', 'gemini', check=False)
        self.assertNotEqual(unsupported.returncode, 0)
        self.assertIn('unsupported_provider', unsupported.stderr)
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id}'), before)

    def test_provider_history_rejects_symlinks_fifos_and_invalid_native_references(self):
        path = self.provider_history()
        path.with_name('symlink.jsonl').symlink_to(path)
        os.mkfifo(path.with_name('fifo.jsonl'))
        path.with_name('invalid.jsonl').write_text(json.dumps({'type': 'session_meta', 'payload': {
            'id': '--new-session', 'cwd': str(self.server.path)}}) + '\n')
        found = self.session_cli('provider-conversations', 'codex')
        self.assertEqual(len(found['conversations']), 1)
        self.assertEqual(found['unreadable_snapshots'], 3)
        self.assertEqual(self.session_cli('conversations')['conversations'], [])

    def test_provider_history_native_chooser_reads_only_after_selection_and_opens_reference(self):
        import select
        path = self.provider_history()
        self.server.run('set-environment', '-g', 'PATH', self.env['PATH'])
        master, child = start_client(self.server, '-f', '/dev/null', 'attach-session', '-t', 'main',
                                     width=40, height=20)
        try:
            wait_for(lambda: bool(client_sessions(self.server)))
            client = self.server.text('list-clients', '-F', '#{client_name}').strip()
            output = bytearray()
            def visible(text):
                while select.select([master], [], [], 0)[0]:
                    data = os.read(master, 65536)
                    if not data:
                        break
                    output.extend(data)
                return text.encode() in output
            self.session_cli('--client', client, 'conversations-menu', '', '1', check=False)
            wait_for(lambda: visible('No saved conversations'))
            wait_for(lambda: visible('Cancel'))
            output.clear()
            os.write(master, b'p')
            wait_for(lambda: visible('~/.codex/sessions'))
            wait_for(lambda: visible('Cancel'))
            self.assertEqual(self.cli('list')['agents'], [])
            output.clear()
            os.write(master, b'2')
            wait_for(lambda: visible('한글 review'))
            wait_for(lambda: visible('Cancel'))
            output.clear()
            os.write(master, b'1')
            wait_for(lambda: visible('Local history; binding unverified'))
            wait_for(lambda: visible('Copy resume command'))
            wait_for(lambda: visible('Cancel'))
            os.write(master, b'c')
            wait_for(lambda: 'provider-native-session' in self.server.run(
                'show-buffer', '-b', 'masil-resume', check=False).stdout)
            entry = self.session_cli('provider-conversations', 'codex')['conversations'][0]
            output.clear()
            self.session_cli('--client', client, 'conversation-item', entry['snapshot'], entry['digest'], '0', check=False)
            wait_for(lambda: visible('Cancel'))
            os.write(master, b'r')
            wait_for(lambda: any(agent['name'] == entry['name'] and agent['process'] == 'running'
                                for agent in self.cli('list')['agents']), 5)
            pane = self.cli('get', entry['name'])['pane_id']
            wait_for(lambda: self.server.text('list-clients', '-F', '#{pane_id}').strip() == pane)
            self.assertTrue(path.is_file())
        finally:
            stop_client(master, child)

    def test_conversation_history_search_is_scoped_readonly_and_copies_native_command(self):
        self.start('builder', '--', '--literal', 'never replay this prompt')
        self.report_session('builder', 'history-native-session')
        saved = self.session_cli('save', '--auto')['snapshot']
        before = self.server.text('list-panes', '-a', '-F', '#{pane_id}')
        found = self.session_cli('conversations', 'builder codex')
        self.assertEqual(len(found['conversations']), 1)
        self.assertFalse(found['truncated'])
        entry = found['conversations'][0]
        self.assertEqual(entry['snapshot'], saved)
        self.assertEqual(self.session_cli('conversations', 'no-matching-project')['conversations'], [])
        args, detail = self.conversation()
        self.assertEqual(detail['reason'], 'native_history_unverified')
        self.assertNotIn('never replay', detail['command'])
        self.assertIn('history-native-session', detail['command'])
        copied = self.session_cli('copy-conversation', *args)
        self.assertEqual(self.server.text('show-buffer', '-b', 'masil-resume').strip(), copied['command'])
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id}'), before)
        path = self.server.path / '.local/share/masil/sessions' / (saved + '.json')
        document = json.loads(path.read_text())
        document['source']['server_key'] = 'f' * 64
        path.write_text(json.dumps(document))
        foreign = self.session_cli('conversations')
        self.assertEqual(foreign['conversations'], [])
        self.assertEqual(foreign['other_sources'], 1)

    def test_conversation_resume_reuses_renamed_live_session_and_fences_changed_history(self):
        self.start('builder')
        original = self.report_session('builder', 'history-native-session')
        self.session_cli('save', '--auto')
        args, detail = self.conversation()
        self.cli('rename', 'builder', 'renamed')
        self.start('builder')  # Reused saved name must not obscure native identity.
        before = self.server.text('list-panes', '-a', '-F', '#{pane_id}')
        reused = self.session_cli('resume-conversation', *args, detail['boot'], detail['operation_id'])
        self.assertEqual(reused['stage'], 'already_running', reused)
        self.assertEqual(reused['run'], original['run'])
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id}'), before)
        path = self.server.path / '.local/share/masil/sessions' / (args[0] + '.json')
        document = json.loads(path.read_text())
        for session in document['sessions']:
            for window in session['windows']:
                for pane in window['panes']:
                    if pane.get('native'):
                        pane['cwd'] = str(self.server.path / 'moved-away-project')
        path.write_text(json.dumps(document))
        args, detail = self.conversation()
        reused = self.session_cli('resume-conversation', *args, detail['boot'], detail['operation_id'])
        self.assertEqual(reused['stage'], 'already_running', reused)
        self.assertEqual(reused['run'], original['run'])
        path.write_text(path.read_text() + '\n')
        refused = self.session_cli('resume-conversation', *args, detail['boot'], detail['operation_id'], check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn('snapshot_changed', refused.stderr)
        path.unlink()
        missing = self.session_cli('conversation', *args, check=False)
        self.assertNotEqual(missing.returncode, 0)
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id}'), before)

    def test_conversation_resume_concurrent_receipts_launch_only_once(self):
        self.workspace_slot('--literal', 'do not resend')
        args, detail = self.conversation()
        before = len(self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines())
        argv = [str(AGENT), 'session', '--socket', str(self.server.socket),
                'resume-conversation', *args, detail['boot'], detail['operation_id']]
        processes = [subprocess.Popen(argv, env=self.env, text=True, stdout=subprocess.PIPE,
                                      stderr=subprocess.PIPE) for _ in range(2)]
        outcomes = []
        for process in processes:
            stdout, stderr = process.communicate(timeout=25)
            # A busy lock refuses before effect; the same operation can be replayed.
            if process.returncode:
                self.assertTrue('busy' in stderr or 'in progress' in stderr, stderr)
            else:
                outcomes.append(json.loads(stdout))
        self.assertTrue(outcomes)
        wait_for(lambda: self.cli('get', 'builder')['process'] == 'running', 4)
        agent = self.cli('get', 'builder')
        replay = self.session_cli('resume-conversation', *args, detail['boot'], detail['operation_id'])
        self.assertEqual(replay['stage'], 'process_started', replay)
        self.assertEqual(self.cli('get', 'builder')['run'], agent['run'])
        self.assertEqual(len(self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines()), before + 1)
        self.assertFalse(replay['native_session_verified'])
        # A fresh user selection also reuses the live native conversation.
        fresh = self.session_cli('conversation', *args)
        reused = self.session_cli('resume-conversation', *args, fresh['boot'], fresh['operation_id'])
        self.assertEqual(reused['stage'], 'already_running')
        self.assertEqual(reused['run'], agent['run'])
        self.close_and_wait('builder')
        again = self.session_cli('conversation', *args)
        reopened = self.session_cli('resume-conversation', *args, again['boot'], again['operation_id'])
        self.assertEqual(reopened['stage'], 'process_started', reopened)
        wait_for(lambda: self.cli('get', 'builder')['process'] == 'running', 4)
        self.assertNotEqual(self.cli('get', 'builder')['run'], agent['run'])

    def test_conversation_new_selection_cannot_bypass_unknown_launch(self):
        import sqlite3
        self.workspace_slot()
        args, detail = self.conversation()
        database_path = next((self.server.path / '.local/state/masil/operations').glob('*.sqlite3'))
        namespace = 'boot:' + detail['boot']
        key = namespace + '/start/lost-conversation-launch'
        with sqlite3.connect(database_path) as database:
            database.execute('''INSERT INTO operations
                (key,namespace,action,client_id,explicit,target,run,boot,digest,payload_bytes,
                 state,ticket,attempts,lease_until_ms,owner_pid,created_ms,updated_ms,store_seq)
                 VALUES (?,?, 'start','lost-conversation-launch',1,'builder',NULL,?,?,0,
                         'outcome_unknown','unobserved-history-ticket',1,0,0,1,1,0)''',
                (key, namespace, detail['boot'], 'a' * 64))
        before = self.server.text('list-panes', '-a', '-F', '#{pane_id}')
        for _ in range(2):
            selected = self.session_cli('conversation', *args)
            refused = self.session_cli('resume-conversation', *args, selected['boot'],
                                        selected['operation_id'], check=False)
            self.assertNotEqual(refused.returncode, 0)
            self.assertIn('outcome_unknown', refused.stderr)
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id}'), before)

    def test_conversation_conflicting_report_cannot_duplicate_requested_session(self):
        self.cli('start', 'builder', 'codex', '--cwd', str(self.server.path), '--session', 'requested-s')
        wait_for(lambda: self.cli('get', 'builder')['process'] == 'running', 4)
        self.session_cli('save', '--auto')
        args, detail = self.conversation()
        reported = self.report_session('builder', 'reported-t')
        self.assertEqual(reported['binding']['state'], 'conflict', reported['binding'])
        self.cli('rename', 'builder', 'renamed')
        before = self.server.text('list-panes', '-a', '-F', '#{pane_id}')
        refused = self.session_cli('resume-conversation', *args, detail['boot'], detail['operation_id'], check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn('identity_mismatch', refused.stderr)
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id}'), before)
        slot = self.session_cli('slots', args[0])['slots'][0]
        pane, generation = self.reserve_slot(slot)
        before = self.server.text('list-panes', '-a', '-F', '#{pane_id}')
        refused = self.session_cli('resume-slot', args[0], str(slot['index']), pane, generation, check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn('identity_mismatch', refused.stderr)
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id}'), before)

    def test_conversation_reused_receipt_is_final_after_agent_closes(self):
        self.start('builder')
        self.report_session('builder', 'already-live-native')
        self.session_cli('save', '--auto')
        args, detail = self.conversation()
        selected = (*args, detail['boot'], detail['operation_id'])
        first = self.session_cli('resume-conversation', *selected)
        self.assertEqual(first['stage'], 'already_running')
        self.close_and_wait('builder')
        before = self.server.text('list-panes', '-a', '-F', '#{pane_id}')
        replay = self.session_cli('resume-conversation', *selected)
        for field in ['stage', 'operation_key', 'pane_id', 'run', 'boot', 'generation']:
            self.assertEqual(replay[field], first[field])
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id}'), before)

    def test_conversation_resume_missing_directory_or_old_boot_has_no_effect(self):
        saved, _ = self.workspace_slot()
        path = self.server.path / '.local/share/masil/sessions' / (saved + '.json')
        document = json.loads(path.read_text())
        for session in document['sessions']:
            for window in session['windows']:
                for pane in window['panes']:
                    if pane.get('native'):
                        pane['cwd'] = str(self.server.path / 'missing-project')
        path.write_text(json.dumps(document))
        args, detail = self.conversation()
        self.assertEqual(detail['reason'], 'missing_working_directory')
        before = self.server.text('list-panes', '-a', '-F', '#{pane_id}')
        refused = self.session_cli('resume-conversation', *args, detail['boot'], detail['operation_id'], check=False)
        self.assertNotEqual(refused.returncode, 0)
        refused = self.session_cli('resume-conversation', *args, '00000000-0000-0000-0000-000000000000', detail['operation_id'], check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn('identity_mismatch', refused.stderr)
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id}'), before)

    def test_conversation_history_bounds_saved_files_and_keeps_newest_reference(self):
        saved, _ = self.workspace_slot()
        directory = self.server.path / '.local/share/masil/sessions'
        document = json.loads((directory / (saved + '.json')).read_text())
        for index in range(130):
            document['created_at_ms'] += 1
            for session in document['sessions']:
                for window in session['windows']:
                    for pane in window['panes']:
                        if pane.get('native'):
                            pane['native']['name'] = f'new-name-{index}'
            (directory / f'20991231-235959-{index + 2}-manual.json').write_text(json.dumps(document))
        found = self.session_cli('conversations')
        self.assertTrue(found['truncated'])
        self.assertEqual(found['scanned_snapshots'], 128)
        self.assertEqual(len(found['conversations']), 1)
        self.assertEqual(found['conversations'][0]['name'], 'new-name-129')
        rejected = self.session_cli('conversations', 'x' * 4097, check=False)
        self.assertNotEqual(rejected.returncode, 0)

    def test_conversation_native_menu_search_copy_and_resume(self):
        import select
        import time
        self.workspace_slot()
        self.server.run('set-environment', '-g', 'PATH', self.env['PATH'])
        master, child = start_client(self.server, '-f', '/dev/null', 'attach-session', '-t', 'main',
                                     width=40, height=20)
        try:
            wait_for(lambda: bool(client_sessions(self.server)))
            client = self.server.text('list-clients', '-F', '#{client_name}').strip()
            output = bytearray()
            def visible(text):
                while select.select([master], [], [], 0)[0]:
                    data = os.read(master, 65536)
                    if not data:
                        break
                    output.extend(data)
                return text.encode() in output
            self.session_cli('--client', client, 'conversations-menu', '', '1', check=False)
            wait_for(lambda: visible('Conversation search'))
            wait_for(lambda: visible('builder'))
            output.clear()
            os.write(master, b'/')
            wait_for(lambda: visible('Search conversations:'))
            sentinel = self.server.path / 'query-must-not-execute'
            query = f"$(touch {sentinel}) #(touch {sentinel}) '; #{{session_name}},%Y"
            output.clear()
            os.write(master, query.encode() + b'\r')
            wait_for(lambda: visible('No matches:'))
            self.assertFalse(sentinel.exists())
            output.clear()
            os.write(master, b'/')
            wait_for(lambda: visible('Search conversations:'))
            time.sleep(.2)
            self.assertFalse(sentinel.exists())
            output.clear()
            os.write(master, b'\x15codex\r')
            wait_for(lambda: visible('builder'))
            os.write(master, b'1')
            wait_for(lambda: visible('Copy resume command'))
            os.write(master, b'c')
            wait_for(lambda: 'workspace-native-session' in self.server.run(
                'show-buffer', '-b', 'masil-resume', check=False).stdout)
            args, _ = self.conversation()
            output.clear()
            self.server.run('set-option', '-g', '@masil-lang', 'ko')
            self.session_cli('--client', client, 'conversation-item', *args, check=False)
            wait_for(lambda: visible('이력: 미확인'))
            wait_for(lambda: visible('재개 / 열기'))
            os.write(master, b'r')
            wait_for(lambda: any(agent['name'] == 'builder' and agent['process'] == 'running'
                                for agent in self.cli('list')['agents']), 5)
            pane = self.cli('get', 'builder')['pane_id']
            wait_for(lambda: self.server.text('list-clients', '-F', '#{pane_id}').strip() == pane)
        finally:
            stop_client(master, child)

    def test_conversation_menu_paging_preserves_option_shaped_query(self):
        import copy
        import select
        saved, _ = self.workspace_slot()
        path = self.server.path / '.local/share/masil/sessions' / (saved + '.json')
        document = json.loads(path.read_text())
        window = next(w for s in document['sessions'] for w in s['windows']
                      if any(p.get('native') for p in w['panes']))
        original = next(p for p in window['panes'] if p.get('native'))
        window['panes'] = []
        for index in range(12):
            pane = copy.deepcopy(original)
            pane.update(index=index, origin=f'%{100 + index}', title='--boot')
            pane['native']['name'] = f'builder-{index:02}'
            pane['native']['session_ref'] = f'history-{index}'
            pane['resume'][-1] = f'history-{index}'
            window['panes'].append(pane)
        path.write_text(json.dumps(document))
        master, child = start_client(self.server, '-f', '/dev/null', 'attach-session', '-t', 'main',
                                     width=80, height=20)
        try:
            wait_for(lambda: bool(client_sessions(self.server)))
            client = self.server.text('list-clients', '-F', '#{client_name}').strip()
            output = bytearray()
            def visible(text):
                while select.select([master], [], [], 0)[0]:
                    data = os.read(master, 65536)
                    if not data:
                        break
                    output.extend(data)
                return text.encode() in output
            self.session_cli('--client', client, '--', 'conversations-menu', '--boot', '1', check=False)
            wait_for(lambda: visible('Next'))
            self.assertTrue(visible('builder-00'))
            output.clear()
            os.write(master, b'\x0e')  # Next page (C-n), independent of toolbar rows.
            wait_for(lambda: visible('builder-09'))
            wait_for(lambda: visible('Previous'))
            os.write(master, b'q')
            self.assertEqual(self.cli('list')['agents'], [])
        finally:
            stop_client(master, child)

    def restart_empty_server(self):
        self.server.run('kill-server')
        configuration = self.server.path / 'empty-server.conf'
        configuration.write_text('set-option -s exit-empty off\n')
        subprocess.run([str(MASIL), '-S', str(self.server.socket), '-f', str(configuration),
                        'start-server'], env=self.env, check=True, capture_output=True)

    def test_closed_shell_before_native_slot_keeps_correct_resume_binding(self):
        self.start('builder')
        self.report_session('builder', 'surviving-native-slot')
        self.session_cli('save', '--auto')
        (self.server.path / '.tmux.conf').write_text(
            'set -s exit-empty off\nset -g @masil-session-autosave off\n')
        def restart_product():
            self.server.run('kill-server', check=False)
            wait_for(lambda: not server_alive(self.server), timeout=5)
            subprocess.run([str(MASIL), '-S', str(self.server.socket), 'start-server'],
                           env=self.env, check=True, capture_output=True, timeout=10)
            return self.session_cli('startup')
        self.assertEqual(restart_product()['resumed'], 1)
        shell = self.server.text('display-message', '-p', '-t', 'main:0', '#{pane_id}').strip()
        self.server.run('kill-window', '-t', 'main:0')
        wait_for(lambda: closure_recorded(self.server, 'pane', shell), timeout=5)
        result = restart_product()
        self.assertEqual(result['resumed'], 1, result)
        self.assertEqual(len(self.server.text('list-panes', '-a').splitlines()), 1)
        wait_for(lambda: self.cli('get', 'builder')['state'] == 'idle', 4)
        agent = self.cli('get', 'builder')
        self.cli('close', 'builder')
        wait_for(lambda: closure_recorded(self.server, 'pane', agent['pane_id']), timeout=5)
        self.assertEqual(restart_product()['stage'], 'empty')

    def test_cold_workspace_startup_restores_native_first_pane_and_layout(self):
        self.start('builder')
        self.report_session('builder', 'cold-native-session')
        self.server.run('kill-window', '-t', 'main:0')
        self.server.run('split-window', '-h', '-t', 'main:', '/bin/sh')
        self.session_cli('save', '--auto')
        before = len(self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines())
        self.restart_empty_server()
        restored = self.session_cli('startup')
        self.assertEqual(restored['stage'], 'restored', restored)
        self.assertTrue(restored['layout_complete'], restored)
        self.assertEqual(restored['resumed'], 1, restored)
        self.assertEqual(restored['failed'], 0, restored)
        self.assertEqual(len(self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines()), before)
        wait_for(lambda: self.cli('get', 'builder')['process'] == 'running')
        again = self.session_cli('startup', check=False)
        self.assertNotEqual(again.returncode, 0)
        self.assertEqual(len(self.cli('list')['agents']), 1)

    def interrupted_startup(self, product=False):
        """A saved workspace whose startup helper dies after its first new-window.

        main:0 is created whole, main:1 (the native agent and a shell) has only
        its first pane and main:5 (two shells) does not exist yet. A product
        server runs the masil layer, which records explicit closes.
        """
        self.start('builder')
        self.report_session('builder', 'interrupted-native-session')
        self.server.run('split-window', '-d', '-h', '-t', 'main:1', '/bin/sh')
        self.server.run('new-window', '-d', '-t', 'main:5', '/bin/sh')
        self.server.run('split-window', '-d', '-h', '-t', 'main:5', '/bin/sh')
        saved = self.session_cli('save', '--auto')['snapshot']
        before = len(self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines())
        if product:
            (self.server.path / '.tmux.conf').write_text(
                'set -s exit-empty off\nset -g @masil-session-autosave off\n')
            self.server.run('kill-server', check=False)
            wait_for(lambda: not server_alive(self.server), timeout=5)
            subprocess.run([str(MASIL), '-S', str(self.server.socket), 'start-server'],
                           env=self.env, check=True, capture_output=True, timeout=10)
        else:
            self.restart_empty_server()
        # The hook runs before the helper reads the reply to its new-window.
        # [s] keeps the pattern from matching the shell that runs pkill.
        pattern = f'[s]ession --socket {self.server.socket} startup'
        self.server.run('set-hook', '-g', 'after-new-window',
                        f'run-shell "pkill -9 -f \'{pattern}\'"')
        killed = self.session_cli('startup', check=False)
        self.assertEqual(killed.returncode, -9, killed.stdout + killed.stderr)
        self.server.run('set-hook', '-gu', 'after-new-window')
        panes = self.server.text('list-panes', '-a', '-F', '#{window_index}').split()
        self.assertEqual(sorted(panes), ['0', '1'])
        return saved, before

    def window_panes(self, target):
        return self.server.text('list-panes', '-t', target, '-F',
                                '#{pane_id} #{pane_floating_flag}').splitlines()

    def test_interrupted_layout_resume_adopts_created_panes_and_creates_only_missing(self):
        saved, before = self.interrupted_startup()
        self.assertEqual(self.server.text('show-options', '-gv', '@masil-workspace-restoring').strip(), 'on')
        refused = self.session_cli('save', '--auto', check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn('still preparing its layout', refused.stderr)
        layout = self.session_cli('report')['layout']
        self.assertEqual((layout['stage'], layout['snapshot'], layout['can_resume']),
                         ('layout_pending', saved, True), layout)
        # Someone else's session, with typed but unsent input and its own window.
        self.server.run('new-session', '-d', '-s', 'user', '/bin/sh')
        self.server.run('new-window', '-d', '-t', 'user:', '/bin/sh')
        self.server.run('send-keys', '-t', 'user:0', '-l', 'unsent words')
        wait_for(lambda: 'unsent words' in self.server.text('capture-pane', '-p', '-t', 'user:0'), 4)
        existing = set(self.server.text('list-panes', '-a', '-F', '#{pane_id}').split())
        for digest, boot in [('0' * 64, layout['boot']), (layout['digest'], 'stale-boot')]:
            mismatch = self.session_cli('resume-layout', digest, boot, check=False)
            self.assertNotEqual(mismatch.returncode, 0)
            self.assertIn('identity_mismatch', mismatch.stderr)

        result = self.session_cli('resume-layout', layout['digest'], layout['boot'])
        self.assertEqual(result['stage'], 'ready', result)
        self.assertEqual((result['created'], result['refused'], result['resumed'], result['failed']),
                         (3, [], 1, 0), result)
        main = self.server.text('list-panes', '-s', '-t', 'main', '-F', '#{pane_id}').split()
        self.assertEqual(len(main), before)
        self.assertTrue(existing <= set(self.server.text('list-panes', '-a', '-F', '#{pane_id}').split()))
        self.assertEqual(self.server.text('list-windows', '-t', 'main', '-F', '#{window_index}').split(),
                         ['0', '1', '5'])
        for window in ['main:1', 'main:5']:
            panes = self.window_panes(window)
            self.assertEqual(len(panes), 2, panes)
            self.assertTrue(all(line.endswith(' 0') for line in panes), panes)
        wait_for(lambda: self.cli('get', 'builder')['process'] == 'running', 6)
        self.assertIn('unsent words', self.server.text('capture-pane', '-p', '-t', 'user:0'))
        self.assertEqual(self.server.text('display-message', '-p', '-t', 'user:', '#{window_index}').strip(), '0')
        self.assertEqual(self.server.text('show-options', '-gv', '@masil-workspace-restoring').strip(), 'off')
        self.assertIsNone(self.session_cli('report')['layout'])

        again = self.session_cli('resume-layout', layout['digest'], layout['boot'], check=False)
        self.assertNotEqual(again.returncode, 0)
        self.assertIn('layout_absent', again.stderr)
        self.assertEqual(len(self.cli('list')['agents']), 1)
        latest = self.session_cli('save', '--auto')['snapshot']
        self.assertEqual([slot['native_session_ref'] for slot in self.session_cli('slots', latest)['slots']],
                         ['interrupted-native-session'])

    def test_interrupted_layout_resume_leaves_a_changed_window_and_keeps_its_reference(self):
        saved, _ = self.interrupted_startup()
        builder = self.window_panes('main:1')
        self.assertEqual(len(builder), 1)
        mine = self.server.text('split-window', '-d', '-t', 'main:1', '-P', '-F', '#{pane_id}', '/bin/sh').strip()
        self.server.run('send-keys', '-t', mine, '-l', 'typed by me')
        wait_for(lambda: 'typed by me' in self.server.text('capture-pane', '-p', '-t', mine), 4)
        layout = self.session_cli('report')['layout']
        result = self.session_cli('resume-layout', layout['digest'], layout['boot'])
        self.assertEqual(result['stage'], 'layout_partial', result)
        self.assertEqual(result['refused'], [{'session': 'main', 'window': 1, 'reason': 'window_changed'}])
        self.assertEqual((result['created'], result['refused_slots'], result['resumed']), (2, 1, 0), result)
        self.assertEqual([line.split()[0] for line in self.window_panes('main:1')],
                         [builder[0].split()[0], mine])
        self.assertIn('typed by me', self.server.text('capture-pane', '-p', '-t', mine))
        self.assertEqual(len(self.window_panes('main:5')), 2)
        self.assertEqual(self.cli('list')['agents'], [])
        report = self.session_cli('report')
        self.assertEqual((report['layout']['stage'], report['layout']['can_resume']), ('layout_partial', False))
        target = next(row for row in report['targets'] if row['snapshot'] == saved)
        self.assertEqual((target['name'], target['status'], target['reason'], target['can_retry']),
                         ('builder', 'held', 'layout_window_changed', False), target)
        # Autosave runs again, and the refused slot's snapshot stays readable.
        self.session_cli('save', '--auto')
        self.assertEqual(self.session_cli('slots', saved)['slots'][0]['native_session_ref'],
                         'interrupted-native-session')
        again = self.session_cli('resume-layout', layout['digest'], layout['boot'], check=False)
        self.assertIn('layout_absent', again.stderr)

    def test_interrupted_layout_restarts_from_the_original_snapshot_after_server_exit(self):
        saved, before = self.interrupted_startup()
        self.restart_empty_server()
        restored = self.session_cli('startup')
        self.assertEqual((restored['snapshot'], restored['layout_complete'], restored['resumed']),
                         (saved, True, 1), restored)
        self.assertEqual(len(self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines()), before)
        wait_for(lambda: self.cli('get', 'builder')['process'] == 'running', 6)

    def test_interrupted_layout_resume_does_not_recreate_a_window_closed_before_binding(self):
        self.interrupted_startup(product=True)
        tag = self.server.text('display-message', '-p', '-t', 'main:1', '#{@masil-restore-binding}').strip()
        self.assertTrue(tag.startswith('workspace.'), tag)
        self.server.run('kill-window', '-t', 'main:1')
        wait_for(lambda: closure_recorded(self.server, 'binding', tag), timeout=5)
        layout = self.session_cli('report')['layout']
        result = self.session_cli('resume-layout', layout['digest'], layout['boot'])
        self.assertEqual(result['stage'], 'ready', result)
        self.assertEqual((result['created'], result['resumed']), (2, 0), result)
        self.assertEqual(self.server.text('list-windows', '-t', 'main', '-F', '#{window_index}').split(),
                         ['0', '5'])
        self.assertEqual(self.cli('list')['agents'], [])

    def test_interrupted_layout_resume_does_not_recreate_a_session_closed_before_binding(self):
        self.interrupted_startup(product=True)
        tag = self.server.text('display-message', '-p', '-t', 'main:0', '#{@masil-restore-binding}').strip()
        self.server.run('new-session', '-d', '-s', 'user', '/bin/sh')
        self.server.run('kill-session', '-t', 'main')
        wait_for(lambda: closure_recorded(self.server, 'binding', tag), timeout=5)
        layout = self.session_cli('report')['layout']
        result = self.session_cli('resume-layout', layout['digest'], layout['boot'])
        self.assertEqual((result['stage'], result['created'], result['resumed']), ('ready', 0, 0), result)
        self.assertEqual(self.server.text('list-sessions', '-F', '#{session_name}').split(), ['user'])
        self.assertEqual(self.cli('list')['agents'], [])

    def test_interrupted_layout_resume_finds_a_closed_session_whose_saved_first_pane_was_filtered(self):
        self.interrupted_startup(product=True)
        # The saved first pane closes in this boot, so the next boot's helper
        # builds main from a later slot.
        first = self.server.text('display-message', '-p', '-t', 'main:0', '#{pane_id}').strip()
        self.server.run('kill-window', '-t', 'main:0')
        wait_for(lambda: closure_recorded(self.server, 'pane', first), timeout=5)
        self.server.run('kill-server', check=False)
        wait_for(lambda: not server_alive(self.server), timeout=5)
        subprocess.run([str(MASIL), '-S', str(self.server.socket), 'start-server'],
                       env=self.env, check=True, capture_output=True, timeout=10)
        pattern = f'[s]ession --socket {self.server.socket} startup'
        # The helper stops at main:1's split, before main:5 exists.
        self.server.run('set-hook', '-g', 'after-split-window', f'run-shell "pkill -9 -f \'{pattern}\'"')
        killed = self.session_cli('startup', check=False)
        self.assertEqual(killed.returncode, -9, killed.stdout + killed.stderr)
        self.server.run('set-hook', '-gu', 'after-split-window')
        self.assertEqual(self.server.text('list-windows', '-t', 'main', '-F', '#{window_index}').split(), ['1'])
        builder = self.server.text('display-message', '-p', '-t', 'main:1', '#{pane_id}').strip()
        self.server.run('new-session', '-d', '-s', 'user', '/bin/sh')
        self.server.run('kill-session', '-t', 'main')
        wait_for(lambda: closure_recorded(self.server, 'pane', builder), timeout=5)
        layout = self.session_cli('report')['layout']
        result = self.session_cli('resume-layout', layout['digest'], layout['boot'])
        self.assertEqual((result['stage'], result['created'], result['resumed']), ('ready', 0, 0), result)
        self.assertEqual(self.server.text('list-sessions', '-F', '#{session_name}').split(), ['user'])

    def test_interrupted_layout_resume_refuses_a_session_the_person_kept_with_their_own_window(self):
        saved, _ = self.interrupted_startup(product=True)
        tag = self.server.text('display-message', '-p', '-t', 'main:1', '#{@masil-restore-binding}').strip()
        mine = self.server.text('new-window', '-d', '-t', 'main:7', '-P', '-F', '#{window_id}', '/bin/sh').strip()
        self.server.run('kill-window', '-t', 'main:0')
        self.server.run('kill-window', '-t', 'main:1')
        wait_for(lambda: closure_recorded(self.server, 'binding', tag), timeout=5)
        layout = self.session_cli('report')['layout']
        result = self.session_cli('resume-layout', layout['digest'], layout['boot'])
        self.assertEqual((result['stage'], result['created'], result['resumed']), ('layout_partial', 0, 0), result)
        self.assertEqual(result['refused'], [{'session': 'main', 'window': 5, 'reason': 'session_changed'}])
        self.assertEqual(self.server.text('list-windows', '-t', 'main', '-F', '#{window_index} #{window_id}').split(),
                         ['7', mine])

    def test_interrupted_layout_resume_with_an_error_exits_nonzero_and_stays_pending(self):
        self.interrupted_startup()
        self.server.run('set-option', '-p', '-t', 'main:1', '@masil-restore-slot', 'workspace.other.1')
        layout = self.session_cli('report')['layout']
        failed = self.session_cli('resume-layout', layout['digest'], layout['boot'], check=False)
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn('layout_incomplete', failed.stderr)
        self.assertEqual(self.server.text('show-options', '-gv', '@masil-workspace-restoring').strip(), 'on')
        self.assertEqual(self.session_cli('report')['layout']['stage'], 'layout_pending')
        self.assertEqual(self.cli('list')['agents'], [])

    def test_interrupted_layout_resume_with_a_missing_provider_keeps_the_reference(self):
        wrapper = self.server.path / 'removed-provider'
        wrapper.mkdir()
        (wrapper / 'codex').write_text(f"#!/bin/sh\nexec {self.fixture / 'codex'} \"$@\"\n")
        (wrapper / 'codex').chmod(0o755)
        self.env['PATH'] = f"{wrapper}:{self.env['PATH']}"
        saved, before = self.interrupted_startup()
        (wrapper / 'codex').unlink()
        layout = self.session_cli('report')['layout']
        result = self.session_cli('resume-layout', layout['digest'], layout['boot'])
        self.assertEqual((result['stage'], result['created']), ('ready', 3), result)
        target = next(row for row in self.session_cli('report')['targets'] if row['snapshot'] == saved)
        self.assertNotEqual(target['status'], 'running', target)
        # The reference survives an autosave and a second restart, where the
        # provider is back and the agent resumes.
        latest = self.session_cli('save', '--auto')['snapshot']
        self.assertEqual([slot['native_session_ref'] for slot in self.session_cli('slots', latest)['slots']],
                         ['interrupted-native-session'])
        (wrapper / 'codex').write_text(f"#!/bin/sh\nexec {self.fixture / 'codex'} \"$@\"\n")
        (wrapper / 'codex').chmod(0o755)
        self.restart_empty_server()
        restored = self.session_cli('startup')
        self.assertEqual((restored['stage'], restored['resumed']), ('restored', 1), restored)
        wait_for(lambda: self.cli('get', 'builder')['process'] == 'running', 6)
        self.assertEqual(len(self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines()), before)

    def test_interrupted_layout_resume_keeps_a_window_the_person_moved(self):
        self.interrupted_startup()
        first = self.server.text('display-message', '-p', '-t', 'main:0', '#{window_id}').strip()
        self.server.run('move-window', '-s', 'main:0', '-t', 'main:3')
        layout = self.session_cli('report')['layout']
        result = self.session_cli('resume-layout', layout['digest'], layout['boot'])
        self.assertEqual(result['stage'], 'ready', result)
        self.assertEqual(self.server.text('list-windows', '-t', 'main', '-F',
                                          '#{window_index} #{window_id}').splitlines()[1],
                         f'3 {first}')
        self.assertEqual(self.server.text('list-windows', '-t', 'main', '-F', '#{window_index}').split(),
                         ['1', '3', '5'])

    def test_layout_resume_after_a_launch_before_the_stop_does_not_launch_again(self):
        self.start('builder')
        self.report_session('builder', 'launched-native-session')
        self.server.run('new-window', '-d', '-t', 'main:5', '/bin/sh')
        self.session_cli('save', '--auto')
        self.restart_empty_server()
        # The helper dies while it registers the launched agent, after its
        # batch has reached the server and before the layout row is finished.
        # An earlier kill leaves a launch that never registered, and the
        # launched pane gives up and exits.
        pattern = f'[s]ession --socket {self.server.socket} startup'
        self.server.run('set-hook', '-g', 'after-set-option',
                        f'if-shell -F "#{{@masil-agent-run-evidence}}" '
                        f'{{ run-shell "pkill -9 -f \'{pattern}\'" }}')
        killed = self.session_cli('startup', check=False)
        self.server.run('set-hook', '-gu', 'after-set-option')
        self.assertEqual(killed.returncode, -9, killed.stdout + killed.stderr)
        layout = self.session_cli('report')['layout']
        self.assertEqual((layout['stage'], layout['can_resume']), ('layout_pending', True), layout)
        wait_for(lambda: len(self.cli('list')['agents']) == 1, 6)
        agent = self.cli('list')['agents'][0]
        result = self.session_cli('resume-layout', layout['digest'], layout['boot'])
        self.assertEqual((result['stage'], result['created'], result['resumed'], result['errors']),
                         ('ready', 0, 0, []), result)
        self.assertEqual(self.server.text('show-options', '-gv', '@masil-workspace-restoring').strip(), 'off')
        self.assertIsNone(self.session_cli('report')['layout'])
        agents = self.cli('list')['agents']
        self.assertEqual([(a['pane_id'], a['run']) for a in agents], [(agent['pane_id'], agent['run'])])
        self.session_cli('save', '--auto')

    def test_layout_resume_waits_for_a_running_startup(self):
        self.interrupted_startup()
        layout = self.session_cli('report')['layout']
        directory = Path(self.env['HOME']) / '.local/share/masil/sessions'
        source = self.session_cli('policy')['source']['server_key']
        fd = os.open(directory / f'.workspace-startup-{source}.lock', os.O_CREAT | os.O_WRONLY, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX)
            self.assertFalse(self.session_cli('report')['layout']['can_resume'])
            busy = self.session_cli('resume-layout', layout['digest'], layout['boot'], check=False)
            self.assertNotEqual(busy.returncode, 0)
            self.assertIn('startup_running', busy.stderr)
        finally:
            os.close(fd)
        self.assertEqual(len(self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines()), 2)

    def test_interrupted_layout_resume_waits_for_a_close_the_core_has_not_recorded(self):
        self.interrupted_startup(product=True)
        # A slow helper keeps the close in the core's queue while resume starts.
        agent = self.server.text('show-options', '-gv', '@masil-agent').strip()
        slow = self.server.path / 'slow-agent'
        slow.write_text(f'#!/bin/sh\nsleep 3\nexec {agent} "$@"\n')
        slow.chmod(0o755)
        self.server.run('set-option', '-g', '@masil-agent', str(slow))
        try:
            tag = self.server.text('display-message', '-p', '-t', 'main:1', '#{@masil-restore-binding}').strip()
            layout = self.session_cli('report')['layout']
            self.server.run('kill-window', '-t', 'main:1')
            self.assertEqual(self.server.text('display-message', '-p', '#{masil_workspace_closes_pending}').strip(), '1')
            self.assertFalse(closure_recorded(self.server, 'binding', tag))
            result = self.session_cli('resume-layout', layout['digest'], layout['boot'])
        finally:
            self.server.run('set-option', '-g', '@masil-agent', agent)
        self.assertEqual((result['stage'], result['created'], result['resumed']), ('ready', 2, 0), result)
        self.assertEqual(self.server.text('list-windows', '-t', 'main', '-F', '#{window_index}').split(),
                         ['0', '5'])
        self.assertEqual(self.cli('list')['agents'], [])

    def test_interrupted_layout_does_not_bring_back_a_closed_session_after_server_exit(self):
        saved, _ = self.interrupted_startup(product=True)
        session = self.server.text('display-message', '-p', '-t', 'main:', '#{session_id}').strip()
        self.server.run('new-session', '-d', '-s', 'user', '/bin/sh')
        self.server.run('kill-session', '-t', 'main')
        wait_for(lambda: closure_recorded(self.server, 'session', session), timeout=5)
        wait_for(lambda: self.server.text('display-message', '-p', '#{masil_workspace_closes_pending}').strip() == '0',
                 timeout=5)
        self.server.run('kill-server', check=False)
        wait_for(lambda: not server_alive(self.server), timeout=5)
        subprocess.run([str(MASIL), '-S', str(self.server.socket), 'start-server'],
                       env=self.env, check=True, capture_output=True, timeout=10)
        # main:5 was never created; it does not bring main back.
        restored = self.session_cli('startup')
        self.assertEqual(restored['stage'], 'empty', restored)
        self.assertEqual(self.server.run('list-sessions', check=False).stdout, '')

    def test_layout_resume_menu_keeps_every_client_where_it_was(self):
        import select
        self.interrupted_startup()
        self.server.run('set-environment', '-g', 'PATH', self.env['PATH'])
        self.server.run('new-session', '-d', '-s', 'user', '/bin/sh')
        self.server.run('new-window', '-d', '-t', 'user:', '/bin/sh')
        self.server.run('send-keys', '-t', 'user:0', '-l', 'unsent words')
        wait_for(lambda: 'unsent words' in self.server.text('capture-pane', '-p', '-t', 'user:0'), 4)
        clients = [start_client(self.server, '-f', '/dev/null', 'attach-session', '-t', target)
                   for target in ('main:0', 'user:1')]
        try:
            wait_for(lambda: len(client_sessions(self.server).splitlines()) == 2)
            def positions():
                return dict(line.split('\t', 1) for line in self.server.text(
                    'list-clients', '-F',
                    '#{client_name}\t#{client_session}:#{window_index}:#{pane_id}').splitlines())
            before = positions()
            main_client = next(name for name, value in before.items() if value.startswith('main:'))
            master = clients[0][0]
            output = bytearray()
            def visible(text):
                while select.select([master], [], [], 0)[0]:
                    data = os.read(master, 65536)
                    if not data:
                        break
                    output.extend(data)
                return text.encode() in output
            self.session_cli('--client', main_client, 'report-menu', '1', check=False)
            try:
                wait_for(lambda: visible('Finish layout restore'))
            except AssertionError as error:
                visible('')
                raise AssertionError(output[-3000:].decode(errors='replace')) from error
            os.write(master, b'l')
            wait_for(lambda: self.session_cli('report')['layout'] is None, 10)
            self.assertEqual(self.server.text('list-windows', '-t', 'main', '-F', '#{window_index}').split(),
                             ['0', '1', '5'])
            wait_for(lambda: self.cli('get', 'builder')['process'] == 'running', 6)
            self.assertEqual(positions(), before)
            self.assertIn('unsent words', self.server.text('capture-pane', '-p', '-t', 'user:0'))
        finally:
            for master, child in clients:
                stop_client(master, child)

    def test_autosave_captures_every_native_reference_past_the_management_bound(self):
        # Agent management bounds agent panes, not shells: plain shells take
        # the server past 64 panes and every agent stays managed.
        self.start('builder')
        self.report_session('builder', 'bound-native-first')
        self.start('reviewer')
        self.report_session('reviewer', 'bound-native-last')
        self.server.run('new-session', '-d', '-s', 'shells', '/bin/sh')
        for _ in range(66):
            self.server.run('new-window', '-d', '-t', 'shells:', '/bin/sh')
        # A window linked into a second session lists its pane once per session.
        self.server.run('link-window', '-d', '-s', 'shells:1', '-t', 'main:')
        live = self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines()
        self.assertGreater(len(set(live)), 64)
        self.assertGreater(len(live), len(set(live)))
        self.assertEqual({agent['name'] for agent in self.cli('list')['agents']},
                         {'builder', 'reviewer'})

        saved = self.session_cli('save', '--auto')['snapshot']
        listed = next(entry for entry in self.session_cli('list') if entry['name'] == saved)
        self.assertEqual(listed['panes'], len(live))
        references = sorted(slot['native_session_ref']
                            for slot in self.session_cli('slots', saved)['slots'])
        self.assertEqual(references, ['bound-native-first', 'bound-native-last'])
        self.assertIsNone(self.session_cli('policy')['save_error'])

        self.restart_empty_server()
        restored = self.session_cli('startup')
        self.assertEqual(restored['stage'], 'restored', restored)
        self.assertTrue(restored['layout_complete'], restored)
        self.assertEqual((restored['resumed'], restored['failed']), (2, 0), restored)
        after = self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines()
        self.assertGreater(len(set(after)), 64)
        wait_for(lambda: {agent['name'] for agent in self.cli('list')['agents']
                          if agent['process'] == 'running'} == {'builder', 'reviewer'}, 6)

    def test_implicit_cold_entry_restores_agent_or_layout_using_saved_policy(self):
        self.start('builder')
        self.report_session('builder', 'implicit-native-session')
        self.session_cli('save', '--auto')
        before = len(self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines())
        self.server.env.update(self.env)
        for mode in ['layout', 'agents']:
            with self.subTest(mode=mode):
                (self.server.path / '.tmux.conf').write_text(
                    f'set -g @masil-session-restore {mode}\n'
                    'set -g @masil-session-autosave off\n')
                self.server.run('kill-server')
                master, child = start_client(self.server)
                try:
                    wait_for(lambda: client_sessions(self.server) == 'main', timeout=12)
                    report = json.loads(self.server.text(
                        'show-options', '-gv', '@masil-workspace-restore-report'))
                    self.assertTrue(report['layout_complete'], report)
                    self.assertEqual(report['failed'], 0, report)
                    self.assertEqual(report['resumed'], int(mode == 'agents'), report)
                    self.assertEqual(len(self.server.text(
                        'list-panes', '-a', '-F', '#{pane_id}').splitlines()), before)
                    agents = self.cli('list')['agents']
                    self.assertEqual(len(agents), int(mode == 'agents'))
                    if agents:
                        self.assertEqual(agents[0]['name'], 'builder')
                    else:
                        self.server.run('set-option', '-g', '@masil-session-autosave', 'on')
                        saved = self.session_cli('save', '--auto')['snapshot']
                        self.assertEqual(self.session_cli('slots', saved)['slots'][0]
                                         ['native_session_ref'], 'implicit-native-session')
                        self.server.run('set-option', '-g', '@masil-session-autosave', 'off')
                finally:
                    stop_client(master, child)

    def test_missing_native_directory_survives_autosave_and_second_restart(self):
        project = self.server.path / 'project'
        project.mkdir()
        self.cli('start', 'builder', 'codex', '--cwd', str(project))
        wait_for(lambda: self.cli('get', 'builder')['state'] == 'idle', 4)
        self.report_session('builder', 'missing-directory-session')
        self.session_cli('save', '--auto')
        self.restart_empty_server()
        project.rmdir()
        result = self.session_cli('startup')
        self.assertEqual(result['failed'], 1, result)
        latest = self.session_cli('save', '--auto')['snapshot']
        slot = self.session_cli('slots', latest)['slots'][0]
        self.assertEqual(slot['cwd'], str(project.resolve()))
        project.mkdir()
        self.restart_empty_server()
        result = self.session_cli('startup')
        self.assertEqual(result['resumed'], 1, result)
        self.assertEqual(result['failed'], 0, result)
        self.assertEqual(self.cli('get', 'builder')['cwd'], str(project.resolve()))

    def test_excluded_agent_keeps_native_reference_across_save_and_restart(self):
        self.start('builder')
        self.report_session('builder', 'excluded-native-session')
        self.session_cli('save', '--auto')
        self.restart_empty_server()
        self.server.run('set-option', '-g', '@masil-restore-exclude-agents', '["builder"]')
        result = self.session_cli('startup')
        self.assertEqual((result['resumed'], result['failed'], result['excluded']), (0, 0, 1))
        self.assertEqual(self.cli('list')['agents'], [])
        saved = self.session_cli('save', '--auto')['snapshot']
        self.assertEqual(self.session_cli('slots', saved)['slots'][0]['native_session_ref'],
                         'excluded-native-session')
        self.restart_empty_server()
        self.server.run('set-option', '-g', '@masil-restore-exclude-agents', '["builder"]')
        again = self.session_cli('startup')
        self.assertEqual(again['excluded'], 1, again)
        self.assertEqual(again['resumed'], 0, again)
        self.session_cli('save', '--auto')
        self.restart_empty_server()
        self.server.run('set-option', '-g', '@masil-restore-exclude-agents', '[]')
        result = self.session_cli('startup')
        self.assertEqual((result['resumed'], result['failed'], result['excluded']), (1, 0, 0))
        wait_for(lambda: self.cli('get', 'builder')['process'] == 'running', 4)

    def test_project_exclusion_holds_descendants_but_resumes_sibling_project(self):
        project = self.server.path / 'project'
        child = project / 'subdirectory'
        sibling = self.server.path / 'project-other'
        child.mkdir(parents=True)
        sibling.mkdir()
        for name, cwd in [('builder', child), ('other', sibling)]:
            self.cli('start', name, 'codex', '--cwd', str(cwd))
            wait_for(lambda: self.cli('get', name)['state'] == 'idle', 4)
            self.report_session(name, name + '-native-session')
        self.session_cli('save', '--auto')
        panes = self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines()
        self.restart_empty_server()
        self.server.run('set-option', '-g', '@masil-restore-exclude-projects',
                        json.dumps([str(project)]))
        result = self.session_cli('startup')
        self.assertEqual((result['resumed'], result['failed'], result['excluded']), (1, 0, 1))
        self.assertEqual([a['name'] for a in self.cli('list')['agents']], ['other'])
        self.assertEqual(len(self.server.text('list-panes', '-a').splitlines()), len(panes))
        report = json.loads(self.server.text('show-options', '-gv', '@masil-workspace-restore-report'))
        self.assertEqual(report['excluded_slots'][0]['reason'], 'project_excluded')

    def test_invalid_exclusions_refuse_startup_before_layout_and_allow_fixed_retry(self):
        self.start('builder')
        self.report_session('builder', 'policy-validation-session')
        self.session_cli('save', '--auto')
        self.restart_empty_server()
        for key in ['@masil-restore-exclude-projects', '@masil-restore-exclude-agents']:
            for invalid in ['', 'null', '[1]', '["bad\\nentry"]']:
                self.server.run('set-option', '-g', key, invalid)
                result = self.session_cli('startup', check=False)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn(key, result.stderr)
                self.assertEqual(self.server.run('list-sessions', check=False).stdout, '')
                self.assertEqual(self.server.text('show-options', '-gqv',
                                                 '@masil-workspace-startup-boot'), '')
            self.server.run('set-option', '-g', key, '[]')
        self.assertEqual(self.session_cli('startup')['resumed'], 1)

    def test_resume_slot_rechecks_exclusion_and_does_not_stop_a_live_run(self):
        saved, slot = self.workspace_slot()
        pane, generation = self.reserve_slot(slot)
        args = ('resume-slot', saved, str(slot['index']), pane, generation)
        self.server.run('set-option', '-g', '@masil-restore-exclude-agents', '["builder"]')
        held = self.session_cli(*args)
        self.assertEqual((held['stage'], held['reason']), ('excluded', 'agent_excluded'))
        self.assertEqual(self.cli('list')['agents'], [])
        self.server.run('set-option', '-g', '@masil-restore-exclude-agents', '[]')
        first = self.session_cli(*args)
        self.assertEqual(first['stage'], 'process_started')
        self.server.run('set-option', '-g', '@masil-restore-exclude-agents', '["builder"]')
        self.assertEqual(self.session_cli(*args)['stage'], 'excluded')
        self.assertEqual(self.cli('get', 'builder')['run'], first['run'])
        self.server.run('set-option', '-g', '@masil-restore-exclude-agents', '[]')
        replay = self.session_cli(*args)
        self.assertEqual(replay['run'], first['run'])
        self.assertEqual(len(self.cli('list')['agents']), 1)

    def test_recovery_report_retries_only_failed_target_and_verifies_native_binding(self):
        saved, slot = self.workspace_slot()
        pane, generation = self.reserve_slot(slot)
        executable = self.fixture / 'codex'
        permissions = executable.stat().st_mode
        try:
            executable.chmod(0o600)
            failed = self.session_cli('resume-slot', saved, str(slot['index']), pane, generation, check=False)
            self.assertNotEqual(failed.returncode, 0)
            target = self.session_cli('report')['targets'][0]
            self.assertEqual(target['status'], 'failed', target)
            self.assertTrue(target['can_retry'], target)
            # A new autosave does not replace this target's original identity.
            self.session_cli('save', '--auto')
            again = self.session_cli('report')['targets'][0]
            self.assertEqual((again['digest'], again['index']), (target['digest'], target['index']))
        finally:
            executable.chmod(permissions)
        args = ('retry-recovery', target['digest'], str(target['index']), target['boot'])
        before = self.server.text('list-panes', '-a', '-F', '#{pane_id}')
        resumed = self.session_cli(*args)
        self.assertEqual(resumed['stage'], 'process_started')
        wait_for(lambda: self.cli('get', 'builder')['state'] == 'idle', 4)
        target = self.session_cli('report')['targets'][0]
        self.assertEqual(target['status'], 'unconfirmed', target)
        self.assertFalse(target['can_retry'], target)
        refused = self.session_cli(*args, check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.report_session('builder', 'workspace-native-session')
        target = self.session_cli('report')['targets'][0]
        self.assertEqual(target['status'], 'ready', target)
        self.assertTrue(target['can_open'], target)
        self.assertFalse(target['can_retry'], target)
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id}'), before)

    def test_recovery_report_never_retries_an_unknown_launch(self):
        import sqlite3
        saved, slot = self.workspace_slot()
        pane, generation = self.reserve_slot(slot)
        self.server.run('set-option', '-g', '@masil-restore-exclude-agents', '["builder"]')
        self.session_cli('resume-slot', saved, str(slot['index']), pane, generation)
        self.server.run('set-option', '-g', '@masil-restore-exclude-agents', '[]')
        target = self.session_cli('report')['targets'][0]
        operation = f"workspace.{target['digest'][:32]}.{target['index']}"
        namespace = 'boot:' + target['boot']
        key = namespace + '/start/' + operation
        database_path = next((self.server.path / '.local/state/masil/operations').glob('*.sqlite3'))
        with sqlite3.connect(database_path) as database:
            database.execute('''INSERT INTO operations
                (key,namespace,action,client_id,explicit,target,run,boot,digest,payload_bytes,
                 state,ticket,attempts,lease_until_ms,owner_pid,created_ms,updated_ms,store_seq)
                 VALUES (?,?, 'start',?,1,'builder',NULL,?,?,0,'outcome_unknown',
                         'unobserved-ticket',1,0,0,1,1,0)''',
                (key, namespace, operation, target['boot'], 'a' * 64))
        before = self.server.text('list-panes', '-a', '-F', '#{pane_id}')
        for _ in range(2):
            target = self.session_cli('report')['targets'][0]
            self.assertEqual(target['status'], 'unknown', target)
            self.assertFalse(target['can_retry'], target)
            result = self.session_cli('retry-recovery', target['digest'], str(target['index']),
                                      target['boot'], check=False)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('retry_refused', result.stderr)
        self.assertEqual(self.cli('list')['agents'], [])
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id}'), before)
        with sqlite3.connect(database_path) as database:
            self.assertEqual(database.execute('SELECT state FROM operations WHERE key=?', (key,)).fetchone()[0],
                             'outcome_unknown')

    def test_recovery_retry_does_not_restart_another_verified_target(self):
        project = self.server.path / 'temporarily-missing'
        project.mkdir()
        self.cli('start', 'builder', 'codex', '--cwd', str(project))
        wait_for(lambda: self.cli('get', 'builder')['state'] == 'idle', 4)
        self.report_session('builder', 'builder-session')
        self.start('other')
        self.report_session('other', 'other-session')
        self.session_cli('save', '--auto')
        self.restart_empty_server()
        project.rmdir()
        result = self.session_cli('startup')
        self.assertEqual((result['resumed'], result['failed']), (1, 1), result)
        wait_for(lambda: self.cli('get', 'other')['state'] == 'idle', 4)
        other = self.report_session('other', 'other-session')
        rows = {row['name']: row for row in self.session_cli('report')['targets']}
        self.assertEqual(rows['other']['status'], 'ready', rows)
        self.assertEqual(rows['builder']['reason'], 'missing_working_directory', rows)
        self.assertTrue(rows['builder']['can_retry'], rows)
        project.mkdir()
        selected = rows['builder']
        self.assertEqual(self.session_cli('retry-recovery', selected['digest'], str(selected['index']),
                                          selected['boot'])['stage'], 'process_started')
        self.assertEqual(self.cli('get', 'other')['run'], other['run'])
        selected = rows['other']
        refused = self.session_cli('retry-recovery', selected['digest'], str(selected['index']),
                                   selected['boot'], check=False)
        self.assertNotEqual(refused.returncode, 0)
        self.assertEqual(self.cli('get', 'other')['run'], other['run'])

    def test_recovery_report_refuses_stale_selection_and_changed_snapshot(self):
        saved, slot = self.workspace_slot()
        pane, generation = self.reserve_slot(slot)
        self.server.run('set-option', '-g', '@masil-restore-exclude-agents', '["builder"]')
        self.session_cli('resume-slot', saved, str(slot['index']), pane, generation)
        target = self.session_cli('report')['targets'][0]
        self.assertEqual(target['status'], 'held', target)
        wrong_boot = '0' * 36
        rejected = self.session_cli('retry-recovery', target['digest'], str(target['index']),
                                    wrong_boot, check=False)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn('identity_mismatch', rejected.stderr)
        path = self.server.path / '.local/share/masil/sessions' / (saved + '.json')
        document = json.loads(path.read_text())
        document['created_at_ms'] += 1
        path.write_text(json.dumps(document))
        target = self.session_cli('report')['targets'][0]
        self.assertEqual((target['status'], target['reason']), ('missing', 'snapshot_changed'))
        self.assertFalse(target['can_retry'])
        self.assertEqual(self.cli('list')['agents'], [])

    def test_recovery_report_opens_agent_for_the_named_client(self):
        saved, slot = self.workspace_slot()
        pane, generation = self.reserve_slot(slot)
        self.session_cli('resume-slot', saved, str(slot['index']), pane, generation)
        wait_for(lambda: self.cli('get', 'builder')['state'] == 'idle', 4)
        self.server.run('new-session', '-d', '-s', 'other', '/bin/sh')
        self.server.run('select-pane', '-t', 'main:0.0')
        clients = [start_client(self.server, '-f', '/dev/null', 'attach-session', '-t', name)
                   for name in ['main', 'other']]
        try:
            wait_for(lambda: len(client_sessions(self.server).splitlines()) == 2)
            def positions():
                return dict(line.split('\t', 1) for line in self.server.text(
                    'list-clients', '-F', '#{client_name}\t#{client_session}\t#{pane_id}').splitlines())
            before = positions()
            main_client = next(name for name, value in before.items() if value.startswith('main\t'))
            other_client = next(name for name, value in before.items() if value.startswith('other\t'))
            target = self.session_cli('report')['targets'][0]
            self.assertTrue(target['can_open'], target)
            result = self.session_cli('--client', main_client, 'visit-recovery', target['digest'],
                                      str(target['index']), target['boot'], check=False)
            self.assertEqual(result.returncode, 0, result.stderr)
            wait_for(lambda: positions()[main_client] == 'main\t' + pane)
            self.assertEqual(positions()[other_client], before[other_client])
        finally:
            for master, child in clients:
                stop_client(master, child)

    def test_recovery_detail_menu_displays_disabled_labels_and_routes_retry_and_open(self):
        import select
        saved, slot = self.workspace_slot()
        pane, generation = self.reserve_slot(slot)
        self.server.run('set-option', '-g', '@masil-restore-exclude-agents', '["builder"]')
        self.session_cli('resume-slot', saved, str(slot['index']), pane, generation)
        self.server.run('set-option', '-g', '@masil-restore-exclude-agents', '[]')
        self.server.run('set-environment', '-g', 'PATH', self.env['PATH'])
        master, child = start_client(self.server, '-f', '/dev/null', 'attach-session', '-t', 'main')
        try:
            wait_for(lambda: bool(client_sessions(self.server)))
            client = self.server.text('list-clients', '-F', '#{client_name}').strip()
            target = self.session_cli('report')['targets'][0]
            output = bytearray()
            def visible(text):
                while select.select([master], [], [], 0)[0]:
                    data = os.read(master, 65536)
                    if not data:
                        break
                    output.extend(data)
                return text.encode() in output
            self.session_cli('--client', client, 'report-item', target['digest'], str(target['index']),
                             target['boot'], check=False)
            wait_for(lambda: visible('Agent restore details'))
            wait_for(lambda: visible('Retry restore'))
            wait_for(lambda: visible('Back to report'))
            output.clear()
            os.write(master, b't')
            wait_for(lambda: any(agent['name'] == 'builder' and agent['process'] == 'running'
                                for agent in self.cli('list')['agents']), 5)
            wait_for(lambda: visible('not confirmed'))
            # Wait for the complete menu frame before deciding to refresh.
            # A header can arrive before its Open row; refreshing on that
            # partial frame leaves a gap in which the next key hits the shell.
            wait_for(lambda: visible('Back to report'))
            if not visible('Open agent'):
                output.clear()
                os.write(master, b'r')
                wait_for(lambda: visible('Open agent'))
                wait_for(lambda: visible('Back to report'))
            os.write(master, b'o')
            try:
                wait_for(lambda: self.server.text('list-clients', '-F', '#{pane_id}').strip() == pane)
            except AssertionError as error:
                visible('')
                raise AssertionError(output[-3000:].decode(errors='replace')) from error
        finally:
            stop_client(master, child)

    def test_startup_chooses_newer_manual_snapshot_over_old_autosave(self):
        automatic = self.session_cli('save', '--auto')['snapshot']
        self.server.run('new-window', '-d', '-n', 'newer-work', '/bin/sh')
        manual = self.session_cli('save')['snapshot']
        self.assertNotEqual(automatic, manual)
        directory = Path(self.env['HOME']) / '.local/share/masil/sessions'
        # Filenames and per-kind suffixes are not the capture-time ordering.
        (directory / (automatic + '.json')).rename(directory / '20990101-000000-auto.json')
        foreign = json.loads((directory / (manual + '.json')).read_text())
        foreign['source']['server_key'] = '0' * 64
        foreign['created_at_ms'] += 100000
        (directory / '20990102-000000-auto.json').write_text(json.dumps(foreign))
        (directory / '20990103-000000-auto.json').write_text('{invalid')
        self.restart_empty_server()
        restored = self.session_cli('startup')
        self.assertEqual(restored['snapshot'], manual, restored)
        self.assertIn('newer-work', self.server.text('list-windows', '-a', '-F', '#{window_name}'))

    def test_cold_start_never_replays_saved_shell_commands(self):
        name = self.session_cli('save', '--auto')['snapshot']
        path = Path(self.env['HOME']) / '.local/share/masil/sessions' / (name + '.json')
        snapshot = json.loads(path.read_text())
        marker = self.server.path / 'unexpected-command'
        snapshot['sessions'][0]['windows'][0]['panes'][0]['command'] = ['touch', str(marker)]
        path.write_text(json.dumps(snapshot))
        self.restart_empty_server()
        self.server.run('set-option', '-g', '@masil-restore-commands', 'touch')
        self.assertEqual(self.session_cli('startup')['stage'], 'restored')
        self.assertFalse(marker.exists())

    def test_failed_native_reference_is_carried_into_the_next_workspace_snapshot(self):
        saved, slot = self.workspace_slot()
        pane, generation = self.reserve_slot(slot)
        executable = self.fixture / 'codex'
        permissions = executable.stat().st_mode
        try:
            executable.chmod(0o600)
            result = self.session_cli('resume-slot', saved, str(slot['index']), pane, generation, check=False)
            self.assertNotEqual(result.returncode, 0)
            latest = self.session_cli('save', '--auto')['snapshot']
        finally:
            executable.chmod(permissions)
        path = Path(self.env['HOME']) / '.local/share/masil/sessions' / (latest + '.json')
        document = json.loads(path.read_text())
        held = next(p for s in document['sessions'] for w in s['windows'] for p in w['panes']
                    if p['origin'] == pane)['native']
        self.assertEqual(held['session_ref'], 'workspace-native-session')
        self.assertTrue(held['pending'])

    def test_workspace_resume_uses_reserved_pane_and_replays_without_duplication(self):
        saved, slot = self.workspace_slot('PROMPT-MUST-NOT-REPLAY')
        pane, generation = self.reserve_slot(slot)
        before = self.server.text('list-panes', '-a', '-F', '#{pane_id}')
        args = ('resume-slot', saved, str(slot['index']), pane, generation)
        first = self.session_cli(*args)
        self.assertEqual(first['stage'], 'process_started', first)
        self.assertEqual(first['pane_id'], pane)
        self.assertEqual(first['original_arguments_held'], ['PROMPT-MUST-NOT-REPLAY'])
        wait_for(lambda: self.cli('get', 'builder')['process'] == 'running')
        pid = self.server.text('display-message', '-p', '-t', pane, '#{pane_pid}').strip()
        command = subprocess.check_output(['ps', '-p', pid, '-o', 'args='], text=True)
        self.assertNotIn('PROMPT-MUST-NOT-REPLAY', command)
        second = self.session_cli(*args)
        self.assertEqual(second['pane_id'], pane)
        self.assertEqual(second['run'], first['run'])
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id}'), before)

    def test_workspace_resume_reuses_renamed_live_native_conversation(self):
        self.start('builder')
        live = self.report_session('builder', 'workspace-native-session')
        saved = self.session_cli('save', '--auto')['snapshot']
        slot = self.session_cli('slots', saved)['slots'][0]
        self.cli('rename', 'builder', 'renamed')
        pane, generation = self.reserve_slot(slot)
        reservation = self.server.text('display-message', '-p', '-t', pane, '#{pane_pid}:#{masil_pty_generation}')
        result = self.session_cli('resume-slot', saved, str(slot['index']), pane, generation)
        self.assertEqual(result['stage'], 'already_running', result)
        self.assertEqual(result['pane_id'], live['pane_id'])
        self.assertEqual(self.server.text('display-message', '-p', '-t', pane, '#{pane_pid}:#{masil_pty_generation}'), reservation)
        self.assertEqual(self.server.text('display-message', '-p', '-t', pane, '#{masil_pty_generation}').strip(), generation)
        self.assertEqual(len(self.cli('list')['agents']), 1)

    def test_invalid_workspace_placement_does_not_poison_a_retry(self):
        saved, slot = self.workspace_slot()
        pane, generation = self.reserve_slot(slot)
        invalid = self.session_cli('resume-slot', saved, str(slot['index']), pane, 'oops', check=False)
        self.assertNotEqual(invalid.returncode, 0)
        result = self.session_cli('resume-slot', saved, str(slot['index']), pane, generation)
        self.assertEqual(result['stage'], 'process_started', result)

    def test_workspace_storage_lock_defers_pruning_and_resume_admission(self):
        saved, slot = self.workspace_slot()
        pane, generation = self.reserve_slot(slot)
        directory = Path(self.env['HOME']) / '.local/share/masil/sessions'
        source = self.session_cli('policy')['source']['server_key']
        original = directory / (saved + '.json')
        for index in range(23):
            (directory / f'20990101-000000-{index + 2}-auto.json').write_text(original.read_text())
        fd = os.open(directory / f'.workspace-storage-{source}.lock', os.O_CREAT | os.O_WRONLY, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX)
            before = set(directory.glob('*.json'))
            self.session_cli('save', '--auto')
            self.assertTrue(before <= set(directory.glob('*.json')))
            busy = self.session_cli('resume-slot', saved, str(slot['index']), pane, generation, check=False)
            self.assertNotEqual(busy.returncode, 0)
            self.assertIn('storage is busy', busy.stderr)
        finally:
            os.close(fd)
        resumed = self.session_cli('resume-slot', saved, str(slot['index']), pane, generation)
        self.assertEqual(resumed['stage'], 'process_started', resumed)

    def test_workspace_resume_refuses_changed_target_and_disabled_policy(self):
        saved, slot = self.workspace_slot()
        pane, generation = self.reserve_slot(slot)
        self.server.run('respawn-pane', '-t', pane, '/bin/sh')
        before = self.server.text('list-panes', '-a', '-F', '#{pane_id} #{pane_pid} #{masil_pty_generation}')
        args = ('resume-slot', saved, str(slot['index']), pane, generation)
        failed = self.session_cli(*args, check=False)
        if failed.returncode == 0:
            self.assertNotEqual(json.loads(failed.stdout)['stage'], 'process_started')
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id} #{pane_pid} #{masil_pty_generation}'), before)
        self.server.run('set-option', '-g', '@masil-session-restore', 'layout')
        disabled = self.session_cli(*args, check=False)
        self.assertNotEqual(disabled.returncode, 0)
        self.assertIn('disabled by the workspace policy', disabled.stderr)

    def test_workspace_failed_resume_survives_autosave_retention_and_restart(self):
        saved, slot = self.workspace_slot()
        pane, generation = self.reserve_slot(slot)
        executable = self.fixture / 'codex'
        permissions = executable.stat().st_mode
        try:
            executable.chmod(0o600)
            failed = self.session_cli('resume-slot', saved, str(slot['index']), pane, generation, check=False)
            self.assertNotEqual(failed.returncode, 0)
        finally:
            executable.chmod(permissions)
        directory = Path(self.env['HOME']) / '.local/share/masil/sessions'
        original = directory / (saved + '.json')
        document = original.read_text()
        for index in range(23):
            (directory / f'20990101-000000-{index + 2}-auto.json').write_text(document)
        self.session_cli('save', '--auto')
        self.assertTrue(original.is_file(), 'incomplete recovery snapshot was pruned')
        self.server.run('kill-server')
        self.server.run('new-session', '-d', '-s', 'main', '/bin/sh')
        pane, generation = self.reserve_slot(slot)
        resumed = self.session_cli('resume-slot', saved, str(slot['index']), pane, generation)
        self.assertEqual(resumed['stage'], 'process_started', resumed)
        self.assertEqual(resumed['pane_id'], pane)

    def cli_on(self, server, *args, check=True):
        result = subprocess.run(
            [str(AGENT), 'agent', '--socket', str(server.socket), *args],
            env=self.env, text=True, capture_output=True, timeout=10,
        )
        if check:
            self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
            self.assertEqual(result.stderr, '')
            return json.loads(result.stdout)
        return result

    @staticmethod
    def receipt(snapshot):
        return snapshot.with_name(f'.{snapshot.name}.restore.json')

    def test_snapshot_is_private_versioned_and_preserves_native_references(self):
        self.start('builder', '--', '--literal', 'arg with spaces')
        observed = self.report_session('builder', 'native-session-1')
        snapshot = self.snapshot()
        result = self.cli('save', str(snapshot))
        self.assertEqual(result['stage'], 'snapshot_saved')
        self.assertEqual(stat.S_IMODE(snapshot.stat().st_mode), 0o600)

        document = json.loads(snapshot.read_text())
        self.assertEqual(document['version'], 1)
        self.assertEqual(len(document['agents']), 1)
        entry = document['agents'][0]
        self.assertEqual(entry['native_session_ref'], 'native-session-1')
        self.assertEqual(entry['original_args'], ['--literal', 'arg with spaces'])
        self.assertEqual(entry['native'], {
            'core_boot_id': observed['boot'],
            'pty_generation': observed['generation'],
            'pane_id': observed['pane_id'],
            'run': observed['run'],
        })
        serialized = snapshot.read_text()
        self.assertNotIn('STATE:idle', serialized)
        self.assertNotIn('evidence', serialized)
        self.assertNotIn('MASIL_AGENT_', serialized)

        invalid = self.snapshot('invalid.json')
        document['version'] = 99
        invalid.write_text(json.dumps(document))
        invalid.chmod(0o600)
        rejected = self.cli('restore', str(invalid), check=False)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn('unsupported agent snapshot version', rejected.stderr)

        victim = self.snapshot('victim')
        victim.write_text('do not replace')
        victim.chmod(0o600)
        link = self.snapshot('link.json')
        link.symlink_to(victim)
        rejected = self.cli('save', str(link), check=False)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertEqual(victim.read_text(), 'do not replace')

    def test_restore_and_repeat_do_not_duplicate_an_agent(self):
        self.start('builder')
        self.report_session('builder', 'native-session-2')
        snapshot = self.snapshot()
        self.cli('save', str(snapshot))
        live_panes = self.server.text('list-panes', '-a', '-F', '#{pane_id}')
        live = self.cli('restore', str(snapshot))
        self.assertEqual(live['entries'][0]['stage'], 'already_running')
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id}'), live_panes)
        self.close_and_wait('builder')
        before = self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines()

        first = self.cli('restore', str(snapshot))
        self.assertEqual(first['stage'], 'restore_finished')
        self.assertTrue(first['all_started'])
        self.assertFalse(first['partial'])
        self.assertEqual(first['entries'][0]['stage'], 'process_started')
        self.assertFalse(first['entries'][0]['native_session_verified'])
        # Up, but no hook ever reported a session: the resume cannot be shown.
        self.assertEqual((first['entries'][0]['readiness'], first['entries'][0]['readiness_reason']),
                         ('readiness_unconfirmed', 'no_session_report'))
        after_first = self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines()
        self.assertEqual(len(after_first), len(before) + 1)

        second = self.cli('restore', str(snapshot))
        self.assertEqual(second['entries'][0]['stage'], 'already_restored')
        self.assertEqual(
            self.server.text('list-panes', '-a', '-F', '#{pane_id}').splitlines(),
            after_first,
        )

    def test_workspace_snapshot_keeps_structured_native_resume_identity(self):
        self.start('builder', '--', '--literal', 'arg with spaces')
        observed = self.report_session('builder', 'workspace-native-session')
        result = subprocess.run(
            [str(AGENT), 'session', '--socket', str(self.server.socket), 'save', '--auto'],
            env=self.env, text=True, capture_output=True, timeout=15,
        )
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        name = json.loads(result.stdout)['snapshot']
        path = Path(self.env['HOME']) / '.local/share/masil/sessions' / (name + '.json')
        saved = json.loads(path.read_text())
        pane = next(p for s in saved['sessions'] for w in s['windows'] for p in w['panes']
                    if p['origin'] == observed['pane_id'])
        self.assertEqual(pane['native'], {
            'name': 'builder', 'provider': 'codex',
            'session_ref': 'workspace-native-session',
            'original_args': ['--literal', 'arg with spaces'],
            'boot': observed['boot'], 'generation': observed['generation'],
            'run': observed['run'],
        })
        self.assertEqual(pane['resume'][-1], 'workspace-native-session')
        self.assertNotIn('--literal', pane['resume'])
        self.assertIsNone(pane['command'])
        self.assertNotIn('environment', pane['native'])

    def test_partial_failure_retries_only_the_proven_unlaunched_entry(self):
        missing = self.server.path / 'disappearing-cwd'
        missing.mkdir()
        self.start('good')
        bad = self.cli('start', 'bad', 'codex', '--cwd', str(missing))
        wait_for(lambda: self.cli('get', 'bad')['process'] == 'running', 4)
        self.report_session('good', 'native-session-good')
        self.report_session('bad', 'native-session-bad')
        snapshot = self.snapshot()
        self.cli('save', str(snapshot))
        self.close_and_wait('good')
        self.close_and_wait('bad')
        missing.rmdir()

        first = self.cli('restore', str(snapshot))
        self.assertFalse(first['all_started'])
        self.assertTrue(first['partial'])
        self.assertEqual(first['counts']['failed_not_started'], 1)
        self.assertEqual(first['counts']['launched'], 1)
        stages = {entry['name']: entry['stage'] for entry in first['entries']}
        self.assertEqual(stages, {'good': 'process_started', 'bad': 'failed_not_started'})
        # Only what may have started is claimed for other servers.
        claims = json.loads(snapshot.with_name(f'.{snapshot.name}.restore-claims.json').read_text())
        names = [json.loads(snapshot.read_text())['agents'][int(index)]['name'] for index in claims['claims']]
        self.assertEqual(names, ['good'])
        self.assertEqual(len([agent for agent in self.cli('list')['agents']
                              if agent['name'] in ('good', 'bad')]), 1)

        missing.mkdir()
        second = self.cli('restore', str(snapshot))
        stages = {entry['name']: entry['stage'] for entry in second['entries']}
        self.assertEqual(stages, {'good': 'already_restored', 'bad': 'process_started'})
        self.assertEqual(len([agent for agent in self.cli('list')['agents']
                              if agent['name'] in ('good', 'bad')]), 2)
        self.assertEqual(bad['provider'], 'codex')

    def test_unresolved_pending_is_reported_without_resubmission(self):
        self.start('builder')
        self.report_session('builder', 'native-session-pending')
        snapshot = self.snapshot()
        saved = self.cli('save', str(snapshot))
        self.close_and_wait('builder')
        receipt = self.receipt(snapshot)
        receipt.write_text(json.dumps({
            'version': 1,
            'snapshot_id': saved['snapshot_id'],
            'entries': [{
                'index': 0,
                'state': 'pending',
                'pane_id': None,
                'run': None,
                'error': None,
            }],
        }))
        receipt.chmod(0o600)
        before = self.server.text('list-panes', '-a', '-F', '#{pane_id}')

        result = self.cli('restore', str(snapshot))
        self.assertEqual(result['counts']['unknown'], 1)
        self.assertTrue(result['partial'])
        self.assertEqual(result['entries'][0]['stage'], 'unknown')
        self.assertFalse(result['entries'][0]['can_retry'])
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id}'), before)
        # Once a person has looked, --again starts it.
        again = self.cli('restore', str(snapshot), '--again', '--wait', '0')
        self.assertEqual((again['entries'][0]['stage'], again['entries'][0]['readiness']),
                         ('process_started', 'not_checked'))

    def test_fresh_start_requires_explicit_permission(self):
        self.start('builder')
        snapshot = self.snapshot()
        self.cli('save', str(snapshot))
        self.close_and_wait('builder')

        denied = self.cli('restore', str(snapshot))
        self.assertEqual(denied['entries'][0]['stage'], 'fresh_start_not_allowed')
        self.assertEqual(self.cli('list')['agents'], [])

        allowed = self.cli('restore', str(snapshot), '--allow-fresh')
        self.assertEqual(allowed['entries'][0]['stage'], 'process_started')
        self.assertIsNone(allowed['entries'][0]['native_session_requested'])

    def test_parallel_restore_lock_fails_without_launching(self):
        self.start('builder')
        self.report_session('builder', 'native-session-lock')
        snapshot = self.snapshot()
        self.cli('save', str(snapshot))
        self.close_and_wait('builder')
        lock_path = self.server.socket.parent / f'.{self.server.socket.name}.restore.lock'
        lock = open(lock_path, 'a+')
        self.addCleanup(lock.close)
        os.chmod(lock_path, 0o600)
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)

        rejected = self.cli('restore', str(snapshot), check=False)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn('another restore operation is in progress', rejected.stderr)
        self.assertEqual(self.cli('list')['agents'], [])

    def test_snapshot_lock_excludes_save_and_restore_across_servers(self):
        self.start('builder')
        self.report_session('builder', 'native-session-shared-lock')
        snapshot = self.snapshot()
        self.cli('save', str(snapshot))
        snapshot_before = snapshot.read_bytes()
        self.close_and_wait('builder')

        second = Server(MASIL)
        second.__enter__()
        self.addCleanup(second.__exit__)
        alias_directory = self.server.path / 'alias'
        alias_directory.mkdir(mode=0o700)
        alias = alias_directory / '..' / snapshot.name

        lock_path = snapshot.with_name(f'.{snapshot.name}.snapshot.lock')
        lock = open(lock_path, 'a+')
        self.addCleanup(lock.close)
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        for server, path in ((self.server, snapshot), (second, alias)):
            rejected = self.cli_on(server, 'restore', str(path), check=False)
            self.assertNotEqual(rejected.returncode, 0)
            self.assertIn('another snapshot operation is in progress', rejected.stderr)
        rejected = self.cli('save', str(snapshot), check=False)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn('another snapshot operation is in progress', rejected.stderr)
        self.assertEqual(snapshot.read_bytes(), snapshot_before)
        self.assertFalse(self.receipt(snapshot).exists())
        self.assertEqual(self.cli_on(second, 'list')['agents'], [])

        fcntl.flock(lock, fcntl.LOCK_UN)
        first = self.cli('restore', str(snapshot))
        self.assertEqual(first['entries'][0]['stage'], 'process_started')
        repeated = self.cli_on(second, 'restore', str(alias))
        self.assertEqual(repeated['entries'][0]['stage'], 'already_restored')
        self.assertEqual(repeated['entries'][0]['restored_by'], str(self.server.socket.resolve()))
        self.assertEqual(self.cli_on(second, 'list')['agents'], [])

    def test_a_resume_reported_in_time_is_ready(self):
        self.start('builder')
        self.report_session('builder', 'native-session-ready')
        snapshot = self.snapshot()
        self.cli('save', str(snapshot))
        self.close_and_wait('builder')
        child = subprocess.Popen([str(AGENT), 'agent', '--socket', str(self.server.socket), 'restore',
                                  str(snapshot), '--wait', '20'],
                                 env=self.env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.addCleanup(lambda: child.poll() is None and child.kill())
        wait_for(lambda: any(agent['name'] == 'builder' and agent['state'] == 'idle'
                             for agent in self.cli('list')['agents']), 6)
        # The provider says which session it opened: the requested one.
        self.report_session('builder', 'native-session-ready')
        out, err = child.communicate(timeout=25)
        self.assertEqual(child.returncode, 0, err)
        result = json.loads(out)
        self.assertEqual(result['entries'][0]['readiness'], 'ready')
        self.assertEqual(result['counts']['ready'], 1)
        self.assertEqual(self.cli('get', 'builder')['binding']['resume'], 'verified')

    def test_after_a_server_restart_a_restored_agent_is_started_again(self):
        self.start('builder')
        self.report_session('builder', 'native-session-boot')
        snapshot = self.snapshot()
        self.cli('save', str(snapshot))
        self.close_and_wait('builder')
        first = self.cli('restore', str(snapshot), '--wait', '0')
        self.assertEqual(first['entries'][0]['stage'], 'process_started')
        self.assertEqual(self.cli('restore', str(snapshot), '--wait', '0')['entries'][0]['stage'],
                         'already_restored')
        # The same socket and store, a new server: that run is gone.
        self.server.run('kill-server')
        wait_for(lambda: self.server.run('list-sessions', check=False).returncode != 0, 10)
        self.server.run('new-session', '-d', '-s', 'main', '-x', '120', '-y', '40', '/bin/sh')
        again = self.cli('restore', str(snapshot), '--wait', '0')
        self.assertEqual(again['entries'][0]['stage'], 'process_started')
        self.assertNotEqual(again['entries'][0]['run'], first['entries'][0]['run'])

    def test_an_interrupted_restore_asks_its_key_instead_of_starting_again(self):
        import sqlite3
        self.start('builder')
        self.report_session('builder', 'native-session-cut')
        snapshot = self.snapshot()
        self.cli('save', str(snapshot))
        self.close_and_wait('builder')
        first = self.cli('restore', str(snapshot), '--wait', '0')
        self.assertEqual(first['entries'][0]['stage'], 'process_started')
        panes = self.server.text('list-panes', '-a', '-F', '#{pane_id}')
        # As if the restore had stopped between the launch and its record.
        stores = list((self.server.path / '.local/state/masil/operations').glob('*.sqlite3'))
        with sqlite3.connect(stores[0]) as database:
            database.execute("UPDATE restore_targets SET stage = 'pending', pane_id = NULL, run = NULL")
        again = self.cli('restore', str(snapshot), '--wait', '0')
        self.assertEqual(again['entries'][0]['stage'], 'process_started')
        self.assertEqual(again['entries'][0]['run'], first['entries'][0]['run'])
        self.assertEqual(self.server.text('list-panes', '-a', '-F', '#{pane_id}'), panes)
        self.assertEqual(self.cli('restore', str(snapshot))['entries'][0]['stage'], 'already_restored')


if __name__ == '__main__':
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(ManagedRestore)
    result = unittest.TextTestRunner(verbosity=2).run(suite)
    raise SystemExit(not result.wasSuccessful())
