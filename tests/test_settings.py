"""Behavioral checks for controls, rollback, focus state and portable configuration."""
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
import victoria_settings as settings
import bar_config


class SettingsTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.home = Path(self.temp.name); self.mango = self.home / '.config/mango'; self.local = self.mango / 'local'
        self.local.mkdir(parents=True)
        self.state = self.home / 'state'
        for key, value in [('HOME', self.home), ('MANGO', self.mango), ('LOCAL', self.local), ('STATE', self.state)]:
            p = patch.object(settings, key, value); p.start(); self.addCleanup(p.stop)

    def test_saved_blur_is_disabled_for_screencast_compatibility(self):
        (self.local / 'settings.json').write_text(json.dumps({'blur': True}))
        (self.local / 'custom.conf').write_text('blur=1\nblur_layer=1\n')
        self.assertFalse(settings.read_settings()['blur'])
        self.assertFalse(settings.validate_settings(dict(settings.DEFAULTS, blur=True))['blur'])

    def test_profile_validation_and_invalid_color(self):
        for profile in settings.PROFILES.values():
            data = dict(settings.DEFAULTS, **profile)
            self.assertEqual(settings.validate_settings(data), data)
        with self.assertRaises(ValueError): settings.validate_settings(dict(settings.DEFAULTS, accent='red; shell'))
        with self.assertRaises(ValueError): settings.validate_settings(dict(settings.DEFAULTS, opacity=2))

    def test_invalid_compositor_change_restores_personal_settings(self):
        p = self.local / 'custom.conf'; p.write_text('blur_optimized=0\n# keep me\n')
        with patch.object(settings, 'check_mango', side_effect=RuntimeError('invalid')), patch.object(settings, 'reload_ui'):
            with self.assertRaises(RuntimeError): settings.save_appearance(settings.DEFAULTS)
        self.assertEqual(p.read_text(), 'blur_optimized=0\n# keep me\n')
        self.assertFalse((self.local / 'settings.json').exists())

    def test_managed_settings_do_not_duplicate_or_erase_personal_text(self):
        a = settings.managed('blur_optimized=0\n', 'border_px=3')
        b = settings.managed(a, 'border_px=5')
        self.assertIn('blur_optimized=0', b)
        self.assertNotIn('border_px=3', b)
        self.assertEqual(b.count(settings.BEGIN), 1)

    def test_shortcuts_follow_sources_and_ignore_comments_and_cycles(self):
        (self.mango / 'config.conf').write_text('source=./bind.conf\nsource=./local/custom.conf\n')
        (self.mango / 'bind.conf').write_text('# bind=SUPER,x,quit\nbind=SUPER,q,killclient,\nsource=./config.conf\n')
        (self.local / 'custom.conf').write_text('bind=SUPER,comma,spawn,python3 panel.py\n')
        rows = settings.shortcuts()
        self.assertEqual(len(rows), 2)
        self.assertTrue(any('panel.py' in row[1] for row in rows))

    def _focus_twice(self, quickshell):
        calls = []
        def command(args, **kwargs):
            calls.append(args)
            return subprocess.CompletedProcess(args, 0, stdout='true\n', stderr='')
        which = (lambda name: '/usr/bin/' + name) if quickshell else (lambda name: None if name == 'quickshell' else '/usr/bin/' + name)
        with patch.object(settings, 'command', side_effect=command), patch.object(settings, 'refresh_bar_config'), \
                patch.object(settings.shutil, 'which', side_effect=which):
            self.assertTrue(settings.focus())
            self.assertTrue(json.loads((self.state / 'focus.json').read_text())['previous_dnd'])
            self.assertFalse(settings.focus())
        return calls

    def test_focus_restores_previous_dnd_and_preserves_base_bar(self):
        # Waybar setups: swaync owns notifications.
        calls = self._focus_twice(quickshell=False)
        self.assertEqual(sum('-dn' in call for call in calls), 2)
        self.assertFalse(any('-df' in call for call in calls))

    def test_focus_uses_quickshell_dnd_when_the_bar_is_quickshell(self):
        calls = self._focus_twice(quickshell=True)
        ipc = [call for call in calls if call[:2] == ['quickshell', 'ipc']]
        self.assertEqual([call[-2:] for call in ipc if call[-2] == 'dnd'], [['dnd', 'true'], ['dnd', 'true']])
        self.assertFalse(any('swaync-client' in call for call in calls))

    def test_focus_uses_the_rust_daemon_and_never_starts_swaync(self):
        # A swaync-client call would D-Bus-activate swaync and take the notification name.
        self.local.mkdir(parents=True, exist_ok=True)
        (self.local / 'bar-backend').write_text('rust\n')
        calls = []
        def command(args, **kwargs):
            calls.append(args)
            out = '{"quick": {"dnd": true}}' if args[:3] == ['victoria-ctl', 'get', 'quick'] else ''
            return subprocess.CompletedProcess(args, 0, stdout=out, stderr='')
        with patch.object(settings, 'command', side_effect=command), patch.object(settings, 'refresh_bar_config'), \
                patch.object(settings, 'swaync_running', return_value=False), \
                patch.object(settings.shutil, 'which', side_effect=lambda name: '/usr/bin/' + name):
            self.assertTrue(settings.focus())
            self.assertFalse(settings.focus())
        sets = [call[-1] for call in calls if call[:4] == ['victoria-ctl', 'quick', 'set', 'dnd']]
        self.assertEqual(sets, ['true', 'true'])
        self.assertFalse(any(call[0] == 'swaync-client' for call in calls))

    def test_jsonc_comments_and_focus_filter_do_not_touch_actions(self):
        text = '''{ // personal bar
          "modules-right": ["cpu", "clock", "battery",],
          "clock": {"on-click": "echo https://example.org",},
        }'''
        focused = json.loads(bar_config.build(text, focus=True))
        normal = json.loads(bar_config.build(text))
        self.assertEqual(normal['modules-right'], ['cpu', 'clock', 'battery', 'custom/victoria-settings', 'custom/control-center'])
        self.assertEqual(focused['modules-right'], ['custom/focus', 'clock', 'battery', 'custom/victoria-settings', 'custom/control-center'])
        self.assertEqual(focused['clock']['on-click'], 'echo https://example.org')

    def test_cpu_sensor_ignores_wifi_and_prefers_package_over_core(self):
        root = self.home / 'hwmon'
        for directory, name, values in [('hwmon0','iwlwifi_1',{'temp1_input':'0'}),
                ('hwmon8','coretemp',{'temp1_input':'43000','temp1_label':'Core 0',
                                     'temp2_input':'47000','temp2_label':'Package id 0'})]:
            p = root / directory; p.mkdir(parents=True)
            (p / 'name').write_text(name)
            for key, value in values.items(): (p / key).write_text(value)
        self.assertEqual(bar_config.temperature_sensor(root), str(root / 'hwmon8/temp2_input'))
        (root / 'hwmon8').rename(root / 'hwmon2')
        self.assertEqual(bar_config.temperature_sensor(root), str(root / 'hwmon2/temp2_input'))

    def test_cpu_sensor_missing_or_unreadable_is_not_zero(self):
        root = self.home / 'hwmon'; root.mkdir()
        p = root / 'hwmon1'; p.mkdir(); (p / 'name').write_text('coretemp')
        (p / 'temp1_input').write_text('not available')
        self.assertIsNone(bar_config.temperature_sensor(root))
        (p / 'temp1_input').write_text('0')
        self.assertIsNone(bar_config.temperature_sensor(root))

    def test_bar_preferences_are_reversible_without_erasing_modules(self):
        source = json.dumps({'modules-left':['cpu','memory'], 'modules-center':['tray'],
                             'modules-right':['temperature','mpris','clock','custom/power'],
                             'clock':{'on-click-right':'calendar.sh'}})
        prefs = {'show_stats':False,'show_media':False,'show_tray':False,
                 'clock_seconds':False,'clock_24h':False,'bar_margin':8}
        modified = json.loads(bar_config.build(source, preferences=prefs))
        self.assertNotIn('cpu', modified['modules-left'])
        self.assertNotIn('mpris', modified['modules-right'])
        self.assertEqual(modified['clock']['format'], '󰥔 {:%I:%M %p}')
        self.assertEqual(modified['clock']['on-click-right'], 'calendar.sh')
        self.assertEqual(modified['margin-top'], 8)
        restored = json.loads(bar_config.build(source))
        self.assertIn('mpris', restored['modules-right'])
        self.assertIn('cpu', restored['modules-left'])

    def test_expanded_settings_save_preserves_notification_and_local_preferences(self):
        (self.local/'custom.conf').write_text('blur_optimized=0\n')
        (self.mango/'waybar').mkdir()
        (self.mango/'waybar/config.jsonc').write_text('{"position":"top","modules-right":["clock"]}')
        (self.mango/'env.conf').write_text('env=XCURSOR_SIZE,24\nenv=LANGUAGE,en\n')
        (self.mango/'autostart.sh').write_text('#!/bin/sh\nexport XCURSOR_SIZE=24\n')
        nc = self.home/'.config/swaync/config.json'; nc.parent.mkdir()
        nc.write_text(json.dumps({'timeout-critical':0,'widgets':['title','notifications'],'positionX':'right'}))
        values = dict(settings.DEFAULTS, notification_position='bottom-left',notification_timeout=12,
                      notification_images=False,cursor_size=40,natural_scroll=True,animation_speed='fast')
        with patch.object(settings,'check_mango'), patch.object(settings,'reload_ui'), patch.dict(os.environ,{'WAYLAND_DISPLAY':''}):
            settings.save_appearance(values)
        actual = json.loads(nc.read_text())
        self.assertEqual(actual['timeout-critical'],0)
        self.assertEqual(actual['widgets'],['title','notifications'])
        self.assertEqual(actual['positionX'],'left')
        self.assertEqual(actual['positionY'],'bottom')
        self.assertEqual(actual['timeout'],12)
        self.assertEqual(actual['image-visibility'],'never')
        # Managed values go into the current generation; personal and versioned files stay as they were.
        self.assertEqual((self.local/'custom.conf').read_text(),'blur_optimized=0\n')
        appearance=(self.local/'current/appearance.conf').read_text()
        self.assertIn('animation_duration_open=210',appearance)
        self.assertIn('env=XCURSOR_SIZE,40',appearance)
        self.assertIn('blur=0',appearance)
        self.assertEqual((self.mango/'env.conf').read_text(),'env=XCURSOR_SIZE,24\nenv=LANGUAGE,en\n')
        self.assertEqual((self.mango/'autostart.sh').read_text(),'#!/bin/sh\nexport XCURSOR_SIZE=24\n')
        self.assertEqual(settings.read_settings(),values)

    def test_legacy_save_keeps_v2_keys_it_does_not_edit(self):
        # Pacote 3D: the Python editor must not drop the bar layout, the MPRIS
        # switch or keys written by a newer Victoria.
        layout = {'left': [{'id': 'tags', 'module': 'tags', 'enabled': True, 'options': {}}], 'center': [], 'right': []}
        (self.local/'settings.json').write_text(json.dumps(dict(settings.DEFAULTS, schema_version=2, bar_layout=layout,
                                                                enable_mpris=False, future_key={'x': 1})))
        values = dict(settings.DEFAULTS, gaps=12)
        with patch.object(settings,'check_mango'), patch.object(settings,'reload_ui'), patch.dict(os.environ,{'WAYLAND_DISPLAY':''}):
            settings.save_appearance(values)
        saved = json.loads((self.local/'settings.json').read_text())
        self.assertEqual(saved['gaps'], 12)
        self.assertEqual(saved['schema_version'], 2)
        self.assertEqual(saved['bar_layout'], layout)
        self.assertIs(saved['enable_mpris'], False)
        self.assertEqual(saved['future_key'], {'x': 1})

    def test_apply_leaves_git_checkout_clean(self):
        # BUG-07/14/18: Apply and the palette write only to ignored local/.
        import shutil
        shutil.rmtree(self.mango)
        shutil.copytree(ROOT/'config/mango',self.mango)
        shutil.copytree(ROOT/'config/waybar',self.mango/'waybar')
        git=['git','-C',str(self.mango),'-c','user.name=t','-c','user.email=t@example.invalid','-c','commit.gpgsign=false']
        env=dict(os.environ,HOME=str(self.home),GIT_CONFIG_NOSYSTEM='1')
        subprocess.run(git[:3]+['init','-q'],check=True,env=env)
        subprocess.run(git+['add','-A'],check=True,env=env)
        subprocess.run(git+['commit','-qm','base'],check=True,env=env)
        values=dict(settings.DEFAULTS,gaps=14,animation_speed='fast',cursor_size=32)
        with patch.object(settings,'check_mango'),patch.object(settings,'reload_ui'),patch.dict(os.environ,{'WAYLAND_DISPLAY':'','HOME':str(self.home)}):
            settings.save_appearance(values)
            settings.save_appearance(dict(values,gaps=6))
        status=subprocess.run(git+['status','--porcelain','--ignored=no'],capture_output=True,text=True,check=True,env=env).stdout
        self.assertEqual(status,'')
        self.assertTrue((self.local/'current').is_symlink())
        self.assertTrue((self.local/'previous').is_symlink())
        self.assertIn('blur=0',(self.local/'current/appearance.conf').read_text())
        self.assertRegex((self.mango/'config.conf').read_text(),r'(?m)^blur=0$')
        self.assertRegex((self.mango/'config.conf').read_text(),r'(?m)^blur_layer=0$')

    def test_mango_errors_in_sourced_files_fail_validation(self):
        # mango -p exits 0 for an unknown key inside a sourced file; the output decides.
        fake=self.home/'bin';fake.mkdir()
        (fake/'mango').write_text('#!/bin/sh\nprintf "\\033[31m[ERROR]\\033[0m: Unknown keyword: bad\\n" >&2\nexit 0\n')
        (fake/'mango').chmod(0o755)
        (self.mango/'config.conf').write_text('source=./local/custom.conf\n')
        with patch.dict(os.environ,{'PATH':f'{fake}:'+os.environ['PATH']}):
            with self.assertRaisesRegex(RuntimeError,'Unknown keyword: bad'):
                settings.check_mango()
            (fake/'mango').write_text('#!/bin/sh\necho parsed\nexit 0\n')
            settings.check_mango()

    def test_preexisting_user_errors_do_not_block_but_new_ones_do(self):
        fake=self.home/'bin2';fake.mkdir()
        (fake/'mango').write_text('#!/bin/sh\ngrep -h "^bad" "$2" | while read -r line; do\n'
                                  '  printf "[ERROR]: Unknown keyword: %s\\n╰─[Index] %s:1\\n   ╰─%s\\n" "${line%%=*}" "$2" "$line"; done\nexit 0\n')
        (fake/'mango').chmod(0o755)
        live=self.mango/'config.conf';live.write_text('bad_typo=1\n')
        candidate=self.home/'candidate.conf'
        with patch.dict(os.environ,{'PATH':f'{fake}:'+os.environ['PATH']}):
            candidate.write_text('bad_typo=1\ngood=1\n')
            settings.check_mango(candidate)
            candidate.write_text('bad_typo=1\nbad_new=2\n')
            with self.assertRaisesRegex(RuntimeError,'bad_new'):
                settings.check_mango(candidate)
            known=settings.generation.mango_errors(live)[1]
            settings.check_mango(known=known)

    def test_monitor_positions_respect_scale(self):
        from monitors import Mode
        rules = settings.display_rules(2, [('DP-1', Mode(1920,1080,60)), ('HDMI-A-1', Mode(1600,900,60))])
        self.assertIn('x:960,y:0,scale:2', rules)
        with self.assertRaises(RuntimeError): settings.display_rules(1, [])

    def test_calendar_english_leap_year(self):
        import datetime
        spec = importlib.util.spec_from_file_location('cal', ROOT / 'scripts/notification-calendar.py')
        module = importlib.util.module_from_spec(spec); spec.loader.exec_module(module)
        text = module.render(2024, 2, datetime.date(2024,2,29))
        self.assertIn('[29]', text); self.assertIn('MON TUE', text)

