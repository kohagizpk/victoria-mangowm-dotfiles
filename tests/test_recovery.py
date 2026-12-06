"""Section 5 snapshot and plain-TTY recovery: backup -> mutate -> check -> restore."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
BACKUP = ROOT / 'scripts/backup-victoria.sh'
ROLLBACK = ROOT / 'scripts/rollback-victoria.sh'


class RecoveryTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='victoria-recovery-')
        self.addCleanup(self.temp.cleanup)
        self.home = Path(os.path.realpath(self.temp.name))
        self.bin = self.home / 'bin'; self.bin.mkdir()
        # Recovery must not need a display, D-Bus, Python or the compositor.
        for name in ('python3', 'python', 'mmsg', 'mango', 'dbus-send', 'busctl', 'quickshell', 'git'):
            path = self.bin / name
            path.write_text('#!/bin/sh\necho "$0" >> "$HOME/forbidden"; exit 99\n'); path.chmod(0o755)
        self.env = {'HOME': str(self.home), 'PATH': f'{self.bin}:/usr/bin:/bin', 'LANG': 'C.UTF-8', 'TERM': 'dumb'}
        # GNU Stow layout: ~/.config/mango -> ~/dotfiles/mango/.config/mango
        self.real = self.home / 'dotfiles/mango/.config/mango'
        (self.real / 'local/generations/r000001').mkdir(parents=True)
        (self.real / 'config.conf').write_text('blur=0\n')
        (self.real / 'local/generations/r000001/appearance.conf').write_text('gaps=4\n')
        (self.real / 'local/current').symlink_to('generations/r000001')
        (self.home / '.config').mkdir()
        (self.home / '.config/mango').symlink_to('../dotfiles/mango/.config/mango')
        (self.home / '.config/wlogout').mkdir()
        (self.home / '.config/wlogout/layout').write_text('original layout\n')
        self.base = self.home / '.local/state/victoria-backups'

    def run_script(self, script, *args, check=None):
        result = subprocess.run(['bash', str(script), *args], env=self.env, text=True,
                                capture_output=True, timeout=120, stdin=subprocess.DEVNULL)
        if check is not None:
            self.assertEqual(result.returncode, check, result.stdout + result.stderr)
        return result

    def snapshot(self):
        path = Path(self.run_script(BACKUP, '--quiet', check=0).stdout.strip())
        self.assertTrue(path.is_dir())
        self.assertEqual(path.stat().st_mode & 0o777, 0o700)
        return path

    def test_full_cycle_with_stow_root(self):
        snap = self.snapshot()
        # Mutate: edit, swap a generation link, add files that did not exist.
        (self.real / 'config.conf').write_text('broken=\n')
        (self.real / 'local/generations/r000002').mkdir()
        (self.real / 'local/current').unlink()
        (self.real / 'local/current').symlink_to('generations/r000002')
        (self.home / '.config/wlogout/layout').write_text('mutated\n')
        (self.home / '.config/waybar').mkdir()
        (self.home / '.config/waybar/config.jsonc').write_text('{}')
        result = self.run_script(ROLLBACK, '--check', snap.name, check=0)
        self.assertIn('is valid', result.stdout)
        listing = self.run_script(ROLLBACK, '--list', check=0).stdout
        self.assertIn(snap.name, listing); self.assertIn('[ok]', listing)
        # Without a terminal and without --yes nothing happens.
        self.run_script(ROLLBACK, '--restore', snap.name, check=1)
        self.assertEqual((self.real / 'config.conf').read_text(), 'broken=\n')
        result = self.run_script(ROLLBACK, '--restore', snap.name, '--yes', check=0)
        self.assertEqual((self.real / 'config.conf').read_text(), 'blur=0\n')
        self.assertTrue((self.home / '.config/mango').is_symlink())
        self.assertEqual(os.readlink(self.home / '.config/mango'), '../dotfiles/mango/.config/mango')
        self.assertEqual(os.readlink(self.real / 'local/current'), 'generations/r000001')
        self.assertFalse((self.real / 'local/generations/r000002').exists())
        self.assertEqual((self.home / '.config/wlogout/layout').read_text(), 'original layout\n')
        # Captured as absent, created later: removed.
        self.assertFalse((self.home / '.config/waybar').exists())
        self.assertFalse((self.home / 'forbidden').exists())
        # A rescue snapshot of the mutated state exists and undoes the restore.
        rescue = [line.split(': ', 1)[1] for line in result.stdout.splitlines() if line.startswith('Rescue snapshot: ')][0]
        journal = [line.split(': ', 1)[1] for line in result.stdout.splitlines() if line.startswith('Journal: ')][0]
        self.assertIn('done\t' + snap.name, Path(journal).read_text())
        self.run_script(ROLLBACK, '--restore', Path(rescue).name, '--yes', check=0)
        self.assertEqual((self.real / 'config.conf').read_text(), 'broken=\n')
        self.assertTrue((self.home / '.config/waybar/config.jsonc').is_file())
        self.assertFalse(list(self.base.glob('.restore.*')))
        self.assertFalse(list(self.home.rglob('*.victoria-rollback-*')))

    def test_rejects_bad_ids_and_damaged_snapshots(self):
        snap = self.snapshot()
        self.run_script(ROLLBACK, '--check', '../../etc', check=2)
        self.run_script(ROLLBACK, '--check', '20990101T000000Z-AAAAAAAA', check=3)
        self.run_script(ROLLBACK, check=2)
        # Damaged archive: checksum mismatch.
        damaged = self.base / '20990101T000000Z-BBBBBBBB'
        shutil.copytree(snap, damaged)
        with open(damaged / 'files.tar', 'r+b') as stream:
            stream.seek(600); stream.write(b'X')
        self.run_script(ROLLBACK, '--check', damaged.name, check=5)
        self.assertIn('[damaged]', self.run_script(ROLLBACK, '--list', check=0).stdout)
        # Manifest escaping HOME, with checksums recomputed: still refused.
        evil = self.base / '20990101T000000Z-CCCCCCCC'
        shutil.copytree(snap, evil)
        (evil / 'absent.nul').write_bytes(b'.config/../../outside\0')
        subprocess.run(['sh', '-c', 'sha256sum files.tar present.nul absent.nul META > SHA256SUMS'], cwd=evil, check=True)
        self.run_script(ROLLBACK, '--check', evil.name, check=4)
        # Extra file listed in SHA256SUMS: refused.
        extra = self.base / '20990101T000000Z-DDDDDDDD'
        shutil.copytree(snap, extra)
        (extra / 'payload.sh').write_text('#!/bin/sh\n')
        subprocess.run(['sh', '-c', 'sha256sum files.tar present.nul absent.nul META payload.sh > SHA256SUMS'], cwd=extra, check=True)
        self.run_script(ROLLBACK, '--check', extra.name, check=4)
        # Group-writable snapshot: refused.
        loose = self.base / '20990101T000000Z-EEEEEEEE'
        shutil.copytree(snap, loose)
        loose.chmod(0o770)
        self.run_script(ROLLBACK, '--check', loose.name, check=4)
        # Archive with a member outside the manifest.
        rogue = self.base / '20990101T000000Z-FFFFFFFF'
        shutil.copytree(snap, rogue)
        (self.home / 'notes.txt').write_text('private\n')
        subprocess.run(['tar', '-rf', str(rogue / 'files.tar'), '-C', str(self.home), 'notes.txt'], check=True)
        subprocess.run(['sh', '-c', 'sha256sum files.tar present.nul absent.nul META > SHA256SUMS'], cwd=rogue, check=True)
        self.run_script(ROLLBACK, '--check', rogue.name, check=4)

    def test_snapshot_for_another_home_is_refused(self):
        snap = self.snapshot()
        other = self.base / '20990101T000000Z-GGGGGGGG'
        shutil.copytree(snap, other)
        meta = (other / 'META').read_text().replace(f'home={self.home}', 'home=/home/someone-else')
        (other / 'META').write_text(meta)
        subprocess.run(['sh', '-c', 'sha256sum files.tar present.nul absent.nul META > SHA256SUMS'], cwd=other, check=True)
        self.run_script(ROLLBACK, '--check', other.name, check=4)

    def test_backup_refuses_root_outside_home(self):
        outside = tempfile.TemporaryDirectory(prefix='victoria-outside-'); self.addCleanup(outside.cleanup)
        (self.home / '.config/mango').unlink()
        (self.home / '.config/mango').symlink_to(outside.name)
        self.run_script(BACKUP, '--quiet', check=4)

    def test_scripts_parse_with_bash(self):
        for script in (BACKUP, ROLLBACK):
            self.assertEqual(subprocess.run(['bash', '-n', str(script)]).returncode, 0)


if __name__ == '__main__':
    unittest.main()
