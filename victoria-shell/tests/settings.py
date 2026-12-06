"""victoria-settings and the wallpaper picker in an isolated two-output Mango.

The configuration root is a staged copy of this checkout under Git, so the
test proves that Apply only writes ignored files under local/. A fake `awww`
and a fake Wallust hook record their argv. Screenshots (grim) of every page
on both scales go to --screens for visual inspection; --perf measures opening
latency (p50/p95) and PSS/USS of the running client.
"""
import argparse
import contextlib
import json
import math
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
REPO = ROOT.parent
sys.path.insert(0, str(HERE))
from panels import Client, terminate, until  # noqa: E402

TABS = ("profile", "appearance", "bar", "notifications", "input", "idle", "setup", "shortcuts", "health")


def stage_config(target, home, palette=None):
    """The runtime tree the installer would deploy, without touching HOME."""
    code = ("import sys; sys.path.insert(0, sys.argv[1]); import deploy; "
            "deploy.stage(sys.argv[2], config_only=False, include_local=False)")
    subprocess.run([sys.executable, "-c", code, str(REPO / "installer"), str(target)],
                   env=dict(os.environ, HOME=str(home)), check=True, capture_output=True, timeout=60)
    local = target / "local"
    local.mkdir(exist_ok=True)
    shutil.copy(ROOT / "fixtures/settings-v1.json", local / "settings.json")
    for name in ("custom.conf", "env.conf", "performance.conf", "monitor.conf"):
        (local / name).write_text("# Personal overrides; preserved by the installer.\n")
    hook = target / "scripts/wallust-reload.sh"
    hook.write_text('#!/bin/sh\nprintf "%s\\n" "$@" >> "$VICTORIA_TEST_LOG/wallust.log"\n')
    hook.chmod(0o755)
    if palette:
        shutil.copy(palette, target / "waybar/colors.css")
    (target / ".gitignore").write_text("local/\n__pycache__/\n")
    git = ["git", "-C", str(target), "-c", "user.name=t", "-c", "user.email=t@localhost"]
    subprocess.run(git + ["init", "-q"], check=True)
    subprocess.run(git + ["add", "-A"], check=True)
    subprocess.run(git + ["commit", "-qm", "staged"], check=True)


def porcelain(target):
    return subprocess.run(["git", "-C", str(target), "status", "--porcelain", "--untracked-files=all"],
                          capture_output=True, text=True, check=True).stdout


def memory(pid):
    """PSS and USS (kB) of a live process."""
    fields = {}
    for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines()[1:]:
        key, value = line.split(":", 1)
        fields[key] = int(value.split()[0])
    return fields["Pss"], fields.get("Private_Clean", 0) + fields.get("Private_Dirty", 0)


