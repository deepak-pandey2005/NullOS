//! # Unix Domain Sockets (`AF_UNIX` / `socketpair`)
//!
//! ## Overview
//! Unix domain sockets provide full-duplex, bidirectional inter-process streaming channels.
//! Unlike Internet sockets (`AF_INET`), Unix sockets operate entirely in host memory:
//! - Eliminates TCP state tracking, flow control timers, checksums, and IP encapsulation.
//! - Utilizes paired in-memory ring buffers ([`PipeBuffer`]) for sub-microsecond latency.
//! - Supports `SCM_RIGHTS` ancillary file descriptor passing over `sendmsg`/`recvmsg`.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use crate::fs::fd::FileDescriptor;
use crate::fs::vfs::{DirEntry, FileStat, FileType, FsError, Inode, POLLHUP, POLLIN, POLLOUT};
use crate::ipc::pipe::PipeBuffer;
use crate::sync::Spinlock;

/// Default capacity for Unix domain socket ring buffers (64 KiB).
pub const DEFAULT_UNIX_SOCKET_CAPACITY: usize = 65536;

/// A bidirectional Unix domain socket endpoint with byte streams and ancillary FD queues.
pub struct UnixSocket {
    /// Inbound reception ring buffer.
    pub rx_buf: Arc<Spinlock<PipeBuffer>>,
    /// Outbound transmission ring buffer.
    pub tx_buf: Arc<Spinlock<PipeBuffer>>,
    /// Inbound ancillary file descriptors (`SCM_RIGHTS`).
    pub rx_fds: Arc<Spinlock<VecDeque<Arc<FileDescriptor>>>>,
    /// Outbound ancillary file descriptors (`SCM_RIGHTS`).
    pub tx_fds: Arc<Spinlock<VecDeque<Arc<FileDescriptor>>>>,
}

impl UnixSocket {
    /// Constructs a socket endpoint with the given receive and transmit buffers.
    pub fn new(
        rx_buf: Arc<Spinlock<PipeBuffer>>,
        tx_buf: Arc<Spinlock<PipeBuffer>>,
        rx_fds: Arc<Spinlock<VecDeque<Arc<FileDescriptor>>>>,
        tx_fds: Arc<Spinlock<VecDeque<Arc<FileDescriptor>>>>,
    ) -> Self {
        Self {
            rx_buf,
            tx_buf,
            rx_fds,
            tx_fds,
        }
    }

    /// Transmits data across the local socket into the peer's receive buffer.
    pub fn send(&self, data: &[u8]) -> Result<usize, FsError> {
        let mut guard = self.tx_buf.lock();
        guard.write(data)
    }

    /// Receives buffered data from the local socket's receive buffer.
    pub fn recv(&self, buf: &mut [u8]) -> Result<usize, FsError> {
        let mut guard = self.rx_buf.lock();
        guard.read(buf)
    }

    /// Enqueues ancillary file descriptors (`SCM_RIGHTS`) for the peer.
    pub fn send_fds(&self, fds: &[Arc<FileDescriptor>]) {
        if fds.is_empty() {
            return;
        }
        let mut guard = self.tx_fds.lock();
        for fd in fds {
            guard.push_back(fd.clone());
        }
    }

    /// Dequeues up to `max_fds` ancillary file descriptors (`SCM_RIGHTS`).
    pub fn recv_fds(&self, max_fds: usize) -> Vec<Arc<FileDescriptor>> {
        let mut out = Vec::new();
        if max_fds == 0 {
            return out;
        }
        let mut guard = self.rx_fds.lock();
        while out.len() < max_fds {
            if let Some(fd) = guard.pop_front() {
                out.push(fd);
            } else {
                break;
            }
        }
        out
    }

    /// Returns the number of bytes currently buffered and available for reading.
    pub fn available(&self) -> usize {
        self.rx_buf.lock().available()
    }
}

impl Drop for UnixSocket {
    fn drop(&mut self) {
        self.rx_buf.lock().close_reader();
        self.tx_buf.lock().close_writer();
    }
}

impl Inode for UnixSocket {
    fn stat(&self) -> FileStat {
        FileStat {
            inode_num: 0,
            file_type: FileType::CharDevice,
            size: self.available(),
            mode: 0o666,
        }
    }

    fn read_at(&self, _offset: usize, buf: &mut [u8]) -> Result<usize, FsError> {
        self.recv(buf)
    }

    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize, FsError> {
        self.send(buf)
    }

    fn lookup(&self, _name: &str) -> Result<Arc<dyn Inode>, FsError> {
        Err(FsError::NotADirectory)
    }

    fn read_dir(&self) -> Result<Vec<DirEntry>, FsError> {
        Err(FsError::NotADirectory)
    }

    fn create(&self, _name: &str, _file_type: FileType) -> Result<Arc<dyn Inode>, FsError> {
        Err(FsError::NotADirectory)
    }

