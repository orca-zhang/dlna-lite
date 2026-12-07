use axum::{
    body::{Body, Bytes},
    extract::connect_info::Connected,
    serve::{IncomingStream, Listener},
};
use http_body::{Frame, SizeHint};
use std::{
    convert::Infallible,
    fs::File,
    future::Future,
    io::{self, IoSlice},
    net::{IpAddr, Shutdown, SocketAddr},
    os::{fd::AsRawFd, unix::fs::FileExt},
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, Interest, ReadBuf},
    net::{TcpListener, TcpStream, tcp::OwnedReadHalf, tcp::OwnedWriteHalf},
    sync::mpsc,
    task::JoinHandle,
};

const CHUNK: usize = 2 * 1024 * 1024;
// ponytail: cap a worker dispatch so a continuously writable socket yields to
// the HTTP connection and other transfers after a bounded amount of work.
const MAX_BATCH_BYTES: u64 = 32 * 1024 * 1024;
const PARALLEL_BATCH_BYTES: u64 = 128 * 1024 * 1024;
static MARKER: OnceLock<Vec<u8>> = OnceLock::new();

pub(super) struct FileListener {
    listener: TcpListener,
    transfers: Arc<AtomicUsize>,
}

impl FileListener {
    pub(super) fn new(listener: TcpListener) -> Self {
        Self {
            listener,
            transfers: Arc::default(),
        }
    }
}

impl Listener for FileListener {
    type Io = FileSocket;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (FileSocket, SocketAddr) {
        let (socket, addr) = Listener::accept(&mut self.listener).await;
        let (read, write) = socket.into_split();
        let (files, queued) = mpsc::unbounded_channel();
        (
            FileSocket {
                read,
                write: Arc::new(write),
                files,
                queued,
                active: None,
                writing: None,
                written_ahead: 0,
                transfers: Arc::clone(&self.transfers),
            },
            addr,
        )
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

#[derive(Clone)]
pub(super) struct HttpPeer {
    addr: SocketAddr,
    files: mpsc::UnboundedSender<FileRange>,
    transfers: Arc<AtomicUsize>,
}

impl Connected<IncomingStream<'_, FileListener>> for HttpPeer {
    fn connect_info(stream: IncomingStream<'_, FileListener>) -> Self {
        Self {
            addr: *stream.remote_addr(),
            files: stream.io().files.clone(),
            transfers: Arc::clone(&stream.io().transfers),
        }
    }
}

impl HttpPeer {
    pub(super) fn ip(&self) -> IpAddr {
        self.addr.ip()
    }

    pub(super) fn file_body(&self, file: File, offset: u64, length: u64) -> Result<Body, ()> {
        let transfers = Arc::clone(&self.transfers);
        transfers.fetch_add(1, Ordering::Relaxed);
        self.files
            .send(FileRange {
                file,
                offset,
                remaining: length,
                fallback: Vec::new(),
                transfers,
            })
            .map_err(|_| ())?;
        Ok(Body::new(FileBody(length)))
    }
}

struct FileBody(u64);

impl http_body::Body for FileBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if self.0 == 0 {
            return Poll::Ready(None);
        }
        let length = self.0.min(CHUNK as u64);
        self.0 -= length;
        let marker = MARKER.get_or_init(|| vec![0; CHUNK]);
        Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(
            &marker[..length as usize],
        )))))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.0)
    }

    fn is_end_stream(&self) -> bool {
        self.0 == 0
    }
}

// ponytail: Axum's HTTP/1 vectored writer preserves body slices, so the socket
// can replace markers by address. Other HTTP versions use the buffered body.
fn is_marker(buf: &[u8]) -> bool {
    !buf.is_empty()
        && MARKER
            .get()
            .is_some_and(|marker| marker.as_ptr_range().contains(&buf.as_ptr()))
}

type WriteResult = (FileRange, io::Result<usize>);

pub(super) struct FileSocket {
    read: OwnedReadHalf,
    write: Arc<OwnedWriteHalf>,
    files: mpsc::UnboundedSender<FileRange>,
    queued: mpsc::UnboundedReceiver<FileRange>,
    active: Option<FileRange>,
    writing: Option<JoinHandle<WriteResult>>,
    written_ahead: usize,
    transfers: Arc<AtomicUsize>,
}

