"""Exercise real deployment twice in an isolated HOME; forbid system commands."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]


class DeploymentTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='victoria deploy ')
        self.addCleanup(self.temp.cleanup)
        self.home = Path(self.temp.name)
        self.bin = self.home / 'bin'; self.bin.mkdir()
        for name in ('sudo', 'pacman', 'systemctl', 'loginctl', 'git'):
            script = self.bin / name
            script.write_text('#!/bin/sh\necho forbidden >> "$HOME/forbidden"; exit 99\n')
            script.chmod(0o755)
        self.env = dict(os.environ, HOME=str(self.home), PATH=f'{self.bin}:/usr/bin:/bin',
                        XDG_CACHE_HOME=str(self.home / 'cache'), XDG_STATE_HOME=str(self.home / 'state'))
        # Keep this deployment test offline even on CI machines with real Wallust.
        script = self.bin / 'wallust'
        script.write_text('#!/bin/sh\nexit 0\n'); script.chmod(0o755)

    def run_install(self, *args):
        return subprocess.run(['bash', str(ROOT / 'install.sh'), *args], env=self.env,
                              text=True, capture_output=True, timeout=30)

    def test_deployment_preserves_preferences_and_backup(self):
        # Mock Wallust delegates rendering to the already tested deterministic fixture.
        from test_theme import ThemeTests
        theme = ThemeTests(); theme.setUp(); self.addCleanup(theme.doCleanups)
        (self.bin / 'wallust').write_text((theme.bin / 'wallust').read_text())
        mango = self.home / '.config/mango'; mango.mkdir(parents=True)
        (mango / 'config.conf').write_text('xkb_rules_layout=br\nxkb_rules_variant=\n')
        (mango / 'monitor.conf').write_text('monitorrule=DP-9,1920x1080@60,0.0,1\n')
        (mango / 'apps.conf').write_text('START_BROWSER=1\n')
        (mango / 'env.conf').write_text('env=LANG,pt_BR.UTF-8\nenv=LC_ALL,pt_BR.UTF-8\nenv=LANGUAGE,pt_BR\nenv=PERSONAL_SETTING,keep\n')
        (mango / 'bind.conf').write_text('# personal bindings\nbind=none,XF86MonBrightnessDown,spawn,custom-down\n')
        (mango / 'autostart.sh').write_text('#!/bin/sh\n# Preferências pessoais preservadas na atualização.\nexample-personal-command &\n# Show guided setup\npython3 victoria-controls.py --first-run &\n')
        (mango / 'rule.conf').write_text('# personal rules\n')
        (mango / 'waybar').mkdir()
        (mango / 'waybar/config.jsonc').write_text('{"power":"loginctl poweroff","script":"WaybarCava.sh"}')
        for _ in range(2):
            result = self.run_install('--config-only')
            self.assertEqual(result.returncode, 0, result.stderr)
            environment = (mango / 'env.conf').read_text()
            self.assertIn('env=PERSONAL_SETTING,keep', environment)
            self.assertNotIn('pt_BR', environment)
            for name, value in [('LANG', 'C.UTF-8'), ('LC_ALL', 'C.UTF-8'), ('LANGUAGE', 'en'), ('LC_MESSAGES', 'C.UTF-8'), ('LC_TIME', 'C.UTF-8')]:
                self.assertEqual(environment.count(f'env={name},{value}'), 1)
            # The old keyboard is adopted by the first generation (local/ only).
            self.assertTrue((mango / 'local/current').is_symlink())
            self.assertIn('xkb_rules_layout=br', (mango / 'local/current/input.conf').read_text())
            self.assertNotIn('xkb_rules_variant=', (mango / 'local/current/input.conf').read_text())
            self.assertIn('DP-9', (mango / 'local/monitor.conf').read_text())
            self.assertEqual((mango / 'apps.conf').read_text(), 'START_BROWSER=1\n')
            self.assertTrue((mango / 'bind.conf').read_text().startswith('# personal bindings\n'))
            self.assertEqual((mango / 'bind.conf').read_text().count('bind=SUPER,F1,'), 1)
            binds = (mango / 'bind.conf').read_text()
            self.assertEqual(binds.count('bind=none,XF86MonBrightnessUp,'), 1)
            self.assertEqual(binds.count('bind=none,XF86MonBrightnessDown,'), 1)
            self.assertIn('XF86MonBrightnessDown,spawn,custom-down', binds)
            self.assertNotIn('bind=SUPER,slash,', (mango / 'bind.conf').read_text())
            self.assertIn('loginctl poweroff', (mango / 'waybar/config.jsonc').read_text())
            self.assertIn('waybar-cava.sh', (mango / 'waybar/config.jsonc').read_text())
            (mango / 'local/custom.conf').write_text('gap_outer_horizontal=17\n')
        self.assertEqual((mango / 'local/custom.conf').read_text(), 'gap_outer_horizontal=17\n')
        backups = list((self.home / 'state/victoria/backups').glob('install-*'))
        self.assertEqual(len(backups), 2)
        # Section 5 snapshot before each deployment, checkable by the recovery tool.
        snapshots = sorted(p.name for p in (self.home / '.local/state/victoria-backups').iterdir() if not p.name.startswith('.'))
        self.assertEqual(len(snapshots), 2)
        recovery = self.home / '.local/lib/victoria-recovery/rollback-victoria.sh'
        self.assertTrue(recovery.stat().st_mode & 0o100)
        check = subprocess.run(['bash', str(recovery), '--check', snapshots[0]], env=self.env, text=True, capture_output=True, timeout=60)
        self.assertEqual(check.returncode, 0, check.stderr)
        self.assertTrue(any((b / '.config/mango/config.conf').read_text().startswith('xkb_rules_layout=br') for b in backups))
        import json
        notifications = json.loads((self.home / '.config/swaync/config.json').read_text())
        self.assertIn('MON TUE', notifications['widget-config']['label#calendar']['text'])
        self.assertNotIn('/home/julia', json.dumps(notifications))
        self.assertTrue((self.home / '.config/swaync/style.css').is_file())
        self.assertIn('example-personal-command &', (mango / 'local/autostart.sh').read_text())
        self.assertNotIn('victoria-controls', (mango / 'local/autostart.sh').read_text())
        self.assertTrue((mango / 'rule.conf').read_text().startswith('# personal rules'))
        self.assertTrue((mango / 'config/hyprlock/hyprlock.conf').is_file())
        self.assertTrue((self.home / '.config/swaync/performance-on.svg').is_file())
        self.assertTrue((self.home / '.config/wlogout/icons/lock.svg').is_file())
        self.assertFalse((self.home / 'forbidden').exists())
        self.assertFalse((mango / 'tests').exists())
        self.assertFalse((mango / '.git').exists())
        self.assertFalse((mango / 'scripts/__pycache__').exists())
        self.assertTrue((self.home / '.local/share/icons/Animated-Mew-Cursor/index.theme').is_file())
        self.assertTrue((mango / 'config/terminal_configs/img_terminal/example.png').is_file())
        self.assertTrue((mango / 'scripts/waybar-cava.sh').stat().st_mode & 0o100)

    def test_stow_symlinked_root(self):
        # BUG-08: ~/.config/mango -> ~/dotfiles/mango/.config/mango (GNU Stow).
        from test_theme import ThemeTests
        theme = ThemeTests(); theme.setUp(); self.addCleanup(theme.doCleanups)
        (self.bin / 'wallust').write_text((theme.bin / 'wallust').read_text())
        real = self.home / 'dotfiles/mango/.config/mango'; real.mkdir(parents=True)
        (self.home / 'dotfiles/.git').mkdir()
        (real / 'local').mkdir()
        (real / 'local/custom.conf').write_text('gaps_in=3\n')
        (self.home / '.config').mkdir()
        link = self.home / '.config/mango'
        link.symlink_to('../dotfiles/mango/.config/mango')
        for _ in range(2):
            result = self.run_install('--config-only')
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(link.is_symlink())
        self.assertEqual(os.readlink(link), '../dotfiles/mango/.config/mango')
        self.assertTrue((real / 'config.conf').is_file())
        self.assertTrue((real / 'local/current').is_symlink())
        self.assertEqual((real / 'local/custom.conf').read_text(), 'gaps_in=3\n')
        self.assertFalse((self.home / 'forbidden').exists())

    def test_symlinked_root_outside_home_is_refused(self):
        outside = tempfile.TemporaryDirectory(prefix='victoria-outside-'); self.addCleanup(outside.cleanup)
        (self.home / '.config').mkdir()
        (self.home / '.config/mango').symlink_to(outside.name)
        result = self.run_install('--config-only')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(list(Path(outside.name).iterdir()), [])

    def test_dry_run_and_diagnostic_are_read_only(self):
        before = sorted(str(p.relative_to(self.home)) for p in self.home.rglob('*'))
        for args in [('--config-only', '--dry-run'), ('--diagnose', '--dry-run'), ('--diagnose',)]:
            result = self.run_install(*args)
            self.assertIn(result.returncode, (0, 1), result.stderr)
        self.assertEqual(before, sorted(str(p.relative_to(self.home)) for p in self.home.rglob('*')))
