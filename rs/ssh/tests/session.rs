// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

use std::{
    future::{poll_fn, Future},
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf},
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::{sleep, timeout},
};
use tunnels_ssh::{
    client::{self, ClientConfig},
    server::{self, ServerConfig},
    Channel, ChannelOpenFailure, DisconnectReason, Error, Events, HostKeyAlg, HostKeyPair,
    Incoming, Limits, Result, Security, Session, TcpipChannelInfo,
};

type Pair = ((Session, Events), (Session, Events));

struct NoIo;

impl AsyncRead for NoIo {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        panic!("invalid limits must be rejected before I/O")
    }
}

impl AsyncWrite for NoIo {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
        panic!("invalid limits must be rejected before I/O")
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        panic!("invalid limits must be rejected before I/O")
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        panic!("invalid limits must be rejected before I/O")
    }
}

#[tokio::test]
async fn zero_rekey_limits_are_rejected_before_io() -> Result<()> {
    let key = HostKeyPair::generate_rsa(2048)?;
    for limits in [
        Limits {
            rekey_bytes: 0,
            ..Limits::default()
        },
        Limits {
            rekey_packets: 0,
            ..Limits::default()
        },
        Limits {
            rekey_time: Some(Duration::ZERO),
            ..Limits::default()
        },
    ] {
        let mut client = ClientConfig::new(|_| panic!("invalid limits must not verify a host key"));
        client.limits = limits.clone();
        assert!(matches!(
            client::connect(NoIo, client).await,
            Err(Error::Protocol("invalid session limits"))
        ));
        let mut server = ServerConfig::new(key.clone());
        server.limits = limits;
        assert!(matches!(
            server::accept(NoIo, server).await,
            Err(Error::Protocol("invalid session limits"))
        ));
    }
    Ok(())
}

async fn pair(limits: Limits) -> Result<Pair> {
    pair_with_key(limits, HostKeyPair::generate_rsa(2048)?).await
}

async fn pair_with_key(limits: Limits, key: HostKeyPair) -> Result<Pair> {
    let pin = key.public_key().to_base64();
    let mut client = ClientConfig::new(move |key| key.to_base64() == pin);
    client.limits = limits.clone();
    let mut server = ServerConfig::new(key);
    server.limits = limits;
    let (a, b) = tokio::io::duplex(64 * 1024);
    tokio::try_join!(client::connect(a, client), server::accept(b, server))
}

fn data(length: usize) -> Vec<u8> {
    (0..length)
        .map(|index| ((index.wrapping_mul(73) ^ (index >> 11) ^ (index >> 17)) & 255) as u8)
        .collect()
}

fn put_string(bytes: &mut Vec<u8>, value: &[u8]) {
    bytes.extend_from_slice(&(value.len() as u32).to_be_bytes());
    bytes.extend_from_slice(value);
}

fn plain_packet(payload: &[u8]) -> Vec<u8> {
    let mut padding = 8 - (5 + payload.len()) % 8;
    if padding < 4 {
        padding += 8;
    }
    let mut bytes = ((1 + payload.len() + padding) as u32)
        .to_be_bytes()
        .to_vec();
    bytes.push(padding as u8);
    bytes.extend_from_slice(payload);
    bytes.resize(bytes.len() + padding, 0);
    bytes
}

async fn read_packet(peer: &mut DuplexStream) -> Result<Vec<u8>> {
    let length = peer.read_u32().await? as usize;
    assert!((6..=16 * 1024).contains(&length), "bounded reply packet");
    let mut body = vec![0; length];
    peer.read_exact(&mut body).await?;
    let padding = body[0] as usize;
    assert!(padding >= 4 && padding + 1 < length, "reply padding");
    Ok(body[1..length - padding].to_vec())
}

async fn raw_none_session() -> Result<(Session, Events, DuplexStream)> {
    raw_none_session_with_limits(Limits::default()).await
}

