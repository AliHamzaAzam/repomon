//! Carries the same framed daemon protocol over Unix sockets and Windows named pipes.

use std::io;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// A resolved local IPC endpoint: a socket path on unix, a pipe name on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    #[cfg(unix)]
    Unix(std::path::PathBuf),
    #[cfg(windows)]
    Pipe(String),
}

impl Endpoint {
    /// Interpret a configured "socket path" for this platform.
    pub fn from_path(path: &Path) -> Self {
        #[cfg(unix)]
        {
            Endpoint::Unix(path.to_path_buf())
        }
        #[cfg(windows)]
        {
            Endpoint::Pipe(pipe_name_from_path(path))
        }
    }
}

/// Preserves explicit Windows pipe names and maps other configured paths into the pipe namespace by
/// replacing invalid name characters.
pub fn pipe_name_from_path(path: &Path) -> String {
    const PIPE_PREFIX: &str = r"\\.\pipe\";
    let s = path.to_string_lossy();
    if s.starts_with(PIPE_PREFIX) {
        return s.into_owned();
    }
    let flat: String = s
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | ' ' => '-',
            other => other,
        })
        .collect();
    format!("{PIPE_PREFIX}{}", flat.trim_matches('-'))
}

enum ListenerInner {
    #[cfg(unix)]
    Unix(tokio::net::UnixListener),
    #[cfg(windows)]
    Pipe {
        name: String,
        /// The per-user security descriptor every instance is created with (see
        /// [`pipe_instance`]): local IPC must not be reachable by other users.
        security: repomon_host::dacl::PipeSecurity,
        /// The instances currently listening for clients, topped up to [`PARKED_INSTANCES`] by
        /// every accept. They stay owned by the listener across each await: see
        /// [`IpcListener::accept`].
        parked: Vec<tokio::net::windows::named_pipe::NamedPipeServer>,
    },
}

/// How many pipe instances the daemon keeps listening. With one, every client that arrived
/// between a connection being accepted and the accept loop coming back around saw
/// `ERROR_PIPE_BUSY`; on a saturated machine that gap is long, and the desktop, the CLI and each
/// agent's bridge all connect.
#[cfg(windows)]
const PARKED_INSTANCES: usize = 4;

/// How long a client keeps retrying a pipe whose instances are all busy. Busy proves a daemon
/// owns the name and has not come back to listen yet, so the right response is to wait. Callers
/// sit under their own longer timeouts.
#[cfg(windows)]
const PIPE_BUSY_CEILING: std::time::Duration = std::time::Duration::from_secs(10);

/// `ERROR_PIPE_BUSY`: the pipe exists and every instance is connected or not yet listening.
pub const WINDOWS_ERROR_PIPE_BUSY: i32 = 231;

/// Whether a failed connect shows that something is listening at the endpoint but could not
/// take this client right now, as opposed to nothing being there.
///
/// A launcher must never answer this by starting another daemon: the endpoint is owned, the new
/// process cannot bind it, and its startup only adds load to a machine that is already slow.
pub fn endpoint_is_busy(error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        error.raw_os_error() == Some(WINDOWS_ERROR_PIPE_BUSY)
    }
    #[cfg(not(windows))]
    {
        // A Unix stream socket whose accept queue is full: only a live listener has a queue.
        error.kind() == io::ErrorKind::WouldBlock
    }
}

/// Create a pipe with a protected current-user-only DACL; the first instance also claims the name
/// exclusively.
#[cfg(windows)]
fn pipe_instance(
    name: &str,
    security: &repomon_host::dacl::PipeSecurity,
    first: bool,
) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use tokio::net::windows::named_pipe::ServerOptions;
    let mut attrs = security.attributes();
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(
                name,
                &mut attrs as *mut _ as *mut std::ffi::c_void,
            )
    }
}

/// A bound local IPC listener. Obtain with [`listen`], then call [`IpcListener::accept`].
pub struct IpcListener {
    inner: ListenerInner,
    #[cfg(unix)]
    identity: (u64, u64),
}

