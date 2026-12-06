#!/usr/bin/env python3
"""Dynamic Picture-in-Picture & browser popup handler for MangoWM (BUG-17).

Mango evaluates static `window_rule` entries only when a window is first
mapped. Browser OAuth/login popups (Google Sign-In, for example) and some
Picture-in-Picture windows map with an empty or generic title ("Untitled",
"about:blank") and change it a few hundred milliseconds later.

This watcher follows two event streams at once, without polling:
`mmsg watch all-clients` (window snapshots) and `mmsg watch all-monitors`
(output geometry, cached). A PiP window seen before any monitor geometry is
known is remembered and positioned as soon as the geometry arrives.

One instance per Wayland session: a lock in the session's runtime directory.
With the Rust backend the daemon does this job and this watcher is not started.
"""

from __future__ import annotations

import fcntl
import json
import os
from pathlib import Path
import re
import selectors
import signal
import subprocess
import sys
import time
from typing import Any, Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))

PIP_RE = re.compile(
    r"^(?:picture[- ]in[- ]picture|imagem (?:em|na) imagem)$",
    re.IGNORECASE,
)

BROWSER_APPID_RE = re.compile(
    r"(?:helium|chromium|chrome|brave|firefox|zen|vivaldi|librewolf|floorp|waterfox|edge|opera)",
    re.IGNORECASE,
)

EXTENSION_POPUP_RE = re.compile(
    r"^(?:extension:|bitwarden|1password|keepass|metamask|rabby|phantom)",
    re.IGNORECASE,
)

OAUTH_POPUP_RE = re.compile(
    r"(?:"
    r"google accounts|contas do google|accounts\.google\.com|"
    r"sign in(?:\s*[-–—|]|$)|fazer login(?:\s*[-–—|]|$)|"
    r"log in(?:\s*[-–—|]|$)|entrar(?:\s*[-–—|]|$)|"
    r"\boauth\b|openid|single sign[- ]on|\bsso\b|"
    r"authorize(?:\s+application)?|autorizar|autenticar|authenticate|"
    r"sign in with|continue with|continuar com|"
    r"choose an account|escolha uma conta|"
    r"paypal|gov\.br"
    r")",
    re.IGNORECASE,
)

# Only float newly-created browser windows whose title switches to a login/OAuth
# popup shortly after opening, so navigating an existing main tab to Google login
# never floats the main browser window.
POPUP_MAX_AGE_SECONDS = 12.0

PIP_DEFAULT_W = 560
PIP_DEFAULT_H = 315
PIP_MARGIN_X = 16
PIP_MARGIN_Y = 16

POPUP_DEFAULT_W = 520
POPUP_DEFAULT_H = 680
EXT_POPUP_W = 420
EXT_POPUP_H = 600

MAX_LINE = 4 * 1024 * 1024  # a snapshot larger than this is a broken stream