impl FileSocket {
    fn poll_file(&mut self, cx: &mut Context<'_>, length: usize) -> Poll<io::Result<usize>> {
        loop {
            // A worker writes into the socket as far as it can. Hyper still
            // accounts for the response a marker slice at a time.
            if self.written_ahead != 0 {
                let acknowledged = length.min(self.written_ahead);
                self.written_ahead -= acknowledged;
                return Poll::Ready(Ok(acknowledged));
            }
            if let Some(task) = &mut self.writing {
                let (file, result) = ready!(Pin::new(task).poll(cx)).map_err(io::Error::other)?;
                self.writing = None;
                self.active = (file.remaining != 0).then_some(file);
                match result {
                    Ok(written) => {
                        self.written_ahead = written;
                        continue;
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                    Err(err) => return Poll::Ready(Err(err)),
                }
            }
            ready!(self.write.as_ref().as_ref().poll_write_ready(cx))?;
            let mut file = self
                .active
                .take()
                .or_else(|| self.queued.try_recv().ok())
                .ok_or_else(|| io::Error::other("missing file for media response"))?;
            let write = Arc::clone(&self.write);
            self.writing = Some(tokio::task::spawn_blocking(move || {
                let result = file.write_ready(write.as_ref().as_ref());
                (file, result)
            }));
        }
    }
}

impl AsyncRead for FileSocket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.writing.is_none() {
            return Pin::new(&mut self.read).poll_read(cx, buf);
        }

        // A sendfile worker may temporarily use the socket in blocking mode.
        // Keep request reads nonblocking while that worker owns the writer.
        let socket = self.read.as_ref();
        let unfilled = buf.initialize_unfilled();
        loop {
            ready!(socket.poll_read_ready(cx))?;
            let result = socket.try_io(Interest::READABLE, || {
                // recv initializes at most the initialized buffer's length.
                let received = unsafe {
                    libc::recv(
                        socket.as_raw_fd(),
                        unfilled.as_mut_ptr().cast(),
                        unfilled.len(),
                        libc::MSG_DONTWAIT,
                    )
                };
                if received < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(received as usize)
            });
            match result {
                Ok(received) => {
                    buf.advance(received);
                    return Poll::Ready(Ok(()));
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(err) => return Poll::Ready(Err(err)),
            }
        }
    }
}

impl AsyncWrite for FileSocket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_write_vectored(cx, &[IoSlice::new(buf)])
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let Some(first) = bufs.iter().position(|buf| !buf.is_empty()) else {
            return Poll::Ready(Ok(0));
        };
        let bufs = &bufs[first..];
        let prefix = bufs
            .iter()
            .position(|buf| is_marker(buf))
            .unwrap_or(bufs.len());
        if prefix == 0 {
            return self.poll_file(cx, bufs[0].len());
        }
        let socket = self.write.as_ref().as_ref();
        loop {
            ready!(socket.poll_write_ready(cx))?;
            match socket.try_write_vectored(&bufs[..prefix]) {
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                result => return Poll::Ready(result),
            }
        }
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(socket2::SockRef::from(self.write.as_ref().as_ref()).shutdown(Shutdown::Write))
    }
}

struct FileRange {
    file: File,
    offset: u64,
    remaining: u64,
    fallback: Vec<u8>,
    transfers: Arc<AtomicUsize>,
}

impl Drop for FileRange {
    fn drop(&mut self) {
        self.transfers.fetch_sub(1, Ordering::Relaxed);
    }
}