/// Binds local IPC, rejecting an active listener and remote Windows clients while removing only
/// stale Unix socket files.
pub async fn listen(endpoint: &Endpoint) -> io::Result<IpcListener> {
    match endpoint {
        #[cfg(unix)]
        Endpoint::Unix(path) => {
            {
                use std::os::unix::fs::{DirBuilderExt, MetadataExt};
                // A bare file name binds in the working directory, which is checked like any
                // other.
                let parent = match path.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => parent,
                    _ => Path::new("."),
                };
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
                // The directory may have been there already, and then nothing above says who
                // owns it. Follow a symlinked parent (`/tmp` on macOS): what matters is the
                // directory the socket really lands in.
                let metadata = std::fs::metadata(parent)?;
                if let Err(reason) = socket_parent_is_safe(
                    metadata.is_dir(),
                    metadata.uid(),
                    metadata.mode(),
                    own_uid(),
                ) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "refusing to bind the daemon socket in {}: {reason}",
                            parent.display()
                        ),
                    ));
                }
            }
            if let Ok(metadata) = std::fs::symlink_metadata(path) {
                use std::os::unix::fs::FileTypeExt;
                if !metadata.file_type().is_socket() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "refusing to replace a non-socket endpoint",
                    ));
                }
                // Probe before unlinking: removing a live socket would orphan its daemon and allow
                // two daemons to control the same backend. A full accept queue is a live daemon
                // too, one that is merely slow to accept.
                let live = match tokio::net::UnixStream::connect(path).await {
                    Ok(_) => true,
                    Err(error) => endpoint_is_busy(&error),
                };
                if live {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        format!(
                            "another repomond is already listening on {}",
                            path.display()
                        ),
                    ));
                }
                let _ = std::fs::remove_file(path);
            }
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let listener = tokio::net::UnixListener::bind(path)?;
            // Bind creates the socket with whatever the umask leaves, and connecting needs write
            // permission on it. Owner only, whatever directory the path is in. A client that
            // slips in before this line is still turned away by the peer check in `accept`.
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
            let metadata = std::fs::symlink_metadata(path)?;
            Ok(IpcListener {
                inner: ListenerInner::Unix(listener),
                identity: (metadata.dev(), metadata.ino()),
            })
        }
        #[cfg(windows)]
        Endpoint::Pipe(name) => {
            let security =
                repomon_host::dacl::PipeSecurity::current_user_only().map_err(io::Error::other)?;
            let first = pipe_instance(name, &security, true)?;
            let mut parked = vec![first];
            top_up(name, &security, &mut parked);
            Ok(IpcListener {
                inner: ListenerInner::Pipe {
                    name: name.clone(),
                    security,
                    parked,
                },
            })
        }
    }
}

/// The user this process acts as, which is who owns the files and sockets it creates.
#[cfg(unix)]
fn own_uid() -> u32 {
    unsafe { libc::geteuid() }
}

/// Whether a directory is a safe place for the daemon socket, given what `stat` says about it.
///
/// Whoever can rename or unlink entries in the directory can swap the socket for their own, and
/// clients would then talk to them. That is the directory's owner, and anyone with write access
/// to it unless the sticky bit is set. So the owner must be this user or root, and a directory
/// others can write to must be sticky, as the shared temporary directory is. A directory others
/// can merely read is fine: the socket itself is owner only.
#[cfg(unix)]
fn socket_parent_is_safe(
    is_dir: bool,
    owner: u32,
    mode: u32,
    own: u32,
) -> Result<(), &'static str> {
    const STICKY: u32 = 0o1000;
    const GROUP_OR_OTHER_WRITE: u32 = 0o022;
    if !is_dir {
        return Err("it is not a directory");
    }
    if owner != own && owner != 0 {
        return Err("it belongs to another user");
    }
    if mode & GROUP_OR_OTHER_WRITE != 0 && mode & STICKY == 0 {
        return Err("other users can replace files in it");
    }
    Ok(())
}

/// Whether the process on the other end of an accepted connection may talk to this daemon: the
/// same user, or root, who needs no socket to do anything this daemon can do. The same rule
/// `ssh-agent` applies to its own socket.
#[cfg(unix)]
fn peer_may_connect(peer: u32, own: u32) -> bool {
    peer == own || peer == 0
}

/// Whether asking who is on the other end failed only because nobody is there any more. A
/// client that connects just to see whether the daemon is listening, as the desktop app does
/// while it waits for a start, is gone before the daemon looks. That is not a refusal.
#[cfg(unix)]
fn peer_already_left(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotConnected
}