if __name__ == '__main__': unittest.main()


class KeyboardTests(unittest.TestCase):
    """Setup wizard keyboard rules: Mango rejects empty values, so they must never be written."""

    def test_single_layout_without_variant_writes_no_empty_lines(self):
        rules = settings.keyboard_rules('English (US)')
        self.assertEqual(rules, 'xkb_rules_layout=us')
        self.assertNotRegex(rules, r'=\s*$')

    def test_second_layout_and_switch_shortcut(self):
        rules = settings.keyboard_rules('Portuguese (Brazil, ABNT2)', 'English (US, international)', 'Super + Space')
        self.assertEqual(rules.splitlines(), ['xkb_rules_layout=br,us', 'xkb_rules_variant=,intl', 'xkb_rules_options=grp:win_space_toggle'])

    def test_old_names_and_duplicate_secondary(self):
        self.assertEqual(settings.keyboard_rules('US international'), 'xkb_rules_layout=us\nxkb_rules_variant=intl')
        self.assertEqual(settings.keyboard_rules('English (US)', 'English (US)'), 'xkb_rules_layout=us')

    def test_unknown_layout_is_rejected(self):
        with self.assertRaises(ValueError): settings.keyboard_rules('Klingon')
        with self.assertRaises(ValueError): settings.keyboard_rules('English (US)', 'None', 'Shift + F12')

    def test_every_offered_layout_is_a_real_xkb_layout(self):
        rules = Path('/usr/share/X11/xkb/rules/evdev.lst')
        if not rules.is_file():
            self.skipTest('xkeyboard-config is not installed')
        text = rules.read_text()
        for name, (layout, variant) in settings.KEYBOARDS.items():
            pattern = rf'^\s+{variant}\s+{layout}:' if variant else rf'^\s+{layout}\s'
            with self.subTest(name=name):
                self.assertRegex(text, '(?m)' + pattern)