impl FileRange {
    fn write_ready(&mut self, socket: &TcpStream) -> io::Result<usize> {
        let start = self.remaining;
        let end = start.saturating_sub(MAX_BATCH_BYTES);
        let result = socket.try_io(Interest::WRITABLE, || {
            let sock = socket2::SockRef::from(socket);
            // ponytail: use the kernel's wait for longer concurrent sends.
            // Cap the batch and return control on the first send timeout.
            if start >= CHUNK as u64
                && self.fallback.is_empty()
                && (2..=4).contains(&self.transfers.load(Ordering::Relaxed))
                && sock
                    .set_write_timeout(Some(Duration::from_millis(2)))
                    .is_ok()
                && sock.set_nonblocking(false).is_ok()
            {
                let result = without_sigpipe(|| {
                    self.write_to(socket, start.min(PARALLEL_BATCH_BYTES) as usize)?;
                    Ok(())
                });
                sock.set_nonblocking(true)?;
                return result;
            }
            without_sigpipe(|| {
                let mut can_wait = true;
                while self.remaining > end {
                    let result = self.write_to(socket, (self.remaining - end) as usize);
                    if let Err(error) = &result
                        && error.kind() == io::ErrorKind::WouldBlock
                        && can_wait
                        && self.transfers.load(Ordering::Relaxed) == 1
                    {
                        // ponytail: one short poll per batch avoids a worker
                        // handoff for brief backpressure on a solo transfer.
                        can_wait = false;
                        let mut fd = libc::pollfd {
                            fd: socket.as_raw_fd(),
                            events: libc::POLLOUT,
                            revents: 0,
                        };
                        // The socket remains live for the duration of poll.
                        if unsafe { libc::poll(&mut fd, 1, 1) } > 0
                            && fd.revents & libc::POLLOUT != 0
                        {
                            continue;
                        }
                    }
                    result?;
                }
                Ok(())
            })
        });
        let sent = (start - self.remaining) as usize;
        match result {
            Err(err) if sent != 0 && err.kind() == io::ErrorKind::WouldBlock => Ok(sent),
            result => result.map(|()| sent),
        }
    }

    fn write_to(&mut self, socket: &TcpStream, length: usize) -> io::Result<usize> {
        let length = self.remaining.min(length as u64) as usize;
        let sent = if self.fallback.is_empty() {
            match sendfile(socket, &self.file, self.offset, length) {
                Err(err)
                    if matches!(
                        err.raw_os_error(),
                        Some(
                            libc::EINVAL
                                | libc::ENOSYS
                                | libc::EOPNOTSUPP
                                | libc::EOVERFLOW
                                | libc::EXDEV
                        )
                    ) =>
                {
                    self.fallback.resize(64 * 1024, 0);
                    self.write_buffered(socket, length)?
                }
                result => result?,
            }
        } else {
            self.write_buffered(socket, length)?
        };
        if sent == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        self.offset += sent as u64;
        self.remaining -= sent as u64;
        Ok(sent)
    }

    fn write_buffered(&mut self, socket: &TcpStream, length: usize) -> io::Result<usize> {
        let length = length.min(self.fallback.len());
        let read = loop {
            match self.file.read_at(&mut self.fallback[..length], self.offset) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                result => break result?,
            }
        };
        if read == 0 {
            return Ok(0);
        }
        // Use the raw send inside Tokio's try_io so only its outer readiness guard is cleared.
        loop {
            let sent = unsafe {
                libc::send(
                    socket.as_raw_fd(),
                    self.fallback.as_ptr().cast(),
                    read,
                    libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                )
            };
            if sent >= 0 {
                return Ok(sent as usize);
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
}

fn sendfile(socket: &TcpStream, file: &File, start: u64, length: usize) -> io::Result<usize> {
    let mut offset =
        libc::off_t::try_from(start).map_err(|_| io::Error::from_raw_os_error(libc::EOVERFLOW))?;
    loop {
        // The socket and opened file remain live for the call. The kernel updates
        // this private offset as bytes are written.
        let sent =
            unsafe { libc::sendfile(socket.as_raw_fd(), file.as_raw_fd(), &mut offset, length) };
        if sent >= 0 {
            return Ok(sent as usize);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn without_sigpipe(write: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    // sendfile has no MSG_NOSIGNAL flag. Mask SIGPIPE only while sending so an
    // embedded server cannot terminate the host or change its process-wide signal handling.
    unsafe {
        let mut mask = std::mem::zeroed();
        let mut old = std::mem::zeroed();
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, libc::SIGPIPE);
        let error = libc::pthread_sigmask(libc::SIG_BLOCK, &mask, &mut old);
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
        let result = write();
        if libc::sigismember(&old, libc::SIGPIPE) == 0 {
            let immediately = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            while libc::sigtimedwait(&mask, std::ptr::null_mut(), &immediately) < 0
                && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
            {}
        }
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        result
    }
}
