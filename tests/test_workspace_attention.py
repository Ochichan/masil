#!/usr/bin/env python3
"""Public real-PTY coverage for the managed desk's attention navigator."""

import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import time
import unittest

from test_compatibility import MASIL, ROOT, Server, wait_for
from test_workspace_startup import start_client, stop_client


AGENT = Path(os.environ.get("MASIL_AGENT", ROOT / "bin/masil-agent"))
MANIFEST = '''id = "kimi"
version = "1.0.0"
min_engine_version = 4
interrupt_keys = ["Escape"]
[[rules]]
id = "synthetic_blocker"
state = "blocked"
priority = 100
region = "whole_recent"
visible_blocker = true
contains = ["STATE:blocked"]
[[rules]]
id = "synthetic_work"
state = "working"
interruptible = true
priority = 90
region = "whole_recent"
contains = ["STATE:working"]
[[rules]]
id = "synthetic_idle"
state = "idle"
priority = 80
region = "whole_recent"
visible_idle = true
contains = ["STATE:idle"]
'''


class WorkspaceAttention(unittest.TestCase):
    def setUp(self):
        self.server = Server(MASIL)
        self.clients = []

        provider_dir = self.server.path / "provider-bin"
        provider_dir.mkdir()
        subprocess.run(
            [
                "cc",
                "-Wall",
                "-Wextra",
                "-Werror",
                str(ROOT / "tests/faults/agent.c"),
                "-o",
                str(provider_dir / "kimi"),
            ],
            check=True,
            capture_output=True,
        )
        self.server.env["PATH"] = f"{provider_dir}:/usr/bin:/bin"
        self.server.env["XDG_CONFIG_HOME"] = str(self.server.path / "config")
        detection = self.server.path / "config/masil/agent-detection"
        detection.mkdir(parents=True)
        (detection / "kimi.toml").write_text(MANIFEST, encoding="utf-8")

        self.server.__enter__()
        self.addCleanup(self.server.__exit__)
        self.addCleanup(self._stop_clients)
        self._cli("inbox", "enable")
        self.receipts = {
            name: self._start(name) for name in ("alpha", "beta")
        }
        for name, receipt in self.receipts.items():
            self._hook(
                receipt,
                {
                    "hook_event_name": "SessionStart",
                    "session_id": f"{name}-session",
                },
                1,
            )
        self.identities = {
            name: self._cli("get", name) for name in self.receipts
        }

    def _stop_clients(self):
        while self.clients:
            stop_client(*self.clients.pop())

    def _cli(self, *args, timeout=15):
        result = subprocess.run(
            [str(AGENT), "agent", "--socket", str(self.server.socket), *args],
            env=self.server.env,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")
        return json.loads(result.stdout)

    def _start(self, name):
        receipt = self._cli(
            "start", name, "kimi", "--cwd", str(self.server.path), timeout=20
        )
        wait_for(lambda: self._cli("get", name)["process"] == "running", 8)
        return receipt

    def _hook(self, receipt, payload, sequence):
        """Run a real integration hook as a child of its fixture provider."""
        request = Path(tempfile.mkdtemp(prefix="hook-", dir=self.server.path))
        args = [
            str(AGENT),
            "agent",
            "--socket",
            str(self.server.socket),
            "integration",
            "hook",
            "kimi",
        ]
        (request / "args").write_bytes(
            b"".join(argument.encode() + b"\0" for argument in args)
        )
        (request / "env").write_bytes(
            f"MASIL_AGENT_SEQUENCE={sequence}\0".encode()
        )
        (request / "stdin").write_text(json.dumps(payload), encoding="utf-8")
        pane = receipt["pane_id"]
        self.server.run("send-keys", "-t", pane, "-l", f"hook {request}")
        self.server.run("send-keys", "-t", pane, "Enter")
        wait_for(lambda: (request / "done").exists(), 10)
        status = int((request / "status").read_text(encoding="utf-8"))
        stdout = (request / "out").read_text(encoding="utf-8")
        stderr = (request / "err").read_text(encoding="utf-8")
        self.assertEqual(status, 0, stdout + stderr)
        self.assertEqual(stderr, "")
        return json.loads(stdout) if stdout else None

    def _attention(self, *args):
        return self._cli("inbox", "attention", "--limit", "100", *args)

    def _all_event(self, native_ref):
        events = self._cli("inbox", "--all", "--limit", "1000")["events"]
        return next(
            (event for event in events if event["native_ref"] == native_ref),
            None,
        )

    def _attention_snapshot(self):
        page = self._attention()
        events = list(page["events"])
        while page["has_after"]:
            self.assertTrue(events)
            page = self._attention(
                "--after",
                str(events[-1]["seq"]),
                "--ceiling",
                str(page["ceiling"]),
                "--instance",
                str(page["instance"]),
            )
            events.extend(page["events"])
        return page["total"], events

    def _store_path(self):
        key = hashlib.sha256(
            os.fsencode(self.server.socket.resolve())
        ).hexdigest()[:32]
        return (
            self.server.path
            / ".local/state/masil/operations"
            / f"{key}.sqlite3"
        )

    def _inject_closed_operation_incident(self, name):
        """Insert one private-store fixture that run cleanup does not settle.

        Production creates the same shape for an unknown durable operation.
        This direct insertion is deliberately limited to the disposable test
        server so a closed-pane preflight cannot race the background observer.
        """
        identity = self.identities[name]
        source_ref = f"fixture:closed:{identity['run']}"
        observed_ms = time.time_ns() // 1_000_000
        with sqlite3.connect(self._store_path()) as database:
            database.execute("BEGIN IMMEDIATE")
            sequence = database.execute(
                "SELECT value + 1 FROM meta WHERE name = 'store_seq'"
            ).fetchone()[0]
            database.execute(
                "UPDATE meta SET value=? WHERE name='store_seq'", (sequence,)
            )
            database.execute(
                """INSERT INTO inbox_events
                   (store_seq, source, source_ref, provider, pane, run,
                    revision, kind, native_ref, summary, observed_ms)
                   VALUES (?, 'operation', ?, 'kimi', ?, ?, NULL,
                           'operation_unknown', ?, ?, ?)""",
                (
                    sequence,
                    source_ref,
                    identity["pane_id"],
                    identity["run"],
                    source_ref,
                    json.dumps({"action": "closed fixture"}),
                    observed_ms,
                ),
            )
        return sequence

    def _resolve_private_incident(self, native_ref):
        """Remove earlier fixture setup from attention before a stale case."""
        with sqlite3.connect(self._store_path()) as database:
            changed = database.execute(
                """UPDATE inbox_events
                   SET resolved_ms=?, resolution='fixture_cleanup'
                   WHERE native_ref=? AND resolved_ms IS NULL""",
                (time.time_ns() // 1_000_000, native_ref),
            ).rowcount
        self.assertEqual(changed, 1)

    @staticmethod
    def _event_with_tool(events, tool):
        return next(
            event
            for event in events
            if (event.get("summary") or {}).get("tool") == tool
        )

    def _start_client(self):
        self.server.env["MASIL_CLIENT_KEY"] = "workspace-attention-public"
        before = set(
            self.server.text("list-clients", "-F", "#{client_name}").splitlines()
        )
        pair = start_client(self.server, "attach-session", "-t", "main")
        os.set_blocking(pair[0], False)
        self.clients.append(pair)
        wait_for(
            lambda: len(
                set(
                    self.server.text(
                        "list-clients", "-F", "#{client_name}"
                    ).splitlines()
                )
                - before
            )
            == 1,
            5,
        )
        return next(
            iter(
                set(
                    self.server.text(
                        "list-clients", "-F", "#{client_name}"
                    ).splitlines()
                )
                - before
            )
        )

    def _drain_clients(self):
        for master, _ in self.clients:
            try:
                while os.read(master, 65536):
                    pass
            except BlockingIOError:
                pass

    def _screen(self, pane):
        self._drain_clients()
        return self.server.text("capture-pane", "-p", "-t", pane)

    def _desk(self, client):
        pane = self.server.text(
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            "main",
            "-n",
            "attention",
            str(AGENT),
            "agent",
            "--socket",
            str(self.server.socket),
            "--client",
            client,
            "ui",
            "--lang",
            "en",
        ).strip()
        wait_for(lambda: "Agent management" in self._screen(pane), 12)
        wait_for(lambda: "Inbox 106" in self._screen(pane), 12)
        return pane

    def _send(self, pane, key):
        self.server.run("send-keys", "-t", pane, key)

    def _literal(self, pane, text):
        self.server.run("send-keys", "-t", pane, "-l", text)

    def _open_attention(self, pane):
        self._literal(pane, ":")
        wait_for(lambda: "Command palette" in self._screen(pane), 5)
        self._literal(pane, "Needs attention")
        wait_for(lambda: self._screen(pane).count("Needs attention") >= 2, 5)
        self._send(pane, "Enter")
        wait_for(lambda: "Needs attention 100/106" in self._screen(pane), 8)

    def _focused_pane(self, client):
        return self.server.text(
            "display-message", "-p", "-c", client, "#{pane_id}"
        ).strip()

    def _focus_with_key(self, desk, client, key, pane):
        self._send(desk, key)
        wait_for(lambda: self._focused_pane(client) == pane, 8)
        wait_for(
            lambda: f"Selected attention pane {pane}" in self._screen(desk)
            and "loading" not in self._screen(desk),
            8,
        )

    def test_attention_palette_navigation_paging_and_exact_preflight(self):
        beta_tool = "BetaTool"
        self._hook(
            self.receipts["beta"],
            {
                "hook_event_name": "PermissionRequest",
                "session_id": "beta-session",
                "toolCallId": "beta-request",
                "tool_name": beta_tool,
            },
            2,
        )
        for index in range(105):
            self._hook(
                self.receipts["alpha"],
                {
                    "hook_event_name": "PermissionRequest",
                    "session_id": "alpha-session",
                    "toolCallId": f"alpha-{index:03}",
                    "tool_name": f"AlphaTool-{index:03}",
                },
                index + 2,
            )

        total, events = self._attention_snapshot()
        self.assertEqual((total, len(events)), (106, 106))
        self.assertEqual(
            (events[0]["pane"], events[-1]["pane"]),
            (self.receipts["beta"]["pane_id"], self.receipts["alpha"]["pane_id"]),
        )

        client = self._start_client()
        desk = self._desk(client)
        self._open_attention(desk)

        # Reading a provider request acknowledges only the inbox row. It
        # remains in the attention predicate until the provider resolves it.
        self._send(desk, "Home")
        wait_for(
            lambda: any(
                "›" in line and beta_tool in line
                for line in self._screen(desk).splitlines()
            ),
            8,
        )
        self._send(desk, "a")
        wait_for(lambda: "Marked the event read" in self._screen(desk), 8)
        wait_for(
            lambda: self._event_with_tool(
                self._attention_snapshot()[1], beta_tool
            )["read"],
            8,
        )
        total, events = self._attention_snapshot()
        self.assertEqual(total, 106)
        self.assertIsNone(self._event_with_tool(events, beta_tool)["resolution"])
        wait_for(lambda: "Needs attention 100/106" in self._screen(desk), 8)

        self._send(desk, "]")
        wait_for(lambda: "Needs attention 6/106" in self._screen(desk), 8)
        self._send(desk, "[")
        wait_for(lambda: "Needs attention 100/106" in self._screen(desk), 8)

        alpha_pane = self.receipts["alpha"]["pane_id"]
        beta_pane = self.receipts["beta"]["pane_id"]
        alpha_screen = self.server.text("capture-pane", "-p", "-t", alpha_pane)
        self.assertNotIn("INPUTS:", alpha_screen)

        # Starting without a cursor selects the oldest target; subsequent
        # steps move forward, backward, and wrap at the beginning.
        self._focus_with_key(desk, client, "u", beta_pane)
        self._focus_with_key(desk, client, "u", alpha_pane)
        self._focus_with_key(desk, client, "U", beta_pane)
        self._focus_with_key(desk, client, "U", alpha_pane)

        total, events = self._attention_snapshot()
        self.assertEqual(total, 106)
        self.assertFalse(
            self._event_with_tool(events, "AlphaTool-000")["read"],
            "attention navigation must not acknowledge an incident",
        )
        self.assertNotIn(
            "INPUTS:",
            self.server.text("capture-pane", "-p", "-t", alpha_pane),
            "attention navigation must not send provider input",
        )

        # A provider result, unlike an inbox read, removes the exact request.
        result = self._hook(
            self.receipts["alpha"],
            {
                "hook_event_name": "PermissionResult",
                "session_id": "alpha-session",
                "toolCallId": "alpha-000",
                "decision": "allow",
            },
            107,
        )
        self.assertEqual(
            (
                result["stage"],
                result["event"],
                result["state"],
                result["state_applied"],
            ),
            ("native_callback_recorded", "PermissionResult", "working", True),
        )
        wait_for(
            lambda: self._all_event("alpha-000")["resolution"] == "decided",
            8,
        )
        _, events = self._attention_snapshot()
        self.assertFalse(
            any(
                (event.get("summary") or {}).get("tool") == "AlphaTool-000"
                for event in events
            )
        )

        # The cursor is at the newest alpha event. Remove the earlier beta
        # setup row explicitly, then add an operation incident that remains
        # attention after its pane is gone. Exact identity preflight must skip
        # that deterministic stale target and wrap to current alpha.
        self.assertIsNotNone(self._event_with_tool(events, beta_tool))
        self.server.run("kill-pane", "-t", beta_pane)
        self._resolve_private_incident("beta-request")
        self.assertNotIn(
            beta_tool,
            {
                (event.get("summary") or {}).get("tool")
                for event in self._attention_snapshot()[1]
            },
        )
        stale_sequence = self._inject_closed_operation_incident("beta")
        wait_for(
            lambda: stale_sequence
            in {event["seq"] for event in self._attention_snapshot()[1]},
            8,
        )
        self._send(desk, "u")
        wait_for(lambda: self._focused_pane(client) == alpha_pane, 8)
        wait_for(
            lambda: "skipped 1 unavailable incident" in self._screen(desk),
            8,
        )
        self.assertNotIn(
            "INPUTS:",
            self.server.text("capture-pane", "-p", "-t", alpha_pane),
            "stale-target traversal must not send provider input",
        )

        self._send(desk, "q")
        wait_for(
            lambda: desk
            not in self.server.text(
                "list-panes", "-a", "-F", "#{pane_id}"
            ).splitlines(),
            5,
        )


if __name__ == "__main__":
    unittest.main(verbosity=2)
