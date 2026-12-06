#!/usr/bin/env python3
"""C1a coordinator action ledger coverage against private bridge servers."""

from __future__ import annotations

import base64
import contextlib
import copy
import fcntl
import hashlib
import json
import os
import pty
import re
from pathlib import Path
import select
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import time
from typing import Any
import unittest


ROOT = Path(__file__).resolve().parents[1]
MASIL = ROOT / "bin" / "masil"


def wait_for(predicate, timeout=3, message="condition not satisfied before deadline"):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.02)
    raise AssertionError(message)


def isolated_env(path: Path) -> dict[str, str]:
    directories = {}
    for key, name in {
        "HOME": "h",
        "XDG_CONFIG_HOME": "c",
        "XDG_CACHE_HOME": "a",
        "XDG_DATA_HOME": "d",
        "XDG_STATE_HOME": "e",
        "XDG_RUNTIME_DIR": "r",
        "TMPDIR": "t",
        "TMUX_TMPDIR": "t",
    }.items():
        directory = path / name
        directory.mkdir(mode=0o700, exist_ok=True)
        directories[key] = str(directory)
    return {
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
        "SHELL": "/bin/sh",
        "TERM": "xterm-256color",
        "LC_CTYPE": "en_US.UTF-8" if sys.platform == "darwin" else "C.UTF-8",
        **directories,
    }


class Server:
    def __init__(self, bridge_value: str | None = None):
        self.temp = tempfile.TemporaryDirectory(prefix="mcl-", dir="/tmp")
        self.path = Path(self.temp.name)
        os.chmod(self.path, 0o700)
        self.socket = self.path / "s"
        self.env = isolated_env(self.path)
        if bridge_value is not None:
            self.env["MASIL_BRIDGE_SOCKET"] = bridge_value
        self.started = False
        self.server_pid: int | None = None

    def argv(self, *args) -> list[str]:
        return [str(MASIL), "-S", str(self.socket), "-f", "/dev/null", *map(str, args)]

    def run(self, *args, check=True, timeout=5):
        return subprocess.run(
            self.argv(*args),
            env=self.env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=check,
            timeout=timeout,
        )

    def text(self, *args, **kwargs) -> str:
        return self.run(*args, **kwargs).stdout

    def start(self):
        self.started = True
        try:
            self.run("new-session", "-d", "-s", "main", "-x", "100", "-y", "30", "/bin/cat")
            self.server_pid = int(self.text("display-message", "-p", "#{pid}").strip())
        except BaseException:
            self.close()
            raise
        return self

    @property
    def bridge(self) -> Path | None:
        value = self.text("display-message", "-p", "#{masil_bridge_socket}").strip()
        return Path(value) if value else None

    @property
    def active_bridge(self) -> Path:
        bridge = self.bridge
        if bridge is None:
            raise AssertionError("server did not publish a bridge socket")
        return bridge

    def alive(self) -> bool:
        if self.server_pid is None:
            return False
        try:
            os.kill(self.server_pid, 0)
        except OSError:
            return False
        return True

    def close(self):
        if self.started:
            try:
                self.run("kill-server", check=False, timeout=2)
            except (OSError, subprocess.TimeoutExpired):
                pass
            self.started = False
        if self.alive() and self.server_pid is not None:
            os.kill(self.server_pid, signal.SIGTERM)
            try:
                wait_for(lambda: not self.alive(), timeout=1)
            except AssertionError:
                os.kill(self.server_pid, signal.SIGKILL)
        self.temp.cleanup()

    def __enter__(self):
        return self.start()

    def __exit__(self, *_):
        self.close()


@contextlib.contextmanager
def attached_client(server: Server, session="main"):
    before = set(server.text("list-clients", "-F", "#{client_name}").splitlines())
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    child = subprocess.Popen(
        server.argv("attach-session", "-t", session),
        env=server.env,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        start_new_session=True,
    )
    os.close(slave)
    try:
        names: list[str] = []

        def client_appeared():
            current = set(
                server.text("list-clients", "-F", "#{client_name}").splitlines(),
            )
            names[:] = sorted(current - before)
            return len(names) == 1

        wait_for(
            client_appeared,
            message="attached client did not appear",
        )
        yield master, child, names[0]
    finally:
        if child.poll() is None:
            child.terminate()
        try:
            child.wait(timeout=3)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
        os.close(master)


def receive_exact(connection: socket.socket, count: int) -> bytes:
    result = bytearray()
    while len(result) < count:
        part = connection.recv(count - len(result))
        if not part:
            raise EOFError("bridge connection ended during a frame")
        result.extend(part)
    return bytes(result)


def send_request(connection: socket.socket, payload: dict[str, object]) -> dict[str, Any]:
    body = json.dumps(payload, separators=(",", ":")).encode()
    connection.sendall(struct.pack(">I", len(body)) + body)
    while True:
        length = struct.unpack(">I", receive_exact(connection, 4))[0]
        if not 0 < length <= 65536:
            raise AssertionError(f"invalid bridge response length {length}")
        response = json.loads(receive_exact(connection, length))
        if response.get("request_id") == payload.get("request_id"):
            return response
        if response.get("kind") != "event":
            raise AssertionError(f"unexpected bridge frame {response!r}")


class Peer:
    def __init__(self, path: Path, role: str | None = None):
        self.socket = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.socket.settimeout(2)
        self.socket.connect(str(path))
        self.closed = False
        hello: dict[str, object] = {"v": 1, "kind": "hello", "request_id": "hello"}
        if role is not None:
            hello["role"] = role
        try:
            self.hello = send_request(self.socket, hello)
            self.request_number = 0
        except BaseException:
            self.close()
            raise

    def request(self, kind: str, **fields: object) -> dict[str, Any]:
        self.request_number += 1
        return send_request(self.socket, {
            "v": 1,
            "kind": kind,
            "request_id": f"r{self.request_number}",
            **fields,
        })

    def close(self):
        if not self.closed:
            self.socket.close()
            self.closed = True


