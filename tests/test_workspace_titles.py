#!/usr/bin/env python3
"""Public native workspace-location titles through real panes and clients."""

import codecs
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import struct
import subprocess
import termios
import time
import unicodedata
import unittest

try:
    import pyte
except ImportError:  # The public gate intentionally has no third-party Python.
    pyte = None

from test_compatibility import MASIL, ROOT, wait_for
from test_workspace_startup import ProductServer


AGENT = Path(os.environ.get("MASIL_AGENT", ROOT / "bin/masil-agent"))
MANIFEST = '''id = "codex"
version = "1.0.0"
min_engine_version = 4
interrupt_keys = ["Escape"]
[[rules]]
id = "synthetic_idle"
state = "idle"
priority = 80
region = "whole_recent"
visible_idle = true
contains = ["STATE:idle"]
'''


if pyte is not None:
    class Screen(pyte.Screen):
        def report_device_status(self, mode, **kwargs):
            if not kwargs.get("private"):
                super().report_device_status(mode)
else:
    class Screen:
        pass


def cell_width(value):
    """Sufficient stdlib terminal width for sanitized title assertions."""
    return sum(
        0 if unicodedata.combining(character)
        else 2 if unicodedata.east_asian_width(character) in ("W", "F")
        else 1
        for character in value
    )


class Client:
    """One attached native client with a decoded terminal cell grid."""

    def __init__(self, server, session, width, height=18):
        self.server = server
        self.master, slave = pty.openpty()
        fcntl.ioctl(
            slave,
            termios.TIOCSWINSZ,
            struct.pack("HHHH", height, width, 0, 0),
        )
        self.screen = Screen(width, height)
        self.stream = pyte.Stream(self.screen)
        self.decoder = codecs.getincrementaldecoder("utf-8")("replace")

        def controlling_terminal():
            os.setsid()
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)

        self.child = subprocess.Popen(
            [
                server.binary,
                "-S",
                str(server.socket),
                "attach-session",
                "-t",
                session,
            ],
            env=server.env,
            stdin=slave,
            stdout=slave,
            stderr=slave,
            preexec_fn=controlling_terminal,
        )
        os.close(slave)
        wait_for(
            lambda: str(self.child.pid)
            in server.text("list-clients", "-F", "#{client_pid}").split(),
            5,
        )
        self.read_for(0.5)

    def read_for(self, seconds):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            ready = select.select(
                [self.master], [], [], max(0, deadline - time.monotonic())
            )[0]
            if not ready:
                break
            try:
                data = os.read(self.master, 65_536)
            except OSError:
                break
            if not data:
                break
            self.stream.feed(self.decoder.decode(data))
            if b"\x1b[6n" in data:
                os.write(self.master, b"\x1b[1;1R")

    @property
    def text(self):
        self.read_for(0.05)
        return "\n".join(self.screen.display)

    def until_line(self, fragment, timeout=5):
        found = None

        def locate():
            nonlocal found
            found = next(
                (line.rstrip() for line in self.text.splitlines() if fragment in line),
                None,
            )
            return found is not None

        try:
            wait_for(locate, timeout)
        except AssertionError as error:
            raise AssertionError(
                f"expected {fragment!r} in attached terminal:\n{self.text}"
            ) from error
        return found

    def close(self):
        if self.master is None:
            return
        if self.child.poll() is None:
            self.child.terminate()
        try:
            self.child.wait(timeout=3)
        except subprocess.TimeoutExpired:
            self.child.kill()
            self.child.wait(timeout=3)
        os.close(self.master)
        self.master = None


