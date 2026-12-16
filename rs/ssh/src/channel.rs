// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Flow-controlled SSH channels exposed as asynchronous byte streams.

use crate::error::{Error, Result};
use crate::session::Command;
use crate::transport::io_error;
use std::{
    collections::VecDeque,
    future::{poll_fn, Future},
    io,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll, Waker},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf},
    sync::{mpsc, oneshot, Notify},
};

pub(crate) const SEND_CHUNK: usize = 32 * 1024;
type Operation = Pin<Box<dyn Future<Output = Result<()>> + Send>>;
type Reservation = Pin<
    Box<
        dyn Future<
                Output = std::result::Result<
                    mpsc::OwnedPermit<Command>,
                    mpsc::error::SendError<()>,
                >,
            > + Send,
    >,
>;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) struct ChannelState {
    pub received: VecDeque<Vec<u8>>,
    pub read_offset: usize,
    pub consumed: u32,
    pub remote_window: u32,
    pub remote_packet: u32,
    pub read_eof: bool,
    pub peer_closed: bool,
    pub session_closed: bool,
    terminal_failure: Option<io::ErrorKind>,
    pub write_eof: bool,
    pub pending_writes: usize,
    pub write_ticket: u64,
    pub write_failure: Option<io::ErrorKind>,
    pub close_requested: bool,
    pub read_waker: Option<Waker>,
    pub write_waker: Option<Waker>,
}

impl ChannelState {
    pub fn new(remote_window: u32, remote_packet: u32) -> Self {
        Self {
            received: VecDeque::new(),
            read_offset: 0,
            consumed: 0,
            remote_window,
            remote_packet,
            read_eof: false,
            peer_closed: false,
            session_closed: false,
            terminal_failure: None,
            write_eof: false,
            pending_writes: 0,
            write_ticket: 0,
            write_failure: None,
            close_requested: false,
            read_waker: None,
            write_waker: None,
        }
    }

    pub fn wake_reader(&mut self) {
        if let Some(waker) = self.read_waker.take() {
            waker.wake();
        }
    }

    pub fn wake_writer(&mut self) {
        if let Some(waker) = self.write_waker.take() {
            waker.wake();
        }
    }

    pub fn end(&mut self, kind: io::ErrorKind) {
        self.session_closed = true;
        self.write_failure.get_or_insert(kind);
        if !self.read_eof {
            self.terminal_failure.get_or_insert(kind);
        }
        self.wake_reader();
        self.wake_writer();
    }

    fn read_failure(&self) -> Option<io::Error> {
        self.terminal_failure
            .map(|kind| io::Error::new(kind, "SSH channel ended without peer EOF or CLOSE"))
    }

    pub fn write_error(&self) -> Error {
        match self.write_failure {
            Some(kind) => Error::Io(io::Error::new(kind, "SSH channel write failed")),
            None => Error::SessionClosed,
        }
    }
}

pub(crate) struct ChannelHandle {
    pub id: u32,
    pub state: Arc<Mutex<ChannelState>>,
    pub commands: mpsc::Sender<Command>,
    pub notify: Arc<Notify>,
}

impl Drop for ChannelHandle {
    fn drop(&mut self) {
        lock(&self.state).close_requested = true;
        self.notify.notify_one();
    }
}

/// A bidirectional, flow-controlled SSH channel.
///
/// Reads end cleanly only after peer EOF or CLOSE. Other session endings
/// drain buffered data, then report `UnexpectedEof` for transport truncation
/// or `ConnectionAborted` otherwise.
pub struct Channel {
    reader: ChannelReader,
    writer: ChannelWriter,
}

impl Channel {
    pub(crate) fn new(
        id: u32,
        state: Arc<Mutex<ChannelState>>,
        commands: mpsc::Sender<Command>,
        notify: Arc<Notify>,
    ) -> Self {
        let handle = Arc::new(ChannelHandle {
            id,
            state,
            commands,
            notify,
        });
        Self {
            reader: ChannelReader {
                handle: handle.clone(),
            },
            writer: ChannelWriter {
                handle,
                reservation: None,
                flush: None,
                shutdown: None,
            },
        }
    }

    pub(crate) fn handle(&self) -> &Arc<ChannelHandle> {
        &self.reader.handle
    }

    /// Returns this endpoint's channel identifier.
    pub fn id(&self) -> u32 {
        self.reader.handle.id
    }

