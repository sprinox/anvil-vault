"""Paired PB/AV benchmark entry point. Bundle supplies isolated Python, PB and AV."""
import argparse
import csv
import json
import os
import hashlib
import subprocess as sp
import sys
import time
from contextlib import ExitStack, redirect_stdout
from pathlib import Path

HERE = Path(__file__).resolve().parent
PB = HERE / 'PrimeBackup-v1.14.0.pyz'
sys.path.insert(0, str(PB)); sys.path.insert(0, str(HERE))


def pb_worker(out):
    # PB configuration/DB metadata are process globals; never share them with the source reader.
    from prime_backup.cli.cmd.cmd_init import InitCommandHandler, InitCommandArgs
    from prime_backup.config.config import Config
    from prime_backup.action.create_backup_action import CreateBackupAction
    from prime_backup.types.operator import Operator, PrimeBackupOperatorNames
    wire = sys.stdout
    with redirect_stdout(sys.stderr):
        InitCommandHandler(InitCommandArgs(db_path=out/'pb', config_path=out/'pb.json')).handle()
        if not Config.get().backup.chunking_enabled: raise ValueError('PB chunking disabled')
        print('ready', file=wire, flush=True)
        for line in sys.stdin:
            bid = int(line)
            snap = CreateBackupAction(creator=Operator.pb(PrimeBackupOperatorNames.cli), comment=f'replay-{bid}', source_path=out/'live').run()
            print(json.dumps([snap.id,snap.file_count,snap.raw_size]), file=wire, flush=True)


def size(root):
    from repo_measure import allocated
    n = logical = disk = 0
    for p in root.rglob('*'):
        if p == root/'service.sock' or not p.is_file(): continue
        st = p.stat(); logical += st.st_size; disk += allocated(p, st); n += 1
    return dict(bytes=logical, allocated_bytes=disk, files=n)


def validate(root, manifest, hashes):
    import blake3
    seen = set()
    for p in root.rglob('*'):
        name = p.relative_to(root).as_posix(); seen.add(name)
        if name not in manifest or p.is_dir() != (manifest[name].blob is None): raise ValueError(f'Wrong entry: {p}')
        if p.is_file():
            h = blake3.blake3()
            with p.open('rb') as f:
                while block := f.read(1 << 20): h.update(block)
            if h.hexdigest() != hashes[name]: raise ValueError(f'Wrong content: {p}')
    if seen != manifest.keys(): raise ValueError(f'Missing entries in {root}')


