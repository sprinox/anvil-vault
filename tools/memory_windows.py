"""Profile peak working set and optionally force allocation failure using a Windows job."""
import argparse
import ctypes as C
from ctypes import wintypes as W
import json
import subprocess
from pathlib import Path


class Counters(C.Structure):
    _fields_ = [("cb", W.DWORD), ("faults", W.DWORD)] + [
        (name, C.c_size_t) for name in ("peak_ws", "ws", "qpp", "qp", "qnp", "qn", "pagefile", "peak_commit")]


class Basic(C.Structure):
    _fields_ = [("user_time", C.c_int64), ("job_time", C.c_int64), ("flags", W.DWORD),
                ("min_ws", C.c_size_t), ("max_ws", C.c_size_t), ("active", W.DWORD),
                ("affinity", C.c_size_t), ("priority", W.DWORD), ("sched", W.DWORD)]


class Extended(C.Structure):
    _fields_ = [("basic", Basic), ("io", C.c_uint64 * 6), ("process_limit", C.c_size_t),
                ("job_limit", C.c_size_t), ("peak_process", C.c_size_t), ("peak_job", C.c_size_t)]


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--limit-mib", type=int)
    ap.add_argument("command", nargs="+")
    opts = ap.parse_args()
    kernel = C.WinDLL("kernel32", use_last_error=True)
    query = C.WinDLL("psapi").GetProcessMemoryInfo
    p = subprocess.Popen(opts.command, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    handle = W.HANDLE(int(p._handle))
    job = None
    if opts.limit_mib:
        kernel.CreateJobObjectW.restype = W.HANDLE
        job = W.HANDLE(kernel.CreateJobObjectW(None, None))
        limits = Extended()
        limits.basic.flags = 0x100  # JOB_OBJECT_LIMIT_PROCESS_MEMORY
        limits.process_limit = opts.limit_mib << 20
        if not (kernel.SetInformationJobObject(job, 9, C.byref(limits), C.sizeof(limits))
                and kernel.AssignProcessToJobObject(job, handle)):
            p.kill()
            p.wait()
            raise C.WinError(C.get_last_error())
    stdout, stderr = p.communicate()
    info = Counters()
    info.cb = C.sizeof(info)
    if not query(handle, C.byref(info), info.cb):
        raise C.WinError()
    if job:
        kernel.CloseHandle(job)
    print(json.dumps(dict(peak_working_set=info.peak_ws, peak_commit=info.peak_commit,
                          code=p.returncode, stdout=stdout.decode(errors="replace").strip(),
                          stderr=stderr.decode(errors="replace").strip())))
    raise SystemExit(0 if p.returncode == 0 else 1)


if __name__ == "__main__":
    main()
