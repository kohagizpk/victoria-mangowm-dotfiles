#!/usr/bin/env python3
"""Shared paths and directory-fd based writes for the Victoria session.

The configuration root (~/.config/mango) may be a symlink, for example when
GNU Stow manages it. It is resolved once, must stay inside the canonical HOME,
and every later write walks *beneath* the resolved root with directory file
descriptors and O_NOFOLLOW, so a symlink planted inside the tree, a '..'
component or a directory swapped while we write can never redirect a write
outside the authorized root. The only links followed inside the tree are the
generation links Victoria creates itself (local/current, local/previous), and
those are re-checked at the moment they are opened.
"""
import errno
import os
from pathlib import Path, PurePosixPath
import re
import stat

# Links inside the tree that Victoria creates and may follow, with the only
# target shape allowed for each: a direct child of local/generations.
ALLOWED_LINKS = {
    ('local', 'current'): re.compile(r'^generations/[A-Za-z0-9_.-]+$'),
    ('local', 'previous'): re.compile(r'^generations/[A-Za-z0-9_.-]+$'),
}
DIR_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC


class UnsafePath(RuntimeError):
    """A path would leave the authorized root or cross an unexpected symlink."""


def home():
    return Path.home()


def canonical_home(home=None):
    return Path(os.path.realpath(home if home is not None else Path.home()))


def mango():
    return Path.home() / '.config/mango'


def state_dir():
    return Path(os.environ.get('XDG_STATE_HOME') or Path.home() / '.local/state') / 'victoria'


def cache_dir():
    return Path(os.environ.get('XDG_CACHE_HOME') or Path.home() / '.cache')


def runtime_dir():
    """Per-session runtime directory: two compositors of one user never share it."""
    base = Path(os.environ.get('XDG_RUNTIME_DIR') or cache_dir())
    display = re.sub(r'[^A-Za-z0-9_.-]', '_', os.environ.get('WAYLAND_DISPLAY') or 'no-display')
    return base / 'victoria' / display


def authorized_root(path=None, require_home=True, home=None):
    """Resolve the configuration root once; refuse targets outside HOME.

    A root symlink is legitimate (Stow), but its real target must be a
    directory strictly inside the canonical HOME and must not be HOME itself.
    """
    path = Path(path) if path is not None else mango()
    real = Path(os.path.realpath(path))
    if require_home:
        top = canonical_home(home)
        if real == top or top not in real.parents:
            raise UnsafePath(f'{path} resolves to {real}, outside {top}')
    return real


def relative_parts(relative):
    """Split a relative path, refusing absolute paths, '..' and empty names."""
    text = str(relative)
    if not text or text.startswith('/') or '\0' in text:
        raise UnsafePath(f'Not a relative path: {text!r}')
    parts = [p for p in PurePosixPath(text).parts if p not in ('', '.')]
    if not parts or any(p == '..' for p in parts):
        raise UnsafePath(f'Refusing path with "..": {text}')
    return parts


def under_vcs(path):
    """True when path lies inside a Git/Mercurial work tree (no VCS commands run)."""
    real = Path(os.path.realpath(path))
    for parent in (real, *real.parents):
        if (parent / '.git').exists() or (parent / '.hg').exists():
            return True
    return False


