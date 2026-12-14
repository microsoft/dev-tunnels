// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Deterministic raw-peer connection tests, derived only from RFC 4251–4254.

use std::{future::Future, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt, DuplexStream},
    time::timeout,
};
use tunnels_ssh::{
    server::{self, ServerConfig},
    Channel, DisconnectReason, Error, Events, Incoming, Limits, Result, Session,
};

const SEEDS: [u64; 4] = [
    0x0123_4567_89ab_cdef,
    0x9e37_79b9_7f4a_7c15,
    0xd1b5_4a32_d192_ed03,
    0x94d0_49bb_1331_11eb,
];
const FUZZ_PACKETS: usize = 48;
const INPUT_LIMIT: usize = 32 * 1024;
const DEADLINE: Duration = Duration::from_secs(3);

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    fn bytes(&mut self, length: usize) -> Vec<u8> {
        let mut bytes = vec![0; length];
        for chunk in bytes.chunks_mut(8) {
            chunk.copy_from_slice(&self.next().to_le_bytes()[..chunk.len()]);
        }
        bytes
    }

    fn blob(&mut self, max: usize) -> Vec<u8> {
        let length = self.below(max + 1);
        self.bytes(length)
    }
}

async fn run_case(
    seed: u64,
    iteration: usize,
    run: impl Future<Output = Result<()>> + Send + 'static,
) {
    let mut task = tokio::spawn(run);
    match timeout(DEADLINE, &mut task).await {
        Ok(Ok(Ok(()))) => {}
        Ok(result) => panic!("seed={seed:#018x}, iteration={iteration}: {result:?}"),
        Err(_) => {
            task.abort();
            let _ = task.await;
            panic!("seed={seed:#018x}, iteration={iteration}: deadline exceeded");
        }
    }
}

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

fn addressed(number: u8, id: u32) -> Vec<u8> {
    let mut payload = vec![number];
    put_u32(&mut payload, id);
    payload
}

fn data_packet(id: u32, data: &[u8]) -> Vec<u8> {
    let mut payload = addressed(94, id);
    put_string(&mut payload, data);
    payload
}