def run(args, root, stack):
    env = os.environ.copy()
    for key in ["DISPLAY", "WAYLAND_DISPLAY", "VICTORIA_SOCKET", "MANGO_INSTANCE_SIGNATURE"]:
        env.pop(key, None)
    dirs = {k: root / k for k in ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_RUNTIME_DIR",
                                  "XDG_CACHE_HOME", "XDG_STATE_HOME", "VICTORIA_STATE_DIR")}
    for p in dirs.values():
        p.mkdir(mode=0o700)
    env.update({k: str(p) for k, p in dirs.items()})
    config_root = root / "mango"
    stage_config(config_root, dirs["HOME"], args.palette)
    logs = root / "logs"
    logs.mkdir()
    shutil.copy(ROOT / "fixtures/quick-v1.json", dirs["VICTORIA_STATE_DIR"] / "quick.json")
    fake = root / "fake-bin"
    fake.mkdir()
    (fake / "awww").write_text(
        '#!/usr/bin/env python3\nimport json, os, sys\n'
        'open(os.environ["VICTORIA_TEST_LOG"] + "/awww.log", "a").write(json.dumps(sys.argv[1:]) + "\\n")\n')
    (fake / "awww").chmod(0o755)
    env.update(WLR_BACKENDS="headless", WLR_HEADLESS_OUTPUTS="2", LIBGL_ALWAYS_SOFTWARE="1",
               XDG_SEAT="seat0", VICTORIA_PANEL_TRACE=str(root / "frames"), XDG_CURRENT_DESKTOP="Mango",
               VICTORIA_CONFIG_ROOT=str(config_root), VICTORIA_TEST_LOG=str(logs), USER="victoria",
               PATH=f"{fake}:{env['PATH']}")
    walls = dirs["HOME"] / "Pictures/Wallpapers"
    walls.mkdir(parents=True)
    from PIL import Image, ImageDraw
    names = ["Pôr do sol na praia.png", "Noite estrelada (2).jpg", "aurora.webp", "café com leite.png", "zz last.png"]
    for i, name in enumerate(names):
        im = Image.new("RGB", (1920, 1080), (40 + 40 * i, 60, 120 - 15 * i))
        draw = ImageDraw.Draw(im)
        draw.ellipse((600, 200, 1320, 920), fill=(230, 170 - 20 * i, 120 + 25 * i))
        draw.rectangle((0, 760, 1920, 1080), fill=(20, 30 + 20 * i, 60))
        im.save(walls / name)
    (walls / "notes.txt").write_text("not an image")
    config = root / "mango.conf"
    signature = root / "mango-signature"
    export_signature = root / "mango-env"
    export_signature.write_text(f'#!/bin/sh\nprintenv MANGO_INSTANCE_SIGNATURE > "{signature}"\n')
    export_signature.chmod(0o755)
    config.write_text(f"animations=0\nlayer_animations=0\nshadows=0\nblur=0\nexec_once={export_signature}\n")

    def command(argv, **kw):
        return subprocess.run(argv, env=env, check=True, capture_output=True, timeout=20, **kw)

    def start(argv, name):
        log = stack.enter_context((root / f"{name}.log").open("w"))
        p = subprocess.Popen(argv, env=env, stdout=log, stderr=log)
        stack.callback(terminate, p)
        return p

    bin_dir = Path(args.bin).resolve()
    # Migration first, as the installer does.
    command([bin_dir / "victoria-settings", "--migrate"])
    mango = start(["mango", "-c", str(config)], "mango")
    display = until(lambda: next((p for p in dirs["XDG_RUNTIME_DIR"].glob("wayland-*") if p.is_socket()), None),
                    "Mango display")
    env["WAYLAND_DISPLAY"] = display.name
    env["MANGO_INSTANCE_SIGNATURE"] = until(
        lambda: signature.read_text().strip() if signature.exists() else None, "isolated Mango IPC")
    outputs = sorted(v["name"] for v in json.loads(command(["wlr-randr", "--json"]).stdout))
    assert len(outputs) == 2 and mango.poll() is None, outputs
    scales = {}
    for i, name in enumerate(outputs):
        scales[name] = "1.333333" if i == 0 else "1"
        command(["wlr-randr", "--output", name, "--custom-mode", "1440x1000@180Hz",
                 "--scale", scales[name], "--pos", f"{1080 * i},0"])
    daemon = start([bin_dir / "victoria-daemon"], "daemon")
    sock = dirs["XDG_RUNTIME_DIR"] / "victoria" / display.name / "daemon.sock"
    until(sock.exists, "daemon socket")
    client = Client(sock, env)
    stack.callback(client.close)
    until(lambda: client.call("status")["ready"], "bar readiness")
    # One virtual keyboard for the whole run: removing the last keyboard is a
    # real wl_keyboard.leave in Mango, which closes the client.
    bundled = ROOT / "target/panel-test-tools/usr/bin/wtype"
    key = os.environ.get("WTYPE") or shutil.which("wtype") or (str(bundled) if bundled.is_file() else None)
    if not key:
        raise RuntimeError("wtype is required")
    holder = subprocess.Popen([key, "-s", "86400000"], env=env)
    stack.callback(terminate, holder)
    time.sleep(.3)

    def press(*keys):
        command([key, "-d", "30", *keys])
        time.sleep(.25)

    frames = root / "frames"
    phases = []

    def open_panel(kind, output, **options):
        start_ns = time.monotonic_ns()
        pid = client.call("panel.open", kind=kind, output=output, **options)["pid"]

        def presented():
            if not Path(f"/proc/{pid}").exists():
                raise RuntimeError(f"{kind} exited before presenting: " + (root / "daemon.log").read_text()[-1500:])
            if not frames.exists():
                return None
            records = {k: int(t) for p, k, t in (line.split() for line in frames.read_text().splitlines())
                       if p == str(pid)}
            return records if "presented" in records else None
        records = until(presented, f"{kind} presentation")
        if "started" in records:
            phases.append(((records["started"] - start_ns) / 1e6, (records["commit"] - records["started"]) / 1e6))
        return pid, (records["commit"] - start_ns) / 1e6, (records["presented"] - start_ns) / 1e6

    def shot(name, output):
        if args.screens:
            time.sleep(.3)
            command(["grim", "-s", scales[output], "-o", output, str(args.screens / f"{name}-{output}.png")])

    def closed(pid, what):
        until(lambda: not Path(f"/proc/{pid}").exists(), what)

    settings_path = config_root / "local/settings.json"
    if args.perf:
        samples, rss = [], []
        for i in range(30):
            output = outputs[i % 2]
            pid, commit, present = open_panel("settings", output, view="bar")
            samples.append((commit, present))
            if i < 4:
                rss.append(memory(pid))
            client.call("panel.close", kind="settings")
            closed(pid, "settings close")
        for i in range(10):
            pid, commit, present = open_panel("wallpaper", outputs[i % 2])
            time.sleep(.2)
            if i == 0:
                rss.append(memory(pid))
            client.call("panel.close", kind="wallpaper")
            closed(pid, "wallpaper close")
        presents = sorted(s[1] for s in samples)
        commits = sorted(s[0] for s in samples)
        result = dict(
            commit_p50=statistics.median(commits), commit_p95=commits[math.ceil(.95 * len(commits)) - 1],
            present_p50=statistics.median(presents), present_p95=presents[math.ceil(.95 * len(presents)) - 1],
            pss_kb=max(r[0] for r in rss), uss_kb=max(r[1] for r in rss),
            spawn_p50=statistics.median(p[0] for p in phases) if phases else None,
            main_to_commit_p50=statistics.median(p[1] for p in phases) if phases else None)
        print(json.dumps(result))
        if args.timings:
            args.timings.write_text(json.dumps(result, indent=2) + "\n")
        return

    # 1. Every page on both scales (visual gate).
    for output in outputs:
        for tab in TABS:
            pid, _, _ = open_panel("settings", output, view=tab)
            shot(f"settings-{tab}", output)
            client.call("panel.close", kind="settings")
            closed(pid, f"{tab} close")
    before = settings_path.read_bytes()

    # 2. Bar Builder by keyboard: MPRIS off, first Left chip to Center, Ctrl+S.
    migrated = json.loads(before)
    first_left = migrated["bar_layout"]["left"][0]["id"]
    revision = client.call("get", topics=["config"])["config"]["revision"]
    out0 = outputs[0]
    pid, _, _ = open_panel("settings", out0, view="bar")
    press("-k", "Tab", "-k", "Tab", "-k", "Tab", "-k", "space")       # Media (MPRIS) off
    press("-k", "Tab", "-k", "space", "-k", "Right")                    # reorder → Center
    shot("settings-bar-reorder", out0)
    press("-k", "Return")
    shot("settings-bar-edited", out0)
    press("-M", "ctrl", "-k", "s", "-m", "ctrl")
    until(lambda: client.call("get", topics=["config"])["config"]["revision"] > revision, "Apply (bar)", 10)
    saved = json.loads(settings_path.read_text())
    assert saved["enable_mpris"] is False, saved["enable_mpris"]
    assert first_left in [c["id"] for c in saved["bar_layout"]["center"]], saved["bar_layout"]
    assert first_left not in [c["id"] for c in saved["bar_layout"]["left"]]
    assert all(not c["enabled"] for z in ("left", "center", "right") for c in saved["bar_layout"][z]
               if c["module"] == "mpris"), "MPRIS chips follow the switch"
    status = client.call("status")
    assert status["collectors"]["mpris"]["consumers"] == 0 and not status["collectors"]["mpris"]["active"], status["collectors"]["mpris"]
    shot("settings-bar-applied", out0)
    assert Path(f"/proc/{pid}").exists(), "Apply keeps the window open"
    press("-k", "Escape")
    closed(pid, "close after Apply (clean draft)")
    assert porcelain(config_root) == "", porcelain(config_root)

    # 3. Dirty draft: Esc asks Save/Discard/Cancel; Cancel keeps it, Discard drops it.
    out1 = outputs[1]
    before = settings_path.read_bytes()
    pid, _, _ = open_panel("settings", out1, view="appearance")
    press("-k", "Tab", "-k", "Right", "-k", "Escape")
    shot("settings-confirm", out1)
    press("-k", "Escape")                                                # Cancel
    assert Path(f"/proc/{pid}").exists(), "Cancel keeps the window"
    press("-k", "Escape", "-M", "shift", "-k", "Tab", "-m", "shift", "-k", "Return")   # Discard
    closed(pid, "Discard closes")
    assert settings_path.read_bytes() == before, "Discard saves nothing"

    # 4. A compositor value: new generation validated by mango -p, Git clean.
    current_before = os.readlink(config_root / "local/current") if (config_root / "local/current").is_symlink() else None
    gaps = saved.get("gaps", 8)
    pid, _, _ = open_panel("settings", out1, view="appearance")
    press("-k", "Tab", "-k", "Tab", "-k", "Right", "-M", "ctrl", "-k", "s", "-m", "ctrl")
    until(lambda: json.loads(settings_path.read_text()).get("gaps") == gaps + 1, "Apply (gaps)", 15)
    current = os.readlink(config_root / "local/current")
    assert current != current_before and current.startswith("generations/r"), current
    appearance = (config_root / "local/current/appearance.conf").read_text()
    assert f"gappih={gaps + 1}" in appearance or f"gaps={gaps + 1}" in appearance or str(gaps + 1) in appearance, appearance
    shot("settings-appearance-applied", out1)
    press("-k", "Escape")
    closed(pid, "close after Apply (gaps)")
    assert porcelain(config_root) == "", porcelain(config_root)
    assert not list((config_root / "local").rglob("*.tmp*")) and not list((config_root / "local").glob(".staging-*"))

    # 5. Wallpaper picker: names with spaces and accents, clean cancel, argv apply.
    for output in outputs:
        pid, _, _ = open_panel("wallpaper", output)
        time.sleep(1.2)
        shot("wallpaper", output)
        press("-k", "Escape")
        closed(pid, "wallpaper cancel")
    assert not (logs / "awww.log").exists(), "cancel applies nothing"
    pid, _, _ = open_panel("wallpaper", out1)
    time.sleep(.4)
    press("-k", "Right", "-k", "Return")
    closed(pid, "wallpaper apply")
    ordered = sorted(names, key=lambda n: (n.lower(), n))
    chosen = str(walls / ordered[1])
    argv = json.loads((logs / "awww.log").read_text().splitlines()[0])
    assert argv[:4] == ["img", "--outputs", out1, chosen], argv
    assert (logs / "wallust.log").read_text().splitlines() == [chosen]
    thumbs = dirs["XDG_CACHE_HOME"] / "victoria/wallpaper-thumbs"
    assert (thumbs.stat().st_mode & 0o777) == 0o700 and len(list(thumbs.glob("*.png"))) == len(names)
    assert porcelain(config_root) == ""
    assert daemon.poll() is None and mango.poll() is None
    print(f"settings GUI: {len(TABS) * 2} pages captured; bar reorder, MPRIS off, confirm, generation and wallpaper ok")