def bench(src, out, limit, stat_reuse):
    from source import Source
    if out.is_relative_to(src) or src.is_relative_to(out): raise ValueError('Source and output must be disjoint')
    if len(os.fsencode(str(out/'av/service.sock'))) >= 106: raise ValueError('Choose a shorter local output path (e.g. D:\\avtest)')
    source = Source(src); ids = source.ids[:limit]; out.mkdir(parents=True, exist_ok=False)
    live = out/'live'; av = out/'av'; pb = out/'pb'; live.mkdir()
    exe = HERE/'anvil-vault.exe'
    cfg = dict(enabled=True,backup=dict(targets=['*'],ignore_patterns=[],chunking_enabled=True,reuse_stat_unchanged_file=stat_reuse))
    (out/'pb.json').write_text(json.dumps(cfg), encoding='utf8')
    report = dict(state='running', total=len(ids), completed=0, pb_stat_reuse=stat_reuse, source_hash=source.hash_method, pb_version='1.14.0', av_exe_sha256=hashlib.sha256(exe.read_bytes()).hexdigest(), python=sys.version, rows_file='snapshots.csv')
    def save():
        tmp = out/'report.tmp'; tmp.write_text(json.dumps(report,ensure_ascii=False,indent=2),encoding='utf8'); tmp.replace(out/'report.json')
    def cmd(*args): return sp.check_output([exe,*map(str,args)],text=True,encoding='utf8').strip()
    def ctl(*args): return cmd('ctl',av,*args).split('\t')
    with ExitStack() as stack:
        log = stack.enter_context((out/'engine.log').open('wb'))
        def child(args):
            p = sp.Popen(args,stdin=sp.PIPE,stdout=sp.PIPE,stderr=log,text=True,encoding='utf8',env={**os.environ,'PYTHONIOENCODING':'utf-8'})
            def stop():
                if p.poll() is None: p.kill()
                p.wait(); p.stdin.close(); p.stdout.close()
            stack.callback(stop); return p
        try:
            save(); cmd('init',av); a = child([exe,'serve',av,live]);
            if '\tready\t' not in a.stdout.readline(): raise RuntimeError('AV startup failed; see engine.log')
            inst = ctl('world-info')[1]; b = child([sys.executable,'-X','utf8',__file__,'--pb-worker',out]);
            if b.stdout.readline().strip() != 'ready': raise RuntimeError('PB startup failed; see engine.log')
            prev = {'av':size(av),'pb':size(pb)}; report['empty_repositories']=prev.copy(); save()
            old = {}; hashes = {}; writer = None; f = stack.enter_context((out/'snapshots.csv').open('w',encoding='utf-8-sig',newline=''))
            for i,bid in enumerate(ids,1):
                report['current_source_id']=bid; save(); print(f'[{i}/{len(ids)}] PB source #{bid}',flush=True)
                t=time.perf_counter(); new,metrics=source.apply(bid,live,old,hashes)
                row=dict(source_id=bid, **metrics,replay_s=round(time.perf_counter()-t,6)); old=new
                def make_pb():
                    b.stdin.write(f'{bid}\n'); b.stdin.flush(); line=b.stdout.readline()
                    if not line: raise RuntimeError('PB backup failed; see engine.log')
                    n,count,raw=json.loads(line)
                    if count != len(new) or raw != metrics['logical_bytes']: raise ValueError('PB created a different file set')
                    return n
                def make_av():
                    job=f'b{bid}'; r=ctl('world-submit',inst,job,'saved','backup')
                    while r[4] in ('queued','running','waiting'): r=ctl('world-wait',inst,job,30000)
                    if r[4]!='done': raise RuntimeError(r)
                    return int(r[5])
                for engine in (('av','pb') if i%2 else ('pb','av')):
                    t=time.perf_counter(); n=(make_av if engine=='av' else make_pb)(); row[engine+'_s']=round(time.perf_counter()-t,6); row[engine+'_id']=n
                    if engine=='av': ctl('world-release',inst,f'b{bid}')
                ctl('submit',f'w{bid}','watch'); r=ctl('wait',f'w{bid}',30000)
                if r[2]!='done': raise RuntimeError(r)
                row.update({'av_'+k:v for k,v in (x.split('=',1) for x in r[3].split()) if k in ('tracking','last_read_bytes','last_reused_bytes','last_reused_files')})
                for engine,root in [('av',av),('pb',pb)]:
                    now=size(root)
                    for k,v in now.items(): row[engine+'_'+k]=v; row[engine+'_delta_'+k]=v-prev[engine][k]
                    prev[engine]=now
                if writer is None: writer=csv.DictWriter(f,fieldnames=sorted(row)); writer.writeheader()
                writer.writerow(row); f.flush(); report.update(completed=i,last=row); save()
                print(f"  replay wrote {row['written_bytes']:,} B; PB {row['pb_s']:.3f}s; AV {row['av_s']:.3f}s; AV reused {row['av_last_reused_bytes']} B",flush=True)
            b.stdin.close(); b.wait(); ctl('submit','halt','stop'); a.wait(timeout=60)
            if a.returncode or b.returncode: raise RuntimeError('Backend shutdown failed')
            # Independently restore the final snapshot from BOTH target repositories, outside timing.
            import tempfile
            report['state']='verifying'; save()
            with tempfile.TemporaryDirectory(dir=out) as tmp:
                dest=Path(tmp)/'av'; cmd('restore',av,row['av_id'],dest); validate(dest,old,hashes)
            with tempfile.TemporaryDirectory(dir=out) as tmp:
                sp.run([sys.executable,'-X','utf8',PB,'-d',pb,'-c',out/'pb.json','extract',str(row['pb_id']),'.','-r','-o',tmp],stdout=log,stderr=log,check=True); validate(Path(tmp),old,hashes)
            report.update(state='complete',last_snapshot_verified=True); save()
        except BaseException as e:
            report.update(state='failed',error=repr(e)); save(); raise


if __name__=='__main__':
    if sys.argv[1:2]==['--pb-worker']: pb_worker(Path(sys.argv[2])); sys.exit()
    ap=argparse.ArgumentParser(); ap.add_argument('source',nargs='?'); ap.add_argument('output',nargs='?'); ap.add_argument('--limit',type=int)
    ap.add_argument('--pb-stat-reuse', action=argparse.BooleanOptionalAction, default=True,
                    help='reuse PB files with unchanged attributes (default: enabled)')
    args=ap.parse_args()
    if args.limit is not None and args.limit<1: ap.error('--limit must be positive')
    src=Path((args.source or input('Offline pb_files folder: ')).strip().strip('"')).resolve(strict=True)
    if src.is_file() and src.name=='prime_backup.db': src=src.parent
    from datetime import datetime
    default=src.parent/('pb-av-'+datetime.now().strftime('%Y%m%d-%H%M%S'))
    out=Path(args.output or (input(f'New output folder [Enter: {default}]: ').strip().strip('"') if not args.source else '') or default).resolve()
    print(f'Output: {out}',flush=True); bench(src,out,args.limit,args.pb_stat_reuse); print('Complete:',out/'snapshots.csv')