    /// Sends all bytes, waiting for remote channel window credit.
    pub async fn send(&mut self, data: &[u8]) -> Result<()> {
        self.writer.send(data).await
    }

    /// Receives buffered data, then `Ok(None)` only after peer EOF or CLOSE.
    /// Session termination without either returns an error after buffered data.
    pub async fn recv(&mut self) -> Result<Option<Vec<u8>>> {
        self.reader.recv().await
    }

    /// Flushes prior writes and sends EOF without closing the reading direction.
    pub async fn eof(&mut self) -> Result<()> {
        self.writer.eof().await
    }

    /// Requests channel closure. Buffered outbound data precedes CLOSE.
    pub async fn close(self) {
        lock(&self.reader.handle.state).close_requested = true;
        self.reader.handle.notify.notify_one();
    }

    /// Splits this channel into independent reading and writing halves.
    pub fn split(self) -> (ChannelReader, ChannelWriter) {
        (self.reader, self.writer)
    }
}

/// The receiving half of an SSH channel, with the same EOF/error semantics
/// as [`Channel`].
pub struct ChannelReader {
    handle: Arc<ChannelHandle>,
}

impl ChannelReader {
    /// Receives buffered data, then `Ok(None)` only after peer EOF or CLOSE.
    /// Session termination without either returns an error after buffered data.
    pub async fn recv(&mut self) -> Result<Option<Vec<u8>>> {
        poll_fn(|cx| {
            let mut state = lock(&self.handle.state);
            if let Some(mut data) = state.received.pop_front() {
                let offset = std::mem::take(&mut state.read_offset);
                if offset != 0 {
                    data.drain(..offset);
                }
                state.consumed += data.len() as u32;
                drop(state);
                self.handle.notify.notify_one();
                Poll::Ready(Ok(Some(data)))
            } else if let Some(error) = state.read_failure() {
                Poll::Ready(Err(Error::Io(error)))
            } else if state.read_eof {
                Poll::Ready(Ok(None))
            } else {
                state.read_waker = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
    }
}

impl AsyncRead for ChannelReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let mut state = lock(&self.handle.state);
        if let Some(data) = state.received.front() {
            let count = buf.remaining().min(data.len() - state.read_offset);
            buf.put_slice(&data[state.read_offset..state.read_offset + count]);
            state.read_offset += count;
            state.consumed += count as u32;
            if state
                .received
                .front()
                .map_or(false, |data| state.read_offset == data.len())
            {
                state.received.pop_front();
                state.read_offset = 0;
            }
            drop(state);
            self.handle.notify.notify_one();
            Poll::Ready(Ok(()))
        } else if let Some(error) = state.read_failure() {
            Poll::Ready(Err(error))
        } else if state.read_eof {
            Poll::Ready(Ok(()))
        } else {
            state.read_waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

/// The sending half of an SSH channel.
///
/// Flush completes after preceding successful writes have been written to the
/// session's underlying stream and that stream's flush succeeds. It does not
/// wait for peer acknowledgement or subsequent traffic on other channels.
/// Shutdown flushes prior writes before queuing EOF in packet order.
pub struct ChannelWriter {
    handle: Arc<ChannelHandle>,
    reservation: Option<Reservation>,
    flush: Option<Operation>,
    shutdown: Option<Operation>,
}

impl ChannelWriter {
    /// Sends all bytes, respecting the peer's window and packet limits.
    pub async fn send(&mut self, data: &[u8]) -> Result<()> {
        self.write_all(data).await.map_err(Error::Io)
    }

    /// Flushes prior writes and sends EOF; subsequent writes fail with `BrokenPipe`.
    pub async fn eof(&mut self) -> Result<()> {
        self.shutdown().await.map_err(Error::Io)
    }

    fn unavailable(&self) -> bool {
        let state = lock(&self.handle.state);
        self.shutdown.is_some()
            || state.peer_closed
            || state.session_closed
            || state.close_requested
            || state.write_eof
    }
}

impl Drop for ChannelWriter {
    fn drop(&mut self) {
        if let Some(flush) = self.flush.take() {
            drop(flush);
            self.handle.notify.notify_one();
        }
    }
}

impl AsyncWrite for ChannelWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.unavailable() {
            this.reservation = None;
            return Poll::Ready(Err(io_error(Error::ChannelClosed)));
        }
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        {
            let mut state = lock(&this.handle.state);
            if state.peer_closed || state.session_closed || state.close_requested || state.write_eof
            {
                this.reservation = None;
                return Poll::Ready(Err(io_error(Error::ChannelClosed)));
            }
            state.write_waker = Some(cx.waker().clone());
            if state.remote_window == 0 {
                return Poll::Pending;
            }
        }
        let reservation = this
            .reservation
            .get_or_insert_with(|| Box::pin(this.handle.commands.clone().reserve_owned()));
        let permit = match reservation.as_mut().poll(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(_)) => {
                this.reservation = None;
                return Poll::Ready(Err(io_error(Error::SessionClosed)));
            }
            Poll::Ready(Ok(permit)) => permit,
        };
        this.reservation = None;
        let mut state = lock(&this.handle.state);
        if state.peer_closed || state.session_closed || state.close_requested || state.write_eof {
            return Poll::Ready(Err(io_error(Error::ChannelClosed)));
        }
        let count = data
            .len()
            .min(SEND_CHUNK)
            .min(state.remote_packet as usize)
            .min(state.remote_window as usize);
        if count == 0 {
            return Poll::Pending;
        }
        state.remote_window -= count as u32;
        state.pending_writes += 1;
        // A new accepted write supersedes a cancelled flush's old watermark.
        // Cancelling its acknowledgement never removes already accepted data.
        if let Some(flush) = this.flush.take() {
            drop(flush);
            this.handle.notify.notify_one();
        }
        permit.send(Command::Data {
            id: this.handle.id,
            state: this.handle.state.clone(),
            data: data[..count].to_vec(),
        });
        Poll::Ready(Ok(count))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.reservation = None;
        let operation = this.flush.get_or_insert_with(|| {
            let commands = this.handle.commands.clone();
            let state = this.handle.state.clone();
            Box::pin(async move {
                let (reply, result) = oneshot::channel();
                commands
                    .send(Command::Flush {
                        state: state.clone(),
                        reply,
                    })
                    .await
                    .map_err(|_| lock(&state).write_error())?;
                result.await.map_err(|_| lock(&state).write_error())?
            })
        });
        match operation.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(result) => {
                this.flush = None;
                Poll::Ready(result.map_err(io_error))
            }
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if lock(&this.handle.state).write_eof {
            return Poll::Ready(Ok(()));
        }
        if this.shutdown.is_none() {
            match Pin::new(&mut *this).poll_flush(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Ready(Ok(())) => {}
            }
        }
        let operation = this.shutdown.get_or_insert_with(|| {
            let commands = this.handle.commands.clone();
            let id = this.handle.id;
            let state = this.handle.state.clone();
            Box::pin(async move {
                let (reply, result) = oneshot::channel();
                commands
                    .send(Command::Eof { id, reply })
                    .await
                    .map_err(|_| lock(&state).write_error())?;
                result.await.map_err(|_| lock(&state).write_error())?
            })
        });
        match operation.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(result) => {
                this.shutdown = None;
                Poll::Ready(result.map_err(io_error))
            }
        }
    }
}

impl AsyncRead for Channel {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().reader).poll_read(cx, buf)
    }
}

impl AsyncWrite for Channel {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().writer).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().writer).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().writer).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::poll_fn;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn cancelling_eof_wait_does_not_reopen_the_writer() {
        let (commands, mut receiver) = mpsc::channel(2);
        let state = Arc::new(Mutex::new(ChannelState::new(1024, 1024)));
        let mut channel = Channel::new(0, state.clone(), commands, Arc::new(Notify::new()));
        {
            let mut shutdown = Box::pin(channel.shutdown());
            poll_fn(|cx| {
                assert!(shutdown.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            let Command::Flush { reply, .. } = receiver.try_recv().unwrap() else {
                panic!("expected flush before EOF");
            };
            reply.send(Ok(())).unwrap();
            poll_fn(|cx| {
                assert!(shutdown.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        }

        assert_eq!(
            channel.write(b"more data").await.unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        let Command::Eof { reply, .. } = receiver.try_recv().unwrap() else {
            panic!("expected queued EOF");
        };
        assert!(receiver.try_recv().is_err());
        lock(&state).write_eof = true;
        reply.send(Ok(())).unwrap();
        channel.shutdown().await.unwrap();
    }
}
