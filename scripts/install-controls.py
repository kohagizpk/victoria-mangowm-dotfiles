#!/usr/bin/env python3
"""Install discoverable desktop controls and unoccupied default shortcuts.

Files of the configuration tree that belong to a Git/Mercurial work tree (a
Stow-managed checkout, for example) are never rewritten here: they are the
user's versioned files and only change through their own commits (BUG-07/14).
Writes to local/ and to files outside the tree are always allowed.
"""
import sys
sys.dont_write_bytecode = True
from pathlib import Path
import re
from victoria_settings import atomic, MANGO, HOME, read_settings, save_appearance
import victoria_paths

ACTION = '~/.config/mango/scripts/victoria-action.sh'


def editable(path):
    """True for an existing file that we may migrate in place."""
    if not path.exists():
        return False
    try:
        inside_local = (MANGO / 'local') in path.parents
    except ValueError:
        inside_local = False
    return inside_local or not victoria_paths.under_vcs(path)


def install():
    # Migrate preserved overrides too, including installations without settings.json.
    # Options removed from Mango (0.19.9 dropped drag_tile_small) make the whole
    # config fail validation, which also blocks Victoria Settings from saving.
    for conf in (MANGO / 'config.conf', MANGO / 'local/custom.conf'):
        if editable(conf):
            text = conf.read_text()
            fixed = re.sub(r'(?m)^(\s*drag_tile_small\s*=.*)$', r'# \1  # removed in Mango 0.19.9', text)
            if fixed != text:
                atomic(conf, fixed)
    custom = MANGO / 'local/custom.conf'
    if custom.exists():
        atomic(custom, re.sub(r'(?m)^(\s*blur(?:_layer)?\s*=\s*)[^#\n]+', r'\g<1>0', custom.read_text()))
    script = str(MANGO / 'scripts/victoria-action.sh')
    # Desktop Exec quoting is not shell quoting.
    quoted = '"' + script.replace('\\', '\\\\').replace('"', '\\"').replace('`', '\\`').replace('$', '\\$') + '"'
    for suffix, name, arg in [('', 'Victoria Settings', ' settings'), ('-shortcuts', 'Victoria Shortcuts', ' shortcuts')]:
        atomic(HOME / f'.local/share/applications/victoria{suffix}.desktop',
               '[Desktop Entry]\nType=Application\nName=' + name + '\nComment=Personalize your Victoria desktop\n'
               'Exec=' + quoted + arg + '\nIcon=preferences-desktop\nTerminal=false\nCategories=Settings;DesktopSettings;\n')
    p = MANGO / 'bind.conf'
    if editable(p):
        text = p.read_text()
        # Older managed bindings move to the Quickshell panels (victoria-open.sh falls
        # back to the GTK/Rofi tools when the bar is Waybar). Personal bindings stay.
        opener = ACTION
        for old, new in [
            (r'^bind=SUPER,v,spawn_shell,cliphist list[^\n]*$', f'bind=SUPER,v,spawn,{opener} clipboard'),
            (r'^bind=SUPER,v,spawn,python3 ~/\.config/mango/scripts/clipboard-picker\.py\s*$', f'bind=SUPER,v,spawn,{opener} clipboard'),
            (r'^bind=SUPER,d,spawn,rofi -show drun -theme ~/\.config/mango/config/rofi/theme\.rasi\s*$', f'bind=SUPER,d,spawn,{opener} launcher'),
            (r'^bind=SUPER,f,spawn,waypaper\s*$', f'bind=SUPER,f,spawn,{opener} wallpaper'),
            # The action picks victoria-settings --wallpaper on the Rust bar and
            # still falls back to wallpaper-picker.sh on the legacy bars.
            (r'^bind=SUPER,f,spawn,~/\.config/mango/scripts/wallpaper-picker\.sh\s*$', f'bind=SUPER,f,spawn,{opener} wallpaper'),
            # "/" lands on Super+Q (ABNT2) or Super+7 (de, pt); F1 is the same key everywhere.
            (r'^bind=SUPER,slash,spawn,python3 ~/\.config/mango/scripts/victoria-controls\.py --shortcuts\s*$', f'bind=SUPER,F1,spawn,{opener} shortcuts'),
            (r'^bind=SUPER,slash,spawn,~/\.config/mango/scripts/victoria-open\.sh shortcuts\s*$', f'bind=SUPER,F1,spawn,{opener} shortcuts'),
            (r'^bind=SUPER,comma,spawn,python3 ~/\.config/mango/scripts/victoria-controls\.py\s*$', f'bind=SUPER,comma,spawn,{opener} settings'),
            (r'^bind=SUPER,c,spawn,python3 ~/\.config/mango/scripts/control-center\.py\s*$', f'bind=SUPER,c,spawn,{opener} control'),
            # The wrapper still works; new bindings name the action script directly.
            (r'^(bind=[^\n]*,spawn,)~/\.config/mango/scripts/victoria-open\.sh ', r'\g<1>' + opener + ' '),
            (r'^bind=SUPER,l,spawn,python3 ~/\.config/mango/scripts/session-controls\.py lock\s*$', f'bind=SUPER,l,spawn,{opener} lock'),
            (r'^bind=SUPER\+SHIFT,f,spawn,python3 ~/\.config/mango/scripts/victoria-controls\.py --focus\s*$', f'bind=SUPER+SHIFT,f,spawn,{opener} focus'),
            (r'^bind=SUPER\+SHIFT,p,spawn,python3 ~/\.config/mango/scripts/session-controls\.py performance\s*$', f'bind=SUPER+SHIFT,p,spawn,{opener} performance'),
        ]:
            text = re.sub(old, new, text, flags=re.M)
        # BUG-10: Alt+M quit the session without confirmation (and collides with
        # application menus). Logout now asks first, on Super+Shift+M.
        text = re.sub(r'(?m)^(\s*bind\s*=\s*ALT\s*,\s*m\s*,\s*quit\s*(?:,[^\n]*)?)$',
                      r'# \1  # replaced by Super+Shift+M (logout with confirmation)', text)
        for modifiers, key, command in [
            ('none', 'XF86MonBrightnessUp', '~/.config/mango/scripts/brightness.sh up'),
            ('none', 'XF86MonBrightnessDown', '~/.config/mango/scripts/brightness.sh down'),
            ('SUPER', 'F1', f'{opener} shortcuts'),
            ('SUPER', 'comma', f'{opener} settings'),
            ('SUPER+SHIFT', 'f', f'{opener} focus'),
            ('SUPER', 'c', f'{opener} control'),
            ('SUPER', 'l', f'{opener} lock'),
            ('SUPER+SHIFT', 'p', f'{opener} performance'),
            ('SUPER+SHIFT', 'm', f'{opener} logout-confirm'),
        ]:
            if not re.search(r'^bind\s*=\s*' + re.escape(modifiers) + r'\s*,\s*' + key + r'\s*,', text, re.M):
                text += f'\nbind={modifiers},{key},spawn,{command}\n'
        atomic(p, text)
    p = MANGO / 'rule.conf'
    if editable(p):
        text = p.read_text()
        if 'app_id:^io[.]victoria[.]Settings$' not in text:
            text += '\n# Keep desktop settings floating, with room for its controls.\nwindow_rule=is_floating:1,width:0.65,height:0.80,app_id:^io[.]victoria[.]Settings$\n'
        if 'app_id:^io[.]victoria[.]Mixer' not in text:
            text += '\nwindow_rule=is_floating:1,app_id:^io[.]victoria[.]Mixer.*$\n'
        for rule in [
            'layer_rule=animation_type_open:slide,animation_type_close:fade,layer_name:victoria-mixer',
            'window_rule=is_floating:1,app_id:^io[.]victoria[.]Wifi$',
            'window_rule=is_floating:1,no_animation:1,app_id:^io[.]victoria[.]Clipboard$',
        ]:
            if rule not in text:
                text += '\n' + rule + '\n'
        atomic(p, text)
    import importlib.util
    spec=importlib.util.spec_from_file_location('session_controls', MANGO/'scripts/session-controls.py')
    session=importlib.util.module_from_spec(spec);spec.loader.exec_module(session)
    session.ensure_overlay()
    p = MANGO / 'autostart.sh'
    if editable(p) and 'setsid -f' not in p.read_text():
        # Only installations older than the synchronous autostart (BUG-01).
        text = p.read_text().replace(
            'wl-paste --watch cliphist store >/dev/null 2>&1 &',
            'wl-paste --type text --watch cliphist store >/dev/null 2>&1 &\nwl-paste --type image --watch cliphist store >/dev/null 2>&1 &',
        )
        if '--first-run' not in text:
            text += '\n# Show guided setup until the user completes it.\npython3 "$HOME/.config/mango/scripts/victoria-controls.py" --first-run &\n'
        if 'idle-restart' not in text:
            text += '\npython3 "$HOME/.config/mango/scripts/session-controls.py" idle-restart &\n'
        atomic(p, text)

    # Own the notification D-Bus activation so mako/dunst/swaync can't grab the name
    # before the Quickshell bar registers (see scripts/notification-daemon.sh).
    atomic(HOME / '.local/share/dbus-1/services/org.freedesktop.Notifications.service',
           '[D-BUS Service]\nName=org.freedesktop.Notifications\nExec=/usr/bin/env bash '
           + str(MANGO / 'scripts/notification-daemon.sh') + '\n')

    # Victoria's own logout dialog uses local/current/wlogout (generated); this
    # only migrates a separately installed wlogout layout.
    for directory in (MANGO / 'config/wlogout', HOME / '.config/wlogout'):
        layout = directory / 'layout'
        if editable(layout):
            text = layout.read_text().replace('swaylock -f', 'python3 ~/.config/mango/scripts/session-controls.py lock')
            text = re.sub(r'("action"\s*:\s*)"hyprlock"', r'\1"python3 ~/.config/mango/scripts/session-controls.py lock"', text)
            text = text.replace('loginctl suspend', 'python3 ~/.config/mango/scripts/session-controls.py suspend')
            # Shut down/restart/hibernate report a refused action instead of failing silently.
            text = re.sub(r'("action"\s*:\s*)"(?:loginctl|systemctl) (poweroff|reboot|hibernate)"',
                          r'\1"python3 ~/.config/mango/scripts/session-controls.py \2"', text)
            atomic(layout, text)

    if (MANGO / 'local/settings.json').exists():
        save_appearance(read_settings())


if __name__ == '__main__':
    install()
