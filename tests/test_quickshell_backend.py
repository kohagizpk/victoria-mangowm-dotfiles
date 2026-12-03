import importlib.util
from pathlib import Path
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('bar_backend', Path(__file__).resolve().parents[1] / 'config/quickshell/backend.py')
backend = importlib.util.module_from_spec(spec)
spec.loader.exec_module(backend)

class SamplingTests(unittest.TestCase):
    def setUp(self):
        backend.command_cache.clear()

    def test_cache_expires_and_does_not_repeat_external_commands(self):
        with patch.object(backend.time, 'monotonic', side_effect=[0, 2, 31]), patch.object(backend, 'run', side_effect=['first', 'second']) as run:
            self.assertEqual(backend.cached('pactl', 'get-default-sink', ttl=30), 'first')
            self.assertEqual(backend.cached('pactl', 'get-default-sink', ttl=30), 'first')
            self.assertEqual(backend.cached('pactl', 'get-default-sink', ttl=30), 'second')
            self.assertEqual(run.call_count, 2)

    def test_sample_spawns_no_audio_or_notification_processes(self):
        # Audio comes from Quickshell's PipeWire service and DND from a swaync/
        # Quickshell subscription, so a sample may only run the cached network commands.
        sampler = backend.Sampler()
        with patch.object(backend, 'run', return_value='') as run:
            data = sampler.sample()
        self.assertTrue({'cpu', 'memory', 'temperature', 'network', 'battery', 'focus'} <= set(data))
        self.assertFalse(any(call.args[0] in ('pactl', 'swaync-client', 'wpctl') for call in run.call_args_list))


class SensorTests(unittest.TestCase):
    """CPU temperature: hwmon driver first, thermal zones next, nothing in a bare VM."""

    def fake_sys(self, root, hwmon=None, zones=()):
        import tempfile
        sys_root = Path(root)
        for i, (name, value) in enumerate([hwmon] if hwmon else []):
            d = sys_root / f'hwmon/hwmon{i}'; d.mkdir(parents=True)
            (d / 'name').write_text(name + '\n'); (d / 'temp1_input').write_text(f'{value}\n')
        for i, (kind, value) in enumerate(zones):
            d = sys_root / f'thermal/thermal_zone{i}'; d.mkdir(parents=True)
            (d / 'type').write_text(kind + '\n'); (d / 'temp').write_text(f'{value}\n')
        (sys_root / 'hwmon').mkdir(exist_ok=True); (sys_root / 'thermal').mkdir(exist_ok=True)
        real = backend.Path
        return lambda p: real(str(p).replace('/sys/class', str(sys_root)))

    def find(self, **layout):
        import tempfile
        with tempfile.TemporaryDirectory() as root:
            remap = self.fake_sys(root, **layout)
            with patch.object(backend, 'Path', side_effect=remap):
                found = backend.find_sensor()
                return None if found is None else Path(str(found)).parent.name

    def test_cpu_driver_wins(self):
        self.assertEqual(self.find(hwmon=('k10temp', 45000), zones=[('acpitz', 30000)]), 'hwmon0')

    def test_thermal_zone_fallback(self):
        self.assertEqual(self.find(zones=[('iwlwifi_1', 40000), ('x86_pkg_temp', 52000)]), 'thermal_zone1')

    def test_vm_without_sensors_hides_the_module(self):
        self.assertIsNone(self.find(zones=[('acpitz', 0)]))
