use super::*;
use std::{
    fs::{self, File, OpenOptions, Permissions},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::{
            DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt,
        },
    },
    path::{Path, PathBuf},
};
use tokio::net::{UnixListener, UnixStream};
pub(super) type ServerStream = UnixStream;

pub(super) async fn finish_reply(stream: &mut ServerStream) -> Result<(), IpcError> {
    timeout(LIMIT, stream.shutdown()).await??;
    Ok(())
}

fn uid() -> u32 {
    unsafe { libc::geteuid() }
}

fn private(dir: &Path) -> bool {
    dir.is_absolute()
        && fs::symlink_metadata(dir)
            .is_ok_and(|m| m.is_dir() && m.uid() == uid() && m.mode() & 0o777 == 0o700)
}

pub(super) fn endpoint(role: &str) -> Result<ControlEndpoint, IpcError> {
    let dir = match std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| private(p))
    {
        Some(dir) => dir,
        None => {
            let dir = PathBuf::from(format!("/tmp/localdesk-{}", uid()));
            if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&dir) {
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(e.into());
                }
            }
            if !private(&dir) {
                return Err(IpcError::Unauthorized);
            }
            dir
        }
    };
    Ok(
        ControlEndpoint(
            dir
                .join(format!("localdesk-{role}.sock"))
                .into_os_string()
                .into_string()
                .map_err(|_| IpcError::BadRequest)?,
        ),
    )
}

pub struct SingleInstanceLock(File, Option<PathBuf>);