def sha256(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


def action_key(index: int | str) -> dict[str, str]:
    return {
        "environment_id": "ledger-test",
        "principal": "local-user",
        "namespace_epoch": "1",
        "namespace_nonce": "c1a-test-nonce",
        "operation_id": str(index),
    }


def action_key_digest(key: dict[str, str]) -> str:
    fields = ("environment_id", "principal", "namespace_epoch", "namespace_nonce", "operation_id")
    canonical = b"".join(
        bytes((len(key[field].encode()),)) + key[field].encode()
        for field in fields
    )
    return hashlib.sha256(canonical).hexdigest()


def strip_sentinels(text: str) -> str:
    # Earlier sentinels stay on screen; only a stray effect may differ.
    return re.sub(r"mcl-sentinel-[A-Za-z0-9_-]+?-[0-9]+", "", text).rstrip("\n")


class CoreLedger(unittest.TestCase):
    def setUp(self):
        self.server = Server().start()
        self.server.run("set-option", "-p", "-t", "main", "@masil-managed-agent", "test-agent")
        self.server.run("set-option", "-p", "-t", "main", "@masil-managed-observation", "test-observation")
        self.bridge = self.server.active_bridge
        self.sentinel_number = 0

    def tearDown(self):
        self.server.close()

    def coordinator(self) -> Peer:
        peer = Peer(self.bridge, "coordinator")
        self.assertEqual(peer.hello["kind"], "hello")
        self.assertIs(peer.hello["capabilities"]["actions"], True)
        self.assertRegex(peer.hello["capabilities"]["dispatch_epoch"], r"^[1-9][0-9]*$")
        return peer

    def state(self, target="main", assert_live=True) -> dict[str, Any]:
        fields = self.server.text(
            "display-message", "-p", "-t", target,
            "#{masil_core_boot_id}\t#{pane_id}\t#{masil_pty_generation}\t"
            "#{masil_foreground_pgid}\t#{pane_current_command}\t#{pane_dead}\t"
            "#{pane_input_off}\t#{synchronize-panes}\t#{pane_in_mode}\t"
            "#{pane_output_generation}\t#{pane_title}\t#{masil_osc_progress}\t"
            "#{@masil-managed-agent}\t#{@masil-managed-observation}",
        ).rstrip("\n").split("\t")
        if len(fields) != 14:
            raise AssertionError(f"unexpected pane state: {fields!r}")
        (boot, pane, pty, foreground, command, dead, input_off, synchronize,
         mode, output, title, progress, meta, tracked) = fields
        if assert_live:
            self.assertEqual((dead, input_off, synchronize, mode), ("0", "0", "0", "0"))
        return {
            "target": {"core_boot_id": boot, "pane_id": pane, "pty_generation": pty},
            "preconditions": {
                "expected_foreground_pgid": foreground,
                "expected_current_command": command,
                "meta_digest": sha256(meta),
                "pane_dead": False,
                "input_off": False,
                "synchronize": False,
                "mode": "none",
                "expected_output_generation": output,
                "tracked_digest": sha256(tracked),
                "expected_title": title,
                "expected_progress": progress,
            },
        }

    def payload(self, peer: Peer, seq: int, operation: int | str, keys: list[str],
                retain=True, payload_digest: str | None = None,
                state: dict[str, Any] | None = None) -> dict[str, object]:
        state = state or self.state()
        epoch = peer.hello["capabilities"]["dispatch_epoch"]
        return {
            "operation_key": action_key(operation),
            "dispatch_ticket": {"epoch": epoch, "seq": str(seq)},
            "payload_digest": payload_digest or sha256(f"payload:{operation}:{keys}"),
            "retain": retain,
            "target": state["target"],
            "preconditions": state["preconditions"],
            "action": {"kind": "keys", "keys": keys},
        }

    def empty_restore_pane(self, slot: str) -> str:
        pane = self.server.text(
            "split-window", "-d", "-E", "-P", "-F", "#{pane_id}",
            "-t", "main",
        ).strip()
        self.server.run(
            "set-option", "-p", "-t", pane, "@masil-restore-slot", slot,
        )
        self.assertEqual(
            self.server.text(
                "display-message", "-p", "-t", pane,
                "#{pane_pid}\t#{pane_dead}\t#{@masil-restore-slot}",
            ).rstrip("\n"),
            f"\t0\t{slot}",
        )
        return pane

    def pane_launch_payload(
        self,
        peer: Peer,
        seq: int,
        operation: str,
        pane: str,
        restore_slot: str,
        argv: list[str],
        *,
        env: list[list[str]] | None = None,
        staged: bool = False,
        state: dict[str, Any] | None = None,
    ) -> dict[str, object]:
        state = state or self.state(pane)
        cwd = self.server.path
        identity = cwd.stat()
        request = self.payload(peer, seq, operation, [], state=state)
        request["preconditions"] = {}
        action: dict[str, object] = {
            "kind": "launch",
            "mode": "pane",
            "target": pane,
            "restore_slot": restore_slot,
            "cwd": str(cwd),
            "cwd_dev": str(identity.st_dev),
            "cwd_ino": str(identity.st_ino),
        }
        launch_env = env or []
        if staged:
            staging_id = f"pane-launch-{seq}-{operation}"
            spec = json.dumps(
                {"env": launch_env, "argv": argv}, separators=(",", ":"),
            ).encode()
            begin = peer.request(
                "input_begin",
                staging_id=staging_id,
                operation_key=request["operation_key"],
                total_len=len(spec),
                sha256=hashlib.sha256(spec).hexdigest(),
                core_boot_id=state["target"]["core_boot_id"],
            )
            self.assertEqual(begin["kind"], "input_begin", begin)
            chunk = peer.request(
                "input_chunk",
                staging_id=staging_id,
                offset=0,
                data_b64=base64.b64encode(spec).decode(),
            )
            self.assertEqual(chunk["received"], len(spec), chunk)
            action["spec_staging_id"] = staging_id
        else:
            action["env"] = launch_env
            action["argv"] = argv
        request["action"] = action
        request["payload_digest"] = sha256(
            json.dumps(action, sort_keys=True, separators=(",", ":")),
        )
        return request

    def capture(self) -> str:
        return self.server.text("capture-pane", "-p", "-e", "-J", "-t", "main", "-S", "-")

    def assert_code(self, response: dict[str, Any], code: str):
        self.assertEqual(response.get("kind"), "error", response)
        self.assertEqual(response.get("code"), code, response)

    def assert_rejected(self, response: dict[str, Any], reason: str):
        self.assertEqual(response.get("result"), f"rejected_before_effect:{reason}", response)

    def _sentinel(self, label: str) -> str:
        self.sentinel_number += 1
        return f"mcl-sentinel-{label}-{self.sentinel_number}"

    def assert_no_effect_after_ledger_sentinel(self, peer: Peer, seq: int,
                                                before: str, label: str):
        sentinel = self._sentinel(label)
        request = self.payload(peer, seq, f"sentinel-{label}-{seq}", [sentinel],
                               retain=False)
        response = peer.request("guarded_action", **request)
        self.assertEqual(response["result"], "applied", response)
        wait_for(lambda: sentinel in self.capture(), message="sentinel was not typed")
        self.assertEqual(strip_sentinels(self.capture()), strip_sentinels(before))

    def assert_no_effect_after_server_sentinel(self, before: str, label: str):
        sentinel = self._sentinel(label)
        self.server.run("send-keys", "-t", "main", sentinel)
        wait_for(lambda: sentinel in self.capture(), message="sentinel was not typed")
        self.assertEqual(strip_sentinels(self.capture()), strip_sentinels(before))

    def reconnect_coordinator(self) -> Peer:
        peers: list[Peer] = []

        def connect():
            try:
                peer = Peer(self.bridge, "coordinator")
            except (ConnectionError, OSError):
                return False
            if peer.hello.get("kind") == "hello":
                peers.append(peer)
                return True
            peer.close()
            return False

        wait_for(connect, message="closed coordinator epoch was not released")
        return peers[0]

    def focus_target(self, target: str, *, membership=True) -> dict[str, object]:
        fields = self.server.text(
            "display-message", "-p", "-t", target,
            "#{masil_core_boot_id}\t#{pane_id}\t#{masil_pty_generation}\t"
            "#{session_id}\t#{window_id}\t#{masil_workspace_link_id}",
        ).rstrip("\n").split("\t")
        if len(fields) != 6:
            raise AssertionError(f"unexpected focus target state: {fields!r}")
        boot, pane, generation, session, window, link = fields
        result: dict[str, object] = {
            "core_boot_id": boot,
            "pane_id": pane,
            "pty_generation": generation,
        }
        if membership:
            result.update(
                session_id=session,
                window_id=window,
                window_link_id=link,
            )
        return result

    def client_state(self, name: str | None = None) -> dict[str, str]:
        rows = self.server.text(
            "list-clients", "-F",
            "#{client_name}\t#{masil_client_id}\t#{masil_client_view_revision}\t"
            "#{session_id}\t#{window_id}\t#{masil_workspace_link_id}\t#{pane_id}",
        ).rstrip("\n").splitlines()
        if name is not None:
            rows = [row for row in rows if row.split("\t", 1)[0] == name]
        self.assertEqual(len(rows), 1, rows)
        fields = rows[0].split("\t")
        self.assertEqual(len(fields), 7, fields)
        keys = ("name", "client_id", "revision", "session_id", "window_id",
                "window_link_id", "pane_id")
        return dict(zip(keys, fields, strict=True))

    def focus_payload(
        self,
        peer: Peer,
        seq: int,
        operation: str,
        target: dict[str, object],
        client: dict[str, str],
        *,
        revision: str | None = None,
    ) -> dict[str, object]:
        return {
            "operation_key": action_key(operation),
            "dispatch_ticket": {
                "epoch": peer.hello["capabilities"]["dispatch_epoch"],
                "seq": str(seq),
            },
            "payload_digest": sha256(f"focus:{operation}"),
            "retain": False,
            "target": target,
            "preconditions": {"pane_dead": False},
            "action": {
                "kind": "focus",
                "client_id": client["client_id"],
                "expected_view_revision": revision or client["revision"],
                "scope": "client",
            },
        }

    def test_hello_capability_and_format_gate(self):
        ordinary = Peer(self.bridge)
        coordinator = None
        try:
            self.assertIs(ordinary.hello["capabilities"]["actions"], False)
            self.assertNotIn("dispatch_epoch", ordinary.hello["capabilities"])
            coordinator = self.coordinator()
            self.assertEqual(self.server.text("display-message", "-p", "#{masil_core_actions}").strip(), "1")
        finally:
            ordinary.close()
            if coordinator is not None:
                coordinator.close()

        with Server("off") as disabled:
            self.assertIsNone(disabled.bridge)
            self.assertEqual(disabled.text("display-message", "-p", "#{masil_core_actions}").strip(), "0")

    def test_ordinary_connection_requires_coordinator(self):
        coordinator = self.coordinator()
        ordinary = Peer(self.bridge)
        try:
            self.assert_code(ordinary.request("guarded_action"), "coordinator_required")
            self.assert_code(ordinary.request("retire_receipt"), "coordinator_required")
            self.assert_code(ordinary.request("ledger_query"), "coordinator_required")
            self.assert_code(ordinary.request("ledger_list"), "coordinator_required")
            self.assert_code(ordinary.request("ledger_epochs"), "coordinator_required")
        finally:
            ordinary.close()
            coordinator.close()

    def test_keys_and_precondition_rejections_do_not_type(self):
        coordinator = self.coordinator()
        try:
            first = self.payload(coordinator, 0, "keys-ok", ["core-ledger-text"])
            reply = coordinator.request("guarded_action", **first)
            self.assertEqual(reply["result"], "applied", reply)
            wait_for(lambda: "core-ledger-text" in self.capture(), message="cat did not receive keys")

            before = self.capture()
            expected = {
                "core_boot_changed": lambda request: request["target"].update(core_boot_id="other-boot"),
                "pty_generation_changed": lambda request: request["target"].update(pty_generation="999999"),
                "foreground_pgid_changed": lambda request: request["preconditions"].update(expected_foreground_pgid="0"),
                "current_command_changed": lambda request: request["preconditions"].update(expected_current_command="not-cat"),
                "meta_changed": lambda request: request["preconditions"].update(meta_digest="0" * 64),
                "pane_dead": lambda request: request["preconditions"].update(pane_dead=True),
                "input_off": lambda request: request["preconditions"].update(input_off=True),
                "synchronize_panes": lambda request: request["preconditions"].update(synchronize=True),
                "output_changed": lambda request: request["preconditions"].update(expected_output_generation="999999"),
                "tracked_changed": lambda request: request["preconditions"].update(tracked_digest="0" * 64),
                "title_changed": lambda request: request["preconditions"].update(expected_title="other-title"),
                "progress_changed": lambda request: request["preconditions"].update(expected_progress="4;1;99"),
            }
            for index, (reason, mutate) in enumerate(expected.items()):
                # Two tickets per case, so one failing case cannot shift the next.
                sequence = 1 + 2 * index
                with self.subTest(reason=reason):
                    request = self.payload(coordinator, sequence, f"reject-{reason}", ["must-not-type"], retain=False)
                    mutate(request)
                    self.assert_rejected(coordinator.request("guarded_action", **request), reason)
                    self.assert_no_effect_after_ledger_sentinel(
                        coordinator, sequence + 1, before, reason,
                    )
        finally:
            coordinator.close()

    def test_invalid_mouse_mode_and_synchronize_reject_before_effect(self):
        coordinator = self.coordinator()
        try:
            before = self.capture()
            mouse = self.payload(coordinator, 0, "mouse", ["MouseDown1Pane"], retain=False)
            self.assert_rejected(coordinator.request("guarded_action", **mouse), "invalid_key")
            self.assert_no_effect_after_ledger_sentinel(coordinator, 1, before, "mouse")

            copy_state = self.state()
            self.server.run("copy-mode", "-t", "main")
            copied = self.payload(coordinator, 2, "copy-mode", ["must-not-type"], retain=False, state=copy_state)
            self.assert_rejected(coordinator.request("guarded_action", **copied), "mode_active")
            self.server.run("send-keys", "-t", "main", "q")
            self.assert_no_effect_after_server_sentinel(before, "copy-mode")

            synchronize_state = self.state()
            self.server.run("set-option", "-w", "-t", "main", "synchronize-panes", "on")
            synchronized = self.payload(coordinator, 3, "synchronize", ["must-not-type"], retain=False, state=synchronize_state)
            self.assert_rejected(coordinator.request("guarded_action", **synchronized), "synchronize_panes")
            self.server.run("set-option", "-w", "-t", "main", "synchronize-panes", "off")
            self.assert_no_effect_after_server_sentinel(before, "synchronize")
        finally:
            coordinator.close()

    def test_replay_conflict_and_nonretained_receipts(self):
        coordinator = self.coordinator()
        try:
            request = self.payload(coordinator, 0, "replay", ["only-once"])
            first = coordinator.request("guarded_action", **request)
            self.assertEqual(first["result"], "applied", first)
            wait_for(lambda: "only-once" in self.capture())
            once = self.capture()
            replay = coordinator.request("guarded_action", **request)
            self.assertEqual(replay["result"], "applied", replay)
            self.assert_no_effect_after_ledger_sentinel(coordinator, 1, once, "replay")

            conflict = copy.deepcopy(request)
            conflict["payload_digest"] = sha256("different-payload")
            conflict["action"] = {"kind": "keys", "keys": ["must-not-type"]}
            self.assert_code(coordinator.request("guarded_action", **conflict), "idempotency_conflict")
            self.assert_no_effect_after_ledger_sentinel(coordinator, 2, once, "conflict")

            ephemeral = self.payload(coordinator, 3, "ephemeral", ["one-shot"], retain=False)
            self.assertEqual(coordinator.request("guarded_action", **ephemeral)["result"], "applied")
            wait_for(lambda: "one-shot" in self.capture())
            one_shot = self.capture()
            self.assert_code(coordinator.request("guarded_action", **ephemeral), "receipt_not_retained")
            self.assert_no_effect_after_ledger_sentinel(coordinator, 4, one_shot, "ephemeral")
        finally:
            coordinator.close()

    def test_later_actions_are_explicitly_unsupported(self):
        coordinator = self.coordinator()
        try:
            for sequence, kind in enumerate(("input_commit", "launch", "focus")):
                request = self.payload(coordinator, sequence, f"unsupported-{kind}", [], retain=False)
                request["action"] = {"kind": kind}
                reply = coordinator.request("guarded_action", **request)
                self.assertEqual(reply["result"], "unsupported_action", reply)
        finally:
            coordinator.close()

    def test_pane_launch_reserved_empty_replays_exact_receipt_and_literal_argv(self):
        coordinator = self.coordinator()
        try:
            slot = "restore.slot:1_test-ok"
            pane = self.empty_restore_pane(slot)
            before = self.state(pane)
            panes_before = self.server.text(
                "list-panes", "-a", "-F", "#{pane_id}",
            ).splitlines()
            marker = self.server.path / "pane-launch-marker"
            literal = "$HOME;$(touch must-not-run) ' \" `"
            request = self.pane_launch_payload(
                coordinator,
                0,
                "pane-launch-replay",
                pane,
                slot,
                [
                    "/bin/sh", "-c",
                    'printf "%s\\n" "$1" >> "$2"; exec /bin/cat',
                    "masil-pane-launch", literal, str(marker),
                ],
            )
            wire = {
                "v": 1,
                "kind": "guarded_action",
                "request_id": "pane-launch-replay",
                **request,
            }
            first = send_request(coordinator.socket, wire)
            self.assertEqual(first["result"], "applied", first)
            self.assertEqual(first["pane_id"], pane, first)
            self.assertGreater(int(first["pid"]), 0, first)
            self.assertEqual(
                int(first["pty_generation"]),
                int(before["target"]["pty_generation"]) + 1,
                first,
            )
            wait_for(marker.exists, message="pane launch command did not run")
            self.assertEqual(marker.read_text(), f"{literal}\n")

            replay = send_request(coordinator.socket, wire)
            self.assertEqual(replay, first)
            time.sleep(0.05)
            self.assertEqual(marker.read_text(), f"{literal}\n")
            self.assertEqual(
                self.server.text(
                    "display-message", "-p", "-t", pane,
                    "#{pane_pid}\t#{masil_pty_generation}",
                ).strip(),
                f"{first['pid']}\t{first['pty_generation']}",
            )
            self.assertEqual(
                self.server.text(
                    "list-panes", "-a", "-F", "#{pane_id}",
                ).splitlines(),
                panes_before,
            )
        finally:
            coordinator.close()

    def test_pane_launch_rejects_wrong_slot_stale_generation_and_live_target(self):
        coordinator = self.coordinator()
        try:
            inherited_pane = self.server.text(
                "split-window", "-d", "-E", "-P", "-F", "#{pane_id}",
                "-t", "main",
            ).strip()
            self.server.run(
                "set-option", "-w", "-t", inherited_pane,
                "@masil-restore-slot", "inherited-slot",
            )
            inherited = self.pane_launch_payload(
                coordinator, 0, "inherited-slot", inherited_pane,
                "inherited-slot", ["/bin/cat"],
            )
            self.assert_rejected(
                coordinator.request("guarded_action", **inherited),
                "restore_target_changed",
            )
            self.server.run(
                "set-option", "-wu", "-t", inherited_pane,
                "@masil-restore-slot",
            )

            wrong_slot_pane = self.empty_restore_pane("actual-slot")
            wrong_slot = self.pane_launch_payload(
                coordinator, 1, "wrong-slot", wrong_slot_pane,
                "expected-slot", ["/bin/cat"],
            )
            self.assert_rejected(
                coordinator.request("guarded_action", **wrong_slot),
                "restore_target_changed",
            )
            self.assertEqual(
                self.state(wrong_slot_pane)["target"]["pty_generation"],
                wrong_slot["target"]["pty_generation"],
            )

            stale_pane = self.empty_restore_pane("stale-slot")
            stale = self.pane_launch_payload(
                coordinator, 2, "stale-generation", stale_pane,
                "stale-slot", ["/bin/cat"],
            )
            stale["target"]["pty_generation"] = str(
                int(stale["target"]["pty_generation"]) + 1,
            )
            self.assert_rejected(
                coordinator.request("guarded_action", **stale),
                "pty_generation_changed",
            )

            live_pane = self.empty_restore_pane("live-slot")
            self.server.run("respawn-pane", "-t", live_pane, "/bin/cat")
            live_state = self.state(live_pane)
            live_pid = self.server.text(
                "display-message", "-p", "-t", live_pane, "#{pane_pid}",
            ).strip()
            live = self.pane_launch_payload(
                coordinator, 3, "live-target", live_pane,
                "live-slot", ["/bin/sh", "-c", "exit 77"], state=live_state,
            )
            self.assert_rejected(
                coordinator.request("guarded_action", **live),
                "restore_target_changed",
            )
            self.assertEqual(
                self.server.text(
                    "display-message", "-p", "-t", live_pane, "#{pane_pid}",
                ).strip(),
                live_pid,
            )
        finally:
            coordinator.close()

    def test_pane_launch_staged_spec_uses_existing_reserved_pane(self):
        coordinator = self.coordinator()
        try:
            pane = self.empty_restore_pane("staged-slot")
            before = self.state(pane)
            marker = self.server.path / "staged-pane-env"
            request = self.pane_launch_payload(
                coordinator, 0, "staged-pane", pane, "staged-slot",
                [
                    "/bin/sh", "-c",
                    'printf "%s" "$MASIL_STAGED_PANE" > "$1"; exec /bin/cat',
                    "masil-staged-pane", str(marker),
                ],
                env=[["MASIL_STAGED_PANE", "1"]], staged=True,
            )
            reply = coordinator.request("guarded_action", **request)
            self.assertEqual(reply["result"], "applied", reply)
            self.assertEqual(reply["pane_id"], pane, reply)
            self.assertEqual(
                int(reply["pty_generation"]),
                int(before["target"]["pty_generation"]) + 1,
                reply,
            )
            wait_for(marker.exists, message="staged pane launch command did not run")
            self.assertEqual(marker.read_text(), "1")
        finally:
            coordinator.close()

    def test_pane_launch_restore_slot_schema_is_mode_specific(self):
        coordinator = self.coordinator()
        try:
            pane = self.empty_restore_pane("schema-slot")
            missing = self.pane_launch_payload(
                coordinator, 0, "missing-slot", pane, "schema-slot", ["/bin/cat"],
            )
            del missing["action"]["restore_slot"]
            self.assert_code(
                coordinator.request("guarded_action", **missing), "invalid_action",
            )

            invalid = self.pane_launch_payload(
                coordinator, 0, "invalid-slot", pane, "schema-slot", ["/bin/cat"],
            )
            invalid["action"]["restore_slot"] = "bad/slot"
            self.assert_code(
                coordinator.request("guarded_action", **invalid), "invalid_action",
            )

            for mode in ("window", "split"):
                inappropriate = self.pane_launch_payload(
                    coordinator, 0, f"{mode}-slot", pane,
                    "schema-slot", ["/bin/cat"],
                )
                inappropriate["action"]["mode"] = mode
                self.assert_code(
                    coordinator.request("guarded_action", **inappropriate),
                    "invalid_action",
                )
        finally:
            coordinator.close()

    def test_ledger_query_list_retire_and_full_capacity(self):
        coordinator = self.coordinator()
        try:
            gap = self.payload(coordinator, 1, "gap", [], retain=False)
            self.assert_code(coordinator.request("guarded_action", **gap), "ticket_gap")
            first = self.payload(coordinator, 0, "listed", [])
            response = coordinator.request("guarded_action", **first)
            self.assertEqual(response["result"], "applied", response)
            ticket = first["dispatch_ticket"]
            boot = first["target"]["core_boot_id"]
            query = coordinator.request(
                "ledger_query", core_boot_id=boot, dispatch_ticket=ticket,
            )
            self.assertEqual(query["result"], "applied", query)
            listed = coordinator.request(
                "ledger_list", core_boot_id=boot, epoch=ticket["epoch"],
            )
            entry = next(item for item in listed["entries"] if item["operation_id"] == "listed")
            self.assertEqual(entry["operation_key_digest"], action_key_digest(first["operation_key"]))
            self.assertEqual(entry["operation_key"], first["operation_key"])
            self.assertEqual(listed["next_seq"], ticket["seq"])
            self.assertIs(listed["truncated"], False)

            mismatch = coordinator.request(
                "retire_receipt", core_boot_id=boot,
                operation_key=first["operation_key"], dispatch_ticket=ticket,
                result_digest="0" * 64, store_revision="1",
            )
            self.assert_code(mismatch, "retire_mismatch")
            self.assert_code(
                coordinator.request("ledger_query", core_boot_id="other-boot", dispatch_ticket=ticket),
                "boot_mismatch",
            )
            self.assert_code(
                coordinator.request("ledger_list", core_boot_id="other-boot", epoch=ticket["epoch"]),
                "boot_mismatch",
            )
            self.assert_code(
                coordinator.request(
                    "retire_receipt", core_boot_id="other-boot",
                    operation_key=first["operation_key"], dispatch_ticket=ticket,
                    result_digest=response["result_digest"], store_revision="1",
                ),
                "boot_mismatch",
            )
            query = coordinator.request(
                "ledger_query", core_boot_id=boot, dispatch_ticket=ticket,
            )
            self.assertEqual(query["result"], "applied", query)
            retired = coordinator.request(
                "retire_receipt", core_boot_id=boot, operation_key=first["operation_key"],
                dispatch_ticket=ticket, result_digest=response["result_digest"], store_revision="1",
            )
            self.assertIs(retired["retired"], True, retired)
            self.assert_code(
                coordinator.request("ledger_query", core_boot_id=boot, dispatch_ticket=ticket),
                "receipt_not_retained",
            )
        finally:
            coordinator.close()


    def test_ledger_full_then_retire_frees_a_slot(self):
        coordinator = self.coordinator()
        try:
            state = self.state()
            first_request: dict[str, object] | None = None
            first_reply: dict[str, Any] | None = None
            for sequence in range(2048):
                request = self.payload(coordinator, sequence, f"fill-{sequence}", [], state=state)
                reply = coordinator.request("guarded_action", **request)
                self.assertEqual(reply["result"], "applied", (sequence, reply))
                if sequence == 0:
                    first_request, first_reply = request, reply
            full = self.payload(coordinator, 2048, "full", [], state=state)
            self.assert_code(coordinator.request("guarded_action", **full), "ledger_full")
            assert first_request is not None and first_reply is not None
            retired = coordinator.request(
                "retire_receipt", core_boot_id=state["target"]["core_boot_id"],
                operation_key=first_request["operation_key"],
                dispatch_ticket=first_request["dispatch_ticket"],
                result_digest=first_reply["result_digest"], store_revision="2",
            )
            self.assertIs(retired["retired"], True, retired)
            after_free = self.payload(coordinator, 2049, "after-free", [], state=state)
            self.assertEqual(coordinator.request("guarded_action", **after_free)["result"], "applied")
        finally:
            coordinator.close()

    def test_ledger_list_paginates_retained_entries(self):
        coordinator = self.coordinator()
        try:
            state = self.state()
            for sequence in range(320):
                request = self.payload(
                    coordinator, sequence, f"page-{sequence}", [], state=state,
                )
                reply = coordinator.request("guarded_action", **request)
                self.assertEqual(reply["result"], "applied", (sequence, reply))

            after = None
            entries: list[dict[str, Any]] = []
            saw_truncated = False
            while True:
                fields: dict[str, object] = {
                    "core_boot_id": state["target"]["core_boot_id"],
                    "epoch": coordinator.hello["capabilities"]["dispatch_epoch"],
                }
                if after is not None:
                    fields["after_seq"] = after
                page = coordinator.request("ledger_list", **fields)
                self.assertEqual(page["kind"], "ledger_list", page)
                self.assertTrue(page["entries"], page)
                entries.extend(page["entries"])
                if not page["truncated"]:
                    self.assertEqual(page["next_seq"], entries[-1]["dispatch_ticket"]["seq"])
                    break
                saw_truncated = True
                after = page["next_seq"]

            self.assertTrue(saw_truncated)
            self.assertEqual(
                [entry["dispatch_ticket"]["seq"] for entry in entries],
                [str(sequence) for sequence in range(320)],
            )
            self.assertEqual(entries[0]["operation_key_digest"], action_key_digest(action_key("page-0")))
        finally:
            coordinator.close()

    def test_closed_epoch_query_list_retire_and_kill_pane(self):
        first = self.coordinator()
        initial = self.payload(first, 0, "old-epoch", [])
        try:
            reply = first.request("guarded_action", **initial)
            self.assertEqual(reply["result"], "applied")
            old_epoch = initial["dispatch_ticket"]["epoch"]
            boot = initial["target"]["core_boot_id"]
        finally:
            first.close()

        replacement = self.reconnect_coordinator()
        try:
            self.assertNotEqual(replacement.hello["capabilities"]["dispatch_epoch"], old_epoch)
            self.assert_code(replacement.request("guarded_action", **initial), "epoch_closed")
            not_applied = replacement.request(
                "ledger_query", core_boot_id=boot,
                dispatch_ticket={"epoch": old_epoch, "seq": "1"},
            )
            self.assertEqual(not_applied["result"], "not_applied", not_applied)
            listed = replacement.request(
                "ledger_list", core_boot_id=boot, epoch=old_epoch,
            )
            self.assertEqual([entry["operation_id"] for entry in listed["entries"]], ["old-epoch"])
            retired = replacement.request(
                "retire_receipt", core_boot_id=boot,
                operation_key=initial["operation_key"], dispatch_ticket=initial["dispatch_ticket"],
                result_digest=reply["result_digest"], store_revision="3",
            )
            self.assertIs(retired["retired"], True, retired)
            self.assert_code(
                replacement.request(
                    "ledger_query", core_boot_id=boot, dispatch_ticket=initial["dispatch_ticket"],
                ),
                "receipt_not_retained",
            )

            self.server.run("new-window", "-d", "-t", "main", "-n", "keep", "/bin/cat")
            kill = self.payload(replacement, 0, "kill-pane", [])
            kill["action"] = {"kind": "kill_pane"}
            self.assertEqual(replacement.request("guarded_action", **kill)["result"], "applied")
            wait_for(lambda: kill["target"]["pane_id"] not in self.server.text("list-panes", "-a", "-F", "#{pane_id}"))
        finally:
            replacement.close()

    def test_retained_epoch_survives_reconnects(self):
        first = self.coordinator()
        initial = self.payload(first, 0, "retained-first", [])
        reply = first.request("guarded_action", **initial)
        self.assertEqual(reply["result"], "applied", reply)
        boot = initial["target"]["core_boot_id"]
        first.close()

        for _ in range(9):
            peer = self.reconnect_coordinator()
            peer.close()

        current = self.reconnect_coordinator()
        try:
            query = current.request(
                "ledger_query", core_boot_id=boot, dispatch_ticket=initial["dispatch_ticket"],
            )
            self.assertEqual(query["result"], "applied", query)
            listed = current.request(
                "ledger_list", core_boot_id=boot, epoch=initial["dispatch_ticket"]["epoch"],
            )
            self.assertEqual([entry["operation_id"] for entry in listed["entries"]], ["retained-first"])
            retired = current.request(
                "retire_receipt", core_boot_id=boot,
                operation_key=initial["operation_key"], dispatch_ticket=initial["dispatch_ticket"],
                result_digest=reply["result_digest"], store_revision="4",
            )
            self.assertIs(retired["retired"], True, retired)
        finally:
            current.close()

    def test_retained_epochs_do_not_exhaust_coordinator(self):
        retained: list[tuple[dict[str, object], dict[str, Any]]] = []
        boot = ""
        for index in range(10):
            peer = self.coordinator() if index == 0 else self.reconnect_coordinator()
            try:
                request = self.payload(peer, 0, f"closed-{index}", [])
                reply = peer.request("guarded_action", **request)
                self.assertEqual(reply["result"], "applied", reply)
                retained.append((request, reply))
                boot = request["target"]["core_boot_id"]
            finally:
                peer.close()

        current = self.reconnect_coordinator()
        try:
            epochs = current.request("ledger_epochs", core_boot_id=boot)
            self.assertEqual(epochs["kind"], "ledger_epochs", epochs)
            self.assertEqual(
                [(item["epoch"], item["watermark"], item["retained"])
                 for item in epochs["epochs"]],
                [(str(index + 1), "1", "1") for index in range(10)] +
                [("11", "0", "0")],
            )
            first, first_reply = retained[0]
            query = current.request(
                "ledger_query", core_boot_id=boot,
                dispatch_ticket=first["dispatch_ticket"],
            )
            self.assertEqual(query["result"], "applied", query)
            retired = current.request(
                "retire_receipt", core_boot_id=boot,
                operation_key=first["operation_key"],
                dispatch_ticket=first["dispatch_ticket"],
                result_digest=first_reply["result_digest"], store_revision="5",
            )
            self.assertIs(retired["retired"], True, retired)
        finally:
            current.close()

    def test_extended_key_mode_sends_encoded_keys_like_send_keys(self):
        self.server.run("set-option", "-g", "extended-keys", "always")
        # The option applies to panes created after it is set.
        self.server.run("respawn-pane", "-k", "-t", "main", "/bin/cat")
        coordinator = self.coordinator()
        try:
            stock_pane = self.server.text(
                "new-window", "-d", "-P", "-F", "#{pane_id}", "/bin/cat",
            ).strip()
            for pane in ("main", stock_pane):
                wait_for(
                    lambda pane=pane: self.server.text(
                        "display-message", "-p", "-t", pane, "#{pane_key_mode}",
                    ).strip().startswith("Ext"),
                    message="extended keys were not enabled",
                )

            def stock_capture():
                return self.server.text(
                    "capture-pane", "-p", "-e", "-J", "-t", stock_pane, "-S", "-",
                )

            keys = ["X", "C-#", "Y"]
            request = self.payload(coordinator, 0, "extended", keys, retain=False)
            self.assertEqual(coordinator.request("guarded_action", **request)["result"], "applied")
            self.server.run("send-keys", "-t", stock_pane, *keys)
            wait_for(
                lambda: "Y" in self.capture() and "Y" in stock_capture(),
                message="extended keys did not reach both panes",
            )
            self.assertNotIn("C-#", stock_capture())
            self.assertEqual(self.capture(), stock_capture())
        finally:
            coordinator.close()

    def test_literal_key_fallback_and_real_pane_preconditions(self):
        coordinator = self.coordinator()
        try:
            stock_pane = self.server.text(
                "new-window", "-d", "-P", "-F", "#{pane_id}", "/bin/cat",
            ).strip()

            def stock_capture():
                return self.server.text(
                    "capture-pane", "-p", "-e", "-J", "-t", stock_pane, "-S", "-",
                )

            literal = self.payload(coordinator, 0, "literal-name", ["not-a-key-name"], retain=False)
            reply = coordinator.request("guarded_action", **literal)
            self.assertEqual(reply["result"], "applied", reply)
            self.server.run("send-keys", "-t", stock_pane, "not-a-key-name")
            wait_for(
                lambda: "not-a-key-name" in self.capture() and
                "not-a-key-name" in stock_capture(),
                message="literal key name did not reach both panes",
            )
            self.assertEqual(self.capture(), stock_capture())
            key_names = [
                "C-Space", "C-/", "C-2", "C-Up", "C-F5", "C-#", "C-BSpace",
                "C-a",
            ]
            key_forms = self.payload(
                coordinator, 1, "stock-key-forms", key_names, retain=False,
            )
            self.assertEqual(coordinator.request("guarded_action", **key_forms)["result"], "applied")
            self.server.run("send-keys", "-t", stock_pane, *key_names)
            wait_for(
                lambda: all(key in self.capture() and key in stock_capture()
                            for key in ("C-#", "C-BSpace")),
                message="control-key fallback did not reach both panes",
            )
            wait_for(
                lambda: self.capture() == stock_capture(),
                message="ledger key delivery differs from stock send-keys",
            )
            self.assertEqual(self.capture(), stock_capture())

            self.server.run("set-option", "-g", "remain-on-exit", "on")
            dead_pane = self.server.text(
                "new-window", "-d", "-P", "-F", "#{pane_id}",
                "/bin/sh -c 'exit 0'",
            ).strip()
            wait_for(
                lambda: self.server.text(
                    "display-message", "-p", "-t", dead_pane, "#{pane_dead}",
                ).strip() == "1",
                message="remain-on-exit pane did not become dead",
            )
            before = self.capture()
            dead = self.payload(
                coordinator, 2, "real-pane-dead", ["must-not-type"], retain=False,
                state=self.state(dead_pane, assert_live=False),
            )
            self.assert_rejected(coordinator.request("guarded_action", **dead), "pane_dead")
            self.assert_no_effect_after_server_sentinel(before, "pane-dead")

            self.server.run("select-pane", "-t", "main", "-d")
            wait_for(
                lambda: self.server.text(
                    "display-message", "-p", "-t", "main", "#{pane_input_off}",
                ).strip() == "1",
                message="select-pane -d did not disable pane input",
            )
            before = self.capture()
            input_off = self.payload(
                coordinator, 3, "real-input-off", ["must-not-type"], retain=False,
                state=self.state(assert_live=False),
            )
            self.assert_rejected(coordinator.request("guarded_action", **input_off), "input_off")
            self.server.run("select-pane", "-t", "main", "-e")
            self.assert_no_effect_after_server_sentinel(before, "input-off")
        finally:
            coordinator.close()

    def test_focus_exact_cross_session_membership_and_legacy_target(self):
        coordinator = self.coordinator()
        self.server.run("new-session", "-d", "-s", "other", "/bin/cat")
        self.server.run("link-window", "-s", "main:0", "-t", "other:4")
        with attached_client(self.server):
            try:
                client = self.client_state()
                exact = self.focus_target("other:4")
                reply = coordinator.request(
                    "guarded_action",
                    **self.focus_payload(coordinator, 0, "cross-session", exact, client),
                )
                self.assertEqual(reply["result"], "applied", reply)
                selected = self.client_state()
                self.assertEqual(selected["session_id"], exact["session_id"])
                self.assertEqual(selected["window_id"], exact["window_id"])
                self.assertEqual(selected["window_link_id"], exact["window_link_id"])

                legacy = self.focus_target("main:0", membership=False)
                reply = coordinator.request(
                    "guarded_action",
                    **self.focus_payload(
                        coordinator, 1, "legacy-pane-only", legacy, selected,
                    ),
                )
                self.assertEqual(reply["result"], "applied", reply)
                self.assertEqual(self.client_state()["pane_id"], legacy["pane_id"])
            finally:
                coordinator.close()

    def test_focus_duplicate_link_identity_changes_view_revision(self):
        coordinator = self.coordinator()
        self.server.run("link-window", "-s", "main:0", "-t", "main:4")
        with attached_client(self.server):
            try:
                first_link = self.focus_target("main:0")
                duplicate = self.focus_target("main:4")
                self.assertEqual(first_link["session_id"], duplicate["session_id"])
                self.assertEqual(first_link["window_id"], duplicate["window_id"])
                self.assertNotEqual(
                    first_link["window_link_id"], duplicate["window_link_id"],
                )

                attached = self.client_state()
                self.server.run(
                    "switch-client", "-c", attached["name"], "-t", "main:4",
                )
                wait_for(
                    lambda: self.client_state()["window_link_id"]
                    == duplicate["window_link_id"],
                    message="client did not select the duplicate winlink",
                )
                original = self.client_state()
                self.server.run(
                    "switch-client", "-c", original["name"], "-t", "main:0",
                )
                wait_for(
                    lambda: self.client_state()["window_link_id"]
                    == first_link["window_link_id"],
                    message="client did not select the first winlink",
                )
                changed = self.client_state()
                self.assertEqual(changed["session_id"], original["session_id"])
                self.assertEqual(changed["window_id"], original["window_id"])
                self.assertEqual(changed["pane_id"], original["pane_id"])
                self.assertGreater(int(changed["revision"]), int(original["revision"]))

                stale = self.focus_payload(
                    coordinator, 0, "stale-link-only", duplicate, changed,
                    revision=original["revision"],
                )
                self.assert_rejected(
                    coordinator.request("guarded_action", **stale), "view_changed",
                )
                after = self.client_state()
                self.assertEqual(after["window_link_id"], first_link["window_link_id"])
                self.assertEqual(after["revision"], changed["revision"])

                fresh = self.focus_payload(
                    coordinator, 1, "exact-duplicate", duplicate, after,
                )
                reply = coordinator.request("guarded_action", **fresh)
                self.assertEqual(reply["result"], "applied", reply)
                self.assertEqual(
                    self.client_state()["window_link_id"],
                    duplicate["window_link_id"],
                )
            finally:
                coordinator.close()

    def test_focus_grouped_move_preserves_peer_revision_and_membership(self):
        coordinator = self.coordinator()
        self.server.run("new-window", "-d", "-t", "main:1", "/bin/cat")
        self.server.run("new-session", "-d", "-s", "grouped", "-t", "main")
        main_target = self.focus_target("main:0")
        peer_target = self.focus_target("grouped:0")
        self.assertEqual(main_target["window_id"], peer_target["window_id"])
        self.assertNotEqual(
            main_target["window_link_id"], peer_target["window_link_id"],
        )
        with attached_client(self.server, "main") as (_, _, main_name):
            with attached_client(self.server, "grouped") as (_, _, peer_name):
                try:
                    main_before = self.client_state(main_name)
                    peer_before = self.client_state(peer_name)
                    self.server.run("move-window", "-s", "main:0", "-t", "main:2")

                    moved_main = self.focus_target("main:2")
                    moved_peer = self.focus_target("grouped:2")
                    self.assertEqual(
                        moved_main["window_link_id"],
                        main_target["window_link_id"],
                    )
                    self.assertEqual(
                        moved_peer["window_link_id"],
                        peer_target["window_link_id"],
                    )
                    main_after = self.client_state(main_name)
                    peer_after = self.client_state(peer_name)
                    self.assertEqual(main_after["revision"], main_before["revision"])
                    self.assertEqual(peer_after["revision"], peer_before["revision"])
                    self.assertEqual(
                        peer_after["window_link_id"],
                        peer_target["window_link_id"],
                    )

                    main_reply = coordinator.request(
                        "guarded_action",
                        **self.focus_payload(
                            coordinator, 0, "group-move-main", main_target,
                            main_before, revision=main_before["revision"],
                        ),
                    )
                    self.assertEqual(main_reply["result"], "applied", main_reply)
                    peer_reply = coordinator.request(
                        "guarded_action",
                        **self.focus_payload(
                            coordinator, 1, "group-move-peer", peer_target,
                            peer_before, revision=peer_before["revision"],
                        ),
                    )
                    self.assertEqual(peer_reply["result"], "applied", peer_reply)
                finally:
                    coordinator.close()

    def test_focus_membership_survives_preserving_moves_and_rejects_relink(self):
        coordinator = self.coordinator()
        self.server.run("new-window", "-d", "-t", "main", "-n", "guard", "/bin/cat")
        self.server.run("new-session", "-d", "-s", "other", "/bin/cat")
        original = self.focus_target("main:0")
        original_window = original["window_id"]
        original_link = original["window_link_id"]
        with attached_client(self.server):
            try:
                self.server.run("rename-window", "-t", "main:0", "renamed")
                before_move = self.client_state()
                self.server.run("move-window", "-s", "main:0", "-t", "main:5")
                moved = self.focus_target("main:5")
                self.assertEqual(moved["window_id"], original_window)
                self.assertEqual(moved["window_link_id"], original_link)
                after_move = self.client_state()
                self.assertEqual(after_move["revision"], before_move["revision"])
                self.assertEqual(after_move["window_link_id"], original_link)
                reply = coordinator.request(
                    "guarded_action",
                    **self.focus_payload(
                        coordinator, 0, "same-session-move", original, before_move,
                        revision=before_move["revision"],
                    ),
                )
                self.assertEqual(reply["result"], "applied", reply)

                self.server.run("move-window", "-s", "main:5", "-t", "other:5")
                before = self.client_state()
                absent = self.focus_payload(
                    coordinator, 1, "cross-session-absent", original, before,
                )
                self.assert_rejected(
                    coordinator.request("guarded_action", **absent), "window_unlinked",
                )
                self.assertEqual(self.client_state(), before)

                self.server.run("move-window", "-s", "other:5", "-t", "main:7")
                returned = self.focus_target("main:7")
                self.assertEqual(returned["window_link_id"], original_link)
                client = self.client_state()
                reply = coordinator.request(
                    "guarded_action",
                    **self.focus_payload(
                        coordinator, 2, "move-away-return", original, client,
                    ),
                )
                self.assertEqual(reply["result"], "applied", reply)

                self.server.run("link-window", "-s", "main:7", "-t", "other:7")
                self.server.run("unlink-window", "-t", "main:7")
                self.server.run("link-window", "-s", "other:7", "-t", "main:9")
                relinked = self.focus_target("main:9")
                self.assertEqual(relinked["window_id"], original_window)
                self.assertNotEqual(relinked["window_link_id"], original_link)
                before = self.client_state()
                stale_link = self.focus_payload(
                    coordinator, 3, "relinked-stale", original, before,
                )
                self.assert_rejected(
                    coordinator.request("guarded_action", **stale_link),
                    "window_unlinked",
                )
                self.assertEqual(self.client_state(), before)
            finally:
                coordinator.close()

    def test_focus_membership_target_schema_is_strict(self):
        coordinator = self.coordinator()
        with attached_client(self.server):
            try:
                client = self.client_state()
                valid = self.focus_target("main:0")
                malformed = [
                    {"session_id": valid["session_id"]},
                    {
                        "session_id": valid["session_id"],
                        "window_id": valid["window_id"],
                    },
                    {
                        "session_id": "@0",
                        "window_id": valid["window_id"],
                        "window_link_id": valid["window_link_id"],
                    },
                    {
                        "session_id": "$4294967296",
                        "window_id": valid["window_id"],
                        "window_link_id": valid["window_link_id"],
                    },
                    {
                        "session_id": valid["session_id"],
                        "window_id": "$0",
                        "window_link_id": valid["window_link_id"],
                    },
                    {
                        "session_id": valid["session_id"],
                        "window_id": "@4294967296",
                        "window_link_id": valid["window_link_id"],
                    },
                    {
                        "session_id": valid["session_id"],
                        "window_id": valid["window_id"],
                        "window_link_id": "@1",
                    },
                    {
                        "session_id": valid["session_id"],
                        "window_id": valid["window_id"],
                        "window_link_id": "l0",
                    },
                    {
                        "session_id": valid["session_id"],
                        "window_id": valid["window_id"],
                        "window_link_id": "l18446744073709551616",
                    },
                    {
                        "session_id": 0,
                        "window_id": valid["window_id"],
                        "window_link_id": valid["window_link_id"],
                    },
                ]
                for index, fields in enumerate(malformed):
                    with self.subTest(fields=fields):
                        target = {
                            key: value
                            for key, value in valid.items()
                            if key not in {"session_id", "window_id", "window_link_id"}
                        }
                        target.update(fields)
                        request = self.focus_payload(
                            coordinator, 0, f"invalid-membership-{index}", target, client,
                        )
                        self.assert_code(
                            coordinator.request("guarded_action", **request),
                            "invalid_target",
                        )

                ordinary = self.payload(
                    coordinator, 0, "nonfocus-membership", [], retain=False,
                )
                ordinary["target"].update(
                    session_id=valid["session_id"],
                    window_id=valid["window_id"],
                    window_link_id=valid["window_link_id"],
                )
                self.assert_code(
                    coordinator.request("guarded_action", **ordinary),
                    "invalid_target",
                )
            finally:
                coordinator.close()

    def test_sigusr1_rebinds_removed_default_directory_without_losing_peers(self):
        bridge = self.bridge
        peer = Peer(bridge)
        bridge.unlink()
        bridge.parent.rmdir()
        self.assertEqual(self.server.text("display-message", "-p", "#{masil_bridge_socket}").strip(), "")
        self.assertEqual(self.server.text("display-message", "-p", "#{masil_core_actions}").strip(), "1")
        assert self.server.server_pid is not None
        os.kill(self.server.server_pid, signal.SIGUSR1)
        wait_for(bridge.exists, message="SIGUSR1 did not restore bridge socket")
        try:
            self.assertEqual(self.server.text("display-message", "-p", "#{masil_bridge_socket}").strip(), str(bridge))
            self.assertEqual(self.server.text("display-message", "-p", "#{masil_core_actions}").strip(), "1")
            self.assertEqual(peer.request("stats")["kind"], "stats")
            restored = Peer(bridge)
            self.assertEqual(restored.hello["kind"], "hello")
        finally:
            peer.close()
            if "restored" in locals():
                restored.close()


if __name__ == "__main__":
    unittest.main()
