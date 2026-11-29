#!/usr/bin/env python3
"""Explicit source-to-runtime mapping, with backups and preserved user overrides."""
import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
import monitors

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


def stage(target, config_only=False):
    if ROOT == MANGO or MANGO in ROOT.parents:
        raise RuntimeError('Move the checkout outside ~/.config/mango before installing (for example ~/src/victoria-mangowm-dotfiles).')
    for source, destination in MAPPING.items():
        copy(ROOT / source, target / destination)
    for script in target.rglob('*.sh'):
        script.chmod(script.stat().st_mode | 0o111)
    local = target / 'local'
    if (MANGO / 'local').is_dir():
        copy(MANGO / 'local', local)
    local.mkdir(exist_ok=True)
    for name in ('input.conf', 'monitor.conf', 'custom.conf'):
        path = local / name
        if not path.exists():
            path.write_text('# Personal overrides; preserved by the installer.\n')
            if name == 'monitor.conf' and (MANGO / 'monitor.conf').is_file():
                previous = (MANGO / 'monitor.conf').read_text()
                if not previous.startswith(monitors.MARKER) and not monitors.legacy_defaults(previous):
                    copy(MANGO / 'monitor.conf', path)
            if name == 'input.conf' and config_only and (MANGO / 'config.conf').is_file():
                lines = (MANGO / 'config.conf').read_text().splitlines()
                # Mango rejects empty values such as "xkb_rules_variant=".
                path.write_text('\n'.join(line for line in lines if re.match(r'^\s*(xkb_rules_\w+|repeat_rate|repeat_delay|numlock_on)\s*=\s*\S', line)) + '\n')
    # Older deployments migrated the author's hardcoded pair into local overrides.
    # Remove only that exact untouched pair, never an edited personal layout.
    if monitors.legacy_defaults((local / 'monitor.conf').read_text()):
        (local / 'monitor.conf').write_text('# Personal monitor rules; preserved by the installer.\n')
    monitors.configure(target / 'monitor.conf')
    if config_only:
        for name in ('apps.conf', 'bind.conf', 'env.conf', 'rule.conf', 'waybar/config.jsonc'):
            if (MANGO / name).is_file():
                copy(MANGO / name, target / name)

        bar = target / 'waybar/config.jsonc'
        bar.write_text(bar.read_text().replace('WaybarCava.sh', 'waybar-cava.sh'))
    # Migrate the known legacy personal-startup block into the preserved local directory.
    old_autostart = MANGO / 'autostart.sh'
    personal = local / 'autostart.sh'
    if old_autostart.exists() and not personal.exists():
        marker = '# Preferências pessoais preservadas na atualização.'
        text = old_autostart.read_text()
        if marker in text:
            tail = text.split(marker, 1)[1].split('# Show guided setup', 1)[0]
            lines = [line for line in tail.splitlines() if 'session-controls.py' not in line and 'victoria-controls.py' not in line]
            personal.write_text('#!/bin/sh\n# Personal startup commands, preserved on reinstall.\n'+'\n'.join(lines).strip()+'\n')
    configure_cursor(target)
    configure_language(target)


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
    """Preserve an available selected cursor; use the bundled theme otherwise."""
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
        ('autostart.sh', r'^export XCURSOR_THEME=.*$', f'export XCURSOR_THEME="{selected}"'),
    ):
        path = target / name
        text, count = re.subn(pattern, lambda _: value, path.read_text(), flags=re.M)
        if not count:
            text += '\n' + value + '\n'
        path.write_text(text)


def install():
    with tempfile.TemporaryDirectory(prefix='victoria-deploy-') as temporary:
        staged = Path(temporary)
        stage(staged, config_only=True)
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
        copy(staged, MANGO)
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('command', choices=['stage', 'install'])
    parser.add_argument('destination', nargs='?', type=Path)
    args = parser.parse_args()
    if sys.version_info < (3, 11):
        parser.error('Python 3.11+ is required.')
    if args.command == 'stage':
        if args.destination is None:
            parser.error('stage needs a destination')
        stage(args.destination)
    else:
        install()


if __name__ == '__main__':
    try:
        main()
    except (OSError, RuntimeError, subprocess.CalledProcessError) as error:
        sys.exit(f'Installation failed: {error}')
