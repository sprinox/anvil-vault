"""Benchmark full restores from a completed AV-only or paired replay."""
import argparse
import csv
import hashlib
import json
import math
import os
import random
import secrets
import statistics
import subprocess
import sys
import tempfile
import time
from datetime import datetime
from pathlib import Path

import blake3

HERE = Path(__file__).resolve().parent
AV = HERE / 'anvil-vault.exe'
PB = HERE / 'PrimeBackup-v1.14.0.pyz'
IDS = ('source_id', 'pb_id', 'av_id')
METRICS = ('files', 'directories', 'logical_bytes')


def population(run):
    for rel in ('av/CURRENT.avc', 'snapshots.csv', 'report.json'):
        if not (run / rel).is_file():
            raise ValueError(f'Missing {run / rel}; select the original replay output folder')
    report = json.loads((run / 'report.json').read_text(encoding='utf8'))
    with (run / 'snapshots.csv').open(encoding='utf-8-sig', newline='') as f:
        rows = [{k: int(row[k]) for k in IDS + METRICS + ('source_timestamp',)} for row in csv.DictReader(f)]
    if not rows or not report.get('last_snapshot_verified') or report['state'] != 'complete' or not len(rows) == report['total'] == report['completed']:
        raise ValueError('Expected a complete replay and its entire snapshots.csv')
    for k in IDS:
        if (len({r[k] for r in rows}) != len(rows) or any(r[k] <= 0 for r in rows)
                or rows[-1][k] != report['last'][k]):
            raise ValueError(f'Inconsistent snapshot mapping: {k}')
    return rows, report


def default_output(run):
    return run.with_name('restore-'+datetime.now().strftime('%Y%m%d-%H%M%S-%f'))


def restore_history(rows, replay):
    folder = HERE / 'restore-baseline'
    if not folder.exists() or len(rows) != replay['pb_baseline_snapshots']:
        return None, {}
    if replay['pb_baseline_csv_sha256'] != hashlib.sha256((HERE/'baseline/snapshots.csv').read_bytes()).hexdigest():
        return None, {}
    history = json.loads((folder/'restore-report.json').read_text(encoding='utf8'))
    with (folder/'restores.csv').open(encoding='utf-8-sig', newline='') as f:
        saved = list(csv.DictReader(f))
    if not (history['state'] == 'complete' and 0 < len(saved) == history['total'] == history['completed'] <= len(rows)):
        raise ValueError('Incomplete restore baseline')
    picks = random.Random(history['seed']).sample(rows, len(saved))
    if [r['source_id'] for r in picks] != history['selected_source_ids']:
        raise ValueError('Restore baseline snapshot population differs')
    times = {}
    for row, old in zip(picks, saved):
        if (old['verified'] != 'True' or any(int(old[k]) != row[k] for k in ('source_id', 'pb_id', *METRICS))
                or not 0 < float(old['pb_s']) < math.inf):
            raise ValueError('Restore baseline row differs from replay')
        times[row['source_id']] = float(old['pb_s'])
    return history['seed'], times


def manifest(root, row, hasher=blake3.blake3):
    # 比较相对路径、空目录、长度及文件内容；不把 mtime/ACL 当成内容差异。
    files = directories = total = 0
    entries = {}
    def fail(error):
        raise error
    for base, dirs, names in os.walk(root, onerror=fail):
        base = Path(base)
        for name in dirs:
            entries[(base / name).relative_to(root).as_posix()] = None
        directories += len(dirs)
        for name in names:
            path = base / name
            length = path.stat().st_size
            h = hasher()
            with path.open('rb') as f:
                while block := f.read(1 << 20):
                    h.update(block)
            entries[path.relative_to(root).as_posix()] = (length, h.hexdigest())
            files += 1
            total += length
    if (files, directories, total) != tuple(row[k] for k in METRICS):
        raise ValueError(f'Restored tree size/count differs from snapshots.csv: {root}')
    return entries


