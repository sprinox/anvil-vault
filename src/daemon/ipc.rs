//! 本地流协议：每次连接一条请求和一条响应，长度使用网络字节序。
use anyhow::{Context, Result, bail, ensure};
use socket2::{Domain, SockAddr, Socket, Type};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const REQUEST: usize = 64 << 10;
const RESPONSE: usize = 4 << 20;
fn socket() -> io::Result<Socket> {
    Socket::new(Domain::UNIX, Type::STREAM, None)
}
fn endpoint(repo: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(path) = repo
        .to_str()
        .and_then(|s| s.strip_prefix(r"\\?\"))
        .filter(|s| s.as_bytes().get(1) == Some(&b':'))
    {
        return Path::new(path).join("service.sock");
    }
    repo.join("service.sock")
}
fn read_frame(s: &mut Socket, max: usize, timeout: Duration) -> Result<Vec<u8>> {
    let until = Instant::now() + timeout;
    // 限制整帧耗时，分段发送也不能无限占住接入线程。
    let mut fill = |mut buf: &mut [u8]| -> io::Result<()> {
        while !buf.is_empty() {
            let left = until
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or(io::ErrorKind::TimedOut)?;
            s.set_read_timeout(Some(left))?;
            match s.read(buf) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => buf = &mut buf[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    };
    let mut header = [0; 4];
    fill(&mut header)?;
    let n = u32::from_be_bytes(header) as usize;
    ensure!((1..=max).contains(&n), "invalid IPC frame length");
    let mut data = vec![0; n];
    fill(&mut data)?;
    Ok(data)
}
fn send(s: &mut Socket, data: &[u8]) -> Result<()> {
    s.write_all(&u32::try_from(data.len())?.to_be_bytes())?;
    s.write_all(data)?;
    Ok(())
}
pub(super) fn call(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let path = endpoint(repo);
    let mut s = socket()?;
    s.connect(&SockAddr::unix(&path)?)
        .with_context(|| format!("connect {}", path.display()))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    let args = args.join("\0");
    ensure!((1..=REQUEST).contains(&args.len()), "invalid request size");
    send(&mut s, args.as_bytes())?;
    let reply = read_frame(&mut s, RESPONSE, Duration::from_secs(45))?;
    match reply[0] {
        0 => Ok(reply[1..].to_vec()),
        1 => bail!("{}", std::str::from_utf8(&reply[1..])?),
        _ => bail!("invalid IPC status"),
    }
}
fn handle(mut s: Socket, repo: &Path, allow_rollback: bool) -> Result<()> {
    s.set_nonblocking(false)?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    let result = (|| -> Result<Vec<u8>> {
        let data = read_frame(&mut s, REQUEST, Duration::from_secs(5))?;
        let args: Vec<_> = std::str::from_utf8(&data)?.split('\0').collect();
        ensure!(args.len() <= 32, "too many request arguments");
        let mut out = vec![0];
        super::dispatch(repo, &args, &mut out, Some(allow_rollback))?;
        ensure!(out.len() <= RESPONSE, "response too large");
        Ok(out)
    })();
    let bytes = result.unwrap_or_else(|err| {
        let mut out = vec![1];
        out.extend_from_slice(format!("{err:#}").as_bytes());
        out.truncate(RESPONSE);
        out
    });
    send(&mut s, &bytes)
}
#[cfg(unix)]
fn socket_entry(path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::FileTypeExt;
    Ok(fs::symlink_metadata(path)?.file_type().is_socket())
}
#[cfg(windows)]
fn socket_entry(path: &Path) -> io::Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW},
    };
    let wide: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // FindFirstFileW 检查目录项自身的 reparse tag，普通文件和符号链接必须保留。
    #[allow(unsafe_code)]
    unsafe {
        let mut data: WIN32_FIND_DATAW = std::mem::zeroed();
        let h = FindFirstFileW(wide.as_ptr(), &mut data);
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        FindClose(h);
        Ok(data.dwFileAttributes & 0x400 != 0 && data.dwReserved0 == 0x80000023)
    }
}
pub(super) struct Server {
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    path: PathBuf,
}
impl Server {
    pub fn start(repo: &Path, allow_rollback: bool) -> Result<Self> {
        let path = endpoint(repo);
        let addr = SockAddr::unix(&path)
            .context("socket path too long or invalid; use a shorter local repository path")?;
        match socket_entry(&path) {
            Ok(true) => fs::remove_file(&path)?,
            Ok(false) => bail!("service.sock already exists and is not a socket"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let listener = socket()?;
        listener.bind(&addr)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        }
        listener.listen(32)?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let repo = repo.to_owned();
        let worker = thread::Builder::new()
            .name("vault-ipc".into())
            .spawn(move || {
                let mut clients: Vec<thread::JoinHandle<()>> = Vec::new();
                while !flag.load(Ordering::Acquire) {
                    clients.retain(|t| !t.is_finished());
                    match listener.accept() {
                        Ok((s, _)) if clients.len() < 32 => {
                            let repo = repo.clone();
                            if let Ok(t) = thread::Builder::new().spawn(move || {
                                let _ = handle(s, &repo, allow_rollback);
                            }) {
                                clients.push(t);
                            }
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10))
                        }
                        Err(e) => {
                            eprintln!("IPC accept: {e}");
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
                drop(listener);
                for t in clients {
                    let _ = t.join();
                }
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
            path,
        })
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_frame_and_existing_file_are_rejected() -> Result<()> {
        let repo = tempfile::tempdir()?;
        let path = endpoint(repo.path());
        fs::write(&path, b"keep")?;
        assert!(Server::start(repo.path(), true).is_err());
        assert_eq!(fs::read(&path)?, b"keep");
        fs::remove_file(&path)?;
        let server = Server::start(repo.path(), true)?;
        for header in [0u32, REQUEST as u32 + 1] {
            let mut client = socket()?;
            client.connect(&SockAddr::unix(&path)?)?;
            client.write_all(&header.to_be_bytes())?;
            let reply = read_frame(&mut client, RESPONSE, Duration::from_secs(2))?;
            assert_eq!(reply[0], 1);
        }
        drop(server);
        assert!(!path.exists());
        Ok(())
    }
}
