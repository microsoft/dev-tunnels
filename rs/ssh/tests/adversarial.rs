// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Original wire-level cases based on RFC 4251–4254 and the strict-kex
//! sequence-number rule in the OpenSSH PROTOCOL specification.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    time::timeout,
};
use tunnels_ssh::{
    client::{self, ClientConfig},
    server::{self, ServerConfig},
    Channel, DisconnectReason, Error, Events, HostKeyPair, Incoming, Limits, Result, Security,
    Session,
};

const VERSION: &[u8] = b"SSH-2.0-adversarial\r\n";

fn put_u32(bytes: &mut Vec<u8>, value: u32) {
    bytes.extend_from_slice(&value.to_be_bytes());
}

fn put_string(bytes: &mut Vec<u8>, value: &[u8]) {
    put_u32(bytes, value.len() as u32);
    bytes.extend_from_slice(value);
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().expect("u32 field"))
}

fn plain_packet(payload: &[u8]) -> Vec<u8> {
    let mut padding = 8 - (5 + payload.len()) % 8;
    if padding < 4 {
        padding += 8;
    }
    let mut bytes = Vec::new();
    put_u32(&mut bytes, (1 + payload.len() + padding) as u32);
    bytes.push(padding as u8);
    bytes.extend_from_slice(payload);
    bytes.resize(bytes.len() + padding, 0);
    bytes
}

fn kexinit(lists: [&[u8]; 8]) -> Vec<u8> {
    let mut payload = vec![20];
    payload.extend_from_slice(&[0x5a; 16]);
    for list in lists {
        put_string(&mut payload, list);
    }
    put_string(&mut payload, b"");
    put_string(&mut payload, b"");
    payload.push(0);
    put_u32(&mut payload, 0);
    payload
}

fn kexinit_none() -> Vec<u8> {
    kexinit([b"none"; 8])
}

fn kexinit_encrypted(strict: bool, compression: &[u8]) -> Vec<u8> {
    kexinit([
        if strict {
            b"ecdh-sha2-nistp256,kex-strict-c-v00@openssh.com"
        } else {
            b"ecdh-sha2-nistp256"
        },
        b"rsa-sha2-256",
        b"aes256-gcm@openssh.com",
        b"aes256-gcm@openssh.com",
        b"hmac-sha2-256",
        b"hmac-sha2-256",
        compression,
        compression,
    ])
}

fn addressed(number: u8, id: u32) -> Vec<u8> {
    let mut payload = vec![number];
    put_u32(&mut payload, id);
    payload
}

fn channel_data(id: u32, data: &[u8]) -> Vec<u8> {
    let mut payload = addressed(94, id);
    put_string(&mut payload, data);
    payload
}

fn channel_open(id: u32, window: u32) -> Vec<u8> {
    let mut payload = vec![90];
    put_string(&mut payload, b"test");
    put_u32(&mut payload, id);
    put_u32(&mut payload, window);
    put_u32(&mut payload, 32 * 1024);
    payload
}

async fn read_version(peer: &mut DuplexStream) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    loop {
        let byte = peer.read_u8().await?;
        bytes.push(byte);
        assert!(bytes.len() <= 255, "bounded identification");
        if byte == b'\n' {
            return Ok(bytes);
        }
    }
}

async fn read_packet(peer: &mut DuplexStream) -> Result<Vec<u8>> {
    let length = peer.read_u32().await? as usize;
    assert!((6..=256 * 1024).contains(&length), "bounded reply packet");
    let mut body = vec![0; length];
    peer.read_exact(&mut body).await?;
    let padding = body[0] as usize;
    assert!(padding >= 4 && padding + 1 < length, "reply padding");
    Ok(body[1..length - padding].to_vec())
}

async fn raw_handshake(peer: &mut DuplexStream) -> Result<()> {
    let mut bytes = VERSION.to_vec();
    bytes.extend(plain_packet(&kexinit_none()));
    peer.write_all(&bytes).await?;
    assert!(read_version(peer).await?.starts_with(b"SSH-2.0-"));
    assert_eq!(read_packet(peer).await?.first(), Some(&20));
    Ok(())
}

