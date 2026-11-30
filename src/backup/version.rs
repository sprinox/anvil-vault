//! 以打开的句柄获取本次捕获的版本标记；不写进仓库格式。
use anyhow::{Result, ensure};
use std::{fs::File, path::Path};

#[derive(PartialEq, Eq)]
pub(super) struct Version {
    identity: Vec<u8>,
    pub size: u64,
    modified: i128,
    changed: i128,
}
impl Version {
    pub fn matches_identity(&self, token: &[u8]) -> bool {
        token.starts_with(&self.identity)
    }
    pub fn token(&self, independent: bool) -> Vec<u8> {
        // 独立文件只放宽捕获完成后的原地修改，不能放宽消失、换名替换或类型变化。
        let mut out = self.identity.clone();
        if !independent {
            out.extend(self.size.to_le_bytes());
            out.extend(self.modified.to_le_bytes());
            out.extend(self.changed.to_le_bytes());
        }
        out
    }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::{fs, os::unix::fs::MetadataExt};
    fn version(m: fs::Metadata, dir: bool) -> Result<Version> {
        ensure!(
            if dir { m.is_dir() } else { m.is_file() },
            "unexpected source type"
        );
        Ok(Version {
            identity: [m.dev().to_le_bytes(), m.ino().to_le_bytes()].concat(),
            size: m.len(),
            modified: m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128,
            changed: m.ctime() as i128 * 1_000_000_000 + m.ctime_nsec() as i128,
        })
    }
    pub fn entry(f: &File, dir: bool) -> Result<Version> {
        version(f.metadata()?, dir)
    }
    pub fn named(p: &Path) -> Result<Version> {
        version(fs::symlink_metadata(p)?, false)
    }
    pub fn open(p: &Path, _independent: bool) -> Result<(File, bool)> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let f = {
            use rustix::fs::{Mode, OFlags, open};
            File::from(open(
                p,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
            )?)
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let f = File::open(p)?;
        Ok((f, false))
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod platform {
    use super::*;
    use std::{
        fs::OpenOptions,
        io,
        mem::size_of,
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    };
    use windows_sys::Win32::{Foundation::ERROR_SHARING_VIOLATION, Storage::FileSystem::*};

    pub fn entry(f: &File, dir: bool) -> Result<Version> {
        let mut basic = FILE_BASIC_INFO::default();
        let mut id = FILE_ID_INFO::default();
        // 两个结构体均由系统填充；句柄和缓冲区在同步调用期间有效。
        unsafe {
            for (kind, ptr, len) in [
                (
                    FileBasicInfo,
                    (&raw mut basic).cast(),
                    size_of::<FILE_BASIC_INFO>(),
                ),
                (FileIdInfo, (&raw mut id).cast(), size_of::<FILE_ID_INFO>()),
            ] {
                if GetFileInformationByHandleEx(f.as_raw_handle(), kind, ptr, len as u32) == 0 {
                    return Err(io::Error::last_os_error().into());
                }
            }
        }
        let m = f.metadata()?;
        ensure!(
            basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
                && if dir { m.is_dir() } else { m.is_file() },
            "unexpected source type or reparse point"
        );
        Ok(Version {
            identity: [
                id.VolumeSerialNumber.to_le_bytes().as_slice(),
                &id.FileId.Identifier,
            ]
            .concat(),
            size: m.len(),
            modified: basic.LastWriteTime.into(),
            changed: basic.ChangeTime.into(),
        })
    }
    pub fn named(p: &Path) -> Result<Version> {
        handle(
            &OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(p)?,
        )
    }
    pub fn open(p: &Path, independent: bool) -> Result<(File, bool)> {
        let mut opts = OpenOptions::new();
        opts.read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        // Java 可能一直持有可写句柄。不能靠 Windows 的延迟 mtime 单独证明捕获稳定。
        if independent {
            return Ok((opts.open(p)?, true));
        }
        match opts.share_mode(FILE_SHARE_READ).open(p) {
            Ok(f) => Ok((f, false)),
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => Ok((
                opts.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                    .open(p)?,
                true,
            )),
            Err(e) => Err(e.into()),
        }
    }
}
pub(super) use platform::{entry, named, open};
pub(super) fn handle(f: &File) -> Result<Version> {
    entry(f, false)
}
