"""Regression tests: isolated HOME, mocked applications, no package installs."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
INSTALL = '\n'.join((ROOT / 'installer' / name).read_text() for name in ('full.sh', 'packages.sh', 'desktop.sh'))


def section(start, end):
    return INSTALL.split(start, 1)[1].split(end, 1)[0]


class InstallerTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix='victoria test ')
        self.addCleanup(self.tmp.cleanup)
        self.home = Path(self.tmp.name)
        self.bin = self.home / 'bin'
        self.bin.mkdir()
        # A display name of its own: session-scoped process matching can never
        # reach the real desktop's bar.
        self.display = f'victoria-test-{os.getpid()}-{id(self)}'
        self.env = dict(os.environ, HOME=str(self.home), PATH=f'{self.bin}:/usr/bin:/bin', WAYLAND_DISPLAY=self.display,
                        XDG_CACHE_HOME=str(self.home / 'cache'), XDG_RUNTIME_DIR=str(self.home / 'runtime'))
        (self.home / 'runtime').mkdir()

    def mock(self, name, body):
        path = self.bin / name
        path.write_text('#!/bin/bash\n' + body + '\n')
        path.chmod(0o755)

    def run_bash(self, script, data='', check=True):
        return subprocess.run(['/bin/bash', '-euc', script], input=data, text=True,
                              env=self.env, capture_output=True, check=check, timeout=15)

    def test_dry_run_and_help_never_execute_mutating_commands(self):
        for cmd in ('sudo', 'pacman', 'git', 'mkdir', 'mv', 'cp', 'rm', 'curl', 'timeout', 'tput'):
            self.mock(cmd, 'echo called >> "$HOME/unexpected-command"; exit 99')
        before = sorted(str(p.relative_to(self.home)) for p in self.home.rglob('*'))
        for arg in ('--dry-run', '--help'):
            r = subprocess.run(['/bin/bash', str(ROOT / 'install.sh'), arg], env=self.env,
                               text=True, capture_output=True, timeout=5)
            self.assertEqual(r.returncode, 0, r.stderr)
        after = sorted(str(p.relative_to(self.home)) for p in self.home.rglob('*'))
        self.assertEqual(before, after)

    def test_unknown_argument_fails(self):
        r = self.run_bash(f'bash "{ROOT}/install.sh" --unknown', check=False)
        self.assertEqual(r.returncode, 2)

    def test_all_browser_and_app_choices(self):
        choices = section('# Application choices are stored separately from autostart commands.', '# Back up every user')
        functions = 'confirm() { local a; read -r a || return 1; [[ "$a" == y ]]; }; warn() { :; }; err() { :; };\n'
        for number, command in ((1, 'helium-browser'), (2, 'firefox'), (3, 'brave'), (4, '')):
            for discord in (0, 1):
                for spotify in (0, 1):
                    answers = ['y' if discord else 'n', 'y' if spotify else 'n', str(number)]
                    answers += ['n'] * (discord + spotify + bool(command))
                    result = self.run_bash(functions + choices + '\nprintf "RESULT:%s,%s,%s,%s,%s,%s" "$INSTALL_DISCORD" "$INSTALL_SPOTIFY" "$BROWSER_COMMAND" "$START_DISCORD" "$START_SPOTIFY" "$START_BROWSER"', '\n'.join(answers) + '\n')
                    self.assertIn(f'RESULT:{discord},{spotify},{command},0,0,0', result.stdout)

    def test_backup_preserves_existing_files_and_symlinks(self):
        kitty = self.home / '.config/kitty'
        kitty.mkdir(parents=True)
        (kitty / 'kitty.conf').write_text('my settings')
        (kitty / 'link').symlink_to('kitty.conf')
        block = section('# Back up every user', '# ---------- where are the dotfiles')
        # The marker splits a prose comment, so resume at the first statement.
        block = block[block.index('BACKUP_ROOT='):]
        result = self.run_bash('info() { :; };\n' + block + '\nprintf "%s" "$BACKUP_DIR"')
        backup = Path(result.stdout)
        self.assertEqual((backup / '.config/kitty/kitty.conf').read_text(), 'my settings')
        self.assertTrue((backup / '.config/kitty/link').is_symlink())
        self.assertEqual((kitty / 'kitty.conf').read_text(), 'my settings')

    def test_qt_theme_and_repeated_app_configuration(self):
        config = self.home / '.config/mango'
        config.mkdir(parents=True)
        for filename in ('env.conf', 'autostart.sh', 'bind.conf'):
            (config / filename).write_text((ROOT / 'config/mango' / filename).read_text())
        self.mock('gsettings', 'exit 0')
        self.mock('xdg-settings', 'exit 0')
        backup = self.home / 'backup'; backup.mkdir()
        block = '# Qt widgets' + section('# Qt widgets', '# ---------- fastfetch')
        prefix = f'CONFIG_DIR="$HOME/.config/mango"; AUTOSTART="$CONFIG_DIR/autostart.sh"; BACKUP_DIR="$HOME/backup"; warn() {{ :; }}; info() {{ :; }};\n'
        for browser, discord, spotify in [('firefox', 1, 1), ('', 0, 0), ('brave', 1, 0)]:
            values = f'BROWSER_COMMAND={browser}; BROWSER_DESKTOP=""; INSTALL_DISCORD={discord}; INSTALL_SPOTIFY={spotify}; START_DISCORD=0; START_SPOTIFY=0; START_BROWSER=0;\n'
            self.run_bash(prefix + values + block)
            binds = (config / 'bind.conf').read_text()
            self.assertEqual(binds.count('bind=SUPER,w,spawn,'), int(bool(browser)))
            self.assertEqual(binds.count('bind=SUPER,a,spawn,'), discord)
            self.assertEqual(binds.count('bind=SUPER,s,spawn,'), spotify)
            self.assertEqual((config / 'env.conf').read_text().count('env=QT_STYLE_OVERRIDE,kvantum'), 1)
        self.assertIn('theme=MateriaDark', (self.home / '.config/Kvantum/kvantum.kvconfig').read_text())

    def test_waybar_retries_failure_and_cleans_runtime_config(self):
        config = self.home / '.config/mango/waybar'
        config.mkdir(parents=True)
        (config / 'config.jsonc').write_text('{}')
        (config / 'style.css').write_text('')
        self.mock('waybar', 'echo call >> "$HOME/calls"; exit 1')
        self.mock('sleep', ':')
        r = subprocess.run(['bash', str(ROOT / 'scripts/waybar-launch.sh')], env=self.env, capture_output=True, timeout=5)
        self.assertEqual(r.returncode, 1)
        self.assertEqual(len((self.home / 'calls').read_text().splitlines()), 5)
        self.assertEqual(list((self.home / 'runtime/victoria' / self.display).glob('waybar-config.*')), [])

    def test_waybar_does_not_retry_clean_exit(self):
        config = self.home / '.config/mango/waybar'; config.mkdir(parents=True)
        (config / 'config.jsonc').write_text('{}'); (config / 'style.css').write_text('')
        self.mock('waybar', 'echo call >> "$HOME/calls"; exit 0')
        self.run_bash(f'bash "{ROOT}/scripts/waybar-launch.sh"')
        self.assertEqual((self.home / 'calls').read_text().splitlines(), ['call'])

    def test_explicit_autostart_choices(self):
        choices = section('# Application choices are stored separately from autostart commands.', '# Back up every user')
        functions = 'confirm() { local a; read -r a || return 1; [[ "$a" == y ]]; }; warn() { :; }; err() { :; };\n'
        result = self.run_bash(functions + choices + '\nprintf "START:%s,%s,%s" "$START_DISCORD" "$START_SPOTIFY" "$START_BROWSER"', 'y\ny\n2\ny\ny\ny\n')
        self.assertIn('START:1,1,1', result.stdout)

    def test_existing_waybar_lock_does_not_reload_or_start_new_process(self):
        import fcntl
        state = self.home / 'runtime/victoria' / self.display
        state.mkdir(parents=True)
        self.mock('waybar', 'echo unexpected > "$HOME/new-waybar"')
        self.mock('pkill', 'printf "%s " "$@" > "$HOME/reload"')
        with (state / 'waybar-launcher.lock').open('w') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.run_bash(f'bash "{ROOT}/scripts/waybar-launch.sh"')
        self.assertFalse((self.home / 'new-waybar').exists())
        self.assertFalse((self.home / 'reload').exists())

    # ------------------------------------------------------------------
    # Pacote 3D: Rust shell releases
    # ------------------------------------------------------------------
    def fake_workspace(self, flavour='one', fail=False, broken_version=False):
        """A victoria-shell stand-in and a fake cargo that writes four
        executables into $CARGO_TARGET_DIR/release."""
        ws = self.home / 'ws'
        ws.mkdir(exist_ok=True)
        (ws / 'Cargo.toml').write_text('[workspace.package]\nversion = "0.3.0"\n')
        exit_code = 1 if broken_version else 0
        self.mock('cargo', f"""