impl Drop for SingleInstanceLock {
    fn drop(&mut self) {
        // Only per-viewer locks are temporary. Unlink our inode while still
        // holding flock, including when binding the socket itself failed.
        if let Some(path) = &self.1 {
            if let (Ok(held), Ok(current)) = (self.0.metadata(), fs::symlink_metadata(path)) {
                if id(&held) == id(&current) && current.len() == 0 {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }
}

impl SingleInstanceLock {
    pub fn try_acquire(path: impl AsRef<Path>) -> Result<Self, IpcError> {
        Self::acquire(path.as_ref(), false)
    }

    fn acquire(path: &Path, temporary: bool) -> Result<Self, IpcError> {
        let mut lock = Self(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
                .open(path)?,
            None,
        );
        let stat = lock.0.metadata()?;
        if !stat.is_file() || stat.uid() != uid() || stat.nlink() != 1 {
            return Err(IpcError::Unauthorized);
        }
        if temporary && stat.len() != 0 {
            return Err(IpcError::Unauthorized);
        }
        lock.0.set_permissions(Permissions::from_mode(0o600))?;
        // SAFETY: the owned file descriptor stays live through flock and until Drop.
        if unsafe { libc::flock(lock.0.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0
        {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::WouldBlock {
                return Err(IpcError::AlreadyRunning);
            }
            return Err(e.into());
        }
        if temporary {
            if id(&fs::symlink_metadata(path)?) != id(&stat) {
                return Err(IpcError::AlreadyRunning);
            }
            lock.1 = Some(path.into());
        }
        Ok(lock)
    }
}

pub struct HostControlListener {
    listener: UnixListener,
    expected_uid: u32,
    path: String,
    id: (u64, u64),
    _lock: SingleInstanceLock,
}

fn id(m: &fs::Metadata) -> (u64, u64) {
    (m.dev(), m.ino())
}

impl Drop for HostControlListener {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|m| id(&m) == self.id) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(super) fn bind_current(
    endpoint: ControlEndpoint,
) -> Result<HostControlListener, IpcError> {
    HostControlListener::bind(endpoint, uid())
}

// A synchronous UnixStream::connect can block indefinitely on a full backlog.
// Probe without waiting and treat every result except ECONNREFUSED as live.
fn refused(path: &str) -> io::Result<bool> {
    // SAFETY: sockaddr_un is zero-initializable. The checked copy leaves a
    // trailing NUL. The descriptor is owned and closed on all return paths.
    unsafe {
        let mut addr: libc::sockaddr_un = std::mem::zeroed();
        addr.sun_family = libc::AF_UNIX as _;
        if path.len() >= addr.sun_path.len() || path.contains('\0') {
            return Ok(false);
        }
        for (dst, src) in addr.sun_path.iter_mut().zip(path.bytes()) {
            *dst = src as _;
        }
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let socket = OwnedFd::from_raw_fd(fd);
        let rc = libc::connect(socket.as_raw_fd(), std::ptr::addr_of!(addr).cast(), std::mem::size_of_val(&addr) as _);
        Ok(rc < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ECONNREFUSED))
    }
}

impl HostControlListener {
    pub(super) fn bind_viewer(endpoint: ControlEndpoint) -> Result<Self, IpcError> {
        Self::bind_with_lock(endpoint, uid(), true)
    }

    pub(super) fn bind(endpoint: ControlEndpoint, expected_uid: u32) -> Result<Self, IpcError> {
        Self::bind_with_lock(endpoint, expected_uid, false)
    }

    fn bind_with_lock(endpoint: ControlEndpoint, expected_uid: u32, temporary: bool) -> Result<Self, IpcError> {
        let path = endpoint.0;
        let lock = SingleInstanceLock::acquire(Path::new(&format!("{path}.lock")), temporary)?;
        if let Ok(old) = fs::symlink_metadata(&path) {
            if !old.file_type().is_socket() || old.uid() != uid() {
                return Err(IpcError::Unauthorized);
            }
            if !refused(&path)? || id(&fs::symlink_metadata(&path)?) != id(&old) {
                return Err(IpcError::AlreadyRunning);
            }
            fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        let id = id(&fs::symlink_metadata(&path)?);
        let server = Self {
            listener,
            expected_uid,
            path,
            id,
            _lock: lock,
        };
        fs::set_permissions(&server.path, Permissions::from_mode(0o600))?;
        Ok(server)
    }
    pub(super) async fn accept_peer(&self) -> Result<super::PeerAuth, IpcError> {
        let (stream, _) = self.listener.accept().await?;
        // Tokio peer_cred uses getsockopt(SOL_SOCKET, SO_PEERCRED) on Linux.
        let authorized = stream.peer_cred().is_ok_and(|c| c.uid() == self.expected_uid);
        Ok(super::peer::classify(stream, authorized))
    }
}

pub(super) async fn connect(endpoint: &ControlEndpoint) -> Result<UnixStream, IpcError> {
    let stream = UnixStream::connect(&endpoint.0).await?;
    if stream.peer_cred()?.uid() != uid() {
        return Err(IpcError::Unauthorized);
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;
    fn fixture(name: &str) -> ControlEndpoint {
        ControlEndpoint::custom(
            std::env::temp_dir()
                .join(format!("d1-{}-{name}.sock", std::process::id()))
                .to_string_lossy(),
        )
    }
    async fn status(listener: &mut HostControlListener, endpoint: &ControlEndpoint) {
        let server = async {
            let (conn, req) = listener.accept_request().await.unwrap().unwrap();
            assert_eq!(req, ControlRequest::GetStatus);
            let status = HostStatusSnapshot {
                version: 1, pid: 1, addr: "127.0.0.1:1".parse().unwrap(),
                fingerprint: String::new(), run_mode: HostRunMode::Standalone,
                persistent: false, monitors: vec![], active_monitor: 0,
                active_viewer: None, capture_state: String::new(), encoder: String::new(),
            };
            conn.respond(ControlResponse::Ok(ControlPayload::Status(status))).await.unwrap();
        };
        let ((), resp) = tokio::join!(server, HostControlClient::call(endpoint, ControlRequest::GetStatus, LIMIT));
        assert!(matches!(resp, Ok(ControlResponse::Ok(ControlPayload::Status(_)))));
    }
    #[tokio::test]
    async fn m3_wrong_uid_no_dispatch() {
        let ep = fixture("auth");
        let mut wrong = HostControlListener::bind(ep.clone(), uid() + 1).unwrap();
        for req in [ControlRequest::GetStatus, ControlRequest::Shutdown] {
            let (received, resp) = tokio::join!(
                wrong.accept_request(), HostControlClient::call(&ep, req, LIMIT)
            );
            assert!(received.unwrap().is_none(), "unauthorized request dispatched");
            assert!(
                matches!(resp, Ok(ControlResponse::Err { code,.. }) if code ==
                ERR_UNAUTHORIZED)
            );
        }
        drop(wrong);
        status(&mut bind_current(ep.clone()).unwrap(), &ep).await;
    }
    #[tokio::test]
    async fn m4_lock_stale_mode_cleanup() {
        let ep = fixture("lock");
        let path = Path::new(ep.as_str());
        let mut first = bind_current(ep.clone()).unwrap();
        assert!(matches!(bind_current(ep.clone()), Err(IpcError::AlreadyRunning)));
        status(&mut first, &ep).await;
        drop(first);
        assert!(!path.exists());
        assert!(Path::new(&format!("{}.lock", ep.0)).is_file());
        let other = UnixListener::bind(path).unwrap();
        assert!(matches!(bind_current(ep.clone()), Err(IpcError::AlreadyRunning)));
        drop(other);
        assert!(path.exists());
        let mut next = bind_current(ep.clone()).unwrap();
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
        status(&mut next, &ep).await;
        drop(next);
        assert!(!path.exists());
    }
    #[tokio::test]
    async fn m5_malformed_recovery() {
        let ep = fixture("bad");
        let mut listener = bind_current(ep.clone()).unwrap();
        for bad in [
            vec![b'x'; MAX_IPC_LINE_BYTES + 2],
            vec![],
            b"\n".to_vec(),
            b"not-json\n".to_vec(),
            b"{\"op\":\"shutdown\"}".to_vec(),
        ] {
            let client = async {
                let mut socket = connect(&ep).await.unwrap();
                socket.write_all(&bad).await.unwrap();
                socket.shutdown().await.unwrap();
                let bytes = read_bounded_line(BufReader::new(socket)).await.unwrap();
                decode_response_line(&bytes).unwrap()
            };
            let (received, resp) = tokio::join!(listener.accept_request(), client);
            assert!(received.unwrap().is_none(), "bad request dispatched");
            assert!(
                matches!(resp, ControlResponse::Err { code,.. } if code ==
                ERR_BAD_REQUEST)
            );
        }
        status(&mut listener, &ep).await;
    }
}
