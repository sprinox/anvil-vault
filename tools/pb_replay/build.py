"""Build offline Windows x64 bundle using an installed CPython and matching PB venv."""
import argparse, hashlib, shutil, sys, zipfile
from pathlib import Path


def build(out, pyz, deps, exe, pb_baseline=None, restore_baseline=None):
    here=Path(__file__).resolve().parent; base=Path(sys.base_prefix)
    out.mkdir(parents=True,exist_ok=False); rt=out/'runtime'; rt.mkdir()
    for glob in ('python.exe','python3.dll',f'python{sys.version_info.major}{sys.version_info.minor}.dll','vcruntime*.dll','LICENSE.txt'):
        for p in base.glob(glob): shutil.copy2(p,rt)
    skip=shutil.ignore_patterns('__pycache__','*.pyc','site-packages','test','tests','idlelib','tkinter','turtledemo','ensurepip','pip','pip-*')
    shutil.copytree(base/'Lib',rt/'Lib',ignore=skip); shutil.copytree(deps,rt/'Lib/site-packages',ignore=skip)
    shutil.copytree(base/'DLLs',rt/'DLLs',ignore=shutil.ignore_patterns('*test*','*.ico','tk*','_tk*','tcl*'))
    (rt/f'python{sys.version_info.major}{sys.version_info.minor}._pth').write_text('.\nDLLs\nLib\nLib/site-packages\n..\n',encoding='ascii')
    for name in ('replay.py', 'source.py', 'restore_bench.py', 'restore.cmd'):
        shutil.copy2(here/name, out)
    if pb_baseline:
        (out/'baseline').mkdir()
        for name in ('snapshots.csv', 'report.json'):
            shutil.copy2(pb_baseline/name, out/'baseline')
        shutil.copy2(here/'run_av.cmd', out/'run.cmd')
        shutil.copy2(here/'av-only.md', out/'使用说明.md')
    else:
        for name in ('run.cmd', '使用说明.md'):
            shutil.copy2(here/name, out)
    if restore_baseline:
        (out/'restore-baseline').mkdir()
        for name in ('restores.csv', 'restore-report.json'):
            shutil.copy2(restore_baseline/name, out/'restore-baseline')
    for p in (pyz,exe,here.parent/'repo_measure.py'): shutil.copy2(p,out/p.name)
    with zipfile.ZipFile(pyz) as z:
        for n in z.namelist():
            if n.upper()=='LICENSE': (out/'LICENSE-PrimeBackup.txt').write_bytes(z.read(n))
    with zipfile.ZipFile(out.with_suffix('.zip'),'x',zipfile.ZIP_DEFLATED,compresslevel=6) as z:
        for p in sorted(out.rglob('*')):
            if p.is_file(): z.write(p,p.relative_to(out))
    archive=out.with_suffix('.zip'); print(archive,hashlib.sha256(archive.read_bytes()).hexdigest())

if __name__=='__main__':
    ap=argparse.ArgumentParser(); [ap.add_argument(k,type=Path) for k in ('out','pyz','deps','exe')]; ap.add_argument('--pb-baseline',type=Path); ap.add_argument('--restore-baseline',type=Path); build(**vars(ap.parse_args()))
