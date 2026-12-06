#!/usr/bin/env python3
"""Explicit source-to-runtime mapping, with backups and preserved user overrides.

~/.config/mango may be a symlink (GNU Stow): every write into the live tree
goes through victoria_paths.Beneath, which resolves the root once, requires it
inside HOME and refuses any other symlink below it. local/ is never copied
back wholesale: only the files the installer owns there are created, and only
when missing (or, for monitor.conf, while it is still generated).
"""
import argparse
from contextlib import ExitStack
import fcntl
import hashlib
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
import monitors
import victoria_paths

HOME = Path.home()
CONFIG = HOME / '.config'
MANGO = CONFIG / 'mango'
MAPPING = {
    'config/quickshell': 'quickshell', 'config/hyprquickpaper': 'hyprquickpaper', 'config/mango': '.', 'config/hyprlock': 'config/hyprlock', 'config/swaync': 'config/swaync', 'config/waybar': 'waybar', 'scripts': 'scripts',
    'wallpapers': 'wallpaper', 'config/wallust': 'config/wallust',
    'config/fish': 'config/fish', 'config/rofi': 'config/rofi',
    'config/fuzzel/fuzzel.ini': 'config/fuzzel.ini', 'config/wlogout': 'config/wlogout',
    'config/fastfetch': 'config/terminal_configs', 'themes': 'config',
}


def copy(source, target):
    if source.is_dir():
        for item in source.iterdir():
            if item.name == '__pycache__':
                continue
            copy(item, target / item.name)
    else:
        # Never follow a destination symlink into unrelated user files.
        for parent in [target.parent, *target.parents]:
            if parent == HOME.parent:
                break
            if parent.is_symlink():
                raise RuntimeError(f'Refusing to write through directory symlink: {parent}')
        target.parent.mkdir(parents=True, exist_ok=True)
        fd, temporary = tempfile.mkstemp(dir=target.parent)
        os.close(fd)
        try:
            shutil.copy2(source, temporary)
            os.replace(temporary, target)
        finally:
            Path(temporary).unlink(missing_ok=True)


def copy_into(source, writer, relative=''):
    """Copy a file or tree into a Beneath root, keeping permission bits."""
    if source.is_dir():
        for item in sorted(source.iterdir()):
            if item.name == '__pycache__':
                continue
            copy_into(item, writer, f'{relative}/{item.name}' if relative else item.name)
    else:
        writer.write_bytes(relative, source.read_bytes(), stat.S_IMODE(source.stat().st_mode))


def previous_files():
    """Texts of the old tree the local/ migration needs, read before deploying over it."""
    found = {}
    for name in ('monitor.conf', 'config.conf', 'autostart.sh'):
        path = MANGO / name
        try:
            found[name] = path.read_text() if path.is_file() else None
        except (OSError, UnicodeDecodeError):
            found[name] = None
    return found


def has_rules(text):
    return bool(text) and any(line.strip() and not line.lstrip().startswith('#') for line in text.splitlines())


