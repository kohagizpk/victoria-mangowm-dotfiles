"""PiP / browser popup watcher (BUG-17): decisions, monitor cache, streams, single instance."""
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
spec = importlib.util.spec_from_file_location('pip_watcher', ROOT / 'scripts/popup-pip-watcher.py')
pip = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pip)

MONITORS = [{'name': 'DP-1', 'x': 0, 'y': 0, 'width': 1920, 'height': 1080, 'active': False},
            {'name': 'DP-3', 'x': 1920, 'y': 0, 'width': 1920, 'height': 1080, 'active': True}]


def client(cid, title, appid='helium', **extra):
    return dict({'id': cid, 'title': title, 'appid': appid, 'monitor': 'DP-1', 'width': 1200, 'height': 800}, **extra)


class HandlerTests(unittest.TestCase):
    def setUp(self):
        self.calls = []
        self.handler = pip.PopupPipHandler(lambda action, cid: self.calls.append((action, cid)))

    def test_pip_floats_pins_and_moves_to_its_monitor_corner(self):
        self.handler.update_monitors(MONITORS)
        self.handler.process_snapshot([client(1, 'Main')], now=0)
        self.handler.process_snapshot([client(1, 'Main'), client(2, 'Picture-in-Picture')], now=1)
        self.assertEqual(self.calls, [('togglefloating', 2), ('toggleoverlay', 2), ('toggleglobal', 2),
                                      ('resizewin,560,315', 2), ('movewin,1344,749', 2)])
        # Handled once: later snapshots do not repeat the dispatches.
        self.handler.process_snapshot([client(1, 'Main'), client(2, 'Picture-in-Picture', is_floating=True)], now=2)
        self.assertEqual(len(self.calls), 5)

    def test_pip_without_geometry_is_positioned_when_monitors_arrive(self):
        self.handler.process_snapshot([client(2, 'Imagem em imagem', monitor='DP-3')], now=0)
        self.assertNotIn('movewin', ' '.join(a for a, _ in self.calls))
        self.assertEqual(self.handler.pending_move, {2: 'DP-3'})
        self.handler.update_monitors(MONITORS)
        self.assertEqual(self.calls[-1], ('movewin,3264,749', 2))
        self.assertEqual(self.handler.pending_move, {})

    def test_pending_move_dropped_when_window_closes(self):
        self.handler.process_snapshot([client(2, 'Picture in picture')], now=0)
        self.handler.process_snapshot([], now=1)
        self.handler.update_monitors(MONITORS)
        self.assertNotIn('movewin', ' '.join(a for a, _ in self.calls))

    def test_new_oauth_popup_floats_but_existing_tab_does_not(self):
        self.handler.process_snapshot([client(1, 'Inbox')], now=0)
        # The existing window navigates to a login page: never floated.
        self.handler.process_snapshot([client(1, 'Sign in - Google Accounts')], now=1)
        self.assertEqual(self.calls, [])
        self.handler.process_snapshot([client(1, 'Inbox'), client(3, 'about:blank')], now=2)
        self.handler.process_snapshot([client(1, 'Inbox'), client(3, 'Sign in - Google Accounts')], now=2.4)
        self.assertEqual(self.calls, [('togglefloating', 3), ('resizewin,520,680', 3), ('centerwin', 3)])

    def test_old_or_lone_windows_are_left_alone(self):
        self.handler.process_snapshot([client(1, 'Inbox')], now=0)
        self.handler.process_snapshot([client(1, 'Inbox'), client(4, 'Loading')], now=1)
        self.handler.process_snapshot([client(1, 'Inbox'), client(4, 'Log in | Site')], now=30)
        lone = pip.PopupPipHandler(lambda *a: self.calls.append(a))
        lone.process_snapshot([], now=0)
        lone.process_snapshot([client(9, 'Sign in')], now=1)  # only browser window
        self.assertEqual(self.calls, [])

    def test_extension_popup_size(self):
        self.handler.process_snapshot([client(1, 'Inbox')], now=0)
        self.handler.process_snapshot([client(1, 'Inbox'), client(5, 'Bitwarden')], now=1)
        self.assertIn(('resizewin,420,600', 5), self.calls)

    def test_feed_handles_both_streams_and_garbage(self):
        self.handler.feed({'monitors': MONITORS})
        self.handler.feed({'clients': [client(2, 'Picture-in-Picture', monitor='DP-1')]})
        self.handler.feed(['not', 'a', 'dict'])
        self.handler.feed({'clients': [None, {'id': 'x'}]})
        self.assertIn(('movewin,1344,749', 2), self.calls)

    def test_line_buffer_keeps_partial_lines(self):
        buffer = pip.LineBuffer()
        self.assertEqual(buffer.push(b'{"a":'), [])
        self.assertEqual(buffer.push(b'1}\n\n{"b"'), ['{"a":1}'])
        self.assertEqual(buffer.push(b':2}\n'), ['{"b":2}'])


class ProcessTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='victoria-pip-')
        self.addCleanup(self.temp.cleanup)
        self.home = Path(self.temp.name)
        self.bin = self.home / 'bin'; self.bin.mkdir()
        self.runtime = self.home / 'runtime'; self.runtime.mkdir(mode=0o700)
        snapshot_monitors = json.dumps({'monitors': MONITORS})
        snapshot_clients = json.dumps({'clients': [client(7, 'Picture-in-Picture', monitor='DP-3')]})
        (self.bin / 'mmsg').write_text(f'''#!/bin/bash
case "$1 $2" in
  "watch all-monitors") sleep 0.3; printf '%s\\n' '{snapshot_monitors}'; exec sleep 30 ;;
  "watch all-clients") printf '%s\\n' '{snapshot_clients}'; exec sleep 30 ;;
  dispatch*) echo "$2 $3" >> "$HOME/dispatched" ;;
esac
''')
        (self.bin / 'mmsg').chmod(0o755)
        self.env = {'HOME': str(self.home), 'PATH': f'{self.bin}:/usr/bin:/bin',
                    'XDG_RUNTIME_DIR': str(self.runtime), 'WAYLAND_DISPLAY': f'victoria-test-pip-{os.getpid()}'}

    def start(self):
        proc = subprocess.Popen([sys.executable, str(ROOT / 'scripts/popup-pip-watcher.py')], env=self.env,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.addCleanup(lambda: (proc.poll() is None and proc.terminate(), proc.wait(timeout=5)))
        return proc

    def test_two_streams_pending_move_and_single_instance(self):
        first = self.start()
        dispatched = self.home / 'dispatched'
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline and 'movewin' not in (dispatched.read_text() if dispatched.exists() else ''):
            time.sleep(0.05)
        lines = dispatched.read_text().splitlines()
        # Clients arrived before monitors: the move waited for the geometry.
        self.assertIn('movewin,3264,749 client,7', lines)
        self.assertEqual(lines[0], 'togglefloating client,7')
        second = self.start()
        self.assertEqual(second.wait(timeout=10), 0)
        self.assertIsNone(first.poll())
        first.terminate()
        self.assertEqual(first.wait(timeout=10), 0)


if __name__ == '__main__':
    unittest.main()
