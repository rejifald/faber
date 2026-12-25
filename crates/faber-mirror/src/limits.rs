//! What one job can make the service hold (ADR-0047, addendum).
//!
//! The service is one process with a small memory limit that every job on the
//! host shares, so what a job controls is bounded here:
//!
//! - **Answers buffered in memory** (packuments, and their rewritten copies)
//!   draw on one [`Budget`] of bytes, with a smaller share per job network. The
//!   bytes are given back when the answer's last reference is dropped
//!   ([`owned`]): when it is written out, not when the handler returns. An
//!   answer from the registry that gets no room is streamed instead of
//!   buffered, so the budget does not fail an install that fetches.
//! - **Connections** are capped per job network, and one that takes none of its
//!   answer for [`WRITE_STALL`] is closed ([`Guarded`]), so an unread answer
//!   cannot keep its bytes.
//!
//! A job network is known by the service's own address on it
//! ([`crate::Peer`]).

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Bytes;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Sleep;

/// The bytes all buffered answers in flight may hold together.
pub const ANSWER_BYTES: usize = 80 << 20;

/// The part of [`ANSWER_BYTES`] one job network may hold: enough for the
/// largest packument and its copy.
pub const NETWORK_BYTES: usize = 40 << 20;

/// The connections one job network may have open: above what npm, pnpm, yarn,
/// bun and git-lfs open by default. It also bounds what streamed answers hold
/// outside the budget, up to about 1 MiB of buffers each.
pub const NETWORK_CONNECTIONS: usize = 128;

/// How long a write may make no progress before its connection is closed.
pub const WRITE_STALL: Duration = Duration::from_secs(60);

/// How long a request waits for room in the budget before it is refused.
const BUDGET_WAIT: Duration = Duration::from_secs(30);

/// The budget's unit.
const UNIT: usize = 1024;

fn units(bytes: usize) -> usize {
    bytes.div_ceil(UNIT).max(1)
}

/// Bytes of memory for answers in flight.
pub struct Budget {
    all: Arc<Semaphore>,
    total: usize,
    share: usize,
    wait: Duration,
    networks: Mutex<HashMap<Option<IpAddr>, Arc<Semaphore>>>,
}

impl Default for Budget {
    fn default() -> Self {
        Self::new(ANSWER_BYTES, NETWORK_BYTES, BUDGET_WAIT)
    }
}

impl Budget {
    /// `total` bytes, at most `share` of them for one network, waited for at
    /// most `wait`.
    pub fn new(total: usize, share: usize, wait: Duration) -> Self {
        let total = units(total);
        Self {
            all: Arc::new(Semaphore::new(total)),
            total,
            share: units(share).min(total),
            wait,
            networks: Mutex::new(HashMap::new()),
        }
    }

    /// Whether `bytes` can ever be held by one network.
    pub fn fits(&self, bytes: usize) -> bool {
        units(bytes) <= self.share
    }

    /// The bytes held now.
    pub fn in_use(&self) -> usize {
        (self.total - self.all.available_permits()) * UNIT
    }

    fn share_of(&self, network: Option<IpAddr>) -> Arc<Semaphore> {
        let mut networks = self.networks.lock().unwrap();
        networks.retain(|_, s| Arc::strong_count(s) > 1);
        networks
            .entry(network)
            .or_insert_with(|| Arc::new(Semaphore::new(self.share)))
            .clone()
    }

    /// Hold `bytes` for `network` only if they are free now. For an answer that
    /// can be streamed instead, which never waits and is never refused.
    pub fn try_take(&self, network: Option<IpAddr>, bytes: usize) -> Option<Held> {
        if !self.fits(bytes) {
            return None;
        }
        let n = u32::try_from(units(bytes)).ok()?;
        let share = self.share_of(network);
        let all = self.all.clone();
        let own = share.clone().try_acquire_many_owned(n).ok()?;
        let global = all.clone().try_acquire_many_owned(n).ok()?;
        Some(Held {
            share,
            all,
            own,
            global,
        })
    }

