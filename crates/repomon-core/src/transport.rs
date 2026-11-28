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
            if let Some(parent) = path.parent() {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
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
            use std::os::unix::fs::MetadataExt;
            let listener = tokio::net::UnixListener::bind(path)?;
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
            ListenerInner::Unix(listener) => {
                let (stream, _addr) = listener.accept().await?;
                Ok(IpcStream::Unix(stream))
            }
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
        #[cfg(unix)]
        Endpoint::Unix(path) => {
            let legacy = (*path == crate::config::socket_path(&crate::Config::default()))
                .then(crate::config::legacy_socket_path);
            connect_unix(path, legacy.as_deref())
                .await
                .map(IpcStream::Unix)
        }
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

#[cfg(unix)]
async fn connect_unix(path: &Path, legacy: Option<&Path>) -> io::Result<tokio::net::UnixStream> {
    match tokio::net::UnixStream::connect(path).await {
        Ok(stream) => Ok(stream),
        Err(error) => {
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) {
                if let Some(legacy) = legacy {
                    if let Ok(stream) = tokio::net::UnixStream::connect(legacy).await {
                        tracing::warn!(path = %legacy.display(), "deprecated temporary daemon socket; restart repomond to migrate to the runtime directory");
                        return Ok(stream);
                    }
                }
            }
            Err(error)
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

    #[cfg(unix)]
    #[tokio::test]
    async fn migration_prefers_new_listener_and_only_falls_back_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let new = dir.path().join("new.sock");
        let old = dir.path().join("old.sock");
        let legacy = tokio::net::UnixListener::bind(&old).unwrap();
        assert!(connect_unix(&new, None).await.is_err());
        let _old_client = connect_unix(&new, Some(&old)).await.unwrap();
        legacy.accept().await.unwrap();
        let current = tokio::net::UnixListener::bind(&new).unwrap();
        let _new_client = connect_unix(&new, Some(&old)).await.unwrap();
        current.accept().await.unwrap();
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
