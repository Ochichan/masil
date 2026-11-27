#!/usr/bin/env python3
"""Public per-terminal desk persistence through real managed-desk PTYs."""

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
PROFILE_ENV = (
    "MASIL_CLIENT_KEY",
    "TERM_SESSION_ID",
    "ITERM_SESSION_ID",
    "WT_SESSION",
    "WEZTERM_PANE",
    "KITTY_WINDOW_ID",
)
DENSITY_AUTO = "Density: Auto"
DENSITY_DENSE = "Density: Dense"
DENSITY_COMFORTABLE = "Density: Comfortable"


class WorkspaceViews(unittest.TestCase):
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
                str(provider_dir / "codex"),
            ],
            check=True,
            capture_output=True,
        )
        self.server.env["PATH"] = f"{provider_dir}:/usr/bin:/bin"
        self.server.env["XDG_CONFIG_HOME"] = str(self.server.path / "config")
        detection = self.server.path / "config/masil/agent-detection"
        detection.mkdir(parents=True)
        (detection / "codex.toml").write_text('''id = "codex"
version = "1.0.0"
min_engine_version = 4
interrupt_keys = ["Escape"]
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
''')
        self.server.__enter__()
        self.addCleanup(self.server.__exit__)
        self.addCleanup(self._stop_clients)

        self._cli("start", "alpha", "codex", "--cwd", str(self.server.path), timeout=20)
        self._cli("start", "beta", "codex", "--cwd", str(self.server.path), timeout=20)
        for name in ("alpha", "beta"):
            wait_for(lambda name=name: self._cli("get", name)["process"] == "running", 8)
            self._cli("send-keys", name, "working", "Enter")
            wait_for(lambda name=name: self._cli("get", name)["state"] == "working", 8)
        self.agent_ids = {
            name: self._cli("get", name)["id"] for name in ("alpha", "beta")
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

    def _client_rows(self):
        rows = {}
        for line in self.server.text(
            "list-clients", "-F", "#{client_name}\t#{masil_client_profile}"
        ).splitlines():
            name, _, profile = line.partition("\t")
            rows[name] = profile
        return rows

    def _start_client(self, key):
        before = set(self._client_rows())
        for name in PROFILE_ENV:
            self.server.env.pop(name, None)
        if key is not None:
            self.server.env["MASIL_CLIENT_KEY"] = key
        pair = start_client(self.server, "attach-session", "-t", "main")
        os.set_blocking(pair[0], False)
        self.clients.append(pair)
        wait_for(lambda: len(set(self._client_rows()) - before) == 1, 5)
        client = next(iter(set(self._client_rows()) - before))
        wait_for(lambda: bool(self._client_rows().get(client)), 5)
        return client, self._client_rows()[client]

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

    def _desk(self, client, name, compact=False, agents=("alpha", "beta")):
        command = [
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            "main",
            "-n",
            name,
            str(AGENT),
            "agent",
            "--socket",
            str(self.server.socket),
            "--client",
            client,
            "ui",
        ]
        if compact:
            command.append("--compact")
        command.extend(("--lang", "en"))
        pane = self.server.text(*command).strip()
        wait_for(lambda: "Agent management" in self._screen(pane), 12)
        wait_for(
            lambda: all(agent in self._screen(pane) for agent in agents),
            12,
        )
        return pane

    def _send(self, pane, key):
        self.server.run("send-keys", "-t", pane, key)

    def _literal(self, pane, text):
        self.server.run("send-keys", "-t", pane, "-l", text)

    def _palette(self, pane, label, activate=True):
        self._literal(pane, ":")
        wait_for(lambda: "Command palette" in self._screen(pane), 5)
        self._literal(pane, label)
        wait_for(
            lambda: self._screen(pane).count(label) >= 2
            and "Agent list density" in self._screen(pane),
            5,
        )
        screen = self._screen(pane)
        if activate:
            self._send(pane, "Enter")
            wait_for(lambda: "Command palette" not in self._screen(pane), 5)
        return screen

    def _escape_palette(self, pane):
        self._send(pane, "Escape")
        wait_for(lambda: "Command palette" not in self._screen(pane), 5)

    def _close_desk(self, pane):
        self._send(pane, "q")
        wait_for(
            lambda: pane
            not in self.server.text("list-panes", "-a", "-F", "#{pane_id}").splitlines(),
            5,
        )

    @staticmethod
    def _selected_in_left_column(screen, name):
        return any(
            f"› {name}" in line.split("│")[1]
            for line in screen.splitlines()
            if "│" in line
        )

    def _select_agent(self, pane, name):
        self._send(pane, "Home")
        for _ in range(8):
            try:
                wait_for(
                    lambda: self._selected_in_left_column(self._screen(pane), name),
                    0.6,
                )
                return
            except AssertionError:
                self._send(pane, "Down")
        self.fail(f"agent {name} was not selected in the left list:\n{self._screen(pane)}")

    def _working_filter(self, pane):
        self._send(pane, "BTab")
        self._send(pane, "BTab")
        self._send(pane, "Right")
        self._send(pane, "Right")
        self._send(pane, "Tab")
        self._send(pane, "Tab")

    def _store_path(self):
        key = hashlib.sha256(os.fsencode(self.server.socket.resolve())).hexdigest()[:32]
        return self.server.path / ".local/state/masil/operations" / f"{key}.sqlite3"

    def _raw_ui(self, profile):
        store = self._store_path()
        if not store.exists():
            return None
        with contextlib.closing(sqlite3.connect(f"file:{store}?mode=ro", uri=True)) as database:
            row = database.execute(
                "SELECT ui FROM view_preferences WHERE profile=?", (profile,)
            ).fetchone()
        return row[0] if row else None

    def _desk_state(self, profile):
        raw = self._raw_ui(profile)
        return json.loads(raw).get("desk_state") if raw is not None else None

    def _all_ui(self):
        store = self._store_path()
        if not store.exists():
            return []
        with contextlib.closing(sqlite3.connect(f"file:{store}?mode=ro", uri=True)) as database:
            return database.execute("SELECT profile, ui FROM view_preferences").fetchall()

    def _replace_ui(self, profile, raw):
        with contextlib.closing(sqlite3.connect(self._store_path())) as database:
            changed = database.execute(
                "UPDATE view_preferences SET ui=? WHERE profile=?", (raw, profile)
            ).rowcount
            database.commit()
        self.assertEqual(changed, 1)

    def _assert_desk_schema(self, state):
        self.assertEqual(
            set(state),
            {
                "version",
                "revision",
                "filter",
                "selected",
                "scroll",
                "scroll_anchor",
                "density",
            },
        )
        self.assertEqual(state["version"], 1)

    def test_stable_profiles_restore_their_own_density_filter_and_agent(self):
        client_a, profile_a = self._start_client("workspace-view-profile-a")
        client_b, profile_b = self._start_client("workspace-view-profile-b")
        self.assertRegex(profile_a, r"^[0-9a-f]{16,128}$")
        self.assertRegex(profile_b, r"^[0-9a-f]{16,128}$")
        self.assertNotEqual(profile_a, profile_b)

        pane_a = self._desk(client_a, "view-a")
        pane_b = self._desk(client_b, "view-b")
        wait_for(lambda: f"View: terminal {profile_a[:8]}" in self._screen(pane_a), 5)
        wait_for(lambda: f"View: terminal {profile_b[:8]}" in self._screen(pane_b), 5)

        self._select_agent(pane_a, "alpha")
        self._palette(pane_a, DENSITY_DENSE)
        wait_for(
            lambda: (self._desk_state(profile_a) or {}).get("density") == "dense",
            10,
        )

        self._working_filter(pane_b)
        self._select_agent(pane_b, "beta")
        self._palette(pane_b, DENSITY_COMFORTABLE)
        wait_for(
            lambda: (self._desk_state(profile_b) or {}).get("filter") == "working",
            10,
        )
        wait_for(
            lambda: (self._desk_state(profile_b) or {}).get("density") == "comfortable",
            10,
        )

        state_a = self._desk_state(profile_a)
        state_b = self._desk_state(profile_b)
        self._assert_desk_schema(state_a)
        self._assert_desk_schema(state_b)
        self.assertEqual(state_a["filter"], "all")
        self.assertEqual(state_a["selected"], self.agent_ids["alpha"])
        self.assertEqual(state_b["selected"], self.agent_ids["beta"])
        self.assertNotEqual(state_a, state_b)

        self._cli("send-keys", "alpha", "idle", "Enter")
        wait_for(lambda: self._cli("get", "alpha")["state"] == "idle", 8)
        wait_for(lambda: "alpha" in self._screen(pane_a), 8)
        wait_for(lambda: "alpha" not in self._screen(pane_b), 8)
        self._close_desk(pane_a)
        self._close_desk(pane_b)

        reopened_a = self._desk(client_a, "view-a-reopened")
        reopened_b = self._desk(client_b, "view-b-reopened", agents=("beta",))
        wait_for(
            lambda: self._selected_in_left_column(self._screen(reopened_a), "alpha"), 10
        )
        wait_for(
            lambda: self._selected_in_left_column(self._screen(reopened_b), "beta"), 10
        )
        self.assertIn("alpha", self._screen(reopened_a))
        self.assertNotIn("alpha", self._screen(reopened_b))
        wait_for(lambda: f"View: terminal {profile_a[:8]}" in self._screen(reopened_a), 5)
        wait_for(lambda: f"View: terminal {profile_b[:8]}" in self._screen(reopened_b), 5)
        self.assertIn("Current", self._palette(reopened_a, DENSITY_DENSE, activate=False))
        self._escape_palette(reopened_a)
        self.assertIn(
            "Current", self._palette(reopened_b, DENSITY_COMFORTABLE, activate=False)
        )
        self._escape_palette(reopened_b)
        self._close_desk(reopened_a)
        self._close_desk(reopened_b)

    def test_scrolled_view_reopens_independently_of_the_offscreen_selection(self):
        for index in range(8):
            self._cli("start", f"extra-{index}", "codex", "--cwd", str(self.server.path), timeout=20)
        self.server.run("set-option", "-t", "main", "default-size", "80x18")
        self.server.run("set-window-option", "-g", "window-size", "manual")
        client, profile = self._start_client("workspace-view-scroll")
        pane = self._desk(client, "scroll-view")
        self._select_agent(pane, "alpha")
        rows = self._screen(pane).splitlines()
        row = next(index for index, line in enumerate(rows)
                   if "│" in line and "› alpha" in line.split("│")[1])
        # Inject the same pane-local SGR wheel input a terminal delivers.
        # Wheel scrolling must not change the active agent.
        self._literal(pane, f"\x1b[<65;4;{row + 1}M")
        wait_for(lambda: not self._selected_in_left_column(self._screen(pane), "alpha"), 5)
        wait_for(lambda: (self._desk_state(profile) or {}).get("scroll", 0) > 0, 10)
        saved = self._desk_state(profile)
        self.assertEqual(saved["selected"], self.agent_ids["alpha"])
        self.assertTrue(saved["scroll_anchor"].startswith("agent:"))
        anchor = saved["scroll_anchor"].removeprefix("agent:")
        self._close_desk(pane)
        reopened = self._desk(client, "scroll-reopened", agents=())
        names = {"alpha", "beta", *(f"extra-{index}" for index in range(8))}
        def first_visible():
            for line in self._screen(reopened).splitlines():
                if "│" not in line:
                    continue
                left = line.split("│")[1].strip(" ›")
                for name in names:
                    if left.startswith(name + " "):
                        return name
            return None
        wait_for(lambda: first_visible() == anchor, 10)
        self.assertFalse(self._selected_in_left_column(self._screen(reopened), "alpha"))
        self.assertEqual(self._desk_state(profile), saved)
        self._send(reopened, "Home")
        wait_for(lambda: self._selected_in_left_column(self._screen(reopened), "alpha"), 5)
        self._close_desk(reopened)

    def test_same_profile_stale_writer_is_fenced_and_a_new_change_can_save(self):
        clients = [self._start_client("workspace-view-shared") for _ in range(3)]
        profiles = {profile for _, profile in clients}
        self.assertEqual(len(profiles), 1)
        profile = profiles.pop()
        panes = [
            self._desk(client, f"shared-{index}")
            for index, (client, _) in enumerate(clients)
        ]
        for pane in panes:
            wait_for(lambda pane=pane: f"View: terminal {profile[:8]}" in self._screen(pane), 5)

        self._palette(panes[0], DENSITY_DENSE)
        wait_for(
            lambda: (self._desk_state(profile) or {}).get("density") == "dense",
            10,
        )
        first = self._raw_ui(profile)
        self.assertEqual(json.loads(first)["desk_state"]["revision"], 1)

        self._palette(panes[1], DENSITY_COMFORTABLE)
        wait_for(lambda: "View: changed in another desk" in self._screen(panes[1]), 10)
        self._close_desk(panes[1])
        self.assertEqual(self._raw_ui(profile), first)

        self._palette(panes[2], DENSITY_COMFORTABLE)
        wait_for(lambda: "View: changed in another desk" in self._screen(panes[2]), 10)
        self.assertEqual(self._raw_ui(profile), first)
        self._palette(panes[2], DENSITY_AUTO)
        wait_for(
            lambda: (self._desk_state(profile) or {}).get("revision") == 2
            and self._desk_state(profile).get("density") == "auto",
            10,
        )
        self._close_desk(panes[2])
        self._close_desk(panes[0])
        self.assertEqual(self._desk_state(profile)["density"], "auto")

    def test_corrupt_desk_state_stays_raw_while_the_live_desk_remains_usable(self):
        client, profile = self._start_client("workspace-view-corrupt")
        pane = self._desk(client, "corrupt-seed")
        self._palette(pane, DENSITY_DENSE)
        wait_for(lambda: self._desk_state(profile) is not None, 10)
        self._close_desk(pane)

        raw = json.dumps(
            {
                "desk_state": {
                    "version": 2,
                    "revision": 17,
                    "filter": "working",
                    "selected": self.agent_ids["alpha"],
                    "scroll": 0,
                    "scroll_anchor": f"agent:{self.agent_ids['alpha']}",
                    "density": "dense",
                },
                "future": {"preserve": True},
            },
            separators=(",", ":"),
        )
        self._replace_ui(profile, raw)

        reopened = self._desk(client, "corrupt-live")
        wait_for(lambda: "View: saving unavailable" in self._screen(reopened), 10)
        self._select_agent(reopened, "beta")
        self._palette(reopened, DENSITY_COMFORTABLE)
        wait_for(
            lambda: self._selected_in_left_column(self._screen(reopened), "beta"), 5
        )
        self.assertEqual(self._raw_ui(profile), raw)
        self._close_desk(reopened)
        self.assertEqual(self._raw_ui(profile), raw)

    def test_unstable_and_compact_desks_never_create_a_desk_namespace(self):
        unstable_client, unstable_profile = self._start_client(None)
        self.assertEqual(unstable_profile, "unstable")
        unstable = self._desk(unstable_client, "unstable-view")
        wait_for(lambda: "View: this desk only" in self._screen(unstable), 5)
        self._select_agent(unstable, "beta")
        self._palette(unstable, DENSITY_COMFORTABLE)
        self._close_desk(unstable)

        stable_client, stable_profile = self._start_client("workspace-view-compact")
        self.assertRegex(stable_profile, r"^[0-9a-f]{16,128}$")
        compact = self._desk(stable_client, "compact-view", compact=True)
        self._select_agent(compact, "beta")
        self._palette(compact, DENSITY_DENSE)
        self._close_desk(compact)

        for _, raw in self._all_ui():
            self.assertNotIn("desk_state", json.loads(raw))
        self.assertIsNone(self._desk_state(stable_profile))


if __name__ == "__main__":
    unittest.main(verbosity=2)