class DateFormatTests(unittest.TestCase):
    def test_us_and_default_date_formats(self):
        self.assertEqual(settings.DEFAULTS['date_format'], 'dmy')
        self.assertEqual(settings.validate_settings(dict(settings.DEFAULTS, date_format='mdy'))['date_format'], 'mdy')
        with self.assertRaises(ValueError):
            settings.validate_settings(dict(settings.DEFAULTS, date_format='ymd'))


class PowerActionTests(unittest.TestCase):
    """Shut down/restart must tell the user why logind refused, not fail silently."""

    def load(self):
        spec = importlib.util.spec_from_file_location('session_controls_power', ROOT / 'scripts/session-controls.py')
        module = importlib.util.module_from_spec(spec); spec.loader.exec_module(module)
        return module

    def test_refused_poweroff_notifies_with_the_reason(self):
        session = self.load()
        notes = []
        refused = subprocess.CompletedProcess([], 1, stdout='', stderr='Interactive authentication required.')
        with patch.object(session.shutil, 'which', side_effect=lambda name: '/usr/bin/' + name), \
                patch.object(session.subprocess, 'run', return_value=refused), \
                patch.object(session, 'command', side_effect=lambda args, **kw: notes.append(args)):
            with self.assertRaises(RuntimeError):
                session.power('poweroff')
        self.assertEqual(notes[0][:2], ['notify-send', '-u'])
        self.assertIn('Could not shut down', notes[0])
        self.assertIn('polkit agent', notes[0][-1])

    def test_successful_reboot_is_quiet(self):
        session = self.load()
        ok = subprocess.CompletedProcess([], 0, stdout='', stderr='')
        with patch.object(session.shutil, 'which', side_effect=lambda name: '/usr/bin/' + name), \
                patch.object(session.subprocess, 'run', return_value=ok) as run, \
                patch.object(session, 'command') as notify:
            session.power('reboot')
        self.assertEqual(run.call_args_list[0].args[0], ['loginctl', 'reboot'])
        notify.assert_not_called()