class WorkspaceTitles(unittest.TestCase):
    def setUp(self):
        self.server = ProductServer(MASIL)
        self.clients = []
        self.provider_dir = self.server.path / "provider-bin"
        self.provider_dir.mkdir()
        subprocess.run(
            [
                "cc",
                "-Wall",
                "-Wextra",
                "-Werror",
                str(ROOT / "tests/faults/agent.c"),
                "-o",
                str(self.provider_dir / "codex"),
            ],
            check=True,
            capture_output=True,
        )
        self.server.env["PATH"] = f"{self.provider_dir}:/usr/bin:/bin"
        self.server.env["XDG_CONFIG_HOME"] = str(self.server.path / "config")
        detection = self.server.path / "config/masil/agent-detection"
        detection.mkdir(parents=True)
        (detection / "codex.toml").write_text(MANIFEST, encoding="utf-8")
        self.server.__enter__()
        self.addCleanup(self.server.__exit__)
        self.addCleanup(self._close_clients)

        parent = self.server.path / ("아주긴상위경로" * 3)
        self.repo = parent / ("긴한국어프로젝트" * 2)
        self.cwd = self.repo / ("깊은작업폴더" * 2)
        self.cwd.mkdir(parents=True)
        self._git("init", "-q", "-b", "main", str(self.repo), cwd=self.server.path)
        self._git(
            "-c",
            "user.name=Workspace Titles",
            "-c",
            "user.email=titles@example.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "initial",
        )

    def _close_clients(self):
        while self.clients:
            self.clients.pop().close()

    def _git(self, *args, cwd=None):
        return subprocess.run(
            ["git", *args],
            cwd=cwd or self.repo,
            env=self.server.env,
            check=True,
            capture_output=True,
            text=True,
            timeout=15,
        ).stdout

    def _cli(self, *args, server=None, timeout=15):
        server = server or self.server
        result = subprocess.run(
            [str(AGENT), "agent", "--socket", str(server.socket), *args],
            env=server.env,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stderr, "")
        return json.loads(result.stdout)

    def _autosave_rows(self):
        socket = str(self.server.socket.resolve())
        result = subprocess.run(
            ["ps", "-axo", "args="],
            capture_output=True,
            text=True,
            check=True,
            timeout=5,
        )
        return [
            line
            for line in result.stdout.splitlines()
            if "masil-agent" in line
            and "session autosave" in line
            and socket in line
        ]

    def _quiesce_managed_fixture(self):
        # Product startup owns a five-second autosave watchdog. Remove every
        # reason it can revive the coordinator, then make the watchdog exit
        # before requiring a confirmed coordinator stop.
        for option, value in (
            ("@masil-coordinator-wanted", ""),
            ("@masil-inbox", "off"),
            ("@masil-answers", "off"),
            ("@masil-agent", ""),
        ):
            self.server.run("set-option", "-gq", option, value)
        wait_for(lambda: not self._autosave_rows(), 8)
        stopped = self._cli("coordinator", "stop", timeout=20)
        self.assertIn(stopped["state"], ("stopped", "not_running"))
        status = self._cli("coordinator", "status")
        self.assertIn(status["state"], ("not_running", "enabled_but_not_running"))
        self.assertNotIn("coordinator", status)
        self.assertEqual(self._autosave_rows(), [])

    def _start(self):
        receipt = self._cli(
            "start", "builder", "codex", "--cwd", str(self.cwd), timeout=20
        )
        wait_for(lambda: self._cli("get", "builder")["process"] == "running", 8)
        self.addCleanup(self._quiesce_managed_fixture)
        return receipt

    def _option(self, pane, name, server=None):
        server = server or self.server
        return server.text(
            "show-options", "-pqv", "-t", pane, name
        ).rstrip("\n")

    def _format(self, pane, expression, server=None):
        server = server or self.server
        return server.text(
            "display-message", "-p", "-t", pane, expression
        ).rstrip("\n")

    def _location(self, pane, server=None):
        return self._format(pane, "#{E:@masil-location-format}", server)

    def _client(self, pane, width, server=None):
        server = server or self.server
        session = self._format(pane, "#{session_name}", server)
        server.run("select-window", "-t", pane)
        client = Client(server, session, width)
        self.clients.append(client)
        server.run(
            "resize-window", "-t", pane, "-x", str(width), "-y", "18"
        )
        wait_for(
            lambda: self._format(pane, "#{pane_width}", server) == str(width),
            5,
        )
        return client

    def _set_option(self, pane, name, value, server=None):
        (server or self.server).run(
            "set-option", "-p", "-t", pane, name, value
        )

    def test_no_desk_agent_publishes_git_titles_and_external_branch_changes(self):
        receipt = self._start()
        pane = receipt["pane_id"]
        project = self.repo.name

        wait_for(
            lambda: project in self._option(pane, "@masil-location-full")
            and "main" in self._option(pane, "@masil-location-full"),
            12,
        )
        variants = {
            name: self._option(pane, f"@masil-location-{name}")
            for name in ("compact", "normal", "wide", "full")
        }
        for name, cells in (("compact", 16), ("normal", 40), ("wide", 80), ("full", 120)):
            self.assertLessEqual(cell_width(variants[name]), cells, variants[name])
            self.assertIn("local/builder", variants[name])
        self.assertIn(project[:4], variants["normal"])
        self.assertIn(project, variants["full"])
        self.assertIn("main", variants["wide"])
        self.assertTrue(variants["full"].endswith(self.cwd.name), variants["full"])
        self.assertEqual(self._option(pane, "@masil-location-host"), "local")
        self.assertEqual(self._option(pane, "@masil-location-provider"), "codex")

        manual = "사용자 지정 제목"
        self.server.run("select-pane", "-t", pane, "-T", manual)
        before_output = self._format(pane, "#{pane_output_generation}")
        self._git("switch", "-q", "-c", "기능/외부변경")

        # The 30-second negative/positive cache TTL refreshes title metadata
        # without provider output or a desk poll.
        wait_for(
            lambda: "기능/외부변경"
            in self._option(pane, "@masil-location-full"),
            42,
        )
        self.assertEqual(self._format(pane, "#{pane_output_generation}"), before_output)
        self.assertNotIn("INPUTS:", self.server.text("capture-pane", "-p", "-t", pane))
        self.assertEqual(self._format(pane, "#{pane_title}"), manual)
        self.assertTrue(self._location(pane).startswith("local/사용자 지정 제목"))

    @unittest.skipUnless(pyte is not None, "optional visual test requires pyte")
    def test_native_borders_quote_literals_and_stale_owners_hide_titles(self):
        receipt = self._start()
        pane = receipt["pane_id"]
        wait_for(
            lambda: "main" in self._option(pane, "@masil-location-wide"),
            12,
        )
        self.assertIn("local/builder", self._location(pane))
        float_button = (
            "tile"
            if self._format(pane, "#{pane_floating_flag}") == "1"
            else "float"
        )

        for width in (34, 80, 120):
            client = self._client(pane, width)
            fragment = "local/b" if width == 34 else "local/builder"
            line = client.until_line(fragment, 8)
            self.assertIn("x", line)
            self.assertIn("zoom", line)
            if width >= 80:
                self.assertIn("+", line)
                self.assertIn(float_button, line)
            client.close()
            self.clients.remove(client)

        marker = self.server.path / "format-injection-marker"
        literal = f"#(touch {marker}) #[range=control|9] %Y"
        self.server.run("select-pane", "-t", pane, "-T", literal.replace("#(", "##("))
        rendered = self._location(pane)
        self.assertIn("#[range=control|9]", rendered)
        self.assertIn("%Y", rendered)
        self.assertFalse(marker.exists())
        self.assertEqual(self._format(pane, "#{pane_title}"), literal)
        client = self._client(pane, 160)
        line = client.until_line("#[range=control|9]", 8)
        self.assertIn("%Y", line)
        time.sleep(0.2)
        self.assertFalse(marker.exists())
        client.close()
        self.clients.remove(client)

        fixture = self.server.text(
            "new-session",
            "-d",
            "-s",
            "remote-fixture",
            "-P",
            "-F",
            "#{pane_id}",
            "/bin/sh",
        ).strip()
        host = self._format(fixture, "#{host}")
        self.server.run("select-pane", "-t", fixture, "-T", host)
        boot = self._format(fixture, "#{masil_core_boot_id}")
        generation = self._format(fixture, "#{masil_pty_generation}")
        connection = "fixture-endpoint-fingerprint"
        self._set_option(fixture, "@masil-agent-connection", connection)
        for key, value in (
            ("kind", "remote"),
            ("boot", boot),
            ("generation", generation),
            ("connection", connection),
            ("host", literal),
            ("compact", literal),
            ("normal", literal),
            ("wide", literal),
            ("full", literal),
        ):
            self._set_option(fixture, f"@masil-location-{key}", value)
        self.assertEqual(self._format(fixture, "#{E:@masil-location-valid}"), "1")
        self.assertIn("#[range=control|9]", self._location(fixture))
        time.sleep(0.2)
        self.assertFalse(marker.exists())

        # Freeze automatic repair, then prove every local ownership field can
        # independently hide a previously published derived value.
        self._cli("coordinator", "stop", timeout=20)
        sentinel = "DERIVED-LOCATION-SENTINEL"
        for variant in ("compact", "normal", "wide", "full"):
            self._set_option(pane, f"@masil-location-{variant}", sentinel)
        saved = {
            field: self._option(pane, f"@masil-location-{field}")
            for field in ("generation", "cwd", "metadata")
        }
        self.server.run("select-pane", "-t", pane, "-T", self._format(pane, "#{host}"))
        self.assertEqual(self._location(pane), sentinel)
        for field in ("generation", "cwd", "metadata"):
            self._set_option(pane, f"@masil-location-{field}", "stale-owner")
            self.assertEqual(self._format(pane, "#{E:@masil-location-valid}"), "0")
            self.assertNotEqual(self._location(pane), sentinel)
            self._set_option(pane, f"@masil-location-{field}", saved[field])
            self.assertEqual(self._format(pane, "#{E:@masil-location-valid}"), "1")

    def test_never_managed_provider_and_command_use_native_fallback_only(self):
        server = ProductServer(MASIL)
        provider_dir = server.path / "provider-bin"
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
        os.link(provider_dir / "codex", provider_dir / ".kilo")
        server.env["PATH"] = f"{provider_dir}:/usr/bin:/bin"
        server.__enter__()
        self.addCleanup(server.__exit__)

        self.assertEqual(
            self._cli("coordinator", "status", server=server)["state"],
            "not_running",
        )
        shell = self._format("main:0.0", "#{pane_id}", server)
        provider = server.text(
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            "main",
            "-c",
            str(self.cwd),
            str(provider_dir / "codex"),
        ).strip()
        kilo = server.text(
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            "main",
            "-c",
            str(self.cwd),
            str(provider_dir / ".kilo"),
        ).strip()
        wait_for(
            lambda: self._format(provider, "#{pane_current_command}", server)
            == "codex",
            5,
        )
        wait_for(
            lambda: self._format(kilo, "#{masil_pane_agent_id}", server)
            == "kilo",
            5,
        )

        self.assertEqual(self._option(shell, "@masil-location-kind", server), "")
        self.assertEqual(self._option(provider, "@masil-location-kind", server), "")
        self.assertEqual(self._option(provider, "@masil-location-provider", server), "")
        self.assertIn("local/", self._location(shell, server))
        provider_title = self._location(provider, server)
        self.assertIn("local/Codex", provider_title)
        self.assertIn(str(self.cwd), provider_title)
        self.assertEqual(
            self._format(kilo, "#{masil_pane_agent_name}", server),
            "Kilo Code",
        )
        self.assertIn("local/Kilo Code", self._location(kilo, server))
        self.assertEqual(
            self._cli("coordinator", "status", server=server)["state"],
            "not_running",
        )


if __name__ == "__main__":
    unittest.main(verbosity=2)