def prepare_local(writer, old, config_only=False):
    """Create the installer-owned files of local/ without touching the rest."""
    def read(relative):
        try:
            return writer.read_text(relative)
        except (FileNotFoundError, NotADirectoryError):
            return None
    writer.makedirs('local')
    # local/monitor.conf is the only monitor source (BUG-15). Regenerate it while
    # it is missing, empty or still generated; never rewrite personal rules
    # beyond closing the 1-2 px gap after a fractionally scaled output.
    personal = read('local/monitor.conf')
    if not has_rules(personal) or monitors.generated(personal):
        previous = old.get('monitor.conf')
        if has_rules(previous) and not monitors.generated(previous):
            content = monitors.migrate_adjacency(previous)[0]
        else:
            content = monitors.render(monitors.detect())
        if content != personal:
            writer.write_text('local/monitor.conf', content, 0o644)
    else:
        fixed, changes = monitors.migrate_adjacency(personal)
        if changes:
            writer.write_text('local/monitor.conf', fixed)
            print('local/monitor.conf: ' + '; '.join(changes), flush=True)
    # Keyboard of an older config.conf, adopted by the first generation only.
    if config_only and read('local/input.conf') is None and not writer.exists('local/current') and old.get('config.conf'):
        # Mango rejects empty values such as "xkb_rules_variant=".
        lines = [line for line in old['config.conf'].splitlines()
                 if re.match(r'^\s*(xkb_rules_\w+|repeat_rate|repeat_delay|numlock_on)\s*=\s*\S', line)]
        if lines:
            writer.write_text('local/input.conf', '\n'.join(lines) + '\n', 0o644)
    # Migrate the known legacy personal-startup block into local/autostart.sh.
    text = old.get('autostart.sh') or ''
    marker = '# Preferências pessoais preservadas na atualização.'
    if marker in text and read('local/autostart.sh') is None:
        tail = text.split(marker, 1)[1].split('# Show guided setup', 1)[0]
        lines = [line for line in tail.splitlines() if 'session-controls.py' not in line and 'victoria-controls.py' not in line]
        writer.write_text('local/autostart.sh', '#!/bin/sh\n# Personal startup commands, preserved on reinstall.\n'
                          + '\n'.join(lines).strip() + '\n', 0o755)


def stage(target, config_only=False, include_local=True):
    """Build the runtime tree in `target`.

    include_local copies the current local/ (generation links kept as links)
    for the full installer, which replaces the whole directory; the
    config-only install keeps local/ in place instead.
    """
    if ROOT == MANGO or MANGO in ROOT.parents:
        raise RuntimeError('Move the checkout outside ~/.config/mango before installing (for example ~/src/victoria-mangowm-dotfiles).')
    target = Path(target)
    for source, destination in MAPPING.items():
        copy(ROOT / source, target / destination)
    for script in target.rglob('*.sh'):
        script.chmod(script.stat().st_mode | 0o111)
    if config_only:
        for name in ('apps.conf', 'bind.conf', 'env.conf', 'rule.conf', 'waybar/config.jsonc'):
            if (MANGO / name).is_file():
                copy(MANGO / name, target / name)
        bar = target / 'waybar/config.jsonc'
        bar.write_text(bar.read_text().replace('WaybarCava.sh', 'waybar-cava.sh'))
    configure_cursor(target)
    configure_language(target)
    if include_local:
        if (MANGO / 'local').is_dir():
            shutil.copytree(MANGO / 'local', target / 'local', symlinks=True, dirs_exist_ok=True,
                            ignore=shutil.ignore_patterns('__pycache__', '*.lock'))
        writer = victoria_paths.Beneath(target, require_home=False)
        prepare_local(writer, previous_files(), config_only)
        for name in ('custom.conf', 'env.conf', 'performance.conf'):
            if not writer.exists('local/' + name):
                writer.write_text('local/' + name, '# Personal overrides; preserved by the installer.\n', 0o644)


def configure_language(target):
    """Apply the English desktop locale even when upgrading a preserved env.conf."""
    path = target / 'env.conf'
    text = path.read_text()
    for name, value in (
        ('LANG', 'C.UTF-8'), ('LC_ALL', 'C.UTF-8'), ('LANGUAGE', 'en'),
        ('LC_MESSAGES', 'C.UTF-8'), ('LC_TIME', 'C.UTF-8'),
    ):
        text = re.sub(r'^\s*env\s*=\s*' + name + r'\s*,[^\n]*', '', text, flags=re.M)
        text = text.rstrip() + f'\nenv={name},{value}\n'
    path.write_text(text)


def configure_cursor(target):
    """Preserve an available selected cursor; use the bundled theme otherwise.

    Mango exports env= lines to every client, so autostart.sh needs no copy."""
    selected = 'Animated-Mew-Cursor'
    previous = MANGO / 'config.conf'
    if previous.is_file():
        match = re.search(r'^cursor_theme=([A-Za-z0-9_. -]+)$', previous.read_text(), re.M)
        if match and match[1] not in ('.', '..'):
            candidate = match[1]
            roots = [ROOT / 'themes', HOME / '.local/share/icons', HOME / '.icons', Path('/usr/share/icons')]
            if any((root / candidate / 'cursors').is_dir() for root in roots):
                selected = candidate
    for name, pattern, value in (
        ('config.conf', r'^cursor_theme=.*$', f'cursor_theme={selected}'),
        ('env.conf', r'^env=XCURSOR_THEME,.*$', f'env=XCURSOR_THEME,{selected}'),
    ):
        path = target / name
        text, count = re.subn(pattern, lambda _: value, path.read_text(), flags=re.M)
        if not count:
            text += '\n' + value + '\n'
        path.write_text(text)


