"""Exercise real layer-shell clients in an isolated two-output Mango session."""
import argparse
import contextlib
import json
import math
import os
from pathlib import Path
import socket
import statistics
import sys
import shutil
import hashlib
import threading
import socketserver
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
KINDS = ("control", "mixer", "calendar", "launcher", "clipboard", "tray", "media")


def until(callback, description, seconds=5):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = callback()
        if value:
            return value
        time.sleep(.003)
    raise RuntimeError(f"Timed out waiting for {description}")


class Client:
    def __init__(self, path, env):
        self.s = socket.socket(socket.AF_UNIX)
        self.s.settimeout(3)
        self.s.connect(str(path))
        self.file = self.s.makefile("rwb")
        self.id = 0
        self.call("hello", role="test", display=env["WAYLAND_DISPLAY"])

    def call(self, op, **args):
        self.id += 1
        self.file.write(json.dumps(dict(v=1, id=self.id, op=op, args=args)).encode() + b"\n")
        self.file.flush()
        reply = json.loads(self.file.readline())
        assert reply.get("ok"), reply
        return reply["result"]

    def close(self):
        self.file.close()
        self.s.close()


def terminate(p):
    if p.poll() is None:
        p.terminate()
        try:
            p.wait(timeout=3)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()


def run(args, root, stack):
    env = os.environ.copy()
    for key in ["DISPLAY", "WAYLAND_DISPLAY", "VICTORIA_SOCKET", "PIPEWIRE_REMOTE", "PULSE_SERVER", "MANGO_INSTANCE_SIGNATURE"]:
        env.pop(key, None)
    dirs = {k: root / k for k in ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_RUNTIME_DIR",
                                       "XDG_CACHE_HOME", "XDG_STATE_HOME", "VICTORIA_STATE_DIR", "VICTORIA_CONFIG_ROOT")}
    for p in dirs.values():
        p.mkdir(mode=0o700)
    env.update({k: str(p) for k, p in dirs.items()})
    env.update(WLR_BACKENDS="headless", WLR_HEADLESS_OUTPUTS="2", LIBGL_ALWAYS_SOFTWARE="1",
               DBUS_SYSTEM_BUS_ADDRESS=env["DBUS_SESSION_BUS_ADDRESS"], XDG_SEAT="seat0",
               VICTORIA_PANEL_TRACE=str(root/"frames"), XDG_CURRENT_DESKTOP="Mango")
    # Never let the isolated script inherit a path to the user's cliphist DB.
    env["CLIPHIST_DB_PATH"] = str(dirs["XDG_CACHE_HOME"]/"cliphist/db")
    local = dirs["VICTORIA_CONFIG_ROOT"] / "local"
    local.mkdir()
    (local/"settings.json").write_text(json.dumps({"enable_mpris": True, "show_visualizer": False, "show_tray": True}))
    if args.palette:
        (local/"current").mkdir()
        shutil.copy(args.palette, local/"current"/"waybar-colors.css")
    config = root / "mango.conf"
    signature = root / "mango-signature"
    export_signature = root / "mango-env"
    export_signature.write_text(f'#!/bin/sh\nprintenv MANGO_INSTANCE_SIGNATURE > "{signature}"\n')
    export_signature.chmod(0o755)
    config.write_text(f"animations=0\nlayer_animations=0\nshadows=0\nblur=0\nexec_once={export_signature}\n")
    def command(argv, **kw):
        return subprocess.run(argv, env=env, check=True, capture_output=True, timeout=10, **kw)
    def start(argv, name):
        log = stack.enter_context((root/f"{name}.log").open("w"))
        p = subprocess.Popen(argv, env=env, stdout=log, stderr=log)
        stack.callback(terminate, p)
        return p
    bin_dir = Path(args.bin).resolve()
    mango = start(["mango", "-c", str(config)], "mango")
    display = until(lambda: next((p for p in dirs["XDG_RUNTIME_DIR"].glob("wayland-*") if p.is_socket()), None), "Mango display")
    env["WAYLAND_DISPLAY"] = display.name
    env["MANGO_INSTANCE_SIGNATURE"] = until(
        lambda: signature.read_text().strip() if signature.exists() else None, "isolated Mango IPC")
    assert set(d["name"] for d in json.loads(command(["mmsg","get","all-monitors"]).stdout)["monitors"]) == {"HEADLESS-1", "HEADLESS-2"}
    outputs = sorted(v["name"] for v in json.loads(command(["wlr-randr", "--json"]).stdout))
    assert len(outputs) == 2 and mango.poll() is None, outputs
    for i, name in enumerate(outputs):
        command(["wlr-randr", "--output", name, "--custom-mode", "1440x1000@180Hz",
                 "--scale", "1.333333" if i == 0 else "1", "--pos", f"{1080*i},0"])
    for text in (b"Victoria clipboard", "Texto em português\nSegunda linha".encode()):
        command(["cliphist", "store"], input=text)
    # Isolated PipeWire/Pulse graph. Disable all hardware monitors.
    profile=dirs["XDG_CONFIG_HOME"]/"wireplumber/wireplumber.conf.d"
    profile.mkdir(parents=True)
    (profile/"test.conf").write_text("wireplumber.profiles = { main = { hardware.audio = disabled hardware.bluetooth = disabled hardware.video-capture = disabled } }")
    env["PULSE_SERVER"]="unix:"+str(dirs["XDG_RUNTIME_DIR"]/"pulse/native")
    start(["pipewire"], "pw")
    until((dirs["XDG_RUNTIME_DIR"]/"pipewire-0").is_socket,"private PipeWire")
    start(["wireplumber"], "wp")
    start(["pipewire-pulse"], "pulse")
    until((dirs["XDG_RUNTIME_DIR"]/"pulse/native").is_socket,"private Pulse")
    command(["pactl","load-module","module-null-sink","sink_name=speakers","sink_properties=device.description=Speakers"])
    module=command(["pactl","load-module","module-null-sink","sink_name=headphones","sink_properties=device.description=Headphones"]).stdout.decode().strip()
    for name,parent in [("mic","speakers"),("usb","headphones")]:
        command(["pactl","load-module","module-remap-source","source_name="+name,"master="+parent+".monitor","source_properties=device.description="+name])
    start(["pacat","--playback","--device=speakers","--client-name=Victoria","/dev/zero"],"playback")
    start(["pacat","--record","--device=mic","--client-name=Studio","/dev/null"],"capture")
    from PIL import Image, ImageDraw
    im=Image.new("RGB",(180,180),"#603f64")
    ImageDraw.Draw(im).ellipse((32,32,148,148),fill="#d9a8c8")
    im.save(root/"album.png")
    env["USER"] = "Victoria"
    avatar = dirs["XDG_CACHE_HOME"] / "victoria/face-round.png"
    avatar.parent.mkdir()
    face = Image.new("RGBA", (64, 64))
    draw = ImageDraw.Draw(face)
    draw.ellipse((0, 0, 63, 63), fill="#603f64")
    draw.ellipse((21, 10, 43, 32), fill="#e2bfd2")
    draw.ellipse((11, 35, 53, 61), fill="#e2bfd2")
    face.save(avatar)
    im.save(root / "album.webp", lossless=True)
    if not args.perf:
        applications = dirs["XDG_DATA_HOME"] / "applications"
        applications.mkdir()
        helper = root / "desktop-args.py"
        helper.write_text("import json,sys\nfrom pathlib import Path\nPath(sys.argv[1]).write_text(json.dumps(sys.argv[2:]))\n")
        (applications / "victoriaunique.desktop").write_text(
            "[Desktop Entry]\nType=Application\nName=VictóriaUnique\nOnlyShowIn=Mango;\n"
            f'Exec="{sys.executable}" "{helper}" "{root / "desktop-args"}" "two words" %U %%\n')
    start([sys.executable,Path(__file__).with_name("panel_services.py"),root],"services")
    until((root/"services.ready").exists,"fixture services")
    # Preserve the recorder's diagnostics even though the daemon detaches child stdio.
    helpers = root / "test-bin"
    helpers.mkdir()
    recorder_log = helpers / "wf-recorder"
    recorder_log.write_text('#!/bin/sh\nexec "$VICTORIA_TEST_WF_RECORDER" "$@" >"$VICTORIA_TEST_WF_LOG" 2>&1\n')
    recorder_log.chmod(0o755)
    env.update(VICTORIA_TEST_WF_RECORDER=shutil.which("wf-recorder") or "wf-recorder",
               VICTORIA_TEST_WF_LOG=str(root / "recorder.log"), PATH=str(helpers) + ":" + env["PATH"])
    daemon = start([bin_dir/"victoria-daemon"], "daemon")
    sock = dirs["XDG_RUNTIME_DIR"]/"victoria"/display.name/"daemon.sock"
    until(sock.exists, "daemon socket")
    client = Client(sock, env)
    stack.callback(client.close)
    until(lambda: client.call("status")["ready"], "bar readiness")
    status = client.call("status")
    assert sorted(o["scale120"] for o in status["outputs"]) == [120, 160], status["outputs"]
    command(["notify-send", "-t", "500", "Victoria", "Panel acceptance test"])
    time.sleep(.6)
    key = os.environ.get("WTYPE",shutil.which("wtype"))
    def press(*args):
        command([key,"-s","40",*args])
    def wait_open(kind, **options):
        pid=client.call("panel.open",kind=kind,output=outputs[0], **options)["pid"]
        until(lambda:(root/"frames").exists() and f"{pid} presented " in (root/"frames").read_text(),"mapped "+kind)
        return Path(f"/proc/{pid}")
    if not args.perf:
        client.call("service.lease", topic="tray", on=True)
        item = until(lambda: next(iter(client.call("get", topics=["tray"])["tray"]), None), "SNI registration")
        assert item["menu"] == "/Menu", item
        layout = client.call("tray.menu", service=item["service"], path=item["menu"], item=0, event="about-to-show")["layout"]
        assert [row["id"] for row in layout["children"]] == [1, 2, 3], layout
        client.call("service.lease", topic="tray", on=False)
        if not key:
            raise RuntimeError("wtype is required for the interactive acceptance tests")
        proc=wait_open("control")
        until(lambda:any("audio" in p["leases"] for p in client.call("status")["server"]["peers"]),"panel audio lease")
        def get_audio(): return client.call("get",topics=["audio"])["audio"]
        until(lambda:get_audio()["sink_inputs"] and get_audio()["source_outputs"],"playback and capture streams")
        for plural,target,name,streams in [("sinks","sink","headphones","sink_inputs"),("sources","source","usb","source_outputs")]:
            idx=next(d["index"] for d in get_audio()[plural] if d["name"]==name)
            assert client.call("audio.default",target=target,id=idx)["moved_failed"]==[]
            until(lambda:all(s["device"]==idx for s in get_audio()[streams] if s["app"] in ("Victoria","Studio")) and any(d["default"] and d["index"]==idx for d in get_audio()[plural]),"stream migration")
        log=root/"services.log"
        def scanlog(): return log.read_text().splitlines() if log.exists() else []
        assert not any(x=="scan" or x.startswith("start ") for x in scanlog())
        # Keep one virtual keyboard attached throughout. Unplugging the last
        # keyboard between presses is a genuine wl_keyboard.leave in Mango.
        # Row 0 is the header; Wi-Fi and Bluetooth share the tile row below.
        press("-k","Down","-k","Return","-s","500",
              "-k","Return","-k","Right","-k","Return","-s","500","-k","Escape")
        assert "scan" in scanlog() and any(x.startswith("start ") for x in scanlog()), scanlog()
        until(lambda:not proc.exists(),"Escape and discovery cleanup")
        assert [x.split()[1] for x in scanlog() if x.startswith("start ")]==[x.split()[1] for x in scanlog() if x.startswith("stop ")]
        (root / "deny-scan").touch()
        proc = wait_open("control")
        press("-k", "Down", "-k", "Return", "-s", "250", "-k", "Escape")
        until(lambda: not proc.exists(), "panel exit after scan denial")
        assert "scan denied" in scanlog()
        (root / "deny-scan").unlink()
        # Verify foreground clipboard ownership and exact bytes on Wayland.
        for content in [(root/"album.png").read_bytes(), (root/"album.webp").read_bytes(),"Vitória\nsegunda linha\n".encode()]:
            command(["cliphist","store"],input=content)
            proc=wait_open("clipboard")
            time.sleep(.14)
            press("-k","Return")
            until(lambda:not proc.exists(),"clipboard selection")
            original=command(["wl-paste","--no-newline"]).stdout
            assert hashlib.sha256(content).digest()==hashlib.sha256(original).digest()
        previous = original
        command(["cliphist", "store"], input=b"Entry that will be removed")
        stale = command(["cliphist", "list"]).stdout.splitlines(keepends=True)[0]
        assert b"Entry that will be removed" in stale
        proc = wait_open("clipboard")
        time.sleep(.15)
        command(["cliphist", "delete"], input=stale)
        press("-k", "Return", "-s", "120", "-k", "Escape")
        until(lambda: not proc.exists(), "clipboard exit after stale entry")
        assert command(["wl-paste", "--no-newline"]).stdout == previous
        proc=wait_open("launcher")
        press("=2*(5+7)","-k","Return")
        until(lambda:not proc.exists(),"calculator selection")
        assert command(["wl-paste","--no-newline"]).stdout==b"24"
        proc = wait_open("launcher")
        press("victoriaunique", "-k", "Return")
        until(lambda: not proc.exists(), "desktop entry launch")
        until((root / "desktop-args").exists, "launched application argv")
        assert json.loads((root / "desktop-args").read_text()) == ["two words", "%"]
        assert json.loads((dirs["VICTORIA_STATE_DIR"] / "launcher.json").read_text())["victoriaunique.desktop"] == 1
        proc = wait_open("tray", view=item["id"])
        time.sleep(.15)
        press("-k", "Down", "-k", "Down", "-k", "Return", "-s", "200", "-k", "Down", "-k", "Return")
        until(lambda: not proc.exists(), "tray submenu selection")
        assert "menu 3" in scanlog() and "item 4 clicked" in scanlog(), scanlog()
        proc = wait_open("control")
        recorder = client.call("capture.action", kind="record-start")["pid"]
        assert client.call("get", topics=["capture"])["capture"]["recording"]
        client.call("panel.close", kind="control")
        until(lambda: not proc.exists(), "control closing during recording")
        # Force another repaint so the screencopy stream contains real frames.
        proc = wait_open("calendar")
        time.sleep(.5)
        assert Path(f"/proc/{recorder}").exists(), "recorder stopped with the panel"
        client.call("capture.action", kind="record-stop")
        until(lambda: not Path(f"/proc/{recorder}").exists(), "recorder exit")
        assert not client.call("get", topics=["capture"])["capture"]["recording"]
        video, = (dirs["HOME"] / "Videos/Recordings").glob("*.mp4")
        assert command(["ffprobe", "-v", "error", "-select_streams", "v:0",
                        "-show_entries", "stream=codec_type", "-of", "csv=p=0", str(video)]).stdout.strip() == b"video"
        client.call("panel.close", kind="calendar")
        until(lambda: not proc.exists(), "calendar exit")
    if args.hardware:
        hardware_session(bin_dir, env, root, key)
    samples = []
    trace = []
    count = 50 if args.perf else len(KINDS) * 2
    for i in range(count):
        kind, output = KINDS[i % len(KINDS)], outputs[(i // len(KINDS)) % 2]
        start_ns = time.monotonic_ns()
        opts={"view":"org.example.VictoriaTray/StatusNotifierItem"} if kind=="tray" else {}
        pid = client.call("panel.open", kind=kind, output=output, **opts)["pid"]
        proc = Path(f"/proc/{pid}")
        def timing():
            if not proc.exists():
                raise RuntimeError(f"{kind} exited before presenting")
            path = root/"frames"
            if path.exists():
                records = {k: int(ts) for p, k, ts in (line.split() for line in path.read_text().splitlines()) if p == str(pid)}
                if "presented" in records:
                    return records
            return None
        t = until(timing, f"{kind} first presentation", 5)
        commit, present = [(t[k]-start_ns)/1e6 for k in ("commit", "presented")]
        samples.append((kind, output, commit, present))
        trace.append(dict(panel=kind, output=output, request_ns=start_ns, child_main_ns=t["started"],
                          commit_ns=t["commit"], presented_ns=t["presented"]))
        assert client.call("panel.open", kind=kind, output=output)["pid"] == pid
        if args.screens:
            time.sleep(.25)
            scale = "1.333333" if output == outputs[0] else "1"
            command(["grim", "-s", scale, "-o", output, str(args.screens / f"{kind}-{output}.png")])
            if kind == "control" and key:
                # The last page holds the notification history: inspect it too.
                with subprocess.Popen([key, "-d", "5", *["-k", "Down"] * 30, "-s", "1500"], env=env) as keyboard:
                    time.sleep(.8)
                    command(["grim", "-s", scale, "-o", output, str(args.screens / f"{kind}-{output}-end.png")])
                    keyboard.wait(timeout=5)
                # Losing the keyboard (sloppy focus, a removed keyboard) never
                # closes a panel: only Esc, ×, a click outside or the daemon do.
                time.sleep(.3)
                assert proc.exists(), f"{kind} closed on keyboard leave"
        client.call("panel.close", kind=kind)
        until(lambda: not proc.exists(), f"{kind} process exit")
        peers = client.call("status")["server"]["peers"]
        assert all(p["pid"] != pid for p in peers), peers
    if not args.perf:
        command(["pactl","unload-module",module])
        until(lambda:all(d["name"]!="headphones" for d in get_audio()["sinks"]), "device hot-unplug")
        assert not any(s["leases"] for s in client.call("status")["server"]["peers"])
        mock_session(bin_dir,env,root,key,command)
    assert daemon.poll() is None
    print(f"{count} openings; each child and its leases released")
    print(f"First opening: commit {samples[0][2]:.2f} ms, presentation {samples[0][3]:.2f} ms")
    for index, label in ((2, "commit"), (3, "presentation")):
        times = sorted(row[index] for row in samples)
        print(f"{label}: p50={statistics.median(times):.2f} p95={times[math.ceil(.95*count)-1]:.2f} max={times[-1]:.2f} ms")
    if args.timings:
        args.timings.write_text(json.dumps(trace, indent=2) + "\n")
    if args.screens:
        (args.screens/"timing.json").write_text(json.dumps(samples, indent=2))
    if args.perf:
        assert max(s[3] for s in samples) < 15, "first presentation exceeded 15 ms"


def hardware_session(bin_dir, env, root, key):
    # Only the panel under test gets the physical system bus. The compositor,
    # daemon, clipboard, media and audio still belong to the temporary session.
    import dbus

    address = os.environ.get("VICTORIA_TEST_SYSTEM_BUS", "unix:path=/run/dbus/system_bus_socket")
    bus = dbus.bus.BusConnection(address)
    nm = "org.freedesktop.NetworkManager"
    props = "org.freedesktop.DBus.Properties"
    manager = bus.get_object(nm, "/org/freedesktop/NetworkManager")
    devices = manager.GetDevices(dbus_interface=nm)
    wifi = next(dev for path in devices if (dev := bus.get_object(nm, path)).Get(
        nm + ".Device", "DeviceType", dbus_interface=props) == 2)
    def last_scan():
        return int(wifi.Get(nm + ".Device.Wireless", "LastScan", dbus_interface=props))
    objects = bus.get_object("org.bluez", "/").GetManagedObjects(
        dbus_interface="org.freedesktop.DBus.ObjectManager")
    adapter = next(path for path, ifaces in objects.items() if "org.bluez.Adapter1" in ifaces)
    blue = bus.get_object("org.bluez", adapter)
    def discovering():
        return bool(blue.Get("org.bluez.Adapter1", "Discovering", dbus_interface=props))
    assert not discovering(), "another Bluetooth discovery is active"
    for service in ("wifi", "bluetooth"):
        old_scan = last_scan()
        with subprocess.Popen([bin_dir / "victoria-panels", "control"],
                              env=dict(env, DBUS_SYSTEM_BUS_ADDRESS=address)) as panel:
            try:
                until(lambda: f"{panel.pid} presented " in (root / "frames").read_text(),
                      "hardware control panel")
                downs = 2 if service == "wifi" else 3
                keys = ["-k", "Down"] * downs + ["-k", "Return", "-s", "10000", "-k", "Escape"]
                with subprocess.Popen([key, "-s", "40", *keys], env=env) as keyboard:
                    try:
                        if service == "wifi":
                            until(lambda: last_scan() > old_scan, "NetworkManager LastScan", 15)
                        else:
                            until(discovering, "BlueZ discovery", 5)
                        assert panel.wait(timeout=15) == 0
                    finally:
                        terminate(keyboard)
                if service == "bluetooth":
                    until(lambda: not discovering(), "real BlueZ discovery release")
            finally:
                terminate(panel)
    print("NetworkManager LastScan advanced; BlueZ discovery started and stopped on panel exit")


def mock_session(bin_dir,env,root,key,command):
    leases=set()
    acquired=threading.Event()
    released=threading.Event()
    class Handler(socketserver.StreamRequestHandler):
        def handle(self):
            held=set()
            try:
                for raw in self.rfile:
                    msg=json.loads(raw)
                    op,args=msg["op"],msg["args"]
                    if op=="subscribe":
                        result={"snapshot":{"config":{"settings":{"date_format":"mdy"}},"quick":{"weatherOn":True,"weatherCity":"Recife"},"weather":{"error":"Offline"}}}
                    elif op=="service.lease":
                        assert args=={"topic":"weather","on":True}
                        held.add("weather")
                        leases.update(held)
                        acquired.set()
                        result={}
                    else:
                        assert op=="hello"
                        result={}
                    self.wfile.write(json.dumps(dict(v=1,id=msg["id"],ok=True,result=result)).encode()+b"\n")
            finally:
                if held:
                    leases.difference_update(held)
                    released.set()
    class Server(socketserver.ThreadingMixIn,socketserver.UnixStreamServer):
        daemon_threads=True
    path=str(root/"mock.sock")
    with Server(path,Handler) as server:
        thread=threading.Thread(target=server.serve_forever,daemon=True)
        thread.start()
        try:
            monitors = json.loads(command(["mmsg", "get", "all-monitors"]).stdout)["monitors"]
            active = next(m["name"] for m in monitors if m["active"])
            with subprocess.Popen([bin_dir/"victoria-panels", "calendar", "--output", active],
                                  env=dict(env, VICTORIA_SOCKET=path)) as proc:
                try:
                    assert acquired.wait(3)
                    frames = Path(env["VICTORIA_PANEL_TRACE"])
                    until(lambda: frames.exists() and f"{proc.pid} presented " in frames.read_text(),
                          "calendar ready for keyboard input")
                    command([key,"-s","40","-k","Escape"])
                    assert proc.wait(timeout=3)==0
                    assert released.wait(3) and not leases
                finally:
                    terminate(proc)
        finally:
            server.shutdown()
            thread.join()

if __name__ == "__main__":
    if "--private-bus" not in sys.argv:
        with tempfile.TemporaryDirectory(prefix="victoria-panel-bus-") as bus_home:
            env=dict(os.environ,HOME=bus_home,GIO_USE_VFS="local")
            for k,sub in [("XDG_RUNTIME_DIR","run"),("XDG_CACHE_HOME","cache"),("XDG_CONFIG_HOME","config"),("XDG_DATA_HOME","data"),("XDG_STATE_HOME","state")]:
                directory=Path(bus_home)/sub
                directory.mkdir(mode=0o700)
                env[k]=str(directory)
            sys.exit(subprocess.run(["dbus-run-session","--",sys.executable,__file__,"--private-bus",*sys.argv[1:]],env=env).returncode)
    parser = argparse.ArgumentParser()
    parser.add_argument("--private-bus", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--bin", default=str(ROOT/"target/release"))
    parser.add_argument("--screens", type=Path)
    parser.add_argument("--palette", type=Path, help="waybar-colors.css used as the Wallust palette")
    parser.add_argument("--perf", action="store_true")
    parser.add_argument("--timings", type=Path, help="write per-opening monotonic timestamps")
    parser.add_argument("--hardware", action="store_true", help="exercise physical Wi-Fi and Bluetooth discovery")
    args = parser.parse_args()
    if args.screens:
        args.screens.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="victoria-panels-") as tmp, contextlib.ExitStack() as stack:
        root = Path(tmp)
        try:
            run(args, root, stack)
        except Exception:
            for log in root.glob("*.log"):
                print(log.name, log.read_text(errors="replace")[-2000:])
            if (root/"frames").exists():
                print((root/"frames").read_text()[-1000:])
            raise

