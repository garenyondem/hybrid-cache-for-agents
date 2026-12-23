//! Loopback TCP listener wrapper that can force-close remaining connections.
//!
//! Axum's `with_graceful_shutdown` spawns per-connection tasks that are not
//! aborted when the server future is dropped on a grace-period timeout. A
//! client stuck mid-body would otherwise keep its connection task (and its
//! references to `AppState`, cache, and disk locks) alive after shutdown.
//!
//! Wrapping accepted sockets lets shutdown stop the accept loop after 5 seconds
//! and deliver a clean EOF to every remaining connection so their tasks exit
//! and drop cache/disk handles before runtime cleanup runs.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::serve::Listener;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

/// Handle used by runtime cleanup to force-close and observe active streams.
#[derive(Clone)]
pub(crate) struct ConnectionControl {
    force_close: watch::Sender<bool>,
    active: Arc<AtomicUsize>,
}

impl ConnectionControl {
    /// Signals all open connections to behave as if the peer sent EOF.
    pub fn force_close(&self) {
        let _ = self.force_close.send(true);
    }

    /// Returns the number of currently open accepted streams.
    pub fn active_count(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }
}

/// Loopback TCP listener implementing axum's [`Listener`] trait.
pub(crate) struct ManagedListener {
    inner: TcpListener,
    control: ConnectionControl,
}

impl ManagedListener {
    /// Wraps a bound TCP listener and returns a control handle for shutdown.
    pub fn new(inner: TcpListener) -> (Self, ConnectionControl) {
        let (force_close, _receiver) = watch::channel(false);
        let control = ConnectionControl {
            force_close,
            active: Arc::new(AtomicUsize::new(0)),
        };
        (
            Self {
                inner,
                control: control.clone(),
            },
            control,
        )
    }
}

impl Listener for ManagedListener {
    type Io = ManagedStream;
    type Addr = std::net::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.inner.accept().await {
                Ok((stream, addr)) => {
                    let managed = ManagedStream::new(
                        stream,
                        self.control.force_close.subscribe(),
                        Arc::clone(&self.control.active),
                    );
                    return (managed, addr);
                }
                Err(error) => {
                    if error.kind() != io::ErrorKind::Interrupted {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// Accepted TCP stream that yields EOF once `force_close` fires.
pub(crate) struct ManagedStream {
    inner: TcpStream,
    close_fut: Pin<Box<dyn Future<Output = ()> + Send>>,
    closed: bool,
    active: Arc<AtomicUsize>,
}

impl ManagedStream {
    fn new(
        inner: TcpStream,
        mut close_rx: watch::Receiver<bool>,
        active: Arc<AtomicUsize>,
    ) -> Self {
        let closed = *close_rx.borrow();
        let close_fut = Box::pin(async move {
            loop {
                let done = *close_rx.borrow();
                if done || close_rx.changed().await.is_err() {
                    break;
                }
            }
        });
        active.fetch_add(1, Ordering::SeqCst);
        Self {
            inner,
            close_fut,
            closed,
            active,
        }
    }
}

impl Drop for ManagedStream {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

impl AsyncRead for ManagedStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.closed && this.close_fut.as_mut().poll(cx).is_ready() {
            this.closed = true;
        }
        if this.closed {
            // Leaving `buf` unfilled signals a clean end-of-stream to hyper.
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for ManagedStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}