    /// Hold `bytes` for `network`, waiting for them. `None` at once when they
    /// can never fit, and after the wait when they did not come free. Waiters
    /// are served in order, so a large one is not passed over by small ones
    /// that came after it; they wait behind it.
    pub async fn take(&self, network: Option<IpAddr>, bytes: usize) -> Option<Held> {
        if !self.fits(bytes) {
            return None;
        }
        let n = u32::try_from(units(bytes)).ok()?;
        let share = self.share_of(network);
        let all = self.all.clone();
        tokio::time::timeout(self.wait, async move {
            let own = share.clone().acquire_many_owned(n).await.ok()?;
            let global = all.clone().acquire_many_owned(n).await.ok()?;
            Some(Held {
                share,
                all,
                own,
                global,
            })
        })
        .await
        .ok()
        .flatten()
    }
}

/// Bytes held in a [`Budget`] until dropped.
pub struct Held {
    share: Arc<Semaphore>,
    all: Arc<Semaphore>,
    own: OwnedSemaphorePermit,
    global: OwnedSemaphorePermit,
}

impl Held {
    /// Grow to hold `bytes`, only if they are free now: a request that holds
    /// some never waits for more. `false` leaves it as it was.
    pub fn cover(&mut self, bytes: usize) -> bool {
        let Some(more) = units(bytes).checked_sub(self.own.num_permits()) else {
            return true;
        };
        if more == 0 {
            return true;
        }
        let Ok(more) = u32::try_from(more) else {
            return false;
        };
        let (Ok(own), Ok(global)) = (
            self.share.clone().try_acquire_many_owned(more),
            self.all.clone().try_acquire_many_owned(more),
        ) else {
            return false;
        };
        self.own.merge(own);
        self.global.merge(global);
        true
    }

    /// Give back what is held beyond `bytes`.
    pub fn shrink(&mut self, bytes: usize) {
        if let Some(over) = self.own.num_permits().checked_sub(units(bytes)) {
            drop(self.own.split(over));
            drop(self.global.split(over));
        }
    }
}

/// An answer's bytes and the room they hold.
struct Answer {
    data: Vec<u8>,
    _held: Held,
}

impl AsRef<[u8]> for Answer {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// `data` as a body chunk that keeps `held` until its last reference is
/// dropped, which for a response is after it is written out.
pub fn owned(data: Vec<u8>, held: Held) -> Bytes {
    Bytes::from_owner(Answer { data, _held: held })
}

/// Connections open per local address.
type Open = Arc<Mutex<HashMap<IpAddr, usize>>>;

/// One connection counted against its network until dropped.
struct Slot {
    open: Open,
    network: IpAddr,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = self.open.lock().unwrap();
        if let Some(n) = open.get_mut(&self.network) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.network);
            }
        }
    }
}

/// The service's listener: [`NETWORK_CONNECTIONS`] per job network, each
/// closed when a write stalls.
pub struct Guarded {
    inner: TcpListener,
    cap: usize,
    stall: Duration,
    open: Open,
}

impl Guarded {
    pub fn new(inner: TcpListener) -> Self {
        Self::with_limits(inner, NETWORK_CONNECTIONS, WRITE_STALL)
    }

    pub fn with_limits(inner: TcpListener, cap: usize, stall: Duration) -> Self {
        Self {
            inner,
            cap,
            stall,
            open: Open::default(),
        }
    }

    fn slot(&self, network: IpAddr) -> Option<Slot> {
        let mut open = self.open.lock().unwrap();
        let n = open.entry(network).or_default();
        if *n >= self.cap {
            return None;
        }
        *n += 1;
        Some(Slot {
            open: self.open.clone(),
            network,
        })
    }
}

