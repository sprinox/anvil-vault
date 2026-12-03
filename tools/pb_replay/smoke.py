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
    pb_cmd('make','-s',root)  # Stable pair for the default PB attribute-reuse test.
    original_mtime=f.stat().st_mtime_ns
    with f.open('r+b') as fp: fp.seek(4096); fp.write(b'edit')
    os.utime(f,ns=(original_mtime,original_mtime)); (world/'gone').unlink(); (world/'gone').mkdir(); pb_cmd('make','-s',root)
    pb_cmd('make','-s',root)
    db=src/'prime_backup.db'; old=(db.stat().st_size,db.stat().st_mtime_ns,db.read_bytes())
    reuse_out = tmp/'reuse'
    sp.run([python, '-B', '-X', 'utf8', replay, src, reuse_out, '--limit', '2'], check=True)
    settings = json.loads((reuse_out/'pb.json').read_text('utf8'))
    result = json.loads((reuse_out/'report.json').read_text('utf8'))
    assert settings['backup']['reuse_stat_unchanged_file'] and result['pb_stat_reuse'] and result['last_snapshot_verified']
    # For the equal-size/equal-mtime edit, use the full-content comparison mode.
    out=tmp/'out'; sp.run([python,'-X','utf8',replay,src,out,'--no-pb-stat-reuse'],check=True)
    assert json.loads((out/'report.json').read_text('utf8'))['pb_stat_reuse'] is False
    with (out/'snapshots.csv').open(encoding='utf-8-sig') as fp: rows=list(csv.DictReader(fp))
    assert len(rows)==4 and int(rows[2]['written_bytes'])==4096 and int(rows[2]['removed'])==1, rows
    assert int(rows[3]['written_bytes'])==int(rows[3]['decoded_bytes'])==0
    assert int(rows[2]['unchanged'])>=1 and json.loads((out/'report.json').read_text(encoding='utf8'))['last_snapshot_verified']
    assert old==(db.stat().st_size,db.stat().st_mtime_ns,db.read_bytes())

    restored = tmp/'restore-bench'
    sp.run([pkg/'restore.cmd',out,restored,'--count','4','--seed','42'],check=True)
    report = json.loads((restored/'restore-report.json').read_text('utf8'))
    with (restored/'restores.csv').open(encoding='utf-8-sig') as fp: pairs = list(csv.DictReader(fp))
    assert report['state']=='complete' and report['completed']==len(pairs)==4
    assert set(report['selected_source_ids'])=={int(r['source_id']) for r in rows}
    assert all(r['verified']=='True' for r in pairs) and pairs[0]['first']==pairs[2]['first']!=pairs[1]['first']
    assert not list(restored.glob('pair-*'))

    if (pkg/'baseline').is_dir():
        # Exercise the shipped command, substituting a baseline from this fixture.
        short = tmp/'av-short'
        sp.run([pkg/'run.cmd', src, short, '--pb-baseline', reuse_out, '--limit', '2'], check=True)
        auto, = tmp.glob('restore-2*')
        summary = json.loads((auto/'restore-report.json').read_text('utf8'))
        assert summary['state']=='complete' and summary['completed']==2
        assert summary['pb_comparable_count']==0 and 'pb' not in summary
        assert not (short/'pb').exists() and not list(auto.glob('pair-*'))
        assert old==(db.stat().st_size, db.stat().st_mtime_ns, db.read_bytes())


if __name__=='__main__':
    with tempfile.TemporaryDirectory(prefix='pbtest-') as td: check(Path(sys.argv[1]).resolve(),Path(td))
