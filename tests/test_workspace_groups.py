#!/usr/bin/env python3
"""Public native workspace-group behavior through a real managed desk PTY."""

import contextlib
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import unittest

from test_compatibility import MASIL, ROOT, Server, wait_for
from test_workspace_startup import start_client, stop_client


AGENT = Path(os.environ.get("MASIL_AGENT", ROOT / "bin/masil-agent"))


class WorkspaceGroups(unittest.TestCase):
    def setUp(self):
        self.server = Server(MASIL)
        self.clients = []

        provider_dir = self.server.path / "provider-bin"
        provider_dir.mkdir()
        subprocess.run(
            ["cc", "-Wall", "-Wextra", "-Werror",
             str(ROOT / "tests/faults/agent.c"), "-o", str(provider_dir / "codex")],
            check=True, capture_output=True,
        )
        self.server.env["PATH"] = f"{provider_dir}:/usr/bin:/bin"
        self.server.env["XDG_CONFIG_HOME"] = str(self.server.path / "config")
        self.server.__enter__()
        self.addCleanup(self.server.__exit__)
        self.addCleanup(self._stop_clients)

        self.repo = self.server.path / "private-repo"
        self._git("init", "-q", "-b", "main", str(self.repo), cwd=self.server.path)
        self._git("-c", "user.name=Workspace Groups",
                  "-c", "user.email=groups@example.invalid",
                  "commit", "-q", "--allow-empty", "-m", "initial")
        made = self._worktree(
            "create", str(self.repo), "feature/groups", "--name", "feature-groups"
        )["result"]
        self.worktree = Path(made["path"])
        self.worktree_name = made["name"]

        self._cli("start", "builder", "codex", "--cwd", str(self.worktree), timeout=20)
        wait_for(lambda: self._cli("get", "builder")["process"] == "running", 8)

    def _stop_clients(self):
        while self.clients:
            stop_client(*self.clients.pop())

    def _git(self, *args, cwd=None):
        return subprocess.run(
            ["git", *args], cwd=cwd or self.repo, env=self.server.env,
            check=True, capture_output=True, text=True, timeout=15,
        ).stdout

    def _cli(self, *args, timeout=15):
        result = subprocess.run(
            [str(AGENT), "agent", "--socket", str(self.server.socket), *args],
            env=self.server.env, capture_output=True, text=True, timeout=timeout,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")
        return json.loads(result.stdout)

    def _worktree(self, *args):
        result = subprocess.run(
            [str(AGENT), "worktree", *args], env=self.server.env,
            capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")
        return json.loads(result.stdout)

    def _client_rows(self):
        rows = {}
        for line in self.server.text(
            "list-clients", "-F", "#{client_name}\t#{masil_client_profile}"
        ).splitlines():
            name, _, profile = line.partition("\t")
            rows[name] = profile
        return rows

    def _start_profile_client(self, key):
        before = set(self._client_rows())
        self.server.env["MASIL_CLIENT_KEY"] = key
        pair = start_client(self.server, "attach-session", "-t", "main")
        os.set_blocking(pair[0], False)
        self.clients.append(pair)
        wait_for(lambda: len(set(self._client_rows()) - before) == 1, 5)
        client = next(iter(set(self._client_rows()) - before))
        wait_for(lambda: bool(self._client_rows().get(client)), 5)
        profile = self._client_rows()[client]
        self.assertRegex(profile, r"^[0-9a-f]{16,128}$")
        return client, profile

    def _drain_clients(self):
        for master, _ in self.clients:
            try:
                while os.read(master, 65536):
                    pass
            except BlockingIOError:
                pass

    def _desk(self, client, name, expect_agent=True):
        pane = self.server.text(
            "new-window", "-d", "-P", "-F", "#{pane_id}", "-t", "main", "-n", name,
            str(AGENT), "agent", "--socket", str(self.server.socket),
            "--client", client, "ui", "--lang", "en",
        ).strip()
        wait_for(lambda: "Agent management" in self._screen(pane), 12)
        if expect_agent:
            wait_for(lambda: "builder" in self._screen(pane), 12)
        return pane

    def _screen(self, pane):
        self._drain_clients()
        return self.server.text("capture-pane", "-p", "-t", pane)

    def _send(self, pane, key):
        self.server.run("send-keys", "-t", pane, key)

    def _literal(self, pane, text):
        self.server.run("send-keys", "-t", pane, "-l", text)

    def _palette(self, pane, query, activate=True):
        self._literal(pane, ":")
        wait_for(lambda: "Command palette" in self._screen(pane), 5)
        self._literal(pane, query)
        wait_for(lambda: query in self._screen(pane), 5)
        if activate:
            self._send(pane, "Enter")
        return self._screen(pane)

    def _close_desk(self, pane):
        self._send(pane, "q")
        wait_for(
            lambda: pane not in self.server.text("list-panes", "-a", "-F", "#{pane_id}").splitlines(),
            5,
        )

    def _workspace_state(self, profile):
        store_key = hashlib.sha256(os.fsencode(self.server.socket.resolve())).hexdigest()[:32]
        store = (self.server.path / ".local/state/masil/operations"
                 / f"{store_key}.sqlite3")
        if not store.exists():
            return None
        try:
            with contextlib.closing(
                sqlite3.connect(f"file:{store}?mode=ro", uri=True)
            ) as database:
                row = database.execute(
                    "SELECT ui FROM view_preferences WHERE profile=?", (profile,)
                ).fetchone()
        except sqlite3.Error:
            return None
        if not row:
            return None
        return json.loads(row[0]).get("workspace_groups")

    @staticmethod
    def _preference(state, key):
        return next(
            (item for item in state.get("preferences", []) if item["key"] == key), None
        )

    def _membership_snapshot(self):
        fields = ("session_id", "window_id", "window_link_id", "pane_id", "boot", "generation")
        return sorted(
            tuple(row.get(field) for field in fields)
            for row in self._cli("locate", "--limit", "200")["memberships"]
        )

    def _registry_snapshot(self):
        fields = ("id", "name", "path", "repo_root", "branch", "state")
        return sorted(
            tuple(row.get(field) for field in fields)
            for row in self._worktree("list", "--all")["worktrees"]
        )

    def _agent_identity(self):
        agent = self._cli("get", "builder")
        return {key: agent.get(key) for key in
                ("id", "name", "provider", "pane_id", "run", "generation", "cwd")}

    def test_real_group_mode_metadata_and_profile_isolation(self):
        client_a, profile_a = self._start_profile_client("workspace-groups-profile-a")
        pane = self._desk(client_a, "groups-a")
        before = {
            "agent": self._agent_identity(),
            "memberships": self._membership_snapshot(),
            "registry": self._registry_snapshot(),
            "panes": len(self.server.text("list-panes", "-a").splitlines()),
        }
        self.assertEqual(Path(before["agent"]["cwd"]), self.worktree)

        self._palette(pane, "Group by worktree")
        wait_for(lambda: (self._workspace_state(profile_a) or {}).get("mode") == "worktree", 10)
        wait_for(lambda: self.worktree_name in self._screen(pane), 10)

        # Move the active agent to its header, then persist a collapse and
        # expand. The original agent must regain selection after expansion.
        self._send(pane, "Up")
        self._send(pane, "Enter")
        wait_for(
            lambda: any(item.get("collapsed") for item in
                        (self._workspace_state(profile_a) or {}).get("preferences", [])),
            10,
        )
        wait_for(lambda: "builder" not in self._screen(pane), 5)
        collapsed = self._workspace_state(profile_a)
        group_key = next(item["key"] for item in collapsed["preferences"]
                         if item["collapsed"])

        self._send(pane, "Enter")
        wait_for(lambda: (self._workspace_state(profile_a) or {}).get("revision", 0)
                 > collapsed["revision"], 10)
        wait_for(lambda: "builder" in self._screen(pane), 5)
        wait_for(lambda: any("› builder" in line.split("│")[1]
                             for line in self._screen(pane).splitlines() if "│" in line), 5)

        self._send(pane, "Up")
        self._palette(pane, "Pin group")
        wait_for(lambda: group_key in
                 (self._workspace_state(profile_a) or {}).get("pinned", []), 10)
        self._palette(pane, "Rename group")
        wait_for(lambda: "Rename group display" in self._screen(pane), 5)
        self._send(pane, "C-u")
        self._literal(pane, "Pinned Worktree")
        self._send(pane, "Enter")
        wait_for(
            lambda: (self._preference(self._workspace_state(profile_a) or {}, group_key)
                     or {}).get("label") == "Pinned Worktree",
            10,
        )
        wait_for(lambda: "Pinned Worktree" in self._screen(pane), 5)

        after = {
            "agent": self._agent_identity(),
            "memberships": self._membership_snapshot(),
            "registry": self._registry_snapshot(),
            "panes": len(self.server.text("list-panes", "-a").splitlines()),
        }
        self.assertEqual(after, before)

        self.server.run("resize-window", "-t", pane, "-x", "52", "-y", "18")
        wait_for(lambda: "Pinned Worktree" in self._screen(pane), 5)
        self._send(pane, "Enter")
        wait_for(lambda: (self._preference(self._workspace_state(profile_a) or {}, group_key)
                          or {}).get("collapsed") is True, 10)
        self._close_desk(pane)

        client_b, profile_b = self._start_profile_client("workspace-groups-profile-b")
        self.assertNotEqual(profile_b, profile_a)
        pane_b = self._desk(client_b, "groups-b")
        self.assertNotIn("Pinned Worktree", self._screen(pane_b))
        palette = self._palette(pane_b, "Group by project", activate=False)
        self.assertIn("Current", palette)
        self._send(pane_b, "Escape")
        wait_for(lambda: "Command palette" not in self._screen(pane_b), 5)
        self.assertIsNone(self._workspace_state(profile_b))
        self._close_desk(pane_b)

        reopened = self._desk(client_a, "groups-a-reopened", expect_agent=False)
        wait_for(lambda: "Pinned Worktree" in self._screen(reopened), 10)
        persisted = self._workspace_state(profile_a)
        self.assertNotIn("builder", self._screen(reopened))
        self.assertTrue(self._preference(persisted, group_key)["collapsed"])
        self.assertEqual(persisted["mode"], "worktree")
        self.assertIn(group_key, persisted["pinned"])
        self.assertEqual(self._preference(persisted, group_key)["label"], "Pinned Worktree")
        self._close_desk(reopened)


if __name__ == "__main__":
    unittest.main(verbosity=2)
