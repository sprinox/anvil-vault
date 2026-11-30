"""Clone the v3 archive of a completed benchmark, not daemon state or a live world."""
import os
from pathlib import Path
import shutil


def copy_v3(source: Path, dest: Path):
    source = source.resolve(strict=True)
    if dest.resolve().is_relative_to(source):
        raise ValueError('scratch copy must be outside the source repository')
    # Rust takes a whole-file OS lock. A shared lock on byte 0 also conflicts on Windows.
    with (source / 'vault.lock').open('rb') as lock:
        if os.name == 'nt':
            import msvcrt
            msvcrt.locking(lock.fileno(), msvcrt.LK_NBRLCK, 1)
        else:
            import fcntl
            fcntl.flock(lock, fcntl.LOCK_SH | fcntl.LOCK_NB)
        dest.mkdir(mode=0o700)  # Do not expose copied metadata on a shared scratch disk.
        for name in ('vault.conf', 'CURRENT.avc', 'MIRROR.avc', 'vault.db'):
            shutil.copyfile(source / name, dest / name)
        # A crash may leave a hot SQLite journal; never drop it from a cold copy.
        journal = source / 'vault.db-journal'
        if journal.exists():
            shutil.copyfile(journal, dest / journal.name)
        shutil.copytree(source / 'packs', dest / 'packs')