class Beneath:
    """Directory-fd operations confined to one authorized root."""

    def __init__(self, root, require_home=True, allowed_links=ALLOWED_LINKS, home=None):
        self.root = authorized_root(root, require_home, home)
        self.allowed_links = allowed_links

    def _open_root(self):
        return os.open(self.root, DIR_FLAGS)

    def _step(self, fd, name, walked, create):
        """Open child directory `name` of fd without following unexpected links."""
        try:
            return os.open(name, DIR_FLAGS, dir_fd=fd)
        except OSError as error:
            if error.errno == errno.ENOENT and create:
                try:
                    os.mkdir(name, 0o755, dir_fd=fd)
                except FileExistsError:
                    pass
                return os.open(name, DIR_FLAGS, dir_fd=fd)
            if error.errno not in (errno.ELOOP, errno.ENOTDIR):
                raise
        # A symlink (ELOOP) or a non-directory: only explicit generation links pass.
        try:
            info = os.stat(name, dir_fd=fd, follow_symlinks=False)
        except FileNotFoundError:
            raise
        if not stat.S_ISLNK(info.st_mode):
            raise NotADirectoryError(errno.ENOTDIR, 'Not a directory', '/'.join(walked + [name]))
        key = tuple(walked + [name])
        rule = self.allowed_links.get(key)
        target = os.readlink(name, dir_fd=fd)
        if rule is None or not rule.fullmatch(target):
            raise UnsafePath('Unexpected symlink inside the configuration: ' + '/'.join(key))
        # Resolve the link text ourselves, component by component, from its directory.
        current = os.dup(fd)
        try:
            for part in relative_parts(target):
                following = os.open(part, DIR_FLAGS, dir_fd=current)
                os.close(current)
                current = following
            return current
        except BaseException:
            os.close(current)
            raise

    def open_dir(self, relative='.', create=False):
        """Return an O_DIRECTORY fd for root/relative (caller closes it)."""
        fd = self._open_root()
        if str(relative) in ('', '.'):
            return fd
        walked = []
        try:
            for name in relative_parts(relative):
                following = self._step(fd, name, walked, create)
                os.close(fd)
                fd = following
                walked.append(name)
            return fd
        except BaseException:
            os.close(fd)
            raise

    def makedirs(self, relative):
        os.close(self.open_dir(relative, create=True))

    def exists(self, relative):
        parts = relative_parts(relative)
        try:
            fd = self.open_dir('/'.join(parts[:-1]) or '.')
        except (FileNotFoundError, NotADirectoryError):
            return False
        try:
            os.stat(parts[-1], dir_fd=fd, follow_symlinks=False)
            return True
        except FileNotFoundError:
            return False
        finally:
            os.close(fd)

    def read_bytes(self, relative):
        parts = relative_parts(relative)
        fd = self.open_dir('/'.join(parts[:-1]) or '.')
        try:
            file_fd = os.open(parts[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=fd)
        finally:
            os.close(fd)
        with os.fdopen(file_fd, 'rb') as stream:
            return stream.read()

    def read_text(self, relative):
        return self.read_bytes(relative).decode()

    def write_bytes(self, relative, data, mode=None, fsync=True):
        """Atomically replace root/relative; the final name may not be a symlink."""
        parts = relative_parts(relative)
        fd = self.open_dir('/'.join(parts[:-1]) or '.', create=True)
        name = parts[-1]
        try:
            try:
                previous = os.stat(name, dir_fd=fd, follow_symlinks=False)
            except FileNotFoundError:
                previous = None
            if previous is not None:
                if stat.S_ISLNK(previous.st_mode):
                    raise UnsafePath('Refusing to replace a symlink: ' + '/'.join(parts))
                if stat.S_ISDIR(previous.st_mode):
                    raise IsADirectoryError(errno.EISDIR, 'Is a directory', '/'.join(parts))
            if mode is None:
                mode = stat.S_IMODE(previous.st_mode) if previous else 0o644
            for attempt in range(100):
                temporary = f'.{name}.victoria-{os.getpid()}-{attempt}'
                try:
                    file_fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC,
                                      0o600, dir_fd=fd)
                    break
                except FileExistsError:
                    continue
            else:
                raise FileExistsError(errno.EEXIST, 'Could not create a temporary file', name)
            try:
                with os.fdopen(file_fd, 'wb') as stream:
                    stream.write(data)
                    stream.flush()
                    os.fchmod(stream.fileno(), mode)
                    if fsync:
                        os.fsync(stream.fileno())
                os.replace(temporary, name, src_dir_fd=fd, dst_dir_fd=fd)
            except BaseException:
                try:
                    os.unlink(temporary, dir_fd=fd)
                except FileNotFoundError:
                    pass
                raise
            if fsync:
                os.fsync(fd)
        finally:
            os.close(fd)

    def write_text(self, relative, text, mode=None, fsync=True):
        self.write_bytes(relative, text.encode(), mode, fsync)


def atomic_write(path, data, mode=None):
    """Atomic replacement of a single file outside a managed root (state, cache)."""
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    writer = Beneath(path.parent, require_home=False, allowed_links={})
    writer.write_bytes(path.name, data.encode() if isinstance(data, str) else data, mode)
