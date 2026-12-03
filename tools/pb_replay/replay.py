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


def historical_pb(folder, ids, source_hash):
    report = json.loads((folder/'report.json').read_text(encoding='utf8'))
    csv_path = folder/'snapshots.csv'
    with csv_path.open(encoding='utf-8-sig', newline='') as f:
        rows = list(csv.DictReader(f))
    if (report['state'] != 'complete' or not report['last_snapshot_verified']
            or report['completed'] != report['total'] or len(rows) != report['total']
            or report['source_hash'] != source_hash or not report['pb_stat_reuse']
            or report.get('pb_measurement', 'measured') != 'measured'):
        raise ValueError('Expected a completed paired PB stat-reuse baseline for this source')
    if [int(row['source_id']) for row in rows[:len(ids)]] != ids:
        raise ValueError('Source snapshot IDs do not match the historical baseline')
    return rows, report, hashlib.sha256(csv_path.read_bytes()).hexdigest()


def bench(src, out, limit, stat_reuse, baseline=None):
    from source import Source
    if out.is_relative_to(src) or src.is_relative_to(out): raise ValueError('Source and output must be disjoint')
    if len(os.fsencode(str(out/'av/service.sock'))) >= 106: raise ValueError('Choose a shorter local output path (e.g. D:\\avtest)')
    source = Source(src); ids = source.ids[:limit]
    if baseline:
        history, previous, csv_hash = historical_pb(baseline, ids, source.hash_method)
        if limit is None and len(history) != len(ids):
            raise ValueError('Source length differs from the historical baseline')
    out.mkdir(parents=True, exist_ok=False)
    live = out/'live'; av = out/'av'; pb = out/'pb'; live.mkdir()
    exe = HERE/'anvil-vault.exe'
    cfg = dict(enabled=True,backup=dict(targets=['*'],ignore_patterns=[],chunking_enabled=True,reuse_stat_unchanged_file=stat_reuse))
    if not baseline:
        (out/'pb.json').write_text(json.dumps(cfg), encoding='utf8')
    report = dict(state='running', total=len(ids), completed=0, pb_stat_reuse=stat_reuse, source_hash=source.hash_method, pb_version='1.14.0', av_exe_sha256=hashlib.sha256(exe.read_bytes()).hexdigest(), python=sys.version, rows_file='snapshots.csv')
    report['pb_measurement'] = 'historical' if baseline else 'measured'
    if baseline:
        report.update(source_path=str(src), pb_version=previous['pb_version'], pb_baseline_csv_sha256=csv_hash,
                      pb_baseline_snapshots=previous['total'])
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
            inst = ctl('world-info')[1]
            b = None
            if not baseline:
                b = child([sys.executable,'-X','utf8',__file__,'--pb-worker',out])
                if b.stdout.readline().strip() != 'ready': raise RuntimeError('PB startup failed; see engine.log')
            roots = [('av', av)] if baseline else [('av', av), ('pb', pb)]
            prev = {engine: size(root) for engine, root in roots}
            report['empty_repositories'] = prev.copy()
            if baseline:
                report['empty_repositories']['pb'] = previous['empty_repositories']['pb']
            save()
            old = {}; hashes = {}; writer = None; f = stack.enter_context((out/'snapshots.csv').open('w',encoding='utf-8-sig',newline=''))
            for i,bid in enumerate(ids,1):
                report['current_source_id']=bid; save(); print(f'[{i}/{len(ids)}] PB source #{bid}',flush=True)
                t=time.perf_counter(); new,metrics=source.apply(bid,live,old,hashes)
                row=dict(source_id=bid, **metrics,replay_s=round(time.perf_counter()-t,6)); old=new
                if baseline:
                    historical = history[i-1]
                    for key, value in metrics.items():
                        if int(historical[key]) != value:
                            raise ValueError(f'History mismatch at snapshot #{bid}, field {key}')
                    row.update({k: float(v) if k == 'pb_s' else int(v)
                                for k, v in historical.items() if k.startswith('pb_')})
                    row['pb_measurement'] = 'historical'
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
                engines = ('av',) if baseline else (('av','pb') if i%2 else ('pb','av'))
                for engine in engines:
                    t=time.perf_counter(); n=(make_av if engine=='av' else make_pb)(); row[engine+'_s']=round(time.perf_counter()-t,6); row[engine+'_id']=n
                    if engine=='av': ctl('world-release',inst,f'b{bid}')
                ctl('submit',f'w{bid}','watch'); r=ctl('wait',f'w{bid}',30000)
                if r[2]!='done': raise RuntimeError(r)
                row.update({'av_'+k:v for k,v in (x.split('=',1) for x in r[3].split()) if k in ('tracking','last_read_bytes','last_reused_bytes','last_reused_files')})
                for engine,root in roots:
                    now=size(root)
                    for k,v in now.items(): row[engine+'_'+k]=v; row[engine+'_delta_'+k]=v-prev[engine][k]
                    prev[engine]=now
                if writer is None: writer=csv.DictWriter(f,fieldnames=sorted(row)); writer.writeheader()
                writer.writerow(row); f.flush(); report.update(completed=i,last=row); save()
                print(f"  replay wrote {row['written_bytes']:,} B; PB ({report['pb_measurement']}) {row['pb_s']:.3f}s; AV {row['av_s']:.3f}s; AV reused {row['av_last_reused_bytes']} B",flush=True)
            if b is not None:
                b.stdin.close(); b.wait()
            ctl('submit','halt','stop'); a.wait(timeout=60)
            if a.returncode or (b is not None and b.returncode): raise RuntimeError('Backend shutdown failed')
            # Independently restore the final snapshot from each measured repository, outside timing.
            import tempfile
            report['state']='verifying'; save()
            with tempfile.TemporaryDirectory(dir=out) as tmp:
                dest=Path(tmp)/'av'; cmd('restore',av,row['av_id'],dest); validate(dest,old,hashes)
            if b is not None:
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
    ap.add_argument('--pb-baseline', type=Path, help='reuse historical PB measurements from a paired run')
    ap.add_argument('--restore-sample', action='store_true', help='also benchmark up to 20 full restores after creation')
    args=ap.parse_args()
    if args.pb_baseline and not args.pb_stat_reuse: ap.error('baseline requires stat reuse')
    if args.limit is not None and args.limit<1: ap.error('--limit must be positive')
    src=Path((args.source or input('Offline pb_files folder: ')).strip().strip('"')).resolve(strict=True)
    if src.is_file() and src.name=='prime_backup.db': src=src.parent
    from datetime import datetime
    default=src.parent/(('av-only-' if args.pb_baseline else 'pb-av-')+datetime.now().strftime('%Y%m%d-%H%M%S'))
    out=Path(args.output or (input(f'New output folder [Enter: {default}]: ').strip().strip('"') if not args.source else '') or default).resolve()
    print(f'Output: {out}',flush=True); bench(src,out,args.limit,args.pb_stat_reuse,args.pb_baseline); print('Complete:',out/'snapshots.csv')
    if args.restore_sample:
        from restore_bench import default_output, run_bench
        run_bench(out, default_output(out), None, None, src)
