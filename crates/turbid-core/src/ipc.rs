//! The control socket's transport: a Unix socket, or on Windows a named pipe.
//!
//! Both are addressed by the same path ([`crate::paths::Paths::control_socket`]). On Unix it
//! is the socket. On Windows it is a small file in the user's profile naming the pipe the
//! daemon opened (a new random name per start) and holding a secret. Any local account can
//! list pipe names and create one, so the name alone proves nothing: a client sends a random
//! challenge first and talks only to a server that answers with the secret's hash. The pipe's
//! default access list lets only this user (and administrators) write to it.

#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
pub use windows::*;

#[cfg(unix)]
mod unix {
    use std::path::Path;
    pub use tokio::net::unix::{OwnedReadHalf as ReadHalf, OwnedWriteHalf as WriteHalf};
    pub use tokio::net::{UnixListener as Listener, UnixStream as Stream};

    /// A listener opened by the service manager (systemd).
    pub type Inherited = std::os::unix::net::UnixListener;

    pub fn adopt(l: Inherited) -> std::io::Result<Listener> {
        l.set_nonblocking(true)?;
        Listener::from_std(l)
    }

    pub async fn connect(path: &Path) -> std::io::Result<Stream> {
        Stream::connect(path).await
    }

    /// Whether something accepts connections on `path`.
    pub fn answers(path: &Path) -> bool {
        std::os::unix::net::UnixStream::connect(path).is_ok()
    }

    /// Which socket a path holds (device and inode): another one after a daemon replaced it.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct SocketId(u64, u64);

    pub fn socket_id(path: &Path) -> std::io::Result<SocketId> {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::symlink_metadata(path).map(|m| SocketId(m.dev(), m.ino()))
    }
}

#[cfg(windows)]
mod windows {
    use sha2::Digest as _;
    use std::io::{Error, ErrorKind, Result};
    use std::path::Path;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::time::Duration;
    use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use tokio::sync::{Mutex, mpsc};

    /// All instances of the pipe are in use: another one opens in a moment.
    const ERROR_PIPE_BUSY: i32 = 231;
    /// How long a client gets to send its challenge.
    const CHALLENGE_LIMIT: Duration = Duration::from_secs(5);
    const NONCE: usize = 32;

    /// No service manager hands sockets over on Windows: there is no such value.
    #[derive(Debug)]
    pub enum Inherited {}

    pub fn adopt(l: Inherited) -> Result<Listener> {
        match l {}
    }

    #[derive(Debug)]
    pub enum Stream {
        Client(NamedPipeClient),
        Server(NamedPipeServer),
    }

    pub type ReadHalf = tokio::io::ReadHalf<Stream>;
    pub type WriteHalf = tokio::io::WriteHalf<Stream>;

    impl Stream {
        pub fn into_split(self) -> (ReadHalf, WriteHalf) {
            tokio::io::split(self)
        }
    }