def run_bench(run, out, count, seed, source_path=None):
    rows, creation = population(run)
    av_only = creation.get('pb_measurement') == 'historical'
    if count is None:
        count = min(20, len(rows))
    if not 1 <= count <= len(rows):
        raise ValueError(f'Choose --count between 1 and {len(rows)} (requested {count})')
    if out.is_relative_to(run) or run.is_relative_to(out):
        raise ValueError('Choose a NEW output folder separate from the replay repositories')
    old_seed, history = None, {}
    if av_only:
        sys.path.insert(0, str(PB))
        from source import Source
        from prime_backup.db.db_meta_cache import DbMetaCache
        src = Path(source_path or creation.get('source_path') or
                   input('Original offline pb_files folder: ').strip().strip('"')).resolve(strict=True)
        if out.is_relative_to(src) or src.is_relative_to(out):
            raise ValueError('Choose an output folder separate from the PB source')
        source = Source(src)
        if source.hash_method != creation['source_hash'] or source.ids[:len(rows)] != [r['source_id'] for r in rows]:
            raise ValueError('Offline PB source differs from replay')
        old_seed, history = restore_history(rows, creation)
    elif not (run/'pb/prime_backup.db').is_file() or not (run/'pb.json').is_file():
        raise ValueError('Paired replay is missing its PB repository or pb.json')
    if seed is None:
        seed = old_seed if count == len(history) else secrets.randbits(53)
    rng = random.Random(seed)
    picks = rng.sample(rows, count)
    pb_first = rng.choice([True, False])
    out.mkdir(parents=True, exist_ok=False)
    report = dict(state='running', seed=seed, selected_source_ids=[r['source_id'] for r in picks],
                  completed=0, total=count, mode='full restore to empty directory; CLI wall clock')
    report.update(av_exe_sha256=hashlib.sha256(AV.read_bytes()).hexdigest(),
                  creation_av_exe_sha256=creation['av_exe_sha256'])
    print(f'Restore results: {out}', flush=True)
    def save():
        tmp = out / 'report.tmp'
        tmp.write_text(json.dumps(report, indent=2), encoding='utf8')
        tmp.replace(out / 'restore-report.json')
    save()
    times = {'pb': [], 'av': []}
    try:
        with (out / 'engine.log').open('wb') as log, (out / 'restores.csv').open('x', encoding='utf-8-sig', newline='') as f:
            writer = csv.DictWriter(f, fieldnames=(*IDS, *METRICS, 'source_timestamp', 'first', 'pb_measurement', 'pb_s', 'av_s', 'verified'))
            writer.writeheader(); f.flush()
            for i, row in enumerate(picks):
                order = ('pb', 'av') if pb_first == (i % 2 == 0) else ('av', 'pb')
                if av_only:
                    order = ('av',)
                report.update(current_source_id=row['source_id']); save()
                print(f'[{i+1}/{count}] source #{row["source_id"]}: {", ".join(order)}', flush=True)
                result = dict(row, first=order[0], pb_measurement='measured')
                if av_only:
                    result['pb_s'] = history.get(row['source_id'])
                    result['pb_measurement'] = 'historical' if result['pb_s'] is not None else 'unavailable'
                # 只清理本轮新建的临时目录；不在 live 或仓库中恢复。
                with tempfile.TemporaryDirectory(dir=out, prefix='pair-') as tmp:
                    root = Path(tmp)
                    for engine in order:
                        dest = root / engine
                        cmd = ([sys.executable, '-B', '-X', 'utf8', PB, '-d', run/'pb', '-c', run/'pb.json',
                                'extract', str(row['pb_id']), '.', '-r', '-o', dest] if engine == 'pb' else
                               [AV, 'restore', run/'av', str(row['av_id']), dest])
                        if engine == 'pb':
                            dest.mkdir()  # PB 将选中的子树释放到已有目录；AV 创建目标。
                        log.write(f'\nsource #{row["source_id"]} {engine}\n'.encode()); log.flush()
                        start = time.perf_counter()
                        subprocess.run(cmd, stdout=log, stderr=subprocess.STDOUT, check=True)
                        result[engine+'_s'] = round(time.perf_counter() - start, 6)
                    if av_only:
                        expected = source.restore_reference(row['source_id'], row['source_timestamp'])
                        actual = manifest(root/'av', row, DbMetaCache.get_hash_method().value.create_hasher)
                        source.check()
                    else:
                        expected = manifest(root/'pb', row)
                        actual = manifest(root/'av', row)
                    if expected != actual:
                        path = next(k for k in expected.keys() | actual.keys() if k not in expected or k not in actual or expected[k] != actual[k])
                        raise ValueError(f'Restore mismatch: source #{row["source_id"]}, {path}')
                writer.writerow(dict(result, verified=True)); f.flush()
                for engine in times:
                    if result[engine+'_s'] is not None:
                        times[engine].append(result[engine+'_s'])
                report['completed'] = i+1; save()
                print(f'  PB ({result["pb_measurement"]}) {result["pb_s"]} | AV {result["av_s"]:.3f}s | verified', flush=True)
        for engine, t in times.items():
            if len(t) != count:
                continue
            report[engine] = dict(total_s=sum(t), median_s=statistics.median(t), p95_s=sorted(t)[math.ceil(.95*len(t))-1])
        report['pb_comparable_count'] = len(times['pb'])
        report['pb_measurement'] = ('historical' if times['pb'] else 'unavailable') if av_only else 'measured'
        if len(times['pb']) == count:
            report['av_faster'] = sum(a < p for a,p in zip(times['av'], times['pb']))
        report['state'] = 'complete'
    except (Exception, KeyboardInterrupt) as err:
        report.update(state='failed', error=repr(err)); raise
    finally:
        save()
    print(f'Total: AV {sum(times["av"]):.2f}s; results: {out}')


if __name__ == '__main__':
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('replay', nargs='?', help='completed replay output, not original pb_files')
    ap.add_argument('output', nargs='?', help='new folder for reports and temporary restored worlds')
    ap.add_argument('--count', type=int, default=20)
    ap.add_argument('--seed', type=int, help='reuse a seed to reproduce selection and order')
    ap.add_argument('--source', type=Path, help='original offline pb_files for an AV-only run')
    args = ap.parse_args()
    run = Path((args.replay or input('Completed replay folder: ')).strip().strip('"')).resolve(strict=True)
    out = Path(args.output).resolve() if args.output else default_output(run)
    run_bench(run, out, args.count, args.seed, args.source)