async fn none_session(limits: Limits) -> Result<(Session, Events, DuplexStream)> {
    let (stream, mut peer) = tokio::io::duplex(64 * 1024);
    let mut config = ServerConfig::insecure_none();
    config.limits = limits;
    let ((session, events), ()) =
        tokio::try_join!(server::accept(stream, config), raw_handshake(&mut peer))?;
    Ok((session, events, peer))
}

async fn handshake_error(config: ServerConfig, bytes: &[u8], eof: bool) -> Result<Error> {
    let (stream, mut peer) = tokio::io::duplex(64 * 1024);
    let (result, written) = tokio::join!(server::accept(stream, config), async {
        peer.write_all(bytes).await?;
        if eof {
            peer.shutdown().await?;
        }
        std::io::Result::Ok(())
    });
    written?;
    match result {
        Err(error) => Ok(error),
        Ok(_) => panic!("malformed handshake accepted"),
    }
}

async fn offer_channel(
    peer: &mut DuplexStream,
    events: &mut Events,
    remote: u32,
    remote_window: u32,
) -> Result<(Channel, u32, u32)> {
    peer.write_all(&plain_packet(&channel_open(remote, remote_window)))
        .await?;
    let channel = match events.recv().await.expect("channel offer") {
        Incoming::ChannelOpen(offer) => offer.accept().await?,
        _ => panic!("expected channel offer"),
    };
    let confirmation = read_packet(peer).await?;
    assert_eq!(
        (
            confirmation[0],
            u32_at(&confirmation, 1),
            u32_at(&confirmation, 5),
            confirmation.len(),
        ),
        (91, remote, channel.id(), 17)
    );
    Ok((channel, u32_at(&confirmation, 9), u32_at(&confirmation, 13)))
}

async fn finish(session: &Session) -> Result<()> {
    session
        .disconnect(DisconnectReason::ByApplication, "test complete")
        .await?;
    session.closed().await
}

