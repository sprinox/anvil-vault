"""File data streams only: allocated bytes are not logical length rounded to 4 KiB."""
import os
from pathlib import Path

if os.name == 'nt':
    import ctypes as C
    from ctypes import wintypes as W
    import msvcrt

    class StandardInfo(C.Structure):
        _fields_ = [('allocation', C.c_int64), ('end', C.c_int64), ('links', W.DWORD),
                    ('delete_pending', C.c_byte), ('directory', C.c_byte)]

    _info = C.WinDLL('kernel32', use_last_error=True).GetFileInformationByHandleEx
    _info.argtypes = [W.HANDLE, C.c_int, W.LPVOID, W.DWORD]
    _info.restype = W.BOOL

    def allocated(path, stat):
        with path.open('rb') as f:
            info = StandardInfo()
            if not _info(msvcrt.get_osfhandle(f.fileno()), 1, C.byref(info), C.sizeof(info)):
                raise C.WinError(C.get_last_error())
            return info.allocation
else:
    def allocated(path, stat):
        return stat.st_blocks * 512


def repository_sizes(repo: Path):
    logical = packs = allocation = 0
    for path in repo.rglob('*'):
        if path.is_file():
            st = path.stat()
            logical += st.st_size
            allocation += allocated(path, st)
            if path.parent == repo / 'packs' and path.suffix == '.avp':
                packs += st.st_size
    return dict(repo_bytes=logical, pack_bytes=packs, repo_allocated_bytes=allocation)