impl axum::serve::Listener for Guarded {
    type Io = Conn<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (io, from) = axum::serve::Listener::accept(&mut self.inner).await;
            let network = io
                .local_addr()
                .map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |a| a.ip());
            // Past the cap the connection is dropped here, which closes it.
            if let Some(slot) = self.slot(network) {
                let mut conn = Conn::new(io, self.stall);
                conn._slot = Some(slot);
                return (conn, from);
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// A connection whose writes fail once they make no progress for `stall`.
pub struct Conn<S> {
    io: S,
    stall: Duration,
    /// Runs while a write is pending.
    stalled: Option<Pin<Box<Sleep>>>,
    _slot: Option<Slot>,
}

impl<S> Conn<S> {
    fn new(io: S, stall: Duration) -> Self {
        Self {
            io,
            stall,
            stalled: None,
            _slot: None,
        }
    }

    pub fn get_ref(&self) -> &S {
        &self.io
    }

    fn timed(
        &mut self,
        cx: &mut Context<'_>,
        wrote: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        if wrote.is_ready() {
            self.stalled = None;
            return wrote;
        }
        let stall = self.stall;
        let timer = self
            .stalled
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(stall)));
        match timer.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the client stopped reading",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Conn<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Conn<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let wrote = Pin::new(&mut self.io).poll_write(cx, buf);
        self.timed(cx, wrote)
    }

    // Vectored writes pass through, so that hyper queues an answer's bytes
    // rather than copying them into a buffer of its own.
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let wrote = Pin::new(&mut self.io).poll_write_vectored(cx, bufs);
        self.timed(cx, wrote)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const KIB: usize = 1024;

    fn net(n: u8) -> Option<IpAddr> {
        Some(IpAddr::V4(Ipv4Addr::new(172, 20, n, 3)))
    }

    fn budget() -> Budget {
        Budget::new(100 * KIB, 60 * KIB, Duration::from_millis(50))
    }

    #[tokio::test]
    async fn one_network_holds_at_most_its_share_and_leaves_the_rest() {
        let b = budget();
        let first = b.take(net(1), 60 * KIB).await.unwrap();
        assert!(b.take(net(1), KIB).await.is_none(), "its share is used up");
        let other = b.take(net(2), 40 * KIB).await.unwrap();
        assert!(b.take(net(3), KIB).await.is_none(), "all of it is used up");
        drop((first, other));
        assert_eq!(b.in_use(), 0);
        assert!(b.take(net(1), 60 * KIB).await.is_some());
    }

    #[tokio::test]
    async fn try_take_holds_only_what_is_free_now() {
        let b = budget();
        let first = b.try_take(net(1), 50 * KIB).unwrap();
        assert!(b.try_take(net(1), 11 * KIB).is_none(), "past its share");
        assert!(b.try_take(net(2), 51 * KIB).is_none(), "not free");
        assert_eq!(b.in_use(), 50 * KIB, "a refusal holds nothing");
        drop(first);
        assert!(b.try_take(net(2), 51 * KIB).is_some());
    }

    #[tokio::test]
    async fn what_can_never_fit_is_refused_without_waiting() {
        let b = Budget::new(100 * KIB, 60 * KIB, Duration::from_secs(3600));
        let got = tokio::time::timeout(Duration::from_secs(5), b.take(net(1), 61 * KIB)).await;
        assert!(got.expect("no wait").is_none());
    }

    #[tokio::test]
    async fn held_bytes_grow_only_when_free_and_shrink() {
        let b = budget();
        let mut held = b.take(net(1), 10 * KIB).await.unwrap();
        assert!(held.cover(30 * KIB));
        assert_eq!(b.in_use(), 30 * KIB);
        assert!(!held.cover(61 * KIB), "past the share");
        assert_eq!(b.in_use(), 30 * KIB);
        held.shrink(5 * KIB);
        assert_eq!(b.in_use(), 5 * KIB);
        let chunk = owned(vec![1; 10], held);
        let again = chunk.clone();
        drop(chunk);
        assert_eq!(b.in_use(), 5 * KIB, "held while any reference lives");
        drop(again);
        assert_eq!(b.in_use(), 0);
    }

    #[tokio::test]
    async fn a_write_nobody_reads_times_out() {
        let (ours, _theirs) = tokio::io::duplex(16);
        let mut conn = Conn::new(ours, Duration::from_millis(50));
        let err = tokio::time::timeout(Duration::from_secs(10), conn.write_all(&[0; 64]))
            .await
            .expect("the write ends")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn a_network_past_its_connections_is_closed() {
        use axum::serve::Listener as _;
        let inner = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = inner.local_addr().unwrap();
        let mut listener = Guarded::with_limits(inner, 1, WRITE_STALL);
        let _first = TcpStream::connect(addr).await.unwrap();
        let (held, _) = listener.accept().await;
        let mut second = TcpStream::connect(addr).await.unwrap();
        let mut byte = [0; 1];
        tokio::select! {
            _ = listener.accept() => panic!("accepted past the cap"),
            read = second.read(&mut byte) => assert!(matches!(read, Ok(0) | Err(_))),
        }
        // The first one gone, the next is accepted.
        drop(held);
        let _third = TcpStream::connect(addr).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .expect("accepted");
    }
}