def snapshot():
    """Section 5 snapshot before anything in HOME changes; abort without it."""
    result = subprocess.run(['bash', str(ROOT / 'scripts/backup-victoria.sh'), '--quiet'],
                            capture_output=True, text=True, timeout=600)
    if result.returncode:
        raise RuntimeError('Snapshot failed, nothing was changed: ' + (result.stderr.strip() or f'exit {result.returncode}'))
    print(f'Snapshot: {result.stdout.strip()}', flush=True)


def install_recovery():
    """Recovery tools outside the configuration tree, usable from a plain TTY."""
    target = HOME / '.local/lib/victoria-recovery'
    target.mkdir(parents=True, exist_ok=True)
    for name in ('rollback-victoria.sh', 'backup-victoria.sh'):
        copy(ROOT / 'scripts' / name, target / name)
        (target / name).chmod(0o755)


def install():
    snapshot()
    with tempfile.TemporaryDirectory(prefix='victoria-deploy-') as temporary:
        staged = Path(temporary)
        stage(staged, config_only=True, include_local=False)
        old = previous_files()
        backup_root = Path(os.environ.get('XDG_STATE_HOME') or HOME / '.local/state') / 'victoria/backups'
        backup_root.mkdir(parents=True, exist_ok=True)
        backup = Path(tempfile.mkdtemp(prefix='install-', dir=backup_root))
        for name in ('mango', 'wallust', 'waypaper', 'fish', 'wlogout', 'kitty', 'fastfetch', 'swaync', 'gtk-3.0', 'gtk-4.0', 'Kvantum', 'qt5ct', 'qt6ct'):
            source = CONFIG / name
            if source.exists():
                shutil.copytree(source, backup / '.config' / name, symlinks=True)
        icons = HOME / '.local/share/icons/Animated-Mew-Cursor'
        if icons.exists():
            shutil.copytree(icons, backup / '.local/share/icons/Animated-Mew-Cursor', symlinks=True)
        state = Path(os.environ.get('XDG_STATE_HOME') or HOME / '.local/state') / 'waypaper'
        if state.exists():
            shutil.copytree(state, backup / 'waypaper-state', symlinks=True)
        for name in ('victoria.desktop', 'victoria-shortcuts.desktop'):
            source = HOME / '.local/share/applications' / name
            if source.exists():
                copy(source, backup / '.local/share/applications' / name)
        print(f'Backup: {backup}', flush=True)
        if not MANGO.exists() and not MANGO.is_symlink():
            MANGO.mkdir(parents=True)
        root = victoria_paths.Beneath(MANGO)
        copy_into(staged, root)
        prepare_local(root, old, config_only=True)
        sys.path.insert(0, str(MANGO / 'scripts'))
        import victoria_generation
        victoria_generation.ensure_skeleton(MANGO)
        install_recovery()
        copy(ROOT / 'themes/Animated-Mew-Cursor', icons)
        # Existing app preferences stay untouched; only new installations get defaults.
        for source, destination in (
            ('config/kitty/kitty.conf', 'kitty/kitty.conf'),
            ('config/fastfetch/fastfetch.jsonc', 'fastfetch/config.jsonc'),
            ('config/wlogout/layout', 'wlogout/layout'),
        ):
            if not (CONFIG / destination).exists():
                copy(ROOT / source, CONFIG / destination)
        copy(ROOT / 'config/wlogout/icons', CONFIG / 'wlogout/icons')
        for name in ('style.css', 'colors.css'):
            copy(ROOT / 'config/wlogout' / name, CONFIG / 'wlogout' / name)
        subprocess.run([sys.executable, str(MANGO / 'scripts/theme.py'), 'setup'], check=True)
        if shutil.which('wallust'):
            subprocess.run([sys.executable, str(MANGO / 'scripts/theme.py'), 'apply', '--install'], check=True)
        else:
            print('Wallust is missing: fallback colors are installed. Install wallust, then run ~/.config/mango/scripts/wallust-reload.sh.')
        print('User configurations installed. Packages, login manager and system services were not changed.')


