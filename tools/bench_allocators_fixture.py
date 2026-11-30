"""Build a disposable, loose PB v4 benchmark fixture from offline MCA region directories.

This is a minimal input for the benchmark, NOT an exporter for real Prime Backup repositories.
"""
import argparse
from contextlib import closing
import hashlib
from pathlib import Path
import sqlite3


SCHEMA = """
CREATE TABLE db_meta(magic INTEGER PRIMARY KEY, version INTEGER, hash_method TEXT);
INSERT INTO db_meta VALUES(0,4,'sha256');
CREATE TABLE backup(id INTEGER PRIMARY KEY,timestamp INTEGER,timestamp_ns_part INTEGER,
    fileset_id_base INTEGER,fileset_id_delta INTEGER,file_count INTEGER,file_raw_size_sum INTEGER);
CREATE TABLE fileset(id INTEGER PRIMARY KEY,base_id INTEGER);
CREATE TABLE file(fileset_id INTEGER,path TEXT,role INTEGER,mode INTEGER,content BLOB,blob_id INTEGER,
    blob_storage_method INTEGER,blob_hash BLOB,blob_compress TEXT,blob_raw_size INTEGER,blob_stored_size INTEGER,
    PRIMARY KEY(fileset_id,path));
CREATE TABLE blob(id INTEGER PRIMARY KEY,storage_method INTEGER,hash BLOB,compress TEXT,raw_size INTEGER,stored_size INTEGER);
CREATE TABLE chunk(id INTEGER PRIMARY KEY,hash BLOB,compress TEXT,raw_size INTEGER,stored_size INTEGER,pack_id INTEGER,pack_offset INTEGER);
CREATE TABLE chunk_group_chunk_binding(chunk_group_id INTEGER,chunk_offset INTEGER,chunk_id INTEGER);
CREATE TABLE blob_chunk_group_binding(blob_id INTEGER,chunk_group_offset INTEGER,chunk_group_id INTEGER);
"""


def build(dest, regions, names, frozen):
    dest = dest.resolve()
    regions = [p.resolve(strict=True) for p in regions]
    if any(dest.is_relative_to(p) for p in regions):
        raise ValueError('fixture destination must be outside all source regions')
    if len(set(names)) != len(names) or any(Path(n).name != n or not n.endswith('.mca') or n.startswith('zz-frozen-') for n in names):
        raise ValueError('need distinct, flat MCA names; zz-frozen- is reserved')
    if frozen < 0 or any(not (p / n).is_file() for p in regions for n in names):
        raise ValueError('need non-negative alias count and all named files in every version')
    dest.mkdir()  # No overwrite. Input worlds are read only; even the blob data is a copy.
    (dest / 'packs').mkdir()
    (dest / 'blobs').mkdir()
    blobs = {}
    with closing(sqlite3.connect(dest / 'prime_backup.db')) as con, con:
        con.executescript(SCHEMA)
        for i, path in enumerate(regions):
            files = {}
            for name in names:
                data = (path / name).read_bytes()
                digest = hashlib.sha256(data).digest()
                if digest not in blobs:
                    h = digest.hex()
                    out = dest / 'blobs' / h[:2] / h
                    out.parent.mkdir(exist_ok=True)
                    out.write_bytes(data)
                    record = (len(blobs)+1, 1, digest, 'plain', len(data), len(data))
                    con.execute('INSERT INTO blob VALUES(?,?,?,?,?,?)', record)
                    blobs[digest] = record
                files[name] = blobs[digest]
            if i == 0:
                baseline = files[names[0]]
            files.update({f'zz-frozen-{k}.mca': baseline for k in range(frozen)})
            base = 2*i+1
            con.executemany('INSERT INTO fileset VALUES(?,?)', [(base, 0), (base+1, base)])
            con.execute('INSERT INTO backup VALUES(?,?,0,?,?,?,?)',
                        (i+1, 100+i, base, base+1, len(files), sum(r[-1] for r in files.values())))
            con.executemany('INSERT INTO file VALUES(?,?,1,33206,NULL,?,?,?,?,?,?)',
                            ((base, n, *r) for n, r in files.items()))


if __name__ == '__main__':
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('dest', type=Path, help='new directory under an existing parent')
    ap.add_argument('regions', nargs='+', type=Path, help='region directories in chronological order')
    ap.add_argument('--names', nargs='+', default=['r.-1.0.mca', 'r.-1.1.mca', 'r.0.0.mca', 'r.0.1.mca'])
    ap.add_argument('--frozen', type=int, default=34, help='unchanging aliases of the first input file')
    args = ap.parse_args()
    if len(args.regions) < 2:
        ap.error('provide at least two region directories')
    build(args.dest, args.regions, args.names, args.frozen)
