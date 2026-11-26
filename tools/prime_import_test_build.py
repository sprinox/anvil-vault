"""Windows test-build entry point. Package import_prime_backup.py for production."""
from contextlib import contextmanager
import ctypes
from ctypes import wintypes
import json
import os
import sys
import threading
import time

from import_prime_backup import cli


class ProcessMemory(ctypes.Structure):
    _fields_ = [("cb", wintypes.DWORD), ("faults", wintypes.DWORD)] + [
        (field, ctypes.c_size_t) for field in (
            "peak_working_set", "working_set", "peak_paged_pool", "paged_pool",
            "peak_nonpaged_pool", "nonpaged_pool", "commit", "peak_commit", "private_bytes",
        )
    ]


@contextmanager
def observe(child, phase, run, report):
    query = ctypes.WinDLL("psapi", use_last_error=True).GetProcessMemoryInfo
    query.argtypes = (wintypes.HANDLE, ctypes.POINTER(ProcessMemory), wintypes.DWORD)
    query.restype = wintypes.BOOL
    times = ctypes.WinDLL("kernel32", use_last_error=True).GetProcessTimes
    times.argtypes = [wintypes.HANDLE] + [ctypes.POINTER(wintypes.FILETIME)] * 4
    times.restype = wintypes.BOOL
    path = report.with_suffix(".memory.jsonl")
    stop = threading.Event()
    peak = {}

    def sample():
        for role, pid, handle in (("engine", child.pid, int(child._handle)), ("importer", os.getpid(), -1)):
            memory = ProcessMemory()
            memory.cb = ctypes.sizeof(memory)
            if not query(handle, ctypes.byref(memory), memory.cb):
                continue
            row = {"epoch_seconds": time.time(), "pid": pid, "phase": phase, "process": role,
                   **{name: getattr(memory, name) for name in
                      ("working_set", "private_bytes", "peak_working_set", "peak_commit")}}
            ticks = [wintypes.FILETIME() for _ in range(4)]
            if times(handle, *map(ctypes.byref, ticks)):
                row["cpu_seconds"] = sum((t.dwHighDateTime << 32) + t.dwLowDateTime for t in ticks[2:]) / 1e7
            peak[role] = {name: max(peak.get(role, {}).get(name, 0), row[name])
                          for name in ("peak_working_set", "peak_commit")}
            try:
                with path.open("a", encoding="utf-8") as stream:
                    stream.write(json.dumps(row) + "\n")
            except OSError as exc:
                print(f"Memory sampler: {exc}", file=sys.stderr)
                stop.set()
                return

    def monitor():
        while not stop.wait(5):
            sample()

    sample()
    thread = threading.Thread(target=monitor, daemon=True)
    thread.start()
    try:
        yield
    finally:
        stop.set()
        thread.join()
        sample()
        run.setdefault("test_memory_bytes", {})[phase] = peak


if __name__ == "__main__":
    os.environ["ANVIL_STATS"] = "1"
    cli(observe)