async fn raw_none_session_with_limits(limits: Limits) -> Result<(Session, Events, DuplexStream)> {
    let (stream, mut peer) = tokio::io::duplex(4096);
    let mut config = ServerConfig::insecure_none();
    config.limits = limits;
    let ((session, events), ()) = tokio::try_join!(server::accept(stream, config), async {
        let mut init = vec![20];
        init.extend_from_slice(&[0x5a; 16]);
        for _ in 0..8 {
            put_string(&mut init, b"none");
        }
        put_string(&mut init, b"");
        put_string(&mut init, b"");
        init.push(0);
        init.extend_from_slice(&0u32.to_be_bytes());
        let mut bytes = b"SSH-2.0-flush-test\r\n".to_vec();
        bytes.extend(plain_packet(&init));
        peer.write_all(&bytes).await?;
        let mut version = Vec::new();
        loop {
            let byte = peer.read_u8().await?;
            version.push(byte);
            assert!(version.len() <= 255, "bounded identification");
            if byte == b'\n' {
                break;
            }
        }
        assert!(version.starts_with(b"SSH-2.0-"));
        assert_eq!(read_packet(&mut peer).await?.first(), Some(&20));
        Result::Ok(())
    })?;
    Ok((session, events, peer))
}

#[tokio::test]
async fn disconnect_finishes_while_a_flush_is_backpressured() -> Result<()> {
    timeout(Duration::from_secs(5), async {
        let limits = Limits {
            max_channels: 1,
            ..Limits::default()
        };
        let (session, mut events, mut peer) = raw_none_session_with_limits(limits).await?;
        let mut channel = raw_channel(&mut events, &mut peer, 0).await?;
        channel.write_all(&[0; 8 * 1024]).await?;
        let mut flush = Box::pin(channel.flush());
        poll_fn(|cx| {
            assert!(flush.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        // The outstanding flush occupies the only waiter slot. Keep reads paused.
        assert!(timeout(
            Duration::from_millis(100),
            session.global_request("test-barrier", &[], false),
        )
        .await
        .is_err());
        session
            .disconnect(DisconnectReason::ByApplication, "done")
            .await?;
        session.closed().await
    })
    .await
    .expect("disconnect must not wait for peer reads")
}

async fn raw_channel(events: &mut Events, peer: &mut DuplexStream, remote: u32) -> Result<Channel> {
    let mut open = vec![90];
    put_string(&mut open, b"flush-test");
    open.extend_from_slice(&remote.to_be_bytes());
    open.extend_from_slice(&(16 * 1024u32).to_be_bytes());
    open.extend_from_slice(&(16 * 1024u32).to_be_bytes());
    peer.write_all(&plain_packet(&open)).await?;
    let channel = incoming_channel(events).await.accept().await?;
    let confirmation = read_packet(peer).await?;
    assert_eq!(
        (
            confirmation.len(),
            confirmation[0],
            u32::from_be_bytes(confirmation[1..5].try_into().expect("recipient")),
            u32::from_be_bytes(confirmation[5..9].try_into().expect("sender")),
        ),
        (17, 91, remote, channel.id()),
    );
    Ok(channel)
}

async fn incoming_channel(events: &mut Events) -> tunnels_ssh::IncomingChannel {
    match events.recv().await.expect("channel event") {
        Incoming::ChannelOpen(channel) => channel,
        _ => panic!("expected channel offer"),
    }
}

async fn channels(client: &Session, events: &mut Events) -> Result<(Channel, Channel)> {
    tokio::try_join!(
        client.open_direct_tcpip("127.0.0.1", 8080, "127.0.0.2", 1234),
        async {
            let incoming = incoming_channel(events).await;
            assert_eq!(
                incoming.tcpip_info(),
                Some(TcpipChannelInfo {
                    host: "127.0.0.1".into(),
                    port: 8080,
                    originator_address: "127.0.0.2".into(),
                    originator_port: 1234,
                })
            );
            incoming.accept().await
        }
    )
}

async fn echo(client: Channel, mut server: Channel, input: Vec<u8>) -> Result<()> {
    let expected = input.clone();
    let server = tokio::spawn(async move {
        while let Some(bytes) = server.recv().await? {
            server.send(&bytes).await?;
        }
        server.eof().await?;
        Result::Ok(())
    });
    let (mut reader, mut writer) = client.split();
    let sending = tokio::spawn(async move {
        writer.write_all(&input).await?;
        writer.shutdown().await?;
        Result::Ok(())
    });
    let mut received = Vec::new();
    reader.read_to_end(&mut received).await?;
    sending.await.expect("sender task")?;
    server.await.expect("echo task")?;
    assert_eq!(received, expected);
    Ok(())
}

#[tokio::test]
async fn encrypted_pinned_echo_four_mebibytes() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let ((client, _client_events), (server, mut events)) = pair(Limits::default()).await?;
        assert_eq!(client.session_id(), server.session_id());
        let (a, b) = channels(&client, &mut events).await?;
        echo(a, b, data(4 * 1024 * 1024)).await?;
        client
            .disconnect(DisconnectReason::ByApplication, "test complete")
            .await
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn rejected_host_key_never_authenticates() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let key = HostKeyPair::generate_rsa(2048)?;
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (client, _) = tokio::join!(
            client::connect(a, ClientConfig::new(|_| false)),
            server::accept(b, ServerConfig::new(key)),
        );
        assert!(matches!(client, Err(Error::HostKeyRejected)));
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn server_signs_with_the_key_the_client_prefers() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let rsa = HostKeyPair::generate_rsa(2048)?;
        let p384 = HostKeyPair::generate_ecdsa(HostKeyAlg::EcdsaNistp384)?;
        let p256 = HostKeyPair::generate_ecdsa(HostKeyAlg::EcdsaNistp256)?;
        // Server key order must not matter: the client prefers ECDSA P-384.
        for (keys, expected) in [
            (vec![rsa.clone(), p384.clone()], &p384),
            (vec![p384.clone(), rsa.clone()], &p384),
            (vec![rsa.clone(), p256.clone()], &p256),
            (vec![rsa.clone()], &rsa),
        ] {
            let seen = Arc::new(Mutex::new(None));
            let record = seen.clone();
            let client = ClientConfig::new(move |key| {
                *record.lock().unwrap() = Some(key.clone());
                true
            });
            let (a, b) = tokio::io::duplex(64 * 1024);
            let ((session, _), _) = tokio::try_join!(
                client::connect(a, client),
                server::accept(b, ServerConfig::with_host_keys(keys)),
            )?;
            assert_eq!(seen.lock().unwrap().as_ref(), Some(&expected.public_key()));
            drop(session);
        }
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn encrypted_server_requires_a_host_key() {
    assert!(matches!(
        server::accept(NoIo, ServerConfig::with_host_keys(Vec::new())).await,
        Err(Error::Protocol("encrypted server requires a host key"))
    ));
}

#[tokio::test]
async fn encrypted_session_inside_none_relay_channel() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let mut config = ClientConfig::new(|_| panic!("none session must not verify a host key"));
        config.security = Security::None;
        let (a, b) = tokio::io::duplex(64 * 1024);
        let ((outer_host, mut host_events), (relay, _relay_events)) = tokio::try_join!(
            client::connect(a, config),
            server::accept(b, ServerConfig::insecure_none()),
        )?;
        assert_eq!(outer_host.session_id(), None);
        let (relayed_client, host_stream) = tokio::try_join!(
            relay.open_channel("client-ssh-session-stream", &[]),
            async {
                let incoming = incoming_channel(&mut host_events).await;
                assert_eq!(incoming.channel_type(), "client-ssh-session-stream");
                incoming.accept().await
            }
        )?;
        let key = HostKeyPair::generate_rsa(2048)?;
        let pin = key.public_key().to_base64();
        let ((client, _client_events), (_host, mut events)) = tokio::try_join!(
            client::connect(
                relayed_client,
                ClientConfig::new(move |key| key.to_base64() == pin)
            ),
            server::accept(host_stream, ServerConfig::new(key)),
        )?;
        let (a, b) = channels(&client, &mut events).await?;
        echo(a, b, data(256 * 1024)).await?;
        client
            .disconnect(DisconnectReason::ByApplication, "inner complete")
            .await?;
        outer_host
            .disconnect(DisconnectReason::ByApplication, "outer complete")
            .await
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn server_forward_requests_reply_and_drop() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let ((client, mut events), (server, _server_events)) = pair(Limits::default()).await?;
        for success in [true, false] {
            let (result, ()) = tokio::join!(server.tcpip_forward("127.0.0.1", 8080), async {
                match events.recv().await.expect("global request") {
                    Incoming::GlobalRequest(request) => {
                        assert_eq!(
                            request.tcpip_forward_info(),
                            Some(("127.0.0.1".into(), 8080))
                        );
                        if success {
                            request.reply(true);
                        }
                    }
                    _ => panic!("expected global request"),
                }
            },);
            assert_eq!(result?, success);
        }
        client
            .disconnect(DisconnectReason::ByApplication, "test complete")
            .await
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn simultaneous_rekeys_preserve_two_mebibytes() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let limits = Limits {
            rekey_bytes: 64 * 1024,
            ..Limits::default()
        };
        let ((client, _client_events), (_server, mut events)) = pair(limits).await?;
        let (a, b) = channels(&client, &mut events).await?;
        echo(a, b, data(2 * 1024 * 1024)).await?;
        client
            .disconnect(DisconnectReason::ByApplication, "test complete")
            .await
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn continuous_rekeys_have_independent_handshake_deadlines() -> Result<()> {
    let key = HostKeyPair::generate_rsa(2048)?;
    timeout(Duration::from_secs(30), async {
        let limits = Limits {
            rekey_time: Some(Duration::from_nanos(1)),
            handshake_timeout: Some(Duration::from_millis(500)),
            ..Limits::default()
        };
        let ((client, _client_events), (server, mut events)) = pair_with_key(limits, key).await?;
        let traffic = timeout(Duration::from_secs(10), async {
            let (mut a, mut b) = channels(&client, &mut events).await?;
            let input = data(40 * 257);
            let mut received = Vec::new();
            for chunk in input.chunks(257) {
                sleep(Duration::from_millis(50)).await;
                a.send(chunk).await?;
                let mut echoed = vec![0; chunk.len()];
                b.read_exact(&mut echoed).await?;
                b.send(&echoed).await?;
                a.read_exact(&mut echoed).await?;
                received.extend_from_slice(&echoed);
            }
            Result::Ok((input, received))
        })
        .await;

        let (client_end, server_end) = timeout(Duration::from_secs(5), async {
            let _ = tokio::join!(
                client.disconnect(DisconnectReason::ByApplication, "test complete"),
                server.disconnect(DisconnectReason::ByApplication, "test complete"),
            );
            tokio::join!(client.closed(), server.closed())
        })
        .await
        .expect("session cleanup deadline");

        assert!(
            client_end.is_ok() && server_end.is_ok(),
            "sessions errored: client={client_end:?}, server={server_end:?}"
        );
        let (input, received) = traffic.expect("traffic deadline")?;
        assert_eq!(received, input);
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn concurrent_channel_flushes_survive_transport_backlog() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        const CHANNELS: usize = 70;
        const PREFIX: usize = 8 * 1024;
        const CHUNK: usize = 1024;

        let (session, mut events, mut peer) = raw_none_session().await?;

        let mut writers = JoinSet::new();
        let exercise = timeout(Duration::from_secs(10), async {
            let mut channels = Vec::with_capacity(CHANNELS);
            for remote in 0..CHANNELS as u32 {
                channels.push(raw_channel(&mut events, &mut peer, remote).await?);
            }

            // No peer reads occur until every flush has reached the command queue.
            // This prefix alone exceeds the duplex capacity, preventing an idle drain.
            channels[0].write_all(&[0xa5; PREFIX]).await?;
            let mut expected: Vec<Vec<u8>> = (0..CHANNELS)
                .map(|remote| vec![remote as u8; CHUNK])
                .collect();
            expected[0] = vec![0xa5; PREFIX];
            expected[0].extend_from_slice(&[0; CHUNK]);
            let (started, mut starting) = mpsc::channel(CHANNELS);
            for (remote, mut channel) in channels.into_iter().enumerate() {
                let started = started.clone();
                writers.spawn(async move {
                    channel.write_all(&[remote as u8; CHUNK]).await?;
                    let result = {
                        let mut flush = Box::pin(channel.flush());
                        let mut notified = false;
                        poll_fn(|cx| {
                            let result = flush.as_mut().poll(cx);
                            if !notified {
                                started.try_send(()).expect("one notification per writer");
                                notified = true;
                            }
                            result
                        })
                        .await
                    };
                    Result::Ok((channel, result))
                });
            }
            drop(started);
            for _ in 0..CHANNELS {
                starting.recv().await.expect("writer started flush");
            }
            // Bounded mpsc reservations are FIFO. This acknowledgement proves the
            // preceding flush commands were processed while peer reads were paused.
            session
                .global_request("flush-test-barrier", &[], false)
                .await?;

            let mut paused = Vec::with_capacity(CHANNELS);
            let _ = timeout(Duration::from_millis(100), async {
                while let Some(result) = writers.join_next().await {
                    paused.push(result);
                }
            })
            .await;

            let (received, results) = tokio::join!(
                async {
                    let mut received = [0usize; CHANNELS];
                    while received
                        .iter()
                        .zip(&expected)
                        .any(|(count, bytes)| *count < bytes.len())
                    {
                        let packet = read_packet(&mut peer).await?;
                        assert_eq!(packet[0], 94, "expected channel data");
                        let remote = u32::from_be_bytes(packet[1..5].try_into().expect("recipient"))
                            as usize;
                        let length =
                            u32::from_be_bytes(packet[5..9].try_into().expect("data length"))
                                as usize;
                        assert!(remote < CHANNELS, "known channel");
                        assert_eq!(packet.len(), 9 + length, "complete data field");
                        let end = received[remote] + length;
                        assert!(end <= expected[remote].len(), "bounded channel data");
                        assert_eq!(
                            &packet[9..],
                            &expected[remote][received[remote]..end],
                            "ordered data on channel {remote}",
                        );
                        received[remote] = end;
                    }
                    Result::Ok(())
                },
                async {
                    let mut results = Vec::with_capacity(CHANNELS);
                    while let Some(result) = writers.join_next().await {
                        results.push(result);
                    }
                    results
                }
            );
            received?;
            Result::Ok((paused, results))
        })
        .await;

        writers.abort_all();
        let cleanup = timeout(Duration::from_secs(5), async {
            while writers.join_next().await.is_some() {}
            session
                .disconnect(DisconnectReason::ByApplication, "test complete")
                .await?;
            session.closed().await
        })
        .await;
        drop(peer);
        cleanup.expect("session cleanup deadline")?;
        let (paused, results) = exercise.expect("traffic deadline")?;
        let completed_while_paused = !paused.is_empty();
        for result in paused {
            let (_channel, result) = result.expect("writer task")?;
            result.expect("flush must not fail while peer reads are paused");
        }
        assert!(
            !completed_while_paused,
            "flush completed before its data could drain to the transport",
        );
        for result in results {
            let (_channel, result) = result.expect("writer task")?;
            result?;
        }
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn channel_flush_and_shutdown_ignore_later_channel_traffic() -> Result<()> {
    fn channel_data(remote: u32, bytes: &[u8]) -> Vec<u8> {
        let mut packet = vec![94];
        packet.extend_from_slice(&remote.to_be_bytes());
        put_string(&mut packet, bytes);
        packet
    }

    timeout(Duration::from_secs(30), async {
        const CHUNK: usize = 8 * 1024;
        let (session, mut events, mut peer) = raw_none_session().await?;
        let mut writers = JoinSet::new();
        let exercise = timeout(Duration::from_secs(10), async {
            let mut channel_a = raw_channel(&mut events, &mut peer, 0).await?;
            let mut channel_b = raw_channel(&mut events, &mut peer, 1).await?;
            let local_a = channel_a.id();
            channel_a.write_all(&[0xa5; CHUNK]).await?;

            let (started, starting) = oneshot::channel();
            let (finished_b, completion_b) = oneshot::channel();
            writers.spawn(async move {
                let result: io::Result<()> = async {
                    channel_b.write_all(&[0xb5; 1024]).await?;
                    {
                        let mut flush = Box::pin(channel_b.flush());
                        let mut started = Some(started);
                        poll_fn(|cx| {
                            let result = flush.as_mut().poll(cx);
                            if let Some(started) = started.take() {
                                started.send(()).ok();
                            }
                            result
                        })
                        .await?;
                    }
                    channel_b.shutdown().await
                }
                .await;
                finished_b.send(result).ok();
                channel_b
            });
            starting.await.map_err(|_| Error::SessionClosed)?;
            session
                .global_request("flush-test-barrier", &[], false)
                .await?;

            let (queued, queuing) = oneshot::channel();
            let (finished_a, mut completion_a) = oneshot::channel();
            writers.spawn(async move {
                let result: io::Result<()> = async {
                    channel_a.write_all(&[0xa6; CHUNK]).await?;
                    queued.send(()).ok();
                    // The original 16 KiB window is exhausted. This writer stays
                    // active until the peer grants credit after B's half-close.
                    channel_a.write_all(&[0xa6; 1024]).await
                }
                .await;
                finished_a.send(result).ok();
                channel_a
            });
            queuing.await.map_err(|_| Error::SessionClosed)?;
            session
                .global_request("later-traffic-barrier", &[], false)
                .await?;

            assert_eq!(
                read_packet(&mut peer).await?,
                channel_data(0, &[0xa5; CHUNK]),
            );
            assert_eq!(
                read_packet(&mut peer).await?,
                channel_data(1, &[0xb5; 1024]),
            );
            // Pause again with later A data still exceeding the duplex capacity.
            // B must physically flush its preceding data without global idleness.
            timeout(Duration::from_millis(500), completion_b)
                .await
                .map_err(|_| Error::Timeout)?
                .map_err(|_| Error::SessionClosed)??;
            assert!(matches!(
                completion_a.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));

            let mut later_data = 0;
            loop {
                let packet = read_packet(&mut peer).await?;
                match packet[0] {
                    80 => {}
                    94 => {
                        let length = packet.len() - 9;
                        later_data += length;
                        assert!(later_data <= CHUNK, "bounded later traffic");
                        assert_eq!(packet, channel_data(0, &vec![0xa6; length]));
                    }
                    96 => {
                        let mut eof = vec![96];
                        eof.extend_from_slice(&1u32.to_be_bytes());
                        assert_eq!((packet, later_data), (eof, CHUNK));
                        break;
                    }
                    _ => panic!("unexpected packet after B's data"),
                }
            }
            let mut adjust = vec![93];
            adjust.extend_from_slice(&local_a.to_be_bytes());
            adjust.extend_from_slice(&1024u32.to_be_bytes());
            peer.write_all(&plain_packet(&adjust)).await?;
            completion_a.await.map_err(|_| Error::SessionClosed)??;
            assert_eq!(
                read_packet(&mut peer).await?,
                channel_data(0, &[0xa6; 1024]),
            );
            Result::Ok(())
        })
        .await;

        writers.abort_all();
        let cleanup = timeout(Duration::from_secs(5), async {
            while writers.join_next().await.is_some() {}
            session
                .disconnect(DisconnectReason::ByApplication, "test complete")
                .await?;
            session.closed().await
        })
        .await;
        drop(peer);
        cleanup.expect("session cleanup deadline")?;
        exercise.expect("traffic deadline")
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn cancelled_flush_does_not_acknowledge_later_writes() -> Result<()> {
    fn channel_data(bytes: &[u8]) -> Vec<u8> {
        let mut packet = vec![94];
        packet.extend_from_slice(&0u32.to_be_bytes());
        put_string(&mut packet, bytes);
        packet
    }

    timeout(Duration::from_secs(30), async {
        const CHUNK: usize = 8 * 1024;
        let (session, mut events, mut peer) = raw_none_session().await?;
        let mut writers = JoinSet::new();
        let exercise = timeout(Duration::from_secs(10), async {
            let mut channel = raw_channel(&mut events, &mut peer, 0).await?;
            channel.write_all(&[0xa5; CHUNK]).await?;
            assert!(timeout(Duration::from_millis(100), channel.flush())
                .await
                .is_err());
            channel.write_all(&[0xa6; CHUNK]).await?;

            let (started, starting) = oneshot::channel();
            let (finished, mut completion) = oneshot::channel();
            writers.spawn(async move {
                let mut started = Some(started);
                let result = {
                    let mut flush = Box::pin(channel.flush());
                    poll_fn(|cx| {
                        let result = flush.as_mut().poll(cx);
                        if let Some(started) = started.take() {
                            started.send(()).ok();
                        }
                        result
                    })
                    .await
                };
                finished.send(result).ok();
                channel
            });
            starting.await.map_err(|_| Error::SessionClosed)?;
            session
                .global_request("flush-test-barrier", &[], false)
                .await?;
            assert_eq!(read_packet(&mut peer).await?, channel_data(&[0xa5; CHUNK]));
            assert!(timeout(Duration::from_millis(100), &mut completion)
                .await
                .is_err());
            assert_eq!(read_packet(&mut peer).await?, channel_data(&[0xa6; CHUNK]));
            completion.await.map_err(|_| Error::SessionClosed)??;
            Result::Ok(())
        })
        .await;

        writers.abort_all();
        let cleanup = timeout(Duration::from_secs(5), async {
            while writers.join_next().await.is_some() {}
            session
                .disconnect(DisconnectReason::ByApplication, "test complete")
                .await?;
            session.closed().await
        })
        .await;
        drop(peer);
        cleanup.expect("session cleanup deadline")?;
        exercise.expect("traffic deadline")
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn unread_channel_backpressures_sender() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let ((client, _client_events), (_server, mut events)) = pair(Limits::default()).await?;
        let (mut sending, mut receiving) = channels(&client, &mut events).await?;
        let input = data(8 * 1024 * 1024);
        let expected = input.clone();
        let mut sender = tokio::spawn(async move {
            sending.send(&input).await?;
            sending.eof().await
        });
        assert!(timeout(Duration::from_millis(100), &mut sender)
            .await
            .is_err());
        let mut received = Vec::new();
        receiving.read_to_end(&mut received).await?;
        sender.await.expect("sender task")?;
        assert_eq!(received, expected);
        client
            .disconnect(DisconnectReason::ByApplication, "test complete")
            .await
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn channel_rejection_and_abandoned_offer() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let ((client, _client_events), (_server, mut events)) = pair(Limits::default()).await?;
        for explicit in [true, false] {
            let (result, ()) = tokio::join!(client.open_channel("test", &[]), async {
                let incoming = incoming_channel(&mut events).await;
                if explicit {
                    incoming
                        .reject(ChannelOpenFailure::ConnectFailed, "test refusal")
                        .await;
                }
            },);
            let expected = if explicit {
                ChannelOpenFailure::ConnectFailed
            } else {
                ChannelOpenFailure::AdministrativelyProhibited
            };
            assert!(
                matches!(result, Err(Error::ChannelOpenFailed { reason, .. }) if reason == expected)
            );
        }
        client
            .disconnect(DisconnectReason::ByApplication, "test complete")
            .await
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn application_disconnect_ends_peer_and_channel() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let ((client, _client_events), (server, mut events)) = pair(Limits::default()).await?;
        let (mut a, mut b) = channels(&client, &mut events).await?;
        a.send(b"authenticated prefix").await?;
        client
            .disconnect(DisconnectReason::ByApplication, "test complete")
            .await?;
        server.closed().await?;
        assert_eq!(b.recv().await?, Some(b"authenticated prefix".to_vec()));
        assert!(matches!(
            (a.recv().await, b.recv().await),
            (Err(Error::Io(a)), Err(Error::Io(b)))
                if a.kind() == std::io::ErrorKind::ConnectionAborted
                    && b.kind() == std::io::ErrorKind::ConnectionAborted
        ));
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn authenticated_channel_end_survives_session_disconnect() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        for close in [false, true] {
            let ((client, _client_events), (server, mut events)) = pair(Limits::default()).await?;
            let (mut receiving, mut sending) = channels(&client, &mut events).await?;
            sending.send(b"complete").await?;
            if close {
                sending.close().await;
            } else {
                sending.eof().await?;
            }
            server
                .disconnect(DisconnectReason::ByApplication, "test complete")
                .await?;
            let mut received = Vec::new();
            receiving.read_to_end(&mut received).await?;
            let _ = client.closed().await;
            assert_eq!(received, b"complete");
        }
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn last_session_and_events_drop_ends_driver() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let ((client, events), (server, _server_events)) = pair(Limits::default()).await?;
        drop(client);
        drop(events);
        server.closed().await
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn pending_offer_acceptance_fails_after_session_end() -> Result<()> {
    timeout(Duration::from_secs(30), async {
        let ((client, _client_events), (server, mut events)) = pair(Limits::default()).await?;
        let opening_session = client.clone();
        let opening = tokio::spawn(async move { opening_session.open_channel("test", &[]).await });
        let offer = incoming_channel(&mut events).await;
        client
            .disconnect(DisconnectReason::ByApplication, "test complete")
            .await?;
        server.closed().await?;
        let result = offer.accept().await;
        let opening = opening.await.expect("channel opening task");
        assert!(matches!(
            (result, opening),
            (Err(Error::SessionClosed), Err(Error::SessionClosed))
        ));
        Ok(())
    })
    .await
    .expect("test deadline")
}
