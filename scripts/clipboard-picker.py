#!/usr/bin/env python3
"""Clipboard history over cliphist, byte-exact from listing to restore.

Every history line ("ID<TAB>preview") is kept as the original, opaque bytes;
labels shown in menus are a separate, lossy representation. Restoring hands
the original line to `cliphist decode` on stdin, checks the result, and only
then gives the exact bytes to `wl-copy` (with the MIME type when the preview
names one), so a failed decode never touches the current clipboard.
Thumbnails decode each entry independently and pass the bytes to an image
decoder with pixel and size limits; they are cached privately per entry ID and
per identity of the cliphist database.

    clipboard-picker.py               menu (GTK browser, else fuzzel)
    clipboard-picker.py --list-json   one JSON object per entry (Quickshell)
    clipboard-picker.py --restore ID  copy entry ID back to the clipboard
    clipboard-picker.py --delete ID   remove entry ID from the history
    clipboard-picker.py --thumbs      IDs on stdin -> "ID<TAB>thumbnail path"
"""
import fcntl
import json
import os
from pathlib import Path
import re
import subprocess
import sys

MAX_ENTRIES = 300
MAX_THUMBS = 40
MAX_IMAGE_BYTES = 32 * 1024 * 1024
IMAGE_MIME = {'png': 'image/png', 'jpeg': 'image/jpeg', 'jpg': 'image/jpeg', 'webp': 'image/webp',
              'bmp': 'image/bmp', 'gif': 'image/gif'}
BINARY = re.compile(rb'^\[\[ binary data .*? (png|jpeg|jpg|webp|bmp|gif)\b', re.I)


def notify(message):
    subprocess.run(['notify-send','-a','Victoria','Clipboard history',message],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,check=False)


def fuzzel_config():
    generated = Path.home() / '.config/mango/local/current/fuzzel.ini'
    return generated if generated.exists() else Path.home() / '.config/mango/config/fuzzel.ini'


def listing():
    """Raw history lines. Only LF separates entries: CR or other bytes belong to previews."""
    result = subprocess.run(['cliphist','list'],capture_output=True,timeout=10)
    if result.returncode:
        raise RuntimeError('Could not read clipboard history. Your current clipboard was left unchanged.')
    return result.stdout, [row for row in result.stdout.split(b'\n') if row]


def entry_id(row):
    ident = row.partition(b'\t')[0]
    if not ident.isdigit():
        raise RuntimeError('Invalid history entry. Your current clipboard was left unchanged.')
    return ident.decode('ascii')


def mime(row):
    match = BINARY.match(row.partition(b'\t')[2])
    return IMAGE_MIME[match.group(1).decode().lower()] if match else None


def label(row):
    return row.partition(b'\t')[2].decode('utf-8','replace')


def decode(row):
    decoded = subprocess.run(['cliphist','decode'],input=row+b'\n',capture_output=True,timeout=15)
    if decoded.returncode or not decoded.stdout:
        raise RuntimeError('This history entry could not be restored. Your current clipboard was left unchanged.')
    return decoded.stdout


def restore(row):
    data = decode(row)
    args = ['wl-copy']
    kind = mime(row)
    if kind:
        args += ['--type', kind]
    # Keep bytes and all whitespace; without a known MIME wl-copy infers it.
    copied=subprocess.run(args,input=data,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,timeout=10)
    if copied.returncode:raise RuntimeError('Could not restore the clipboard entry.')


def find(ident):
    if not re.fullmatch(r'[0-9]{1,20}', str(ident)):
        raise RuntimeError('Invalid history entry. Your current clipboard was left unchanged.')
    _raw, rows = listing()
    for row in rows:
        if row.partition(b'\t')[0] == str(ident).encode():
            return row
    raise RuntimeError('That entry is no longer in the clipboard history.')


def pick(chooser=None):
    raw, rows = listing()
    if not rows:
        notify('No clipboard history yet. Copy something first.');return
    if chooser is not None:
        index=chooser(rows)
        if index is None:return
    else:
        # An index identifies the original row even with identical/truncated previews.
        selection=subprocess.run(['fuzzel','--config',str(fuzzel_config()),
                                  '--dmenu','--index','--only-match','--with-nth','2','--prompt','Clipboard ❯ '],
                                 input=raw,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL)
        if selection.returncode:return  # Escape must never touch the clipboard.
        try:index=int(selection.stdout.strip())
        except ValueError:return
    if not 0<=index<len(rows):return
    row=rows[index]
    entry_id(row)
    restore(row)


def database_identity():
    base = Path(os.environ.get('XDG_CACHE_HOME') or Path.home() / '.cache') / 'cliphist/db'
    try:
        info = base.stat()
        return f'{info.st_dev:x}-{info.st_ino:x}'
    except OSError:
        return 'unknown'


