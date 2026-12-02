"""End-to-end regression: run this via the packaged runtime, with its folder as argv[1]."""
import csv
import json
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile


def check(pkg, tmp):
    python=pkg/'runtime/python.exe'; replay=pkg/'replay.py'; pb=pkg/'PrimeBackup-v1.14.0.pyz'
    root=tmp/'server'; world=root/'world'; world.mkdir(parents=True); src=tmp/'pb_files'
    config=tmp/'config.json'; config.write_text(json.dumps(dict(backup=dict(chunking_enabled=True))))
    def pb_cmd(*args): sp.run([python,'-X','utf8',pb,'-d',src,'-c',config,*args],check=True,stdout=sp.DEVNULL)
    pb_cmd('init'); (world/'unchanged').write_bytes(b'stable'); f=world/'r.0.0.mca'
    f.write_bytes(os.urandom(512*1024)); (world/'gone').write_bytes(b'gone'); pb_cmd('make','-s',root)
    original_mtime=f.stat().st_mtime_ns
    with f.open('r+b') as fp: fp.seek(4096); fp.write(b'edit')
    os.utime(f,ns=(original_mtime,original_mtime)); (world/'gone').unlink(); (world/'gone').mkdir(); pb_cmd('make','-s',root)
    pb_cmd('make','-s',root)
    db=src/'prime_backup.db'; old=(db.stat().st_size,db.stat().st_mtime_ns,db.read_bytes())
    out=tmp/'out'; sp.run([python,'-X','utf8',replay,src,out],check=True)
    with (out/'snapshots.csv').open(encoding='utf-8-sig') as fp: rows=list(csv.DictReader(fp))
    assert len(rows)==3 and int(rows[1]['written_bytes'])==4096 and int(rows[1]['removed'])==1, rows
    assert int(rows[2]['written_bytes'])==int(rows[2]['decoded_bytes'])==0
    assert int(rows[1]['unchanged'])>=1 and json.loads((out/'report.json').read_text(encoding='utf8'))['last_snapshot_verified']
    assert old==(db.stat().st_size,db.stat().st_mtime_ns,db.read_bytes())

    restored = tmp/'restore-bench'
    sp.run([python,'-B','-X','utf8',pkg/'restore_bench.py',out,restored,'--count','3','--seed','42'],check=True)
    report = json.loads((restored/'restore-report.json').read_text('utf8'))
    with (restored/'restores.csv').open(encoding='utf-8-sig') as fp: pairs = list(csv.DictReader(fp))
    assert report['state']=='complete' and report['completed']==len(pairs)==3
    assert set(report['selected_source_ids'])=={int(r['source_id']) for r in rows}
    assert all(r['verified']=='True' for r in pairs) and pairs[0]['first']==pairs[2]['first']!=pairs[1]['first']
    assert not list(restored.glob('pair-*'))


if __name__=='__main__':
    with tempfile.TemporaryDirectory(prefix='pbtest-') as td: check(Path(sys.argv[1]).resolve(),Path(td))