def dispatch(action: str, client_id: int) -> None:
    try:
        subprocess.run(
            ["mmsg", "dispatch", action, f"client,{client_id}"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=2,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        pass


class PopupPipHandler:
    """Pure decision logic: feed it snapshots, it calls `dispatch`.

    `monitor_fn(name)` may override the monitor cache (tests, one-shot use);
    by default geometry comes from `update_monitors`.
    """

    def __init__(self, dispatch_fn: Callable[[str, int], None] = dispatch,
                 monitor_fn: Callable[[str], dict[str, Any] | None] | None = None) -> None:
        self.dispatch = dispatch_fn
        self.monitor_fn = monitor_fn
        self.monitors: list[dict[str, Any]] = []
        self.initialized = False
        self.initial_ids: set[int] = set()
        self.first_seen: dict[int, float] = {}
        self.handled_pip: set[int] = set()
        self.handled_popup: set[int] = set()
        # PiP windows waiting for monitor geometry: id -> monitor name.
        self.pending_move: dict[int, str] = {}

    # ---------- monitors ----------
    def update_monitors(self, monitors: list[dict[str, Any]]) -> None:
        self.monitors = [m for m in monitors if isinstance(m, dict)]
        for cid, name in list(self.pending_move.items()):
            mon = self.get_monitor(name)
            if mon:
                self.pending_move.pop(cid, None)
                self._move_pip(cid, mon)

    def get_monitor(self, monitor_name: str) -> dict[str, Any] | None:
        if self.monitor_fn is not None:
            return self.monitor_fn(monitor_name)
        for m in self.monitors:
            if m.get("name") == monitor_name:
                return m
        for m in self.monitors:
            if m.get("active"):
                return m
        return self.monitors[0] if self.monitors else None

    # ---------- clients ----------
    def process_snapshot(
        self, clients: list[dict[str, Any]], now: float | None = None
    ) -> None:
        if now is None:
            now = time.monotonic()

        active_ids: set[int] = set()
        appid_counts: dict[str, int] = {}
        for c in clients:
            if not isinstance(c, dict):
                continue
            cid = c.get("id")
            if isinstance(cid, int):
                active_ids.add(cid)
            appid = (c.get("appid") or "").lower()
            if appid:
                appid_counts[appid] = appid_counts.get(appid, 0) + 1

        if not self.initialized:
            self.initialized = True
            self.initial_ids = set(active_ids)
            for cid in active_ids:
                self.first_seen[cid] = now

        # Prune closed clients
        for cid in list(self.first_seen):
            if cid not in active_ids:
                self.first_seen.pop(cid, None)
                self.initial_ids.discard(cid)
                self.handled_pip.discard(cid)
                self.handled_popup.discard(cid)
                self.pending_move.pop(cid, None)

        for c in clients:
            if not isinstance(c, dict):
                continue
            cid = c.get("id")
            if not isinstance(cid, int):
                continue
            if cid not in self.first_seen:
                self.first_seen[cid] = now

            title = (c.get("title") or "").strip()
            appid = (c.get("appid") or "").strip()
            if not title:
                continue

            if PIP_RE.match(title):
                self._handle_pip(c, cid)
                continue

            if (
                cid not in self.handled_popup
                and cid not in self.initial_ids
                and (now - self.first_seen[cid]) <= POPUP_MAX_AGE_SECONDS
                and BROWSER_APPID_RE.search(appid)
                and appid_counts.get(appid.lower(), 0) >= 2
                and not c.get("is_floating")
                and not c.get("is_fullscreen")
                and not c.get("is_maximized")
            ):
                if EXTENSION_POPUP_RE.search(title):
                    self._handle_popup(c, cid, EXT_POPUP_W, EXT_POPUP_H)
                elif OAUTH_POPUP_RE.search(title):
                    self._handle_popup(c, cid, POPUP_DEFAULT_W, POPUP_DEFAULT_H)

    def _handle_pip(self, client: dict[str, Any], cid: int) -> None:
        if cid in self.handled_pip:
            return
        self.handled_pip.add(cid)

        was_tiled = not client.get("is_floating")
        if was_tiled:
            self.dispatch("togglefloating", cid)
        if not client.get("is_overlay"):
            self.dispatch("toggleoverlay", cid)
        if not client.get("is_global"):
            self.dispatch("toggleglobal", cid)

        width = int(client.get("width") or 0)
        height = int(client.get("height") or 0)
        if was_tiled or width > 900 or height > 600:
            self.dispatch(f"resizewin,{PIP_DEFAULT_W},{PIP_DEFAULT_H}", cid)
            name = client.get("monitor") or ""
            mon = self.get_monitor(name)
            if mon:
                self._move_pip(cid, mon)
            else:
                # No geometry yet (watcher just started): position on arrival.
                self.pending_move[cid] = name

    def _move_pip(self, cid: int, mon: dict[str, Any]) -> None:
        x = int(mon.get("x", 0)) + int(mon.get("width", 1920)) - PIP_DEFAULT_W - PIP_MARGIN_X
        y = int(mon.get("y", 0)) + int(mon.get("height", 1080)) - PIP_DEFAULT_H - PIP_MARGIN_Y
        self.dispatch(f"movewin,{x},{y}", cid)

    def _handle_popup(
        self, client: dict[str, Any], cid: int, width: int, height: int
    ) -> None:
        self.handled_popup.add(cid)
        self.dispatch("togglefloating", cid)
        self.dispatch(f"resizewin,{width},{height}", cid)
        self.dispatch("centerwin", cid)

    # ---------- stream payloads ----------
    def feed(self, payload: Any) -> None:
        if not isinstance(payload, dict):
            return
        monitors = payload.get("monitors")
        if isinstance(monitors, list):
            self.update_monitors(monitors)
        clients = payload.get("clients")
        if isinstance(clients, list):
            self.process_snapshot(clients)


class LineBuffer:
    """Bytes in, complete lines out; never blocks on a partial line."""

    def __init__(self) -> None:
        self.data = b""

    def push(self, chunk: bytes) -> list[str]:
        self.data += chunk
        *lines, self.data = self.data.split(b"\n")
        if len(self.data) > MAX_LINE:
            self.data = b""
        return [line.decode("utf-8", "replace").strip() for line in lines if line.strip()]


def acquire_lock() -> Any | None:
    """Single instance per Wayland session; None when another one runs."""
    import victoria_paths
    runtime = victoria_paths.runtime_dir()
    runtime.mkdir(mode=0o700, parents=True, exist_ok=True)
    handle = open(runtime / "pip-watcher.lock", "w")
    try:
        fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        handle.close()
        return None
    os.set_inheritable(handle.fileno(), False)
    return handle


def run_forever(command: Callable[[str], list[str]] = lambda what: ["mmsg", "watch", what]) -> None:
    running = True
    procs: list[subprocess.Popen[bytes]] = []

    def stop(*_args: Any) -> None:
        nonlocal running
        running = False
        for proc in procs:
            if proc.poll() is None:
                proc.terminate()

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)

    while running:
        handler = PopupPipHandler()
        selector = selectors.DefaultSelector()
        procs = []
        try:
            # Monitors first, so geometry is usually cached before the first PiP.
            for what in ("all-monitors", "all-clients"):
                proc = subprocess.Popen(command(what), stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                        stdin=subprocess.DEVNULL, close_fds=True)
                assert proc.stdout is not None
                os.set_blocking(proc.stdout.fileno(), False)
                procs.append(proc)
                selector.register(proc.stdout, selectors.EVENT_READ, LineBuffer())
            open_streams = len(procs)
            while running and open_streams == len(procs):
                for key, _events in selector.select(timeout=5):
                    try:
                        chunk = os.read(key.fileobj.fileno(), 65536)
                    except BlockingIOError:
                        continue
                    if not chunk:
                        # One stream ended (mmsg restarted, compositor gone): restart both.
                        selector.unregister(key.fileobj)
                        open_streams -= 1
                        continue
                    for line in key.data.push(chunk):
                        try:
                            handler.feed(json.loads(line))
                        except ValueError:
                            continue
        except (OSError, subprocess.SubprocessError):
            pass
        finally:
            selector.close()
            for proc in procs:
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=2)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait()
            procs = []
        if running:
            time.sleep(1.0)


def main() -> int:
    lock = acquire_lock()
    if lock is None:
        return 0  # another watcher serves this session
    try:
        run_forever()
    finally:
        lock.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