# ---------------------------------------------------------------------------
# Rust shell (victoria-shell): one release per build, switched atomically.
# ---------------------------------------------------------------------------
RUST_BINARIES = ('victoria-ctl', 'victoria-daemon', 'victoria-panels', 'victoria-settings')
RUST_KEEP = 3


def rust_lib():
    return HOME / '.local/lib/victoria'


def _fsync_dir(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def _swap_symlink(link, target):
    """Point `link` at `target` with one rename (readers never see it missing)."""
    temporary = link.with_name(f'.{link.name}.{os.getpid()}.tmp')
    temporary.unlink(missing_ok=True)
    os.symlink(target, temporary)
    try:
        os.replace(temporary, link)
    finally:
        temporary.unlink(missing_ok=True)
    _fsync_dir(link.parent)


def build_id(binaries, version):
    """`<version>-<content hash>`: the same build always lands in the same directory."""
    digest = hashlib.sha256()
    for path in binaries:
        digest.update(path.name.encode() + b'\0')
        with open(path, 'rb') as stream:
            for block in iter(lambda: stream.read(1 << 20), b''):
                digest.update(block)
    return f'{version}-{digest.hexdigest()[:12]}'


def workspace_version(source):
    match = re.search(r'^version\s*=\s*"([0-9A-Za-z.+-]+)"', (source / 'Cargo.toml').read_text(), re.M)
    return match[1] if match else '0'


def cargo_build(source, target_dir, cargo='cargo'):
    """cargo build --release --locked into a private target directory (the
    checkout stays clean); returns the four release binaries."""
    if not shutil.which(cargo):
        raise RuntimeError('cargo is not installed')
    env = dict(os.environ, CARGO_TARGET_DIR=str(target_dir))
    result = subprocess.run([cargo, 'build', '--release', '--locked', '--manifest-path', str(source / 'Cargo.toml')],
                            env=env, timeout=3600)
    if result.returncode:
        raise RuntimeError(f'cargo build failed (exit {result.returncode})')
    binaries = [Path(target_dir) / 'release' / name for name in RUST_BINARIES]
    missing = [b.name for b in binaries if not b.is_file()]
    if missing:
        raise RuntimeError('cargo build did not produce ' + ', '.join(missing))
    return binaries


def install_release(binaries, version, lib=None, bin_dir=None):
    """Copy a build to releases/<build-id>/bin, smoke-test it, then swap
    `current` and the ~/.local/bin links. A failure before the swap leaves the
    running release untouched; returns the build id."""
    lib = Path(lib or rust_lib())
    bin_dir = Path(bin_dir or HOME / '.local/bin')
    lib.mkdir(parents=True, exist_ok=True)
    with (lib / '.install.lock').open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        return _install_release(binaries, version, lib, bin_dir)


def _install_release(binaries, version, lib, bin_dir):
    releases = lib / 'releases'
    releases.mkdir(parents=True, exist_ok=True)
    ident = build_id(binaries, version)
    final = releases / ident
    if not (final / 'bin').is_dir() or any(not (final / 'bin' / b.name).is_file() for b in binaries):
        staging = Path(tempfile.mkdtemp(prefix=f'.{ident}.', dir=releases))
        try:
            (staging / 'bin').mkdir()
            for b in binaries:
                destination = staging / 'bin' / b.name
                shutil.copyfile(b, destination)
                destination.chmod(0o755)
                with open(destination, 'rb') as stream:
                    os.fsync(stream.fileno())
            _fsync_dir(staging / 'bin')
            shutil.rmtree(final, ignore_errors=True)
            os.rename(staging, final)
            _fsync_dir(releases)
        except BaseException:
            shutil.rmtree(staging, ignore_errors=True)
            raise
    for name in ('victoria-ctl', 'victoria-daemon', 'victoria-settings'):
        exe = final / 'bin' / name
        if exe.exists():
            check = subprocess.run([str(exe), '--version'], capture_output=True, text=True, timeout=20)
            if check.returncode:
                raise RuntimeError(f'{name} --version failed: {check.stderr.strip() or check.returncode}')
    current = lib / 'current'
    previous = os.readlink(current) if current.is_symlink() else None
    bin_dir.mkdir(parents=True, exist_ok=True)
    relative = os.path.relpath(current / 'bin', bin_dir)
    with ExitStack() as undo:
        def publish(link, target, manual=False):
            if link.is_symlink():
                old = os.readlink(link)
                if old == target:
                    return
                undo.callback(_swap_symlink, link, old)
            elif link.exists():
                if not manual or not link.is_file():
                    raise RuntimeError(f'Unexpected installation destination: {link}')
                aside = lib / 'replaced' / link.name
                aside.parent.mkdir(exist_ok=True)
                if os.path.lexists(aside):
                    raise RuntimeError(f'Manual binary backup already exists: {aside}')
                os.replace(link, aside)
                undo.callback(os.replace, aside, link)
            else:
                undo.callback(link.unlink, missing_ok=True)
            _swap_symlink(link, target)

        for binary in binaries:
            publish(bin_dir / binary.name, f'{relative}/{binary.name}', manual=True)
        if previous and previous != f'releases/{ident}':
            publish(lib / 'previous', previous)
        publish(current, f'releases/{ident}')
        undo.pop_all()
    prune_releases(lib)
    return ident


def prune_releases(lib, keep=RUST_KEEP):
    releases = Path(lib) / 'releases'
    protected = set()
    for name in ('current', 'previous'):
        link = Path(lib) / name
        if link.is_symlink():
            protected.add(Path(os.readlink(link)).name)
    entries = sorted((p for p in releases.iterdir() if p.is_dir() and not p.name.startswith('.')),
                     key=lambda p: p.stat().st_mtime, reverse=True)
    for path in entries[keep:]:
        if path.name not in protected:
            shutil.rmtree(path, ignore_errors=True)


def migrate_settings(bin_dir=None):
    """Bring settings.json/quick.json to schema 2 (idempotent; v1 backups kept)."""
    exe = Path(bin_dir or HOME / '.local/bin') / 'victoria-settings'
    result = subprocess.run([str(exe), '--migrate'], capture_output=True, text=True, timeout=60)
    print(result.stdout.strip() or 'Settings already at schema 2.', flush=True)
    if result.returncode:
        raise RuntimeError('settings migration failed: ' + (result.stderr.strip() or str(result.returncode)))


def install_rust(source=None, cargo='cargo'):
    source = Path(source or ROOT / 'victoria-shell')
    cache = Path(os.environ.get('XDG_CACHE_HOME') or HOME / '.cache') / 'victoria/cargo-target'
    cache.mkdir(parents=True, exist_ok=True)
    binaries = cargo_build(source, cache, cargo)
    ident = install_release(binaries, workspace_version(source))
    print(f'Rust shell installed: ~/.local/lib/victoria/releases/{ident}', flush=True)
    if (MANGO / 'local/settings.json').exists() or (MANGO / 'local/current').exists():
        migrate_settings()
    return ident


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('command', choices=['stage', 'install', 'rust'])
    parser.add_argument('destination', nargs='?', type=Path)
    args = parser.parse_args()
    if sys.version_info < (3, 11):
        parser.error('Python 3.11+ is required.')
    if args.command == 'stage':
        if args.destination is None:
            parser.error('stage needs a destination')
        stage(args.destination)
    elif args.command == 'rust':
        install_rust(args.destination)
    else:
        install()


if __name__ == '__main__':
    try:
        main()
    except (OSError, RuntimeError, subprocess.CalledProcessError) as error:
        sys.exit(f'Installation failed: {error}')
