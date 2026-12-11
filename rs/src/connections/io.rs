// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

use std::{io, pin::pin, task::Poll};

use futures_util::{stream, Stream, StreamExt};
use russh::{Channel, ChannelId, ChannelMsg};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
};

/// Helper used when converting Future interfaces to poll-based interfaces.
/// Stores excess data that can be reused on future polls.
#[derive(Default)]
pub(crate) struct ReadBuffer(Option<(Vec<u8>, usize)>);

impl ReadBuffer {
    /// Removes any data stored in the read buffer
    pub fn take_data(&mut self) -> Option<(Vec<u8>, usize)> {
        self.0.take()
    }

    /// Writes as many bytes as possible to the readbuf, stashing any extra.
    pub fn put_data(
        &mut self,
        target: &mut tokio::io::ReadBuf<'_>,
        bytes: Vec<u8>,
        start: usize,
    ) -> Poll<std::io::Result<()>> {
        if bytes.is_empty() {
            self.0 = None;
            // should not return Ok(), since if nothing is written to the target
            // it signals EOF. Instead wait for more data from the source.
            return Poll::Pending;
        }

        if target.remaining() >= bytes.len() - start {
            target.put_slice(&bytes[start..]);
            self.0 = None;
        } else {
            let end = start + target.remaining();
            target.put_slice(&bytes[start..end]);
            self.0 = Some((bytes, end));
        }

        Poll::Ready(Ok(()))
    }
}

pub(super) async fn forward_tcp_channel<S>(
    mut tcp: TcpStream,
    mut channel: Channel<S>,
) -> io::Result<()>
where
    S: From<(ChannelId, ChannelMsg)> + Send + Sync + 'static,
{
    let (tcp_read, tcp_write) = tcp.split();
    let ssh_write = channel.make_writer();
    let messages = stream::unfold(&mut channel, |channel| async {
        channel.wait().await.map(|message| (message, channel))
    });
    let result = forward_channel_io(tcp_read, tcp_write, ssh_write, messages).await;

    // Let russh queue the close without waiting on its session's send queue.
    drop(channel.into_stream());
    result
}

async fn forward_channel_io(
    mut tcp_read: impl AsyncRead + Unpin,
    mut tcp_write: impl AsyncWrite + Unpin,
    ssh_write: impl AsyncWrite,
    messages: impl Stream<Item = ChannelMsg>,
) -> io::Result<()> {
    let mut messages = pin!(messages);
    let mut ssh_write = pin!(ssh_write);
    let mut to_ssh = pin!(async {
        tokio::io::copy(&mut tcp_read, &mut ssh_write).await?;
        ssh_write.shutdown().await
    });

    {
        let mut from_ssh = pin!(async {
            while let Some(message) = messages.next().await {
                match message {
                    ChannelMsg::Data { data } => tcp_write.write_all(&data).await?,
                    ChannelMsg::Eof => {
                        tcp_write.shutdown().await?;
                        return Ok(true);
                    }
                    ChannelMsg::Close => break,
                    _ => {}
                }
            }
            Ok::<_, io::Error>(false)
        });

        tokio::select! {
            result = &mut from_ssh => {
                if !result? {
                    return Ok(());
                }
            }
            result = &mut to_ssh => {
                result?;
                return from_ssh.await.map(|_| ());
            }
        }
    }

    // SSH EOF has shut down TCP writes. Keep listening for a full close until
    // the other direction has also finished, even if the SSH writer is blocked.
    tokio::select! {
        result = to_ssh => result,
        _ = async {
            while let Some(message) = messages.next().await {
                if matches!(message, ChannelMsg::Close) {
                    break;
                }
            }
        } => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use std::time::Duration;
    use tokio::{
        io::{duplex, split, AsyncReadExt},
        sync::mpsc,
        time::timeout,
    };

    #[tokio::test]
    async fn full_ssh_close_stops_a_pending_forwarded_write() {
        timeout(Duration::from_secs(5), async {
            for (with_eof, close) in [
                (false, Some(ChannelMsg::Close)),
                (true, Some(ChannelMsg::Close)),
                (true, None),
            ] {
                let (tcp, mut local) = duplex(16);
                let (tcp_read, tcp_write) = split(tcp);
                let (mut ssh_write, _remote) = duplex(1);
                ssh_write.write_all(b"x").await.unwrap();
                local.write_all(b"pending").await.unwrap();

                let (tx, rx) = mpsc::channel(1);
                let messages = stream::unfold(rx, |mut rx| async {
                    rx.recv().await.map(|message| (message, rx))
                });
                let mut forward =
                    pin!(forward_channel_io(tcp_read, tcp_write, ssh_write, messages));
                assert!(forward.as_mut().now_or_never().is_none());

                if with_eof {
                    tx.send(ChannelMsg::Eof).await.unwrap();
                    assert!(forward.as_mut().now_or_never().is_none());
                    assert_eq!(local.read(&mut [0; 1]).await.unwrap(), 0);
                }
                match close {
                    Some(message) => tx.send(message).await.unwrap(),
                    None => drop(tx),
                }
                forward.await.unwrap();
                assert_eq!(local.read(&mut [0; 1]).await.unwrap(), 0);
            }
        })
        .await
        .expect("forwarding did not stop after the SSH channel closed");
    }
}
