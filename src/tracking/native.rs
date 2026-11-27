use std::{
    fs::{File, OpenOptions},
    io,
    mem::size_of,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::*,
    System::{
        IO::DeviceIoControl,
        Ioctl::{FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_FILE_USN_DATA, USN_JOURNAL_DATA_V0},
        Threading::WaitForSingleObject,
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Revision {
    id: [u8; 16],
    volume: u64,
    usn: i64,
    size: u64,
    changed: i64,
}
impl Revision {
    // probe 在 NTFS 上持有排他读句柄，修订号与随后的读取共享同一句柄。
    pub fn matches_handle(self, _: &File) -> bool {
        true
    }
}
#[derive(Clone, Copy)]
pub struct Journal {
    id: u64,
    first: i64,
    next: i64,
    volume: u64,
}

fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}
fn ioctl(f: &File, code: u32, buf: &mut [u8]) -> Option<usize> {
    let mut n = 0;
    // Synchronous handle; all pointers stay valid until DeviceIoControl returns.
    (unsafe {
        DeviceIoControl(
            f.as_raw_handle(),
            code,
            null_mut(),
            0,
            buf.as_mut_ptr().cast(),
            buf.len().try_into().ok()?,
            &mut n,
            null_mut(),
        )
    } != 0)
        .then_some(n as usize)
}
fn identity(f: &File) -> Option<FILE_ID_INFO> {
    let mut id = FILE_ID_INFO::default();
    (unsafe {
        GetFileInformationByHandleEx(
            f.as_raw_handle(),
            FileIdInfo,
            (&mut id as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } != 0)
        .then_some(id)
}
impl Journal {
    pub fn at(world: &Path) -> Option<Self> {
        let mut mount = vec![0u16; 32768];
        let mut fs = [0u16; 32];
        // Only a local fixed NTFS volume; no remote or synthetic file identities.
        unsafe {
            if GetVolumePathNameW(wide(world).as_ptr(), mount.as_mut_ptr(), mount.len() as u32) == 0
                || GetDriveTypeW(mount.as_ptr()) != 3
                || GetVolumeInformationW(
                    mount.as_ptr(),
                    null_mut(),
                    0,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    fs.as_mut_ptr(),
                    fs.len() as u32,
                ) == 0
                || String::from_utf16(&fs[..fs.iter().position(|x| *x == 0)?]).ok()? != "NTFS"
            {
                return None;
            }
        }
        let root = OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(world)
            .ok()?;
        // A larger buffer also accepts newer versions with an appended tail.
        let mut bytes = [0u8; 256];
        if ioctl(&root, FSCTL_QUERY_USN_JOURNAL, &mut bytes)? < size_of::<USN_JOURNAL_DATA_V0>() {
            return None;
        }
        let info = unsafe {
            bytes
                .as_ptr()
                .cast::<USN_JOURNAL_DATA_V0>()
                .read_unaligned()
        };
        Some(Self {
            id: info.UsnJournalID,
            first: info.FirstUsn.max(info.LowestValidUsn),
            next: info.NextUsn,
            volume: identity(&root)?.VolumeSerialNumber,
        })
    }
    pub fn follows(self, old: Self) -> bool {
        self.id == old.id
            && self.volume == old.volume
            && self.first <= old.next
            && old.next <= self.next
    }
    pub fn probe(self, path: &Path) -> Option<(File, Revision)> {
        // No previous data handles or writable mappings may span a revision checkpoint.
        // Close this handle in the current paused window, never between backups.
        let f = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        let id = identity(&f)?;
        if id.VolumeSerialNumber != self.volume {
            return None;
        }
        let mut basic = FILE_BASIC_INFO::default();
        if unsafe {
            GetFileInformationByHandleEx(
                f.as_raw_handle(),
                FileBasicInfo,
                (&mut basic as *mut FILE_BASIC_INFO).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        } == 0
            || basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return None;
        }
        let mut buf = [0u8; 1024];
        let n = ioctl(&f, FSCTL_READ_FILE_USN_DATA, &mut buf)?;
        // USN_RECORD_V2: the fixed header ends at byte 60, before the UTF-16 name.
        if !(60..=buf.len()).contains(&n) || u16::from_le_bytes(buf[4..6].try_into().ok()?) != 2 {
            return None;
        }
        let len = u32::from_le_bytes(buf[..4].try_into().ok()?) as usize;
        let usn = i64::from_le_bytes(buf[24..32].try_into().ok()?);
        if !(60..=n).contains(&len) || usn <= 0 {
            return None;
        }
        let rev = Revision {
            id: id.FileId.Identifier,
            volume: self.volume,
            usn,
            size: f.metadata().ok()?.len(),
            changed: basic.ChangeTime,
        };
        Some((f, rev))
    }
}
pub struct Changes(windows_sys::Win32::Foundation::HANDLE);
impl Changes {
    pub fn open(path: &Path) -> Option<Self> {
        let h = unsafe {
            FindFirstChangeNotificationW(
                wide(path).as_ptr(),
                1,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE,
            )
        };
        if h == INVALID_HANDLE_VALUE || h.is_null() {
            None
        } else {
            Some(Self(h))
        }
    }
    pub fn poll(&self) -> io::Result<bool> {
        unsafe {
            match WaitForSingleObject(self.0, 0) {
                WAIT_TIMEOUT => Ok(false),
                WAIT_OBJECT_0 if FindNextChangeNotification(self.0) != 0 => Ok(true),
                _ => Err(io::Error::last_os_error()),
            }
        }
    }
}
impl Drop for Changes {
    fn drop(&mut self) {
        unsafe {
            FindCloseChangeNotification(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Journal;
    #[test]
    fn journal_gap_rewind_replacement_or_volume_change_invalidates_baseline() {
        let base = Journal {
            id: 4,
            first: 12,
            next: 20,
            volume: 9,
        };
        let next = Journal {
            first: 20,
            next: 30,
            ..base
        };
        assert!(next.follows(base));
        for bad in [
            Journal { id: 5, ..next },
            Journal { volume: 8, ..next },
            Journal { first: 21, ..next },
            Journal { next: 19, ..base },
        ] {
            assert!(!bad.follows(base))
        }
    }
}