    fn poll(&self) -> u32 {
        let mut mask = 0u32;
        {
            let rx = self.rx_buf.lock();
            if rx.available() > 0 || !self.rx_fds.lock().is_empty() {
                mask |= POLLIN;
            }
            if rx.is_eof() {
                mask |= POLLIN | POLLHUP;
            }
        }
        {
            let tx = self.tx_buf.lock();
            if tx.is_broken() {
                mask |= POLLHUP;
            } else if tx.available() < tx.capacity() {
                mask |= POLLOUT;
            }
        }
        mask
    }

    fn as_any(&self) -> Option<&dyn core::any::Any> {
        Some(self)
    }
}

/// Internal state of a POSIX `AF_UNIX` socket inode created via `socket(AF_UNIX, ...)`.
pub enum UnixSocketState {
    Unbound,
    Bound(String),
    Listening(String),
    Connected {
        sock: UnixSocket,
        peer_path: Option<String>,
    },
}

/// POSIX `AF_UNIX` socket `Inode` supporting `socket`, `bind`, `listen`, `accept`, `connect`,
/// `sendmsg`, `recvmsg`, and `SCM_RIGHTS`.
pub struct UnixSocketNode {
    pub state: Spinlock<UnixSocketState>,
}

impl UnixSocketNode {
    pub fn new_unbound() -> Self {
        Self {
            state: Spinlock::new(UnixSocketState::Unbound),
        }
    }

    pub fn new_connected(sock: UnixSocket, peer_path: Option<String>) -> Self {
        Self {
            state: Spinlock::new(UnixSocketState::Connected { sock, peer_path }),
        }
    }

    pub fn bind(&self, path: String) -> Result<(), FsError> {
        if path.is_empty() {
            return Err(FsError::InvalidInput);
        }
        let mut st = self.state.lock();
        match *st {
            UnixSocketState::Unbound => {
                *st = UnixSocketState::Bound(path);
                Ok(())
            }
            _ => Err(FsError::InvalidInput),
        }
    }

    pub fn listen(&self) -> Result<(), FsError> {
        let mut st = self.state.lock();
        let path = match &*st {
            UnixSocketState::Bound(p) => p.clone(),
            UnixSocketState::Listening(_) => return Ok(()),
            _ => return Err(FsError::InvalidInput),
        };
        unix_listen(&path)?;
        *st = UnixSocketState::Listening(path);
        Ok(())
    }

    pub fn accept(&self) -> Result<Option<(Arc<UnixSocketNode>, String)>, FsError> {
        let path = {
            let st = self.state.lock();
            match &*st {
                UnixSocketState::Listening(p) => p.clone(),
                _ => return Err(FsError::InvalidInput),
            }
        };
        match unix_accept(&path)? {
            Some(sock) => {
                // Move inner UnixSocket out of Arc if unique, or wrap it;
                // unix_accept returns Arc<UnixSocket> with refcount 1.
                let inner = Arc::try_unwrap(sock).unwrap_or_else(|arc| {
                    UnixSocket::new(
                        arc.rx_buf.clone(),
                        arc.tx_buf.clone(),
                        arc.rx_fds.clone(),
                        arc.tx_fds.clone(),
                    )
                });
                Ok(Some((
                    Arc::new(UnixSocketNode::new_connected(inner, Some(path.clone()))),
                    path,
                )))
            }
            None => Ok(None),
        }
    }

    pub fn connect(&self, path: &str) -> Result<(), FsError> {
        let client_sock = unix_connect(path)?;
        let inner = Arc::try_unwrap(client_sock).unwrap_or_else(|arc| {
            UnixSocket::new(
                arc.rx_buf.clone(),
                arc.tx_buf.clone(),
                arc.rx_fds.clone(),
                arc.tx_fds.clone(),
            )
        });
        let mut st = self.state.lock();
        *st = UnixSocketState::Connected {
            sock: inner,
            peer_path: Some(String::from(path)),
        };
        Ok(())
    }

    pub fn send_msg(&self, data: &[u8], fds: &[Arc<FileDescriptor>]) -> Result<usize, FsError> {
        let st = self.state.lock();
        match &*st {
            UnixSocketState::Connected { sock, .. } => {
                let n = sock.send(data)?;
                if !fds.is_empty() {
                    sock.send_fds(fds);
                }
                Ok(n)
            }
            _ => Err(FsError::InvalidInput),
        }
    }

    pub fn recv_msg(
        &self,
        buf: &mut [u8],
        max_fds: usize,
    ) -> Result<(usize, Vec<Arc<FileDescriptor>>), FsError> {
        let st = self.state.lock();
        match &*st {
            UnixSocketState::Connected { sock, .. } => {
                let n = sock.recv(buf)?;
                let fds = sock.recv_fds(max_fds);
                Ok((n, fds))
            }
            _ => Err(FsError::InvalidInput),
        }
    }

