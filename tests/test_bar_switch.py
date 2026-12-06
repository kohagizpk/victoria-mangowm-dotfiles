"""Transactional bar switching with fake bars in an isolated session.

Every process runs with a WAYLAND_DISPLAY of its own and a private HOME and
runtime directory, so session-scoped matching can never touch the real
desktop. The fakes behave like the real bars where the scripts look: version
check, `ipc call bar ready`, Waybar's ready token, a long-running process.
"""
import os
from pathlib import Path
import signal
import socket
import subprocess
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]

FAKE_QUICKSHELL = r'''#!/bin/bash
for arg in "$@"; do
    case "$arg" in
        --version) echo 'quickshell 0.0-fake'; exit 0 ;;
        ipc)
            [[ -e "$HOME/qs-never-ready" ]] && exit 1
            [[ -e "$HOME/qs-running" ]] && { echo ready; exit 0; }
            exit 1 ;;
    esac
done
[[ -e "$HOME/qs-crash" ]] && exit 1
echo $$ >> "$HOME/qs-pids"
touch "$HOME/qs-running"
trap 'rm -f "$HOME/qs-running"; exit 0' TERM
sleep 300 & wait
'''

FAKE_WAYBAR = r'''#!/bin/bash
[[ "${1:-}" == --version ]] && { echo 'Waybar v0-fake'; exit 0; }
[[ -e "$HOME/waybar-crash" ]] && exit 1
echo $$ >> "$HOME/waybar-pids"
printf '%s\n' "$VICTORIA_READY_TOKEN" > "$VICTORIA_READY_FILE"
trap 'exit 0' TERM
sleep 300 & wait
'''


class BarSwitchTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='victoria-bar-')
        self.addCleanup(self.temp.cleanup)
        self.home = Path(self.temp.name)
        self.bin = self.home / 'bin'; self.bin.mkdir()
        self.runtime = self.home / 'runtime'; self.runtime.mkdir(mode=0o700)
        self.display = f'victoria-test-bar-{os.getpid()}-{id(self)}'
        mango = self.home / '.config/mango'
        (mango / 'quickshell').mkdir(parents=True)
        (mango / 'quickshell/shell.qml').write_text('// fake\n')
        (mango / 'waybar').mkdir()
        (mango / 'waybar/config.jsonc').write_text((ROOT / 'config/waybar/config.jsonc').read_text())
        (mango / 'waybar/style.css').write_text('')
        (mango / 'local').mkdir()
        self.mango = mango
        for name, body in (('quickshell', FAKE_QUICKSHELL), ('waybar', FAKE_WAYBAR),
                           # Never reach the real session bus or compositor.
                           ('busctl', '#!/bin/sh\nexit 1\n'), ('mmsg', '#!/bin/sh\nexit 1\n'),
                           ('notify-send', '#!/bin/sh\nexit 0\n'),
                           ('swaync', '#!/bin/sh\nexec sleep 300\n'), ('swayosd-server', '#!/bin/sh\nexec sleep 300\n')):
            path = self.bin / name
            path.write_text(body); path.chmod(0o755)
        # Quickshell waits for PipeWire's socket at startup.
        self.pipewire = socket.socket(socket.AF_UNIX)
        self.pipewire.bind(str(self.runtime / 'pipewire-0'))
        self.addCleanup(self.pipewire.close)
        self.env = {
            'HOME': str(self.home), 'PATH': f'{self.bin}:/usr/bin:/bin', 'LANG': 'C.UTF-8',
            'WAYLAND_DISPLAY': self.display, 'XDG_RUNTIME_DIR': str(self.runtime),
            'XDG_CACHE_HOME': str(self.home / 'cache'), 'XDG_STATE_HOME': str(self.home / 'state'),
            'VICTORIA_SWITCH_TIMEOUT': '4',
        }
        self.addCleanup(self.kill_session)

    def session_pids(self):
        found = []
        for entry in Path('/proc').iterdir():
            if not entry.name.isdigit():
                continue
            try:
                environ = (entry / 'environ').read_bytes().split(b'\0')
            except OSError:
                continue
            if f'WAYLAND_DISPLAY={self.display}'.encode() in environ:
                found.append(int(entry.name))
        return found

    def kill_session(self):
        for _ in range(3):
            pids = self.session_pids()
            if not pids:
                return
            for pid in pids:
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            time.sleep(0.1)

    def switch(self, target, timeout=40):
        return subprocess.run(['bash', str(ROOT / 'scripts/bar-switch.sh'), target], env=self.env,
                              text=True, capture_output=True, timeout=timeout)

    def alive(self, name):
        path = self.home / name
        if not path.exists():
            return []
        result = []
        for pid in map(int, path.read_text().split()):
            try:
                state = Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[0]
            except OSError:
                continue
            if state != 'Z':
                result.append(pid)
        return result

    def backend(self):
        return (self.mango / 'local/bar-backend').read_text().strip()

    def test_switch_hands_over_and_persists_only_after_success(self):
        result = self.switch('quickshell')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.backend(), 'quickshell')
        self.assertEqual(len(self.alive('qs-pids')), 1)
        result = self.switch('waybar')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.backend(), 'waybar')
        self.assertEqual(self.alive('qs-pids'), [])
        self.assertEqual(len(self.alive('waybar-pids')), 1)
        journal = (self.home / 'state/victoria/bar-switch.journal').read_text()
        self.assertIn('done waybar', journal)

    def test_unrecorded_swaync_from_dbus_activation_is_stopped(self):
        # D-Bus activation starts /usr/bin/swaync: nobody records it, and a full path
        # must still match. It would keep org.freedesktop.Notifications from the bar.
        stray = self.home / 'usr/bin'; stray.mkdir(parents=True)
        binary = stray / 'swaync'
        binary.write_bytes(Path('/usr/bin/sleep').read_bytes()); binary.chmod(0o755)
        process = subprocess.Popen([str(binary), '300'], env=self.env)
        self.addCleanup(process.kill)
        result = self.switch('quickshell')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIsNotNone(process.poll(), 'the stray swaync is still running')

    def test_same_healthy_target_is_a_noop(self):
        self.assertEqual(self.switch('quickshell').returncode, 0)
        before = self.alive('qs-pids')
        result = self.switch('quickshell')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('already running', result.stdout)
        self.assertEqual(self.alive('qs-pids'), before)

    def test_failed_candidate_rolls_back_to_previous_bar(self):
        self.assertEqual(self.switch('waybar').returncode, 0)
        first = self.alive('waybar-pids')
        (self.home / 'qs-never-ready').touch()
        result = self.switch('quickshell')
        self.assertEqual(result.returncode, 1)
        self.assertIn('restoring waybar', result.stderr)
        self.assertEqual(self.backend(), 'waybar')
        self.assertEqual(self.alive('qs-pids'), [])
        restored = self.alive('waybar-pids')
        self.assertEqual(len(restored), 1)
        self.assertNotEqual(restored, first)
        self.assertIn('rolled-back waybar', (self.home / 'state/victoria/bar-switch.journal').read_text())

    def test_crashing_candidate_is_detected_quickly(self):
        self.assertEqual(self.switch('waybar').returncode, 0)
        (self.home / 'qs-crash').touch()
        started = time.monotonic()
        result = self.switch('quickshell')
        self.assertEqual(result.returncode, 1)
        self.assertLess(time.monotonic() - started, 15)
        self.assertEqual(self.backend(), 'waybar')
        self.assertEqual(len(self.alive('waybar-pids')), 1)

    def test_unavailable_candidate_changes_nothing(self):
        self.assertEqual(self.switch('quickshell').returncode, 0)
        before = self.alive('qs-pids')
        result = self.switch('rust')
        self.assertEqual(result.returncode, 5)
        self.assertEqual(self.alive('qs-pids'), before)
        self.assertEqual(self.backend(), 'quickshell')
        self.assertEqual(self.switch('nonsense').returncode, 2)

    def test_concurrent_switches_leave_one_bar(self):
        procs = [subprocess.Popen(['bash', str(ROOT / 'scripts/bar-switch.sh'), 'quickshell'], env=self.env,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) for _ in range(3)]
        codes = [p.wait(timeout=60) for p in procs]
        for p in procs:
            p.stdout.close(); p.stderr.close()
        self.assertEqual(codes, [0, 0, 0])
        self.assertEqual(len(self.alive('qs-pids')), 1)

    def test_launch_is_single_instance(self):
        self.assertEqual(self.switch('quickshell').returncode, 0)
        result = subprocess.run(['bash', str(ROOT / 'scripts/bar-launch.sh'), 'quickshell'], env=self.env,
                                capture_output=True, text=True, timeout=20)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.alive('qs-pids')), 1)

    def test_scripts_parse(self):
        for name in ('bar-switch.sh', 'bar-launch.sh', 'wait-for-bar.sh', 'waybar-launch.sh', 'victoria-session.sh',
                     'victoria-action.sh', 'session-apps.sh', 'spotify-launch.sh'):
            shell = 'sh' if name in ('session-apps.sh', 'spotify-launch.sh') else 'bash'
            first = (ROOT / 'scripts' / name).read_text().splitlines()[0]
            if 'bash' in first:
                shell = 'bash'
            result = subprocess.run([shell, '-n', str(ROOT / 'scripts' / name)], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, name + result.stderr)
        result = subprocess.run(['sh', '-n', str(ROOT / 'config/mango/autostart.sh')], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == '__main__':
    unittest.main()