fn open_packet(id: u32) -> Vec<u8> {
    let mut payload = vec![90];
    put_string(&mut payload, b"fuzz-channel");
    put_u32(&mut payload, id);
    put_u32(&mut payload, 4096);
    put_u32(&mut payload, 512);
    payload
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

async fn read_packet(peer: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    let length = peer.read_u32().await? as usize;
    assert!((6..=256 * 1024).contains(&length), "bounded reply packet");
    let mut body = vec![0; length];
    peer.read_exact(&mut body).await?;
    let padding = body[0] as usize;
    assert!(padding >= 4 && padding + 1 < length, "reply padding");
    Ok(body[1..length - padding].to_vec())
}

struct RawPeer {
    stream: DuplexStream,
    sequence: u32,
}

impl RawPeer {
    async fn handshake(&mut self) -> Result<()> {
        let mut init = vec![20];
        init.extend_from_slice(&[0x5a; 16]);
        for _ in 0..8 {
            put_string(&mut init, b"none");
        }
        put_string(&mut init, b"");
        put_string(&mut init, b"");
        init.push(0);
        put_u32(&mut init, 0);
        let mut bytes = b"SSH-2.0-randomized-peer\r\n".to_vec();
        bytes.extend(plain_packet(&init));
        self.stream.write_all(&bytes).await?;
        let mut version = Vec::new();
        loop {
            let byte = self.stream.read_u8().await?;
            version.push(byte);
            assert!(version.len() <= 255, "bounded version");
            if byte == b'\n' {
                break;
            }
        }
        assert!(version.starts_with(b"SSH-2.0-"));
        assert_eq!(read_packet(&mut self.stream).await?.first(), Some(&20));
        self.sequence = 1;
        Ok(())
    }

    async fn send(&mut self, payload: &[u8]) -> Result<u32> {
        self.stream.write_all(&plain_packet(payload)).await?;
        let sequence = self.sequence;
        self.sequence += 1;
        Ok(sequence)
    }

    async fn reply(&mut self, number: u8) -> Result<Vec<u8>> {
        for _ in 0..128 {
            let packet = read_packet(&mut self.stream).await?;
            if packet[0] == 93 {
                assert_eq!(packet.len(), 9, "window adjustment");
                continue;
            }
            assert_eq!(packet[0], number, "unexpected reply: {packet:?}");
            return Ok(packet);
        }
        panic!("unbounded window adjustment replies");
    }

    async fn barrier(&mut self) -> Result<()> {
        let sequence = self.send(&[254]).await?;
        assert_eq!(self.reply(3).await?, addressed(3, sequence));
        Ok(())
    }
}

async fn none_session() -> Result<(Session, Events, RawPeer)> {
    // Both transport directions, application queues, channels, and windows are
    // bounded; no unbounded collector or process-wide RSS measurement is needed.
    let (stream, peer) = tokio::io::duplex(4096);
    let mut peer = RawPeer {
        stream: peer,
        sequence: 0,
    };
    let mut config = ServerConfig::insecure_none();
    config.limits = Limits {
        window_size: 4096,
        max_packet_size: 512,
        max_channels: 4,
        incoming_queue: 4,
        ..Limits::default()
    };
    let ((session, events), ()) =
        tokio::try_join!(server::accept(stream, config), peer.handshake())?;
    Ok((session, events, peer))
}

struct PeerChannel {
    channel: Channel,
    remote: u32,
    window: usize,
    packet: usize,
    eof: bool,
}

async fn offer(peer: &mut RawPeer, events: &mut Events, remote: u32) -> Result<PeerChannel> {
    peer.send(&open_packet(remote)).await?;
    let channel = match events.recv().await.expect("channel offer") {
        Incoming::ChannelOpen(offer) => offer.accept().await?,
        _ => panic!("expected channel offer"),
    };
    let confirmation = peer.reply(91).await?;
    assert_eq!(
        (
            confirmation.len(),
            u32_at(&confirmation, 1),
            u32_at(&confirmation, 5),
        ),
        (17, remote, channel.id()),
    );
    let window = u32_at(&confirmation, 9) as usize;
    let packet = u32_at(&confirmation, 13) as usize;
    assert!(window > 0 && window <= 4096 && packet > 0 && packet <= 512);
    Ok(PeerChannel {
        channel,
        remote,
        window,
        packet,
        eof: false,
    })
}

async fn finish(session: &Session) -> Result<()> {
    session
        .disconnect(DisconnectReason::ByApplication, "randomized test complete")
        .await?;
    session.closed().await
}

fn random_payload(rng: &mut Rng, local: u32) -> Vec<u8> {
    let number = if rng.below(4) != 0 {
        80 + rng.below(21) as u8
    } else {
        1 + rng.below(255) as u8
    };
    let id = if rng.below(4) != 0 {
        local
    } else {
        rng.next() as u32
    };
    let mut payload = if rng.below(2) == 0 {
        let mut payload = vec![number];
        payload.extend(rng.blob(255));
        payload
    } else {
        match number {
            80 => {
                let mut payload = vec![80];
                put_string(&mut payload, b"fuzz-request");
                payload.push(rng.below(2) as u8);
                payload.extend(rng.blob(64));
                payload
            }
            90 => open_packet(rng.next() as u32),
            91 => {
                let mut payload = addressed(number, id);
                for _ in 0..3 {
                    put_u32(&mut payload, rng.next() as u32);
                }
                payload
            }
            92 => {
                let mut payload = addressed(number, id);
                put_u32(&mut payload, rng.next() as u32);
                put_string(&mut payload, &rng.blob(32));
                put_string(&mut payload, b"");
                payload
            }
            93 => {
                let mut payload = addressed(number, id);
                put_u32(&mut payload, rng.next() as u32);
                payload
            }
            94 => data_packet(id, &rng.blob(255)),
            95 => {
                let mut payload = addressed(number, id);
                put_u32(&mut payload, rng.next() as u32);
                put_string(&mut payload, &rng.blob(255));
                payload
            }
            96 | 97 | 99 | 100 => addressed(number, id),
            98 => {
                let mut payload = addressed(number, id);
                put_string(&mut payload, b"fuzz-request");
                payload.push(rng.below(2) as u8);
                payload.extend(rng.blob(64));
                payload
            }
            _ => vec![number],
        }
    };
    if payload.len() > 1 {
        if rng.below(3) == 0 {
            payload.truncate(1 + rng.below(payload.len() - 1));
        } else if rng.below(4) == 0 {
            let index = 1 + rng.below(payload.len() - 1);
            payload[index] ^= 1 << rng.below(8);
        }
    }
    payload
}

#[tokio::test]
async fn randomized_connection_messages_are_bounded_and_do_not_panic() {
    for seed in SEEDS {
        for iteration in 0..8 {
            run_case(seed, iteration, async move {
                let mut rng = Rng(seed.wrapping_add(iteration as u64));
                let (session, mut events, mut peer) = none_session().await?;
                let channel = offer(&mut peer, &mut events, 17).await?;
                let mut input = Vec::new();
                for _ in 0..FUZZ_PACKETS {
                    let payload = random_payload(&mut rng, channel.channel.id());
                    input.extend(plain_packet(&payload));
                }
                let marker_sequence = peer.sequence + FUZZ_PACKETS as u32;
                let marker = addressed(3, marker_sequence);
                input.extend(plain_packet(&[254]));
                assert!(input.len() <= INPUT_LIMIT, "bounded peer input");
                let (mut read, mut write) = tokio::io::split(peer.stream);
                let send = async {
                    let mut offset = 0;
                    while offset < input.len() {
                        let end = (offset + 1 + rng.below(513)).min(input.len());
                        write.write_all(&input[offset..end]).await?;
                        offset = end;
                    }
                    std::io::Result::Ok(())
                };
                let observe = async {
                    for _ in 0..FUZZ_PACKETS * 2 + 8 {
                        match read_packet(&mut read).await {
                            Ok(packet) if packet == marker => return Ok(true),
                            Ok(packet) if packet[0] == 1 => return Ok(false),
                            Ok(_) => {}
                            Err(Error::Io(_)) => return Ok(false),
                            Err(error) => return Err(error),
                        }
                    }
                    Err(Error::Protocol("unbounded replies to bounded input"))
                };
                let (sent, alive) = tokio::join!(send, observe);
                if alive? {
                    sent?;
                    assert!(
                        !session.is_closed(),
                        "session died after processing barrier"
                    );
                    finish(&session).await?;
                } else {
                    let ended = session.closed().await;
                    // A detached driver panic must not masquerade as an ordinary
                    // protocol rejection through the handle's fallback error.
                    assert!(
                        ended.is_err() && !matches!(ended, Err(Error::SessionClosed)),
                        "missing driver error: {ended:?}",
                    );
                }
                Ok(())
            })
            .await;
        }
    }
}

async fn close_channel(peer: &mut RawPeer, mut channel: PeerChannel) -> Result<()> {
    peer.send(&addressed(97, channel.channel.id())).await?;
    assert_eq!(peer.reply(97).await?, addressed(97, channel.remote));
    assert_eq!(channel.channel.read(&mut [0; 1]).await?, 0, "CLOSE is EOF");
    Ok(())
}

#[tokio::test]
async fn randomized_valid_channel_lifecycles_preserve_the_session() {
    for seed in SEEDS {
        for iteration in 0..2 {
            run_case(seed, iteration, async move {
                let mut rng = Rng(seed.wrapping_add(iteration as u64));
                let (session, mut events, mut peer) = none_session().await?;
                let mut channels: Vec<PeerChannel> = Vec::new();
                let mut remote = rng.next() as u32;
                let mut total_data = 0;
                for _ in 0..64 {
                    if channels.is_empty() || (channels.len() < 4 && rng.below(4) == 0) {
                        channels.push(offer(&mut peer, &mut events, remote).await?);
                        remote = remote.wrapping_add(1);
                    } else {
                        let index = rng.below(channels.len());
                        let channel = &mut channels[index];
                        if !channel.eof && channel.window > 0 && rng.below(4) != 0 {
                            // Never spend replenished credit: total bytes per channel
                            // stay within its original advertised receive window.
                            let length = 1 + rng.below(channel.window.min(channel.packet));
                            let data = rng.bytes(length);
                            peer.send(&data_packet(channel.channel.id(), &data)).await?;
                            channel.window -= length;
                            total_data += length;
                            let mut received = vec![0; length];
                            channel.channel.read_exact(&mut received).await?;
                            assert_eq!(received, data);
                        } else if !channel.eof && rng.below(2) == 0 {
                            peer.send(&addressed(96, channel.channel.id())).await?;
                            assert_eq!(channel.channel.read(&mut [0; 1]).await?, 0, "EOF");
                            channel.eof = true;
                        } else {
                            let channel = channels.swap_remove(index);
                            close_channel(&mut peer, channel).await?;
                        }
                    }
                    assert!(!session.is_closed(), "valid channel action ended session");
                }
                for channel in channels {
                    close_channel(&mut peer, channel).await?;
                }
                assert!(total_data <= 64 * 512, "bounded application data");
                peer.barrier().await?;
                assert!(!session.is_closed(), "valid channel sequence ended session");
                finish(&session).await
            })
            .await;
        }
    }
}