#[tokio::test]
async fn server_rejects_invalid_identification() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let mut long = b"SSH-2.0-".to_vec();
        long.resize(256, b'x');
        long.extend_from_slice(b"\r\n");
        for bytes in [
            b"not an SSH peer\r\n".to_vec(),
            b"SSH-1.99-legacy\r\n".to_vec(),
            long,
        ] {
            assert!(matches!(
                handshake_error(ServerConfig::insecure_none(), &bytes, false).await?,
                Error::Protocol(_)
            ));
        }
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn client_accepts_banners_but_bounds_identification_input() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        for banner in [
            b"welcome\r\nmaintenance notice\r\n".to_vec(),
            b"banner\r\n".repeat(33),
            // With the per-line limit, exceeding 8 KiB also exceeds 32 lines.
            [vec![b'x'; 253], b"\r\n".to_vec()].concat().repeat(33),
        ] {
            let should_succeed = banner.len() < 100;
            let mut input = banner;
            input.extend_from_slice(VERSION);
            input.extend(plain_packet(&kexinit_none()));
            let (stream, mut peer) = tokio::io::duplex(64 * 1024);
            let mut config = ClientConfig::new(|_| panic!("no host key in none mode"));
            config.security = Security::None;
            let (result, written) =
                tokio::join!(client::connect(stream, config), peer.write_all(&input));
            written?;
            if should_succeed {
                let (session, _events) = result?;
                assert_eq!(session.session_id(), None);
                finish(&session).await?;
            } else {
                assert!(matches!(result, Err(Error::Protocol(_))));
            }
        }
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn silent_peers_hit_handshake_deadlines() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let limits = Limits {
            handshake_timeout: Some(Duration::from_millis(300)),
            ..Limits::default()
        };
        let (client_stream, _silent_server) = tokio::io::duplex(64 * 1024);
        let (server_stream, _silent_client) = tokio::io::duplex(64 * 1024);
        let mut client = ClientConfig::new(|_| false);
        client.limits = limits.clone();
        let mut server = ServerConfig::insecure_none();
        server.limits = limits;
        let results = tokio::join!(
            client::connect(client_stream, client),
            server::accept(server_stream, server)
        );
        assert!(matches!(
            results,
            (Err(Error::Timeout), Err(Error::Timeout))
        ));
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn eof_mid_identification_fails_both_roles() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let error =
            handshake_error(ServerConfig::insecure_none(), b"SSH-2.0-unfinished", true).await?;
        let (stream, mut peer) = tokio::io::duplex(64 * 1024);
        let (client, written) = tokio::join!(
            client::connect(stream, ClientConfig::new(|_| false)),
            async {
                peer.write_all(b"SSH-2.0-unfinished").await?;
                peer.shutdown().await
            }
        );
        written?;
        assert!(matches!((error, client), (Error::Io(_), Err(Error::Io(_)))));
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn invalid_binary_frames_fail_without_waiting_for_more_bytes() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let mut frames = vec![0x7fff_ffff_u32.to_be_bytes().to_vec()];
        for padding in [0, 3, 11, 12, 255] {
            let mut packet = vec![0; 16];
            packet[..4].copy_from_slice(&12_u32.to_be_bytes());
            packet[4] = padding;
            frames.push(packet);
        }
        frames.push(13_u32.to_be_bytes().to_vec());
        for frame in frames {
            let mut input = VERSION.to_vec();
            input.extend(frame);
            let error = timeout(
                Duration::from_secs(1),
                handshake_error(ServerConfig::insecure_none(), &input, false),
            )
            .await
            .expect("reject invalid framing from its header/body, without peer EOF")?;
            assert!(matches!(error, Error::Protocol(_)));
        }
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn empty_or_disjoint_kex_lists_fail_negotiation() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let mut disjoint: [&[u8]; 8] = [b"none"; 8];
        disjoint[0] = b"unsupported-kex";
        for payload in [kexinit([b""; 8]), kexinit(disjoint)] {
            let mut input = VERSION.to_vec();
            input.extend(plain_packet(&payload));
            assert!(matches!(
                handshake_error(ServerConfig::insecure_none(), &input, false).await?,
                Error::NoCommonAlgorithm(_)
            ));
        }
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn encrypted_server_never_downgrades_or_enables_compression() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let key = HostKeyPair::generate_rsa(2048)?;
        for payload in [kexinit_none(), kexinit_encrypted(false, b"zlib")] {
            let mut input = VERSION.to_vec();
            input.extend(plain_packet(&payload));
            assert!(matches!(
                handshake_error(ServerConfig::new(key.clone()), &input, false).await?,
                Error::NoCommonAlgorithm(_)
            ));
        }
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn truncated_kexinit_is_a_protocol_error() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let payload = kexinit_none();
        for length in [1, 16, 18, 24, payload.len() - 1] {
            let mut input = VERSION.to_vec();
            input.extend(plain_packet(&payload[..length]));
            assert!(matches!(
                handshake_error(ServerConfig::insecure_none(), &input, false).await?,
                Error::Protocol(_)
            ));
        }
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn duplicate_kexinit_before_exchange_completion_is_rejected() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let key = HostKeyPair::generate_rsa(2048)?;
        let packet = plain_packet(&kexinit_encrypted(false, b"none"));
        let mut input = VERSION.to_vec();
        input.extend_from_slice(&packet);
        input.extend_from_slice(&packet);
        assert!(matches!(
            handshake_error(ServerConfig::new(key), &input, false).await?,
            Error::Protocol(_)
        ));
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn strict_kex_rejects_ignore_before_first_kexinit() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let key = HostKeyPair::generate_rsa(2048)?;
        let mut ignore = vec![2];
        put_string(&mut ignore, b"");
        let mut input = VERSION.to_vec();
        input.extend(plain_packet(&ignore));
        input.extend(plain_packet(&kexinit_encrypted(true, b"none")));
        assert!(matches!(
            handshake_error(ServerConfig::new(key), &input, false).await?,
            Error::Protocol(_)
        ));
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn none_session_rejects_newkeys_and_unsolicited_responses() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        for payload in [vec![21], vec![81], channel_data(123, b"unknown channel")] {
            let (session, _events, mut peer) = none_session(Limits::default()).await?;
            peer.write_all(&plain_packet(&payload)).await?;
            assert!(matches!(session.closed().await, Err(Error::Protocol(_))));
        }
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn truncated_channel_open_ends_the_session() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let payload = channel_open(17, 1024 * 1024);
        for length in [1, 3, 7, 10, 14, payload.len() - 1] {
            let (session, _events, mut peer) = none_session(Limits::default()).await?;
            peer.write_all(&plain_packet(&payload[..length])).await?;
            assert!(matches!(session.closed().await, Err(Error::Protocol(_))));
        }
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn channel_data_cannot_exceed_advertised_packet_size() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let (session, mut events, mut peer) = none_session(Limits::default()).await?;
        let (channel, _, packet) = offer_channel(&mut peer, &mut events, 17, 1024).await?;
        assert_eq!(packet, 32 * 1024);
        peer.write_all(&plain_packet(&channel_data(
            channel.id(),
            &vec![0; packet as usize + 1],
        )))
        .await?;
        assert!(matches!(session.closed().await, Err(Error::Protocol(_))));
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn unread_channel_cannot_exceed_advertised_window() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let (session, mut events, mut peer) = none_session(Limits::default()).await?;
        let (channel, window, packet) = offer_channel(&mut peer, &mut events, 17, 1024).await?;
        let mut remaining = window as usize + 1;
        while remaining != 0 {
            let count = remaining.min(packet as usize);
            peer.write_all(&plain_packet(&channel_data(channel.id(), &vec![0; count])))
                .await?;
            remaining -= count;
        }
        assert!(matches!(session.closed().await, Err(Error::Protocol(_))));
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn overflowing_window_adjust_and_data_after_eof_are_rejected() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        for after_eof in [false, true] {
            let (session, mut events, mut peer) = none_session(Limits::default()).await?;
            let (channel, _, _) = offer_channel(&mut peer, &mut events, 17, u32::MAX).await?;
            let mut input = if after_eof {
                plain_packet(&addressed(96, channel.id()))
            } else {
                let mut adjust = addressed(93, channel.id());
                put_u32(&mut adjust, 1);
                plain_packet(&adjust)
            };
            if after_eof {
                input.extend(plain_packet(&channel_data(channel.id(), b"late data")));
            }
            peer.write_all(&input).await?;
            assert!(matches!(session.closed().await, Err(Error::Protocol(_))));
        }
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn fifth_channel_is_refused_without_ending_the_session() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let limits = Limits {
            max_channels: 4,
            ..Limits::default()
        };
        let (session, mut events, mut peer) = none_session(limits).await?;
        let mut channels = Vec::new();
        for id in 0..4 {
            channels.push(offer_channel(&mut peer, &mut events, id, 1024).await?.0);
        }
        peer.write_all(&plain_packet(&channel_open(4, 1024)))
            .await?;
        let failure = read_packet(&mut peer).await?;
        assert_eq!(
            (failure[0], u32_at(&failure, 1), u32_at(&failure, 5)),
            (92, 4, 4)
        );
        peer.write_all(&plain_packet(&channel_data(
            channels[0].id(),
            b"still alive",
        )))
        .await?;
        assert_eq!(channels[0].recv().await?, Some(b"still alive".to_vec()));
        finish(&session).await
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn unknown_messages_report_their_sequence_and_session_survives() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let (session, _events, mut peer) = none_session(Limits::default()).await?;
        let mut ignore = vec![2];
        put_string(&mut ignore, b"sequence filler");
        peer.write_all(&plain_packet(&ignore)).await?;
        peer.write_all(&plain_packet(&[150])).await?;
        let first = read_packet(&mut peer).await?;
        peer.write_all(&plain_packet(&[151])).await?;
        let second = read_packet(&mut peer).await?;
        assert_eq!((first, second), (addressed(3, 2), addressed(3, 3)));
        finish(&session).await
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn channel_request_with_want_reply_receives_failure() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let (session, mut events, mut peer) = none_session(Limits::default()).await?;
        let (channel, _, _) = offer_channel(&mut peer, &mut events, 17, 1024).await?;
        let mut request = addressed(98, channel.id());
        put_string(&mut request, b"exec");
        request.push(1);
        put_string(&mut request, b"not executed");
        peer.write_all(&plain_packet(&request)).await?;
        assert_eq!(read_packet(&mut peer).await?, addressed(100, 17));
        finish(&session).await
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn global_request_flood_preserves_bounded_undrained_events_and_reply_order() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let limits = Limits {
            incoming_queue: 4,
            ..Limits::default()
        };
        let (session, events, mut peer) = none_session(limits).await?;
        let mut request = vec![80];
        put_string(&mut request, b"adversarial-request");
        request.push(1);
        for index in 0..1000 {
            let mut payload = request.clone();
            put_u32(&mut payload, index);
            peer.write_all(&plain_packet(&payload)).await?;
        }
        // A transport reply is a barrier: the flood was processed while Events
        // stayed undrained. Global failures must not overtake queued decisions.
        peer.write_all(&plain_packet(&[150])).await?;
        assert_eq!(read_packet(&mut peer).await?, addressed(3, 1001));
        // Dropping (never draining) Events declines the four pending requests,
        // allowing their replies and all compressed overflow failures to flush.
        drop(events);
        let mut replies = Vec::new();
        for _ in 0..1000 {
            replies.push(read_packet(&mut peer).await?);
        }
        peer.write_all(&plain_packet(&[151])).await?;
        assert_eq!(
            (replies, read_packet(&mut peer).await?),
            (vec![vec![82]; 1000], addressed(3, 1002))
        );
        finish(&session).await
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn packet_boundary_eof_requires_completed_channels() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        for peer_end in [None, Some(96), Some(97)] {
            let (session, mut events, mut peer) = none_session(Limits::default()).await?;
            let mut channel = if let Some(number) = peer_end {
                let (channel, _, _) = offer_channel(&mut peer, &mut events, 17, 1024).await?;
                peer.write_all(&plain_packet(&addressed(number, channel.id())))
                    .await?;
                if number == 97 {
                    assert_eq!(read_packet(&mut peer).await?, addressed(97, 17));
                }
                Some(channel)
            } else {
                None
            };
            drop(peer);
            let closed = session.closed().await;
            if peer_end == Some(96) {
                assert!(matches!(
                    closed,
                    Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof
                ));
            } else {
                closed?;
            }
            if let Some(channel) = &mut channel {
                assert_eq!(channel.recv().await?, None);
            }
        }
        let (session, mut events, mut peer) = none_session(Limits::default()).await?;
        peer.write_all(&plain_packet(&channel_open(17, 1024)))
            .await?;
        let offer = events.recv().await.expect("pending channel offer");
        drop(peer);
        assert!(matches!(
            session.closed().await,
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof
        ));
        drop(offer);
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn dropping_peer_mid_packet_ends_session_and_pending_channel_receive() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let (session, mut events, mut peer) = none_session(Limits::default()).await?;
        let (mut channel, _, _) = offer_channel(&mut peer, &mut events, 17, 1024).await?;
        let pending_receive = channel.recv();
        tokio::pin!(pending_receive);
        tokio::select! {
            biased;
            _ = &mut pending_receive => panic!("channel receive must initially wait"),
            _ = std::future::ready(()) => {}
        }
        // Partial packets and EOF at a packet boundary both fail an unfinished channel.
        peer.write_all(&[0, 0, 0]).await?;
        drop(peer);
        let (closed, received) = tokio::join!(session.closed(), pending_receive);
        assert!(matches!(
            (closed, received),
            (Err(Error::Io(error)), Err(Error::Io(channel_error)))
                if error.kind() == std::io::ErrorKind::UnexpectedEof
                    && channel_error.kind() == std::io::ErrorKind::UnexpectedEof
        ));
        Ok(())
    })
    .await
    .expect("test deadline")
}