def thumbnail_dir():
    root = Path(os.environ.get('XDG_CACHE_HOME') or Path.home() / '.cache') / 'victoria/clipboard-thumbs'
    folder = root / database_identity()
    folder.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(root, 0o700)
    return folder


def thumbnail(row, folder):
    """Decode this entry alone and pass its bytes to ImageMagick with limits."""
    if not mime(row):
        return None
    out = folder / f'{entry_id(row)}.png'
    if out.is_file() and out.stat().st_size:
        return out
    data = decode(row)
    if len(data) > MAX_IMAGE_BYTES:
        return None
    temporary = folder / f'.{out.name}.{os.getpid()}'
    try:
        made = subprocess.run(['magick', '-limit', 'memory', '64MiB', '-limit', 'map', '128MiB',
                               '-limit', 'width', '16KP', '-limit', 'height', '16KP', '-limit', 'area', '64MP',
                               '-limit', 'time', '10', '-', '-thumbnail', '160x100', '-strip', 'png:' + str(temporary)],
                              input=data, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=15)
        if made.returncode or not temporary.is_file() or not temporary.stat().st_size:
            return None
        os.chmod(temporary, 0o600)
        os.replace(temporary, out)
        return out
    finally:
        temporary.unlink(missing_ok=True)


def thumbs(stream):
    wanted = []
    for line in stream:
        ident = line.strip()
        if re.fullmatch(r'[0-9]{1,20}', ident) and ident not in wanted:
            wanted.append(ident)
    wanted = wanted[:MAX_THUMBS]
    if not wanted:
        return
    _raw, rows = listing()
    by_id = {row.partition(b'\t')[0].decode('ascii', 'replace'): row for row in rows}
    folder = thumbnail_dir()
    for ident in wanted:
        row = by_id.get(ident)
        if row is None:
            continue
        try:
            path = thumbnail(row, folder)
        except (OSError, RuntimeError, subprocess.SubprocessError):
            path = None
        if path:
            print(f'{ident}\t{path}', flush=True)
    # Drop thumbnails of entries that left the history.
    alive = {f'{ident}.png' for ident in by_id}
    for old in folder.glob('*.png'):
        if old.name not in alive:
            old.unlink(missing_ok=True)


def list_json():
    _raw, rows = listing()
    for row in rows[:MAX_ENTRIES]:
        try:
            ident = entry_id(row)
        except RuntimeError:
            continue
        kind = mime(row)
        print(json.dumps({'id': ident, 'text': label(row), 'image': bool(kind), 'mime': kind}, ensure_ascii=False))


def delete(ident):
    row = find(ident)
    result = subprocess.run(['cliphist','delete'],input=row+b'\n',capture_output=True,timeout=10)
    if result.returncode:
        raise RuntimeError('Could not remove that entry.')


def main(argv):
    runtime=Path(os.environ.get('XDG_RUNTIME_DIR') or Path.home()/'.cache')/'victoria-clipboard'
    runtime.mkdir(mode=0o700,parents=True,exist_ok=True)
    try:
        if len(argv) == 2 and argv[1] == '--list-json':
            list_json(); return 0
        if len(argv) == 2 and argv[1] == '--thumbs':
            thumbs(sys.stdin); return 0
        if len(argv) == 3 and argv[1] == '--restore':
            restore(find(argv[2])); return 0
        if len(argv) == 3 and argv[1] == '--delete':
            delete(argv[2]); return 0
        if len(argv) != 1:
            print(__doc__.strip().split('\n\n')[-1], file=sys.stderr); return 2
    except (OSError,RuntimeError,subprocess.SubprocessError) as exc:
        message=str(exc) if isinstance(exc,RuntimeError) else 'Clipboard history could not be used. Check cliphist and wl-clipboard.'
        try:notify(message)
        except OSError:pass
        return 1
    with (runtime/'picker.lock').open('w') as guard:
        try:fcntl.flock(guard,fcntl.LOCK_EX|fcntl.LOCK_NB)
        except BlockingIOError:return 0
        try:
            try:
                from clipboard_history import choose
            except (ImportError,ValueError):
                choose=None
            pick(choose)
        except (OSError,RuntimeError,subprocess.SubprocessError) as exc:
            # Do not expose history data or subprocess output in notifications.
            message=str(exc) if isinstance(exc,RuntimeError) else 'Clipboard history could not be opened. Check cliphist, fuzzel and wl-clipboard.'
            try:notify(message)
            except OSError:pass
            return 1
    return 0

if __name__=='__main__':sys.exit(main(sys.argv))