    impl AsyncRead for Stream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<Result<()>> {
            match self.get_mut() {
                Self::Client(p) => Pin::new(p).poll_read(cx, buf),
                Self::Server(p) => Pin::new(p).poll_read(cx, buf),
            }
        }
    }

    impl AsyncWrite for Stream {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<Result<usize>> {
            match self.get_mut() {
                Self::Client(p) => Pin::new(p).poll_write(cx, buf),
                Self::Server(p) => Pin::new(p).poll_write(cx, buf),
            }
        }
        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
            match self.get_mut() {
                Self::Client(p) => Pin::new(p).poll_flush(cx),
                Self::Server(p) => Pin::new(p).poll_flush(cx),
            }
        }
        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
            match self.get_mut() {
                Self::Client(p) => Pin::new(p).poll_shutdown(cx),
                Self::Server(p) => Pin::new(p).poll_shutdown(cx),
            }
        }
    }

    /// Accepts clients that sent their challenge. Dropping it closes the pipe.
    pub struct Listener {
        ready: Mutex<mpsc::Receiver<Stream>>,
        task: tokio::task::AbortHandle,
    }

    impl Listener {
        /// Opens a new pipe and writes the file at `path` naming it; fails with
        /// `AlreadyExists` when the file is there.
        pub fn bind(path: impl AsRef<Path>) -> Result<Self> {
            let path = path.as_ref();
            let id = || uuid::Uuid::new_v4().simple().to_string();
            let name = format!(r"\\.\pipe\turbid-{}", id());
            let secret = format!("{}{}", id(), id());
            let first = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&name)?;
            // Linked into place whole: a reader never sees half of it, and of two daemons
            // starting at once only one gets the path.
            let tmp = path.with_extension(format!("{}.tmp", id()));
            std::fs::write(&tmp, format!("{name}\n{secret}\n"))?;
            let linked = std::fs::hard_link(&tmp, path);
            let _ = std::fs::remove_file(&tmp);
            linked?;
            let (tx, rx) = mpsc::channel(16);
            let task = tokio::spawn(accept_loop(first, name, secret, tx)).abort_handle();
            Ok(Self {
                ready: Mutex::new(rx),
                task,
            })
        }

        /// The next client. Cancel safe.
        pub async fn accept(&self) -> Result<(Stream, ())> {
            match self.ready.lock().await.recv().await {
                Some(s) => Ok((s, ())),
                None => Err(Error::other("the control pipe closed")),
            }
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn accept_loop(
        mut server: NamedPipeServer,
        name: String,
        secret: String,
        tx: mpsc::Sender<Stream>,
    ) {
        // Dropped with the listener: a client half way through its challenge is hung up on.
        let mut greeting = tokio::task::JoinSet::new();
        loop {
            let connected = server.connect().await;
            // The next instance opens before this one is served, so the pipe always exists.
            let next = loop {
                match ServerOptions::new().create(&name) {
                    Ok(s) => break s,
                    Err(e) => {
                        tracing::warn!(error = %e, "could not open the next control pipe");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            };
            let mut client = std::mem::replace(&mut server, next);
            if connected.is_err() {
                continue;
            }
            while greeting.try_join_next().is_some() {}
            let (secret, tx) = (secret.clone(), tx.clone());
            greeting.spawn(async move {
                let greeted = tokio::time::timeout(CHALLENGE_LIMIT, async {
                    let mut nonce = [0u8; NONCE];
                    client.read_exact(&mut nonce).await?;
                    client.write_all(&answer(&secret, &nonce)).await
                })
                .await;
                if matches!(greeted, Ok(Ok(()))) {
                    let _ = tx.send(Stream::Server(client)).await;
                }
            });
        }
    }

    fn answer(secret: &str, nonce: &[u8]) -> [u8; 32] {
        let mut h = sha2::Sha256::new();
        h.update(secret.as_bytes());
        h.update(nonce);
        h.finalize().into()
    }

    /// The pipe name and secret in the file at `path`.
    fn address(path: &Path) -> Result<(String, String)> {
        let text = std::fs::read_to_string(path)?;
        match text.lines().collect::<Vec<_>>().as_slice() {
            [name, secret] if name.starts_with(r"\\.\pipe\turbid-") => {
                Ok(((*name).to_owned(), (*secret).to_owned()))
            }
            _ => Err(Error::new(
                ErrorKind::InvalidData,
                "not a turbid control socket file",
            )),
        }
    }

    pub async fn connect(path: &Path) -> Result<Stream> {
        let (name, secret) = address(path)?;
        let mut pipe = loop {
            match ClientOptions::new().open(&name) {
                Ok(p) => break p,
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(e) => return Err(e),
            }
        };
        let mut nonce = [0u8; NONCE];
        nonce[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        nonce[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        pipe.write_all(&nonce).await?;
        let mut got = [0u8; 32];
        pipe.read_exact(&mut got).await?;
        if got != answer(&secret, &nonce) {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "the control pipe belongs to another program",
            ));
        }
        Ok(Stream::Client(pipe))
    }

    /// Whether the pipe the file at `path` names is open.
    pub fn answers(path: &Path) -> bool {
        let Ok((name, _)) = address(path) else {
            return false;
        };
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name)
        {
            Ok(_) => true,
            Err(e) => e.raw_os_error() == Some(ERROR_PIPE_BUSY),
        }
    }

    /// Which pipe a path names: another one after a daemon replaced it.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct SocketId(String);

    pub fn socket_id(path: &Path) -> Result<SocketId> {
        address(path).map(|(name, _)| SocketId(name))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[tokio::test]
        async fn a_client_reaches_the_pipe_the_file_names_and_a_second_bind_fails() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("t.sock");
            let l = Listener::bind(&path).unwrap();
            assert_eq!(
                Listener::bind(&path).err().map(|e| e.kind()),
                Some(ErrorKind::AlreadyExists)
            );
            assert!(answers(&path));
            for _ in 0..3 {
                let (c, s) = tokio::join!(connect(&path), l.accept());
                let (mut c, (mut s, ())) = (c.unwrap(), s.unwrap());
                c.write_all(b"hi").await.unwrap();
                let mut b = [0u8; 2];
                s.read_exact(&mut b).await.unwrap();
                assert_eq!(&b, b"hi");
                // What was written before the hang up still arrives.
                s.write_all(b"bye").await.unwrap();
                drop(s);
                let mut all = Vec::new();
                let _ = c.read_to_end(&mut all).await;
                assert_eq!(all, b"bye");
            }
            drop(l);
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(!answers(&path));
        }

        #[tokio::test]
        async fn a_server_that_does_not_know_the_secret_is_refused() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("t.sock");
            let l = Listener::bind(&path).unwrap();
            let (name, _) = address(&path).unwrap();
            std::fs::write(&path, format!("{name}\nanother secret\n")).unwrap();
            let e = connect(&path).await.unwrap_err();
            assert_eq!(e.kind(), ErrorKind::PermissionDenied);
            drop(l);
        }
    }
}