    pub fn local_path(&self) -> Option<String> {
        let st = self.state.lock();
        match &*st {
            UnixSocketState::Bound(p) | UnixSocketState::Listening(p) => Some(p.clone()),
            _ => None,
        }
    }

    pub fn peer_path(&self) -> Option<String> {
        let st = self.state.lock();
        match &*st {
            UnixSocketState::Connected { peer_path, .. } => peer_path.clone(),
            _ => None,
        }
    }
}

impl Drop for UnixSocketNode {
    fn drop(&mut self) {
        if let UnixSocketState::Listening(ref path) = *self.state.lock() {
            unix_close_listener(path);
        }
    }
}

impl Inode for UnixSocketNode {
    fn stat(&self) -> FileStat {
        let size = match &*self.state.lock() {
            UnixSocketState::Connected { sock, .. } => sock.available(),
            _ => 0,
        };
        FileStat {
            inode_num: 0,
            file_type: FileType::CharDevice,
            size,
            mode: 0o666,
        }
    }

    fn read_at(&self, _offset: usize, buf: &mut [u8]) -> Result<usize, FsError> {
        let st = self.state.lock();
        match &*st {
            UnixSocketState::Connected { sock, .. } => sock.recv(buf),
            _ => Err(FsError::InvalidInput),
        }
    }

    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize, FsError> {
        let st = self.state.lock();
        match &*st {
            UnixSocketState::Connected { sock, .. } => sock.send(buf),
            _ => Err(FsError::InvalidInput),
        }
    }

    fn lookup(&self, _name: &str) -> Result<Arc<dyn Inode>, FsError> {
        Err(FsError::NotADirectory)
    }

    fn read_dir(&self) -> Result<Vec<DirEntry>, FsError> {
        Err(FsError::NotADirectory)
    }

    fn create(&self, _name: &str, _file_type: FileType) -> Result<Arc<dyn Inode>, FsError> {
        Err(FsError::NotADirectory)
    }

    fn poll(&self) -> u32 {
        let st = self.state.lock();
        match &*st {
            UnixSocketState::Connected { sock, .. } => sock.poll(),
            UnixSocketState::Listening(path) => {
                let listeners = UNIX_LISTENERS.lock();
                if listeners.get(path).map_or(false, |q| !q.is_empty()) {
                    POLLIN
                } else {
                    0
                }
            }
            _ => 0,
        }
    }

    fn as_any(&self) -> Option<&dyn core::any::Any> {
        Some(self)
    }
}

static UNIX_LISTENERS: Spinlock<BTreeMap<String, VecDeque<UnixSocket>>> =
    Spinlock::new(BTreeMap::new());

/// Registers a named `AF_UNIX` listener endpoint (e.g. `/tmp/compositor.sock`).
pub fn unix_listen(path: &str) -> Result<(), FsError> {
    if path.is_empty() {
        return Err(FsError::InvalidInput);
    }
    let mut listeners = UNIX_LISTENERS.lock();
    listeners.entry(String::from(path)).or_insert_with(VecDeque::new);
    Ok(())
}

/// Accepts the next pending client connection on `path` (non-blocking).
pub fn unix_accept(path: &str) -> Result<Option<Arc<UnixSocket>>, FsError> {
    let mut listeners = UNIX_LISTENERS.lock();
    let queue = listeners.get_mut(path).ok_or(FsError::NotFound)?;
    Ok(queue.pop_front().map(Arc::new))
}

/// Connects to a listening `AF_UNIX` endpoint at `path`, returning the client socket.
pub fn unix_connect(path: &str) -> Result<Arc<UnixSocket>, FsError> {
    let mut listeners = UNIX_LISTENERS.lock();
    let queue = listeners.get_mut(path).ok_or(FsError::NotFound)?;
    let (server_end, client_end) = socketpair();
    queue.push_back(server_end);
    Ok(Arc::new(client_end))
}

/// Removes a named `AF_UNIX` listener endpoint.
pub fn unix_close_listener(path: &str) {
    UNIX_LISTENERS.lock().remove(path);
}

/// Creates a connected pair of bidirectional Unix domain sockets conforming to `socketpair(2)`.
pub fn socketpair() -> (UnixSocket, UnixSocket) {
    let a_to_b = Arc::new(Spinlock::new(PipeBuffer::new(DEFAULT_UNIX_SOCKET_CAPACITY)));
    let b_to_a = Arc::new(Spinlock::new(PipeBuffer::new(DEFAULT_UNIX_SOCKET_CAPACITY)));
    let a_to_b_fds = Arc::new(Spinlock::new(VecDeque::new()));
    let b_to_a_fds = Arc::new(Spinlock::new(VecDeque::new()));

    let socket_a = UnixSocket::new(b_to_a.clone(), a_to_b.clone(), b_to_a_fds.clone(), a_to_b_fds.clone());
    let socket_b = UnixSocket::new(a_to_b, b_to_a, a_to_b_fds, b_to_a_fds);

    (socket_a, socket_b)
}