if __name__ == "__main__":
    if "--private-bus" not in sys.argv:
        with tempfile.TemporaryDirectory(prefix="victoria-settings-bus-") as bus_home:
            env = dict(os.environ, HOME=bus_home, GIO_USE_VFS="local")
            for k, sub in [("XDG_RUNTIME_DIR", "run"), ("XDG_CACHE_HOME", "cache"), ("XDG_CONFIG_HOME", "config"),
                           ("XDG_DATA_HOME", "data"), ("XDG_STATE_HOME", "state")]:
                directory = Path(bus_home) / sub
                directory.mkdir(mode=0o700)
                env[k] = str(directory)
            sys.exit(subprocess.run(["dbus-run-session", "--", sys.executable, __file__, "--private-bus", *sys.argv[1:]],
                                    env=env).returncode)
    parser = argparse.ArgumentParser()
    parser.add_argument("--private-bus", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--bin", default=str(ROOT / "target/release"))
    parser.add_argument("--screens", type=Path)
    parser.add_argument("--palette", type=Path, help="waybar-colors.css used as the Wallust palette")
    parser.add_argument("--perf", action="store_true")
    parser.add_argument("--timings", type=Path)
    args = parser.parse_args()
    if args.screens:
        args.screens.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="victoria-settings-", ignore_cleanup_errors=True) as tmp, contextlib.ExitStack() as stack:
        root = Path(tmp)
        try:
            run(args, root, stack)
        except Exception:
            for log in sorted(root.glob("*.log")):
                print(log.name, log.read_text(errors="replace")[-2500:])
            raise