/// Bring `parked` up to [`PARKED_INSTANCES`]. A creation failure is tolerated here: the caller
/// decides what an empty set means.
#[cfg(windows)]
fn top_up(
    name: &str,
    security: &repomon_host::dacl::PipeSecurity,
    parked: &mut Vec<tokio::net::windows::named_pipe::NamedPipeServer>,
) {
    while parked.len() < PARKED_INSTANCES {
        match pipe_instance(name, security, false) {
            Ok(instance) => parked.push(instance),
            Err(_) => break,
        }
    }
}

impl IpcListener {
    /// Filesystem identity captured at bind, including if the pathname is later unlinked.
    #[cfg(unix)]
    pub fn bound_identity(&self) -> (u64, u64) {
        self.identity
    }

    /// Wait for and return the next client connection.
    pub async fn accept(&mut self) -> io::Result<IpcStream> {
        match &mut self.inner {
            #[cfg(unix)]
            ListenerInner::Unix(listener) => loop {
                let (stream, _addr) = listener.accept().await?;
                // File permissions are the first gate and this is the second: the kernel's own
                // record of who is on the other end. Nothing is awaited after the accept, so an
                // abandoned call still cannot strand a connection.
                match stream.peer_cred() {
                    Ok(peer) if peer_may_connect(peer.uid(), own_uid()) => {
                        return Ok(IpcStream::Unix(stream));
                    }
                    Ok(peer) => tracing::warn!(
                        peer_uid = peer.uid(),
                        "refused a daemon connection from another user"
                    ),
                    Err(error) if peer_already_left(&error) => tracing::debug!(
                        %error,
                        "a daemon connection closed before its peer was identified"
                    ),
                    Err(error) => tracing::warn!(
                        %error,
                        "refused a daemon connection whose peer could not be identified"
                    ),
                }
            },
            #[cfg(windows)]
            ListenerInner::Pipe {
                name,
                security,
                parked,
            } => {
                // A previous accept may have failed to create replacements (a transient resource
                // error); retry here rather than listening on fewer instances forever.
                top_up(name, security, parked);
                if parked.is_empty() {
                    // Surface the creation error instead of waiting on nothing.
                    parked.push(pipe_instance(name, security, false)?);
                }
                // Wait on every parked instance at once. The instances stay in `parked`, owned by
                // the listener, for the whole await; only the borrowed `connect` futures live in
                // this call. A client's CreateFile can land on an instance before the server has
                // accepted it, and `serve` polls this future inside a select, so an instance held
                // in a local would be closed by a cancelled accept while a client already holds
                // it, and that client's first read would fail with ERROR_NO_DATA.
                // `NamedPipeServer::connect` is itself cancel safe, so dropping these futures
                // loses nothing: a later accept picks the same waiting client up.
                let (index, connected) = {
                    type Wait<'a> =
                        Pin<Box<dyn std::future::Future<Output = io::Result<()>> + Send + 'a>>;
                    let mut waits: Vec<Wait<'_>> = parked
                        .iter()
                        .map(|instance| Box::pin(instance.connect()) as Wait<'_>)
                        .collect();
                    std::future::poll_fn(|cx| {
                        for (index, wait) in waits.iter_mut().enumerate() {
                            if let Poll::Ready(result) = wait.as_mut().poll(cx) {
                                return Poll::Ready((index, result));
                            }
                        }
                        Poll::Pending
                    })
                    .await
                };
                // No await between the wait resolving and the hand-off, so this cannot be
                // cancelled with the instance in limbo.
                let server = parked.swap_remove(index);
                // Listen again before returning, so the set is full while the caller is busy.
                top_up(name, security, parked);
                // A broken instance is dropped here, never handed to the next accept.
                connected.map(|()| IpcStream::PipeServer(server))
            }
        }
    }
}

/// Connects to local IPC, retrying a busy Windows pipe for up to [`PIPE_BUSY_CEILING`] while
/// returning other errors to the caller at once. A busy error that outlasts the ceiling is
/// returned as is, so callers can tell it from an absent endpoint with [`endpoint_is_busy`].
pub async fn connect(endpoint: &Endpoint) -> io::Result<IpcStream> {
    match endpoint {
        // Only ever the endpoint that was asked for. An older client also tried a second,
        // well-known path under the shared temporary directory when this one was absent; any
        // local user can bind that name, and whoever does is then spoken to as the daemon.
        #[cfg(unix)]
        Endpoint::Unix(path) => tokio::net::UnixStream::connect(path)
            .await
            .map(IpcStream::Unix),
        #[cfg(windows)]
        Endpoint::Pipe(name) => {
            use tokio::net::windows::named_pipe::ClientOptions;
            let mut delay = std::time::Duration::from_millis(10);
            let mut waited = std::time::Duration::ZERO;
            loop {
                match ClientOptions::new().open(name) {
                    Ok(client) => return Ok(IpcStream::PipeClient(client)),
                    Err(e) if endpoint_is_busy(&e) && waited < PIPE_BUSY_CEILING => {
                        tokio::time::sleep(delay).await;
                        waited += delay;
                        delay = (delay * 2).min(std::time::Duration::from_millis(100));
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

/// Provides an AsyncRead + AsyncWrite local IPC stream, including an in-memory duplex variant for
/// tests.
pub enum IpcStream {
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
    #[cfg(windows)]
    PipeServer(tokio::net::windows::named_pipe::NamedPipeServer),
    #[cfg(windows)]
    PipeClient(tokio::net::windows::named_pipe::NamedPipeClient),
    Duplex(tokio::io::DuplexStream),
}

impl IpcStream {
    /// An in-memory connected pair (for tests), like `UnixStream::pair()` but portable.
    pub fn pair() -> (IpcStream, IpcStream) {
        let (a, b) = tokio::io::duplex(64 * 1024);
        (IpcStream::Duplex(a), IpcStream::Duplex(b))
    }
}

macro_rules! with_stream {
    ($self:ident, $s:ident => $e:expr) => {
        match Pin::get_mut($self) {
            #[cfg(unix)]
            IpcStream::Unix($s) => $e,
            #[cfg(windows)]
            IpcStream::PipeServer($s) => $e,
            #[cfg(windows)]
            IpcStream::PipeClient($s) => $e,
            IpcStream::Duplex($s) => $e,
        }
    };
}

impl AsyncRead for IpcStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        with_stream!(self, s => Pin::new(s).poll_read(cx, buf))
    }
}

impl AsyncWrite for IpcStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        with_stream!(self, s => Pin::new(s).poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        with_stream!(self, s => Pin::new(s).poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        with_stream!(self, s => Pin::new(s).poll_shutdown(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{read_frame, write_frame};

    /// A unique per-test endpoint on whichever transport this platform uses.
    fn test_endpoint(tag: &str) -> Endpoint {
        #[cfg(unix)]
        {
            Endpoint::Unix(
                std::env::temp_dir().join(format!("repomon-tr-{tag}-{}.sock", std::process::id())),
            )
        }
        #[cfg(windows)]
        {
            Endpoint::Pipe(format!(r"\\.\pipe\repomon-tr-{tag}-{}", std::process::id()))
        }
    }

    /// The core contract: a length-prefixed protocol frame round-trips over the real platform
    /// transport (UDS here on unix, a named pipe on Windows CI).
    #[tokio::test]
    async fn round_trips_a_frame_over_the_platform_transport() {
        let ep = test_endpoint("rt");
        let mut listener = listen(&ep).await.unwrap();
        let server = tokio::spawn(async move {
            let mut s = listener.accept().await.unwrap();
            let frame = read_frame(&mut s).await.unwrap().expect("a frame");
            write_frame(&mut s, &frame).await.unwrap();
        });

        let mut client = connect(&ep).await.unwrap();
        let payload = br#"{"jsonrpc":"2.0","method":"ping","id":1}"#;
        write_frame(&mut client, payload).await.unwrap();
        let echoed = read_frame(&mut client).await.unwrap().expect("echo");
        assert_eq!(echoed, payload);
        server.await.unwrap();
    }

    /// The listener must keep accepting: two clients in a row (this exercises the Windows
    /// "pre-create the next pipe instance" path; on unix it is a plain double accept).
    #[tokio::test]
    async fn accepts_sequential_clients() {
        let ep = test_endpoint("seq");
        let mut listener = listen(&ep).await.unwrap();
        let server = tokio::spawn(async move {
            for i in 0..2u8 {
                let mut s = listener.accept().await.unwrap();
                write_frame(&mut s, &[b'0' + i]).await.unwrap();
            }
        });

        for i in 0..2u8 {
            let mut c = connect(&ep).await.unwrap();
            let got = read_frame(&mut c).await.unwrap().expect("frame");
            assert_eq!(got, vec![b'0' + i]);
        }
        server.await.unwrap();
    }

    /// `serve` polls `accept` inside a select, so an abandoned accept is routine. Abandoning one
    /// must leave the endpoint connectable: on Windows that means keeping the pre-created pipe
    /// instance alive, because closing it strands any client that already opened it.
    #[tokio::test]
    async fn an_abandoned_accept_leaves_the_endpoint_connectable() {
        let ep = test_endpoint("cancel");
        let mut listener = listen(&ep).await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "no client connected, so this accept must be abandoned by the timeout"
        );

        let mut client = connect(&ep).await.unwrap();
        let mut server = listener.accept().await.unwrap();
        write_frame(&mut server, b"alive").await.unwrap();
        assert_eq!(
            read_frame(&mut client).await.unwrap().expect("frame"),
            b"alive"
        );
    }

    /// A second listener must not evict a live Unix socket owner; Windows enforces this through
    /// first_pipe_instance.
    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_to_steal_a_live_listeners_socket() {
        let ep = test_endpoint("live");
        let _first = listen(&ep).await.unwrap(); // still held: this is the "live" listener

        match listen(&ep).await {
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::AddrInUse),
            Ok(_) => panic!("expected AddrInUse, got a second listener on the same socket"),
        }
    }

    /// Several clients arriving before the server gets back to its accept loop must all get
    /// in. On Windows this is the parked-instance set; on unix the kernel queue already does it.
    #[tokio::test]
    async fn a_burst_of_clients_connects_before_any_is_accepted() {
        let ep = test_endpoint("burst");
        let mut listener = listen(&ep).await.unwrap();
        let mut clients = Vec::new();
        for _ in 0..3 {
            clients.push(connect(&ep).await.unwrap());
        }
        for (i, client) in clients.iter_mut().enumerate() {
            write_frame(client, &[b'a' + i as u8]).await.unwrap();
        }
        let mut seen = Vec::new();
        for _ in 0..3 {
            let mut server = listener.accept().await.unwrap();
            seen.push(read_frame(&mut server).await.unwrap().expect("frame")[0]);
        }
        seen.sort_unstable();
        assert_eq!(seen, b"abc");
    }

    /// Connecting to a Unix socket needs write permission on it, so the mode is the first thing
    /// keeping other users out when the socket sits in a directory they can reach.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_bound_socket_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // A directory other users can enter, as `--socket /tmp/x.sock` would be.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = dir.path().join("d.sock");
        let _listener = listen(&Endpoint::Unix(path.clone())).await.unwrap();
        let mode = std::fs::symlink_metadata(&path)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "socket mode is {:o}", mode & 0o777);
    }

    /// A directory the daemon creates for its socket is private from the start.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_socket_directory_created_by_listen_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run").join("d.sock");
        let _listener = listen(&Endpoint::Unix(path.clone())).await.unwrap();
        let mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    /// Anyone who can write to the directory can replace the socket, unless the directory is
    /// sticky. Binding there would hand the daemon's clients to them.
    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_a_directory_where_others_can_replace_the_socket() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
        let path = shared.join("d.sock");
        match listen(&Endpoint::Unix(path.clone())).await {
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::PermissionDenied),
            Ok(_) => panic!("bound a socket in a world-writable directory"),
        }
        assert!(!path.exists(), "nothing may be created before the refusal");

        // The same directory with the sticky bit is how a shared temporary directory works:
        // others can add their own files there and cannot touch this one.
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();
        listen(&Endpoint::Unix(path)).await.unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn socket_directory_rule() {
        let me = 1000;
        // Private, or readable by others: both fine.
        assert!(socket_parent_is_safe(true, me, 0o700, me).is_ok());
        assert!(socket_parent_is_safe(true, me, 0o755, me).is_ok());
        // Root-owned system directories, sticky ones included.
        assert!(socket_parent_is_safe(true, 0, 0o755, me).is_ok());
        assert!(socket_parent_is_safe(true, 0, 0o1777, me).is_ok());
        // Another user's directory, however tight its mode.
        assert!(socket_parent_is_safe(true, 1001, 0o700, me).is_err());
        assert!(socket_parent_is_safe(true, 1001, 0o1777, me).is_err());
        // Writable by group or by everyone, without the sticky bit.
        assert!(socket_parent_is_safe(true, me, 0o775, me).is_err());
        assert!(socket_parent_is_safe(true, me, 0o777, me).is_err());
        assert!(socket_parent_is_safe(true, 0, 0o777, me).is_err());
        // Not a directory at all.
        assert!(socket_parent_is_safe(false, me, 0o700, me).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn only_this_user_and_root_may_connect() {
        assert!(peer_may_connect(1000, 1000));
        assert!(peer_may_connect(0, 1000));
        assert!(!peer_may_connect(1001, 1000));
        assert!(!peer_may_connect(65534, 1000));
        assert!(peer_may_connect(0, 0));
    }

    #[cfg(unix)]
    #[test]
    fn a_peer_that_left_before_it_was_identified_is_not_a_refusal() {
        // ENOTCONN, which macOS reports as "Socket is not connected (os error 57)".
        assert!(peer_already_left(&io::Error::from(
            io::ErrorKind::NotConnected
        )));
        assert!(peer_already_left(&io::Error::from_raw_os_error(
            libc::ENOTCONN
        )));
        assert!(!peer_already_left(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
    }

    #[test]
    fn only_a_busy_endpoint_reads_as_busy() {
        assert!(!endpoint_is_busy(&io::Error::from(io::ErrorKind::NotFound)));
        assert!(!endpoint_is_busy(&io::Error::from(
            io::ErrorKind::ConnectionRefused
        )));
        assert!(!endpoint_is_busy(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
        #[cfg(windows)]
        assert!(endpoint_is_busy(&io::Error::from_raw_os_error(
            WINDOWS_ERROR_PIPE_BUSY
        )));
        #[cfg(not(windows))]
        assert!(endpoint_is_busy(&io::Error::from(
            io::ErrorKind::WouldBlock
        )));
    }

    /// The in-memory pair used by unit tests behaves like a connected socket.
    #[tokio::test]
    async fn round_trips_over_a_duplex_pair() {
        let (mut a, mut b) = IpcStream::pair();
        write_frame(&mut a, b"hello").await.unwrap();
        let got = read_frame(&mut b).await.unwrap().expect("frame");
        assert_eq!(got, b"hello");
    }

    /// A missing daemon is an error. Nothing listening at any other path, however plausible its
    /// name, may answer in the daemon's place.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_absent_endpoint_is_never_answered_by_another_socket() {
        let dir = tempfile::tempdir().unwrap();
        let wanted = dir.path().join("repomon.sock");
        // A stranger's listener beside the real endpoint, where a fallback would look.
        let _stranger = tokio::net::UnixListener::bind(dir.path().join("other.sock")).unwrap();

        let error = match connect(&Endpoint::Unix(wanted)).await {
            Err(error) => error,
            Ok(_) => panic!("an absent endpoint must not connect"),
        };
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    /// The default endpoint gets no special treatment: with no daemon bound there, the connect
    /// fails even when a socket is listening at the temporary-directory path an older client
    /// fell back to.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_default_endpoint_has_no_temporary_directory_fallback() {
        struct Remove(std::path::PathBuf);
        impl Drop for Remove {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let default = crate::config::socket_path(&crate::Config::default());
        if tokio::net::UnixStream::connect(&default).await.is_ok() {
            return; // a real daemon is running on this machine; nothing to prove here
        }
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("LOGNAME"))
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "user".into());
        let old = if cfg!(target_os = "macos") {
            std::path::PathBuf::from(format!("/tmp/repomon-{user}.sock"))
        } else {
            std::env::temp_dir().join(format!("repomon-{user}.sock"))
        };
        if std::fs::symlink_metadata(&old).is_ok() {
            return; // never disturb a file that is already there
        }
        let Ok(_impostor) = tokio::net::UnixListener::bind(&old) else {
            return; // the shared directory is not writable here
        };
        let _remove = Remove(old);
        assert!(
            connect(&Endpoint::Unix(default)).await.is_err(),
            "connected to a socket nobody asked for"
        );
    }

    /// Pipe-name mapping is pure string logic, verified on every OS.
    #[test]
    fn pipe_name_mapping() {
        assert_eq!(
            pipe_name_from_path(Path::new(r"\\.\pipe\repomon-ali")),
            r"\\.\pipe\repomon-ali"
        );

        assert_eq!(
            pipe_name_from_path(Path::new("/tmp/repomon-ali.sock")),
            r"\\.\pipe\tmp-repomon-ali.sock"
        );
        // Windows filesystem paths lose the drive colon and separators too.
        assert_eq!(
            pipe_name_from_path(Path::new(r"C:\Temp\repomon.sock")),
            r"\\.\pipe\C--Temp-repomon.sock"
        );
    }
}