#[derive(Clone, Copy)]
enum PrefixEnd {
    Truncate,
    BadTag,
    AuthenticatedEof,
}

async fn encrypted_prefix(end: PrefixEnd) -> Result<()> {
    let key = HostKeyPair::generate_rsa(2048)?;
    let pin = key.public_key().to_base64();
    let (client_stream, client_relay) = tokio::io::duplex(64 * 1024);
    let (server_relay, server_stream) = tokio::io::duplex(64 * 1024);
    let armed = Arc::new(AtomicBool::new(false));
    let injected = Arc::new(AtomicBool::new(false));
    let relay_armed = armed.clone();
    let relay_injected = injected.clone();
    let relay = tokio::spawn(async move {
        let (mut client_read, mut client_write) = tokio::io::split(client_relay);
        let (mut server_read, mut server_write) = tokio::io::split(server_relay);
        let upstream = async {
            let _ = tokio::io::copy(&mut client_read, &mut server_write).await;
            let _ = server_write.shutdown().await;
        };
        let downstream = async {
            loop {
                let byte = server_read.read_u8().await?;
                client_write.write_u8(byte).await?;
                if byte == b'\n' {
                    break;
                }
            }
            // The default cipher is GCM: lengths remain clear after NEWKEYS.
            let mut encrypted = false;
            let mut armed_packets = 0;
            loop {
                let length = match server_read.read_u32().await {
                    Ok(length) => length as usize,
                    Err(_) => break,
                };
                assert!((6..=256 * 1024).contains(&length), "bounded relay frame");
                let mut packet = vec![0; 4 + length + if encrypted { 16 } else { 0 }];
                packet[..4].copy_from_slice(&(length as u32).to_be_bytes());
                server_read.read_exact(&mut packet[4..]).await?;
                let newkeys = !encrypted && packet[5] == 21;
                if relay_armed.load(Ordering::SeqCst) {
                    armed_packets += 1;
                    if matches!(end, PrefixEnd::BadTag) && armed_packets == 2 {
                        let last = packet.len() - 1;
                        packet[last] ^= 1;
                        relay_injected.store(true, Ordering::SeqCst);
                    }
                }
                client_write.write_all(&packet).await?;
                encrypted |= newkeys;
                if matches!(end, PrefixEnd::Truncate) && armed_packets == 1 {
                    relay_injected.store(true, Ordering::SeqCst);
                    break;
                }
                if matches!(end, PrefixEnd::BadTag) && armed_packets == 2 {
                    break;
                }
            }
            std::io::Result::Ok(())
        };
        tokio::select! {
            _ = upstream => {},
            _ = downstream => {},
        }
    });
    let ((client, _client_events), (server, mut events)) = tokio::try_join!(
        client::connect(
            client_stream,
            ClientConfig::new(move |key| key.to_base64() == pin),
        ),
        server::accept(server_stream, ServerConfig::new(key)),
    )?;
    let (mut receiving, mut sending) = tokio::try_join!(client.open_channel("test", &[]), async {
        match events.recv().await.expect("channel offer") {
            Incoming::ChannelOpen(offer) => offer.accept().await,
            _ => panic!("expected channel offer"),
        }
    })?;
    let prefix = vec![0x39; 10 * 1024];
    armed.store(true, Ordering::SeqCst);
    sending.send(&prefix).await?;
    match end {
        PrefixEnd::Truncate => {}
        PrefixEnd::BadTag => sending.send(&[0x71; 1024]).await?,
        PrefixEnd::AuthenticatedEof => sending.eof().await?,
    }
    let mut received = Vec::new();
    let read = receiving.read_to_end(&mut received).await;
    assert_eq!(received, prefix);
    match end {
        PrefixEnd::Truncate => {
            assert!(matches!(
                (read, client.closed().await),
                (Err(channel_error), Err(Error::Io(session_error)))
                    if channel_error.kind() == std::io::ErrorKind::UnexpectedEof
                        && session_error.kind() == std::io::ErrorKind::UnexpectedEof
            ));
        }
        PrefixEnd::BadTag => {
            assert!(matches!(
                (read, client.closed().await),
                (Err(error), Err(Error::Crypto(_)))
                    if error.kind() == std::io::ErrorKind::ConnectionAborted
            ));
        }
        PrefixEnd::AuthenticatedEof => {
            assert_eq!(read?, prefix.len());
            assert!(!client.is_closed());
            finish(&client).await?;
        }
    }
    let _ = server.closed().await;
    relay.await.expect("relay task must not panic");
    assert_eq!(
        injected.load(Ordering::SeqCst),
        !matches!(end, PrefixEnd::AuthenticatedEof)
    );
    Ok(())
}

#[tokio::test]
async fn encrypted_relay_prefix_truncation_fails_channel_read_to_end() -> Result<()> {
    timeout(
        Duration::from_secs(20),
        encrypted_prefix(PrefixEnd::Truncate),
    )
    .await
    .expect("test deadline")
}

#[tokio::test]
async fn encrypted_bad_tag_after_prefix_fails_channel_read_to_end() -> Result<()> {
    timeout(Duration::from_secs(20), encrypted_prefix(PrefixEnd::BadTag))
        .await
        .expect("test deadline")
}

#[tokio::test]
async fn authenticated_channel_eof_preserves_complete_prefix() -> Result<()> {
    timeout(
        Duration::from_secs(20),
        encrypted_prefix(PrefixEnd::AuthenticatedEof),
    )
    .await
    .expect("test deadline")
}
