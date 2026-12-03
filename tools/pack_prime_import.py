"""Build the Windows x64 Release import kit from the current release engine."""

import hashlib
from pathlib import Path
import subprocess
import sys
import tempfile
import zipfile


ROOT = Path(__file__).resolve().parents[1]


def main():
    engine = ROOT / "target/release/anvil-vault.exe"
    output = ROOT / "dist/anvil-prime-import-windows-x64.zip"
    output.parent.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent) as scratch:
        build = Path(scratch)
        subprocess.run([
            sys.executable, "-m", "PyInstaller", "--onefile", "--noupx", "--python-option", "X utf8",
            "--name", "anvil-prime-import", "--specpath", str(build),
            "--workpath", str(build / "work"), "--distpath", str(build),
            str(ROOT / "tools/import_prime_backup.py"),
        ], check=True)
        files = {
            "anvil-prime-import.exe": build / "anvil-prime-import.exe",
            "anvil-vault.exe": engine,
            "README.md": ROOT / "docs/IMPORT_PACKAGE.md",
        }
        archive = build / output.name
        with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as bundle:
            checksums = []
            for name, path in files.items():
                data = path.read_bytes()
                bundle.writestr(name, data)
                checksums.append(f"{hashlib.sha256(data).hexdigest()}  {name}\n")
            bundle.writestr("SHA256SUMS.txt", "".join(checksums))
        archive.replace(output)
    print(output)


if __name__ == "__main__":
    main()