echo "$@" >> "$HOME/cargo-args"
[[ "$CARGO_TARGET_DIR" == "$HOME/cache/victoria/cargo-target" ]] || exit 7
{'exit 101' if fail else ''}
mkdir -p "$CARGO_TARGET_DIR/release"
for n in victoria-ctl victoria-daemon victoria-panels victoria-settings; do
    cat > "$CARGO_TARGET_DIR/release/$n" <<EOS
#!/bin/bash
# build {flavour}
[[ "\\$1" == --version ]] && {{ echo "$n 0.3.0"; exit {exit_code}; }}
[[ "\\$1" == --migrate ]] && {{ echo migrated >> "\\$HOME/migrations"; echo 'Settings migrated to schema 2.'; exit 0; }}
exit 0
EOS
    chmod +x "$CARGO_TARGET_DIR/release/$n"
done
""")
        return ws

    def deploy_rust(self, ws, check=True):
        return subprocess.run([sys.executable, str(ROOT / 'installer/deploy.py'), 'rust', str(ws)],
                              env=self.env, capture_output=True, text=True, timeout=60, check=check)

    def test_rust_release_is_installed_atomically_with_links(self):
        ws = self.fake_workspace('one')
        r = self.deploy_rust(ws)
        lib = self.home / '.local/lib/victoria'
        current = os.readlink(lib / 'current')
        self.assertRegex(current, r'^releases/0\.3\.0-[0-9a-f]{12}$')
        self.assertIn('--release --locked', (self.home / 'cargo-args').read_text())
        for name in ('victoria-ctl', 'victoria-daemon', 'victoria-panels', 'victoria-settings'):
            link = self.home / '.local/bin' / name
            self.assertTrue(link.is_symlink(), name)
            self.assertEqual(link.resolve(), (lib / current / 'bin' / name).resolve())
            self.assertTrue(os.access(link, os.X_OK))
        self.assertFalse((lib / 'previous').exists())
        self.assertFalse(any(p.name.startswith('.') for p in (lib / 'releases').iterdir()))
        # The same build again: same directory, no previous link, nothing duplicated.
        self.deploy_rust(ws)
        self.assertEqual(os.readlink(lib / 'current'), current)
        self.assertEqual(len(list((lib / 'releases').iterdir())), 1)
        self.assertIn('Rust shell installed', r.stdout)

    def test_rust_new_build_keeps_previous_and_prunes(self):
        lib = self.home / '.local/lib/victoria'
        seen = []
        for flavour in ('a', 'b', 'c', 'd', 'e'):
            self.deploy_rust(self.fake_workspace(flavour))
            seen.append(os.readlink(lib / 'current'))
        self.assertEqual(len(set(seen)), 5)
        self.assertEqual(os.readlink(lib / 'previous'), seen[-2])
        kept = {f'releases/{p.name}' for p in (lib / 'releases').iterdir()}
        self.assertEqual(len(kept), 3)
        self.assertTrue({seen[-1], seen[-2]} <= kept)

    def test_rust_build_failure_keeps_the_running_release(self):
        lib = self.home / '.local/lib/victoria'
        self.deploy_rust(self.fake_workspace('good'))
        before = os.readlink(lib / 'current')
        r = self.deploy_rust(self.fake_workspace('bad', fail=True), check=False)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn('cargo build failed', r.stderr)
        self.assertEqual(os.readlink(lib / 'current'), before)
        r = self.deploy_rust(self.fake_workspace('broken', broken_version=True), check=False)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn('--version failed', r.stderr)
        self.assertEqual(os.readlink(lib / 'current'), before)
        self.assertTrue((self.home / '.local/bin/victoria-daemon').resolve().is_file())

    def test_rust_link_failure_preserves_version_and_manual_binary(self):
        self.deploy_rust(self.fake_workspace('good'))
        current = self.home / '.local/lib/victoria/current'
        before = os.readlink(current)
        bin_dir = self.home / '.local/bin'
        manual = bin_dir / 'victoria-ctl'
        manual.unlink()
        manual.write_text('manual')
        blocked = bin_dir / 'victoria-settings'
        blocked.unlink()
        blocked.mkdir()
        result = self.deploy_rust(self.fake_workspace('next'), check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(os.readlink(current), before)
        self.assertEqual(manual.read_text(), 'manual')
        self.assertTrue(blocked.is_dir())

    def test_rust_without_cargo_fails_cleanly(self):
        ws = self.fake_workspace()
        (self.bin / 'cargo').unlink()
        env = dict(self.env, PATH=str(self.bin))
        r = subprocess.run([sys.executable, str(ROOT / 'installer/deploy.py'), 'rust', str(ws)],
                           env=env, capture_output=True, text=True, timeout=30)
        self.assertNotEqual(r.returncode, 0)
        self.assertIn('cargo is not installed', r.stderr)
        self.assertFalse((self.home / '.local/lib/victoria/current').exists())

    def test_rust_install_moves_manual_binaries_aside_and_migrates(self):
        (self.home / '.local/bin').mkdir(parents=True)
        (self.home / '.local/bin/victoria-ctl').write_text('#!/bin/sh\necho manual\n')
        (self.home / '.config/mango/local').mkdir(parents=True)
        (self.home / '.config/mango/local/settings.json').write_text('{}')
        self.deploy_rust(self.fake_workspace())
        aside = self.home / '.local/lib/victoria/replaced/victoria-ctl'
        self.assertEqual(aside.read_text(), '#!/bin/sh\necho manual\n')
        self.assertTrue((self.home / '.local/bin/victoria-ctl').is_symlink())
        self.assertEqual((self.home / 'migrations').read_text(), 'migrated\n')

    def test_rust_choice_adds_the_toolchain_per_distro(self):
        self.assertIn('confirm "Build and use the Rust shell (victoria-shell)?" && INSTALL_RUST=1', INSTALL)
        arch = section('# Rust toolchain for victoria-shell', 'step "Packages')
        self.assertIn('PACKAGES+=(rust)', arch)
        self.assertIn('! command -v cargo', arch, 'rustup users keep their toolchain')
        self.assertIn('FEDORA_PACKAGES+=(cargo rust libxkbcommon-devel', INSTALL)
        self.assertIn('cargo rustc pkg-config libxkbcommon', INSTALL)
        rust = section('# ---------- Rust shell ----------', '# ---------- health check ----------')
        self.assertIn('deploy.py" rust', rust)
        self.assertIn('Quickshell stays the bar', rust)
        # The backend switches to rust only after a successful install.
        self.assertLess(rust.index('deploy.py" rust; then'), rust.index('local/bar-backend'))

    def test_install_sh_rust_mode_dry_run(self):
        self.mock('cargo', 'echo called > "$HOME/unexpected"; exit 99')
        r = subprocess.run(['/bin/bash', str(ROOT / 'install.sh'), '--rust', '--dry-run'], env=self.env,
                           text=True, capture_output=True, timeout=5)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn('releases/<build-id>', r.stdout)
        self.assertFalse((self.home / 'unexpected').exists())

    def test_session_scripts_find_the_rust_shell_without_local_bin_in_path(self):
        # Mango's login PATH lacks ~/.local/bin; binds and the bar must still
        # reach the Rust binaries installed there.
        local_bin = self.home / '.local/bin'
        local_bin.mkdir(parents=True)
        ctl = local_bin / 'victoria-ctl'
        ctl.write_text('#!/bin/sh\necho "$@" >> "$HOME/ctl-args"\n')
        ctl.chmod(0o755)
        (self.home / '.config/mango/local').mkdir(parents=True)
        (self.home / '.config/mango/local/bar-backend').write_text('rust\n')
        self.run_bash(f'bash "{ROOT}/scripts/victoria-action.sh" wallpaper')
        self.assertEqual((self.home / 'ctl-args').read_text(), 'panel open wallpaper\n')
        r = self.run_bash(f'. "{ROOT}/scripts/victoria-session.sh"; command -v victoria-ctl')
        self.assertEqual(r.stdout.strip(), str(ctl))

    def test_shell_syntax(self):
        for script in ROOT.rglob('*.sh'):
            subprocess.run(['bash', '-n', str(script)], check=True, capture_output=True)
        subprocess.run(['sh', '-n', str(ROOT / 'config/mango/autostart.sh')], check=True)


if __name__ == '__main__':
    unittest.main(verbosity=2)
