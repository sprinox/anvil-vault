"""Replay offline PB v4 history into one private Windows directory, never into the source."""
import os
import re
import sqlite3
import stat
from pathlib import Path
from dataclasses import dataclass

import blake3
from sqlalchemy import create_engine
from sqlalchemy.orm import Session
from prime_backup.config.config import Config, set_config_instance
from prime_backup.db.db_meta_cache import DbMetaCache
from prime_backup.db.session import DbSession
from prime_backup.types.db_meta_info import DbMetaInfo
from prime_backup.types.file_info import FileInfo
from prime_backup.action.helpers.blob_exporter import BlobExporter, ThreadSafeBlobChunksGetter


def components(name):
    parts = name.split('/')
    if any(not p or p in ('.', '..') or p.endswith(('.', ' ')) or os.path.isreserved(p)
           or re.search(r'[\\:<>"|?*\x00-\x1f]', p) for p in parts):
        raise ValueError(f'Unsupported Windows path: {name!r}')
    return parts


@dataclass(frozen=True)
class Entry:
    blob: object  # None = directory
    mtime: int | None


class Source:
    def __init__(self, root):
        self.db = root / 'prime_backup.db'
        self.initial = self.stamp()
        def connect():
            return sqlite3.connect(self.db.as_uri() + '?mode=ro&immutable=1', uri=True)
        self.engine = create_engine('sqlite://', creator=connect)
        cfg = Config.get_default(); cfg.storage_root = str(root); set_config_instance(cfg)
        with Session(self.engine) as session:
            meta = DbMetaInfo.of(DbSession(session).get_db_meta())
            if (meta.magic, meta.version) != (0, 4):
                raise ValueError(f'Expected offline PB schema v4; got {meta}')
            DbMetaCache.set(meta)
            self.hash_method = meta.hash_method
            self.ids = [r[0] for r in session.connection().exec_driver_sql('SELECT id FROM backup ORDER BY id')]
        if not self.ids: raise ValueError('Empty PB history')

    def stamp(self):
        if any(Path(str(self.db) + s).exists() for s in ('-journal', '-wal')):
            raise ValueError('Source is not a closed/checkpointed copy; do not delete SQLite sidecars')
        st = self.db.stat(); return st.st_size, st.st_mtime_ns

    def check(self):
        if self.stamp() != self.initial: raise RuntimeError('Source database changed during replay')

    def snapshot_manifest(self, db, bid):
        backup = db.get_backup(bid); manifest = {}
        folded = set(); files = db.get_backup_files(backup)
        if len(files) != backup.file_count: raise ValueError(f'Incomplete manifest for #{bid}')
        for f in files:
            parts = components(f.path); name = '/'.join(parts)
            if name.casefold() in folded: raise ValueError(f'Windows path collision: {name}')
            folded.add(name.casefold())
            if stat.S_ISDIR(f.mode): blob = None
            elif stat.S_ISREG(f.mode):
                blob = FileInfo.of(f).blob
                if blob is None or not re.fullmatch(r'[0-9a-f]+', blob.hash) or len(blob.hash) != DbMetaCache.get_hash_method().value.hex_length:
                    raise ValueError(f'Invalid blob for {name}')
            else: raise ValueError(f'Symlink or special file not supported: {name}')
            if name.lower() == 'session.lock': raise ValueError('AV live excludes root session.lock; refusing unequal inputs')
            manifest[name] = Entry(blob, None if f.mtime is None else f.mtime_unix_ns)
        for name in manifest:
            parent = name.rpartition('/')[0]
            if parent and (parent not in manifest or manifest[parent].blob is not None):
                raise ValueError(f'Missing directory for {name}')
        if sum(v.blob.raw_size for v in manifest.values() if v.blob) != backup.file_raw_size_sum:
            raise ValueError(f'Wrong total source size for #{bid}')
        return backup, manifest

    def restore_reference(self, bid, timestamp):
        self.check()
        with Session(self.engine) as session:
            backup, entries = self.snapshot_manifest(DbSession(session), bid)
            if backup.timestamp != timestamp:
                raise ValueError(f'Source timestamp mismatch for #{bid}')
            return {path: (entry.blob.raw_size, entry.blob.hash) if entry.blob else None
                    for path, entry in entries.items()}

    def apply(self, bid, root, old, digests):
        self.check()
        with Session(self.engine) as session:
            db = DbSession(session)
            backup, manifest = self.snapshot_manifest(db, bid)
            cnt = dict(added=0, changed=0, unchanged=0, removed=0, retimed=0, written_bytes=0, decoded_bytes=0)
            for name in sorted(old, key=lambda n: -n.count('/')):
                if name not in manifest or bool(old[name].blob) != bool(manifest[name].blob):
                    p = root / name
                    if old[name].blob: p.unlink(); digests.pop(name); cnt['removed'] += 1
                    else: p.rmdir()
            chunks = ThreadSafeBlobChunksGetter(db)
            for name in sorted(manifest, key=lambda n: n.count('/')):
                e = manifest[name]; before = old.get(name); dest = root / name
                if e.blob is None:
                    if not before or before.blob: dest.mkdir()
                    continue
                exists = before is not None and before.blob is not None
                changed = not exists or (e.blob.hash,e.blob.raw_size) != (before.blob.hash,before.blob.raw_size)
                if changed:
                    cnt['changed' if exists else 'added'] += 1
                    h = blake3.blake3(); source_hash = DbMetaCache.get_hash_method().value.create_hasher()
                    def copy(reader):
                        pos = 0
                        with dest.open('r+b' if exists else 'xb') as out:
                            while data := reader.read(1 << 20):
                                if pos + len(data) > e.blob.raw_size: raise ValueError(f'Excess bytes: {name}')
                                source_hash.update(data); h.update(data)
                                if not exists:
                                    out.write(data); cnt['written_bytes'] += len(data)
                                else:
                                    out.seek(pos); prev = out.read(len(data))
                                    if prev != data:
                                        for i in range(0, len(data), 4096):
                                            part = data[i:i+4096]
                                            if part != prev[i:i+len(part)]:
                                                out.seek(pos+i); out.write(part); cnt['written_bytes'] += len(part)
                                pos += len(data)
                            if pos != e.blob.raw_size or source_hash.hexdigest() != e.blob.hash:
                                raise ValueError(f'PB source content mismatch: {name}')
                            if exists and before.blob.raw_size != pos: out.truncate(pos)
                            cnt['decoded_bytes'] += pos
                    BlobExporter(chunks,e.blob,file_path=name,verify_blob=True).export_as_reader(copy)
                    digests[name] = h.hexdigest()
                else: cnt['unchanged'] += 1
                if e.mtime is not None and (changed or before.mtime != e.mtime):
                    os.utime(dest, ns=(dest.stat().st_atime_ns,e.mtime)); cnt['retimed'] += int(not changed)
            self.check()
            return manifest, dict(source_timestamp=backup.timestamp, files=len(digests), directories=len(manifest)-len(digests), logical_bytes=backup.file_raw_size_sum, **cnt)
