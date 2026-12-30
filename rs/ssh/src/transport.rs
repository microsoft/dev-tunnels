// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Identification, key exchange, and packet protection.

use crate::crypto::{
    cipher::DirectionKeys,
    hostkey::{HostKeyAlg, HostKeyPair, PublicKey},
    kdf::derive_key,
    kex::{exchange_hash, ExchangeHashInput, KexEphemeral},
};
use crate::error::{DisconnectReason, Error, Result};
use crate::kexinit::{self, KexInit, Negotiated, NegotiatedKex, Security};
use crate::packet::{PacketDecoder, PacketEncoder, MAX_FRAMING_OVERHEAD};
use crate::wire::{msg, Reader, Writer};
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::Instant;

pub(crate) type Verifier = Arc<dyn Fn(&PublicKey) -> bool + Send + Sync>;
pub(crate) const HIGH_WATER: usize = 1024 * 1024;

pub(crate) struct OutputPacket {
    pub bytes: Vec<u8>,
    pub ticket: Option<u64>,
}

struct DeferredPacket {
    bytes: Vec<u8>,
    ticket: u64,
}

pub(crate) struct Transport {
    pub encoder: PacketEncoder,
    pub decoder: PacketDecoder,
    pub output: VecDeque<OutputPacket>,
    pub output_offset: usize,
    pub output_bytes: usize,
    pub enqueued_ticket: u64,
    pub written_ticket: u64,
    pub flushed_ticket: u64,
    deferred: VecDeque<DeferredPacket>,
    deferred_bytes: usize,
    pub session_id: Option<Vec<u8>>,
    pub security: Security,
    pub is_server: bool,
    host_keys: Vec<HostKeyPair>,
    verifier: Option<Verifier>,
    pinned_key: Option<Vec<u8>>,
    local_version: Vec<u8>,
    remote_version: Vec<u8>,
    strict: bool,
    state: Option<Exchange>,
    pub last_rekey: Instant,
}

struct Exchange {
    started: Instant,
    local: KexInit,
    local_raw: Vec<u8>,
    remote_raw: Option<Vec<u8>>,
    negotiated: Option<Negotiated>,
    ephemeral: Option<KexEphemeral>,
    incoming_keys: Option<DirectionKeys>,
    skip: bool,
    sent_newkeys: bool,
    initial: bool,
}

impl Transport {
    pub fn new(
        security: Security,
        is_server: bool,
        host_keys: Vec<HostKeyPair>,
        verifier: Option<Verifier>,
    ) -> Self {
        Self {
            encoder: PacketEncoder::new(),
            decoder: PacketDecoder::new(),
            output: VecDeque::new(),
            output_offset: 0,
            output_bytes: 0,
            enqueued_ticket: 0,
            written_ticket: 0,
            flushed_ticket: 0,
            deferred: VecDeque::new(),
            deferred_bytes: 0,
            session_id: None,
            security,
            is_server,
            host_keys,
            verifier,
            pinned_key: None,
            local_version: format!("SSH-2.0-tunnels_ssh_{}", env!("CARGO_PKG_VERSION"))
                .into_bytes(),
            remote_version: Vec::new(),
            strict: false,
            state: None,
            last_rekey: Instant::now(),
        }
    }

    pub async fn identify<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        stream: &mut S,
    ) -> Result<()> {
        self.start_kex(true)?;
        let mut bytes = self.local_version.clone();
        bytes.extend_from_slice(b"\r\n");
        while let Some(packet) = self.output.pop_front() {
            bytes.extend(packet.bytes);
        }
        self.output_bytes = 0;
        let (mut read, mut write) = tokio::io::split(stream);
        let receive = read_version(&mut read, self.is_server);
        let send = async {
            write.write_all(&bytes).await?;
            write.flush().await?;
            Result::<()>::Ok(())
        };
        let (remote, ()) = tokio::try_join!(receive, send)?;
        self.remote_version = remote;
        Ok(())
    }

    pub fn in_kex(&self) -> bool {
        self.state.is_some()
    }

    pub fn kex_started(&self) -> Option<Instant> {
        self.state.as_ref().map(|state| state.started)
    }

    pub fn queued_bytes(&self) -> usize {
        self.output_bytes + self.deferred_bytes
    }

    /// Whether we may start a key re-exchange. The C# and TypeScript Dev
    /// Tunnels SSH libraries disconnect with a protocol error when their peer
    /// initiates one (observed with 3.12.42). Peer-initiated rotation is
    /// accepted; otherwise the hard per-key lifetimes end the session.
    pub fn can_initiate_rekey(&self) -> bool {
        self.security == Security::Encrypted && !self.is_dev_tunnels_peer()
    }

    fn is_dev_tunnels_peer(&self) -> bool {
        const DEV_TUNNELS_VERSIONS: [&[u8]; 2] = [
            b"SSH-2.0-Microsoft.DevTunnels.Ssh_",
            b"SSH-2.0-dev-tunnels-ssh_",
        ];
        DEV_TUNNELS_VERSIONS
            .iter()
            .any(|prefix| self.remote_version.starts_with(prefix))
    }

    pub fn rekey_due(&self, bytes: u64, packets: u64, time: Option<Duration>) -> bool {
        self.can_initiate_rekey()
            && self.state.is_none()
            && (self.encoder.bytes_since_rekey() >= bytes
                || self.decoder.bytes_since_rekey() >= bytes
                || self.encoder.packets_since_rekey() >= packets
                || self.decoder.packets_since_rekey() >= packets
                || time.map_or(false, |time| self.last_rekey.elapsed() >= time))
    }

    pub fn start_kex(&mut self, initial: bool) -> Result<()> {
        if self.state.is_some() {
            return Ok(());
        }
        let local = if self.host_keys.is_empty() {
            KexInit::local(self.is_server, self.security, HostKeyAlg::ALL)?
        } else {
            // Advertise every algorithm our keys can sign, in key order.
            let mut algorithms = Vec::new();
            for &alg in self.host_keys.iter().flat_map(HostKeyPair::algorithms) {
                if !algorithms.contains(&alg) {
                    algorithms.push(alg);
                }
            }
            KexInit::local(self.is_server, self.security, &algorithms)?
        };
        let local_raw = local.encode();
        self.encode(&local_raw)?;
        self.state = Some(Exchange {
            started: Instant::now(),
            local,
            local_raw,
            remote_raw: None,
            negotiated: None,
            ephemeral: None,
            incoming_keys: None,
            skip: false,
            sent_newkeys: false,
            initial,
        });
        log::trace!("SSH key exchange started");
        Ok(())
    }

    fn encode(&mut self, payload: &[u8]) -> Result<()> {
        self.encode_packet(payload, None)
    }

    fn encode_packet(&mut self, payload: &[u8], ticket: Option<u64>) -> Result<()> {
        // A peer may request responses without ever reading them.
        if self.queued_bytes() + self.encoder.wire_len(payload.len()) > HIGH_WATER * 4 {
            return Err(Error::Protocol("excessive pending SSH output"));
        }
        let mut packet = Vec::new();
        self.encoder.encode(payload, &mut packet)?;
        self.output_bytes += packet.len();
        self.output.push_back(OutputPacket {
            bytes: packet,
            ticket,
        });
        Ok(())
    }

    pub fn send(&mut self, payload: Vec<u8>) -> Result<()> {
        // Transport controls can bypass deferred application packets during KEX.
        // They must not advance the application write watermark past those packets.
        if matches!(
            payload.first(),
            Some(&msg::DISCONNECT | &msg::IGNORE | &msg::DEBUG | &msg::UNIMPLEMENTED)
        ) {
            return self.encode(&payload);
        }
        let ticket = self
            .enqueued_ticket
            .checked_add(1)
            .ok_or(Error::Protocol("SSH output ticket exhausted"))?;
        if self
            .state
            .as_ref()
            .map_or(false, |state| !state.sent_newkeys)
        {
            // The new keys may use a different cipher or a longer MAC.
            let reserved = payload.len() + MAX_FRAMING_OVERHEAD;
            if self.queued_bytes() + reserved > HIGH_WATER * 4 {
                return Err(Error::Protocol("excessive deferred SSH output"));
            }
            self.deferred_bytes += reserved;
            self.deferred.push_back(DeferredPacket {
                bytes: payload,
                ticket,
            });
        } else {
            self.encode_packet(&payload, Some(ticket))?;
        }
        self.enqueued_ticket = ticket;
        Ok(())
    }

    fn flush_deferred(&mut self) -> Result<()> {
        while let Some(packet) = self.deferred.pop_front() {
            self.deferred_bytes -= packet.bytes.len() + MAX_FRAMING_OVERHEAD;
            self.encode_packet(&packet.bytes, Some(packet.ticket))?;
        }
        Ok(())
    }

    /// Returns true if this packet belongs to the transport.
    pub fn handle(&mut self, sequence: u32, payload: &[u8]) -> Result<bool> {
        let number = *payload.first().ok_or(Error::Protocol("empty message"))?;
        if number == msg::DISCONNECT {
            let mut reader = Reader::new(&payload[1..]);
            let reason = DisconnectReason::from_code(reader.u32()?);
            // The language tag is omitted by some peers (e.g. Microsoft.DevTunnels.Ssh).
            reader.string()?;
            return Err(Error::Disconnected {
                reason,
                // Peer-controlled descriptions may contain application data.
                description: "peer disconnected".into(),
            });
        }
        if number == msg::KEXINIT {
            if self.state.is_none() {
                self.start_kex(false)?;
            }
            let mut state = self
                .state
                .take()
                .ok_or(Error::Protocol("missing key exchange"))?;
            if state.remote_raw.is_some() {
                return Err(Error::Protocol("duplicate KEXINIT"));
            }
            let remote = KexInit::parse(payload)?;
            let mut negotiated = kexinit::negotiate(
                self.is_server,
                self.security,
                &state.local,
                &remote,
                state.initial,
            )?;
            if self.is_server && self.is_dev_tunnels_peer() {
                negotiated.use_kex_only_guess(&remote);
            }
            if state.initial {
                self.strict = negotiated.strict_kex;
                if self.strict && sequence != 0 {
                    return Err(Error::Protocol("KEXINIT was not the first packet"));
                }
            }
            if negotiated.kex == NegotiatedKex::None {
                self.flush_deferred()?;
                self.last_rekey = Instant::now();
                return Ok(true);
            }
            let alg = match negotiated.kex {
                NegotiatedKex::Alg(alg) => alg,
                NegotiatedKex::None => return Err(Error::Protocol("invalid key exchange")),
            };
            let ephemeral = alg.start()?;
            if !self.is_server {
                let mut init = Writer::message(msg::KEX_ECDH_INIT);
                write_public(&mut init, alg.is_ecdh(), ephemeral.public_value());
                self.encode(&init.into_inner())?;
            }
            state.ephemeral = Some(ephemeral);
            state.remote_raw = Some(payload.to_vec());
            state.skip = negotiated.ignore_guessed_packet;
            state.negotiated = Some(negotiated);
            self.state = Some(state);
            return Ok(true);
        }
        let initial_strict =
            self.strict && self.state.as_ref().map_or(false, |state| state.initial);
        if matches!(number, msg::IGNORE | msg::DEBUG | msg::UNIMPLEMENTED) {
            if initial_strict {
                return Err(Error::Protocol(
                    "non-kex message during strict initial exchange",
                ));
            }
            let mut reader = Reader::new(&payload[1..]);
            match number {
                msg::IGNORE => {
                    reader.string()?;
                }
                msg::DEBUG => {
                    reader.bool()?;
                    reader.string()?;
                    reader.rest();
                }
                _ => {
                    reader.u32()?;
                    log::trace!("SSH peer reported an unimplemented message");
                }
            }
            reader.finish()?;
            return Ok(true);
        }
        if number == msg::EXT_INFO {
            if self.session_id.is_none()
                || self
                    .state
                    .as_ref()
                    .map_or(false, |state| state.initial || state.remote_raw.is_some())
            {
                return Err(Error::Protocol("EXT_INFO before NEWKEYS"));
            }
            return Ok(true);
        }
        if number == msg::NEWKEYS && self.security == Security::None {
            return Err(Error::Protocol("NEWKEYS in none session"));
        }
        if let Some(mut state) = self.state.take() {
            if state.remote_raw.is_none() {
                let initial = state.initial;
                self.state = Some(state);
                if initial {
                    return Err(Error::Protocol("expected KEXINIT"));
                }
                return Ok(false);
            }
            if state.skip && (30..=49).contains(&number) {
                state.skip = false;
                self.state = Some(state);
                return Ok(true);
            }
            if number == msg::NEWKEYS {
                if payload.len() != 1 || !state.sent_newkeys {
                    return Err(Error::Protocol("unexpected NEWKEYS"));
                }
                let keys = state
                    .incoming_keys
                    .take()
                    .ok_or(Error::Protocol("missing incoming keys"))?;
                self.decoder.set_keys(keys)?;
                if self.strict {
                    self.decoder.reset_sequence();
                }
                self.last_rekey = Instant::now();
                log::trace!("SSH key exchange completed");
                return Ok(true);
            }
            let expected = if self.is_server {
                msg::KEX_ECDH_INIT
            } else {
                msg::KEX_ECDH_REPLY
            };
            if number != expected || state.sent_newkeys {
                return Err(Error::Protocol("unexpected message during key exchange"));
            }
            self.exchange(&mut state, payload)?;
            self.state = Some(state);
            return Ok(true);
        }
        if matches!(number, msg::NEWKEYS | 30..=49) {
            return Err(Error::Protocol("unexpected key exchange message"));
        }
        Ok(false)
    }

    fn exchange(&mut self, state: &mut Exchange, payload: &[u8]) -> Result<()> {
        let negotiated = state
            .negotiated
            .ok_or(Error::Protocol("missing negotiated algorithms"))?;
        let ephemeral = state
            .ephemeral
            .take()
            .ok_or(Error::Protocol("missing ephemeral key"))?;
        let alg = ephemeral.alg();
        let signature_alg = negotiated
            .host_key
            .ok_or(Error::Protocol("missing host key algorithm"))?;
        let mut reader = Reader::new(&payload[1..]);
        let host_key = if self.is_server {
            Some(
                self.host_keys
                    .iter()
                    .find(|key| key.algorithms().contains(&signature_alg))
                    .ok_or(Error::Protocol("missing server host key"))?,
            )
        } else {
            None
        };
        let host_blob = if let Some(host_key) = host_key {
            host_key.public_key().blob().to_vec()
        } else {
            reader.string()?.to_vec()
        };
        let peer_public = if alg.is_ecdh() {
            reader.string()?
        } else {
            reader.mpint_positive()?
        };
        let secret = ephemeral.compute_shared_secret(peer_public)?;
        let remote_raw = state
            .remote_raw
            .as_deref()
            .ok_or(Error::Protocol("missing peer KEXINIT"))?;
        let (
            client_version,
            server_version,
            client_kexinit,
            server_kexinit,
            client_public,
            server_public,
        ) = if self.is_server {
            (
                &self.remote_version,
                &self.local_version,
                remote_raw,
                state.local_raw.as_slice(),
                peer_public,
                ephemeral.public_value(),
            )
        } else {
            (
                &self.local_version,
                &self.remote_version,
                state.local_raw.as_slice(),
                remote_raw,
                ephemeral.public_value(),
                peer_public,
            )
        };
        let hash = exchange_hash(
            alg,
            &ExchangeHashInput {
                client_version,
                server_version,
                client_kexinit,
                server_kexinit,
                host_key_blob: &host_blob,
                client_public,
                server_public,
                shared_secret: &secret,
            },
        )?;
        if self.is_server {
            reader.finish()?;
            let signature = host_key
                .ok_or(Error::Protocol("missing host key"))?
                .sign(signature_alg, &hash)?;
            let mut reply = Writer::message(msg::KEX_ECDH_REPLY);
            reply.string(&host_blob);
            write_public(&mut reply, alg.is_ecdh(), ephemeral.public_value());
            reply.string(&signature);
            self.encode(&reply.into_inner())?;
        } else {
            let signature = reader.string()?;
            reader.finish()?;
            let public = PublicKey::from_blob(&host_blob)?;
            public.verify(signature_alg, &hash, signature)?;
            if self
                .pinned_key
                .as_ref()
                .map_or(false, |pinned| pinned != &host_blob)
                || !self
                    .verifier
                    .as_ref()
                    .ok_or(Error::Protocol("missing host verifier"))?(&public)
            {
                return Err(Error::HostKeyRejected);
            }
            self.pinned_key = Some(host_blob);
        }
        let session_id = self.session_id.get_or_insert_with(|| hash.clone());
        let direction = |c2s: bool| -> Result<DirectionKeys> {
            let cipher = if c2s {
                negotiated.cipher_c2s
            } else {
                negotiated.cipher_s2c
            }
            .ok_or(Error::Protocol("missing cipher"))?;
            let mac = if c2s {
                negotiated.mac_c2s
            } else {
                negotiated.mac_s2c
            };
            let derive =
                |letter, length| derive_key(alg.hash(), &secret, &hash, letter, session_id, length);
            Ok(DirectionKeys {
                cipher,
                mac,
                iv: derive(if c2s { b'A' } else { b'B' }, cipher.iv_len())?,
                key: derive(if c2s { b'C' } else { b'D' }, cipher.key_len())?,
                mac_key: mac
                    .map(|mac| derive(if c2s { b'E' } else { b'F' }, mac.key_len()))
                    .transpose()?,
            })
        };
        let c2s = direction(true)?;
        let s2c = direction(false)?;
        let (outgoing, incoming) = if self.is_server {
            (s2c, c2s)
        } else {
            (c2s, s2c)
        };
        self.encode(&[msg::NEWKEYS])?;
        self.encoder.set_keys(outgoing)?;
        if self.strict {
            self.encoder.reset_sequence();
        }
        state.incoming_keys = Some(incoming);
        state.sent_newkeys = true;
        self.flush_deferred()?;
        Ok(())
    }

    pub fn disconnect(&mut self, reason: DisconnectReason, description: &str) -> Result<()> {
        if self.encoder.key_exhausted() {
            return Err(Error::Crypto("key lifetime exhausted"));
        }
        let mut writer = Writer::message(msg::DISCONNECT);
        writer
            .u32(reason.code())
            .string(description.as_bytes())
            .string(b"");
        self.encode(&writer.into_inner())
    }
}

fn write_public(writer: &mut Writer, ecdh: bool, value: &[u8]) {
    if ecdh {
        writer.string(value);
    } else {
        writer.mpint_unsigned(value);
    }
}

async fn read_version<R: AsyncRead + Unpin>(read: &mut R, server: bool) -> Result<Vec<u8>> {
    let mut skipped_lines = 0;
    let mut skipped_bytes = 0;
    loop {
        let mut line = Vec::new();
        loop {
            let byte = read.read_u8().await?;
            line.push(byte);
            if line.len() > 255 {
                return Err(Error::Protocol("SSH identification too long"));
            }
            if byte == b'\n' {
                break;
            }
        }
        let line_length = line.len();
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if !line.iter().all(|byte| (0x20..=0x7e).contains(byte)) {
            return Err(Error::Protocol("invalid SSH identification"));
        }
        if line.starts_with(b"SSH-") {
            if !line.starts_with(b"SSH-2.0-") || line.len() <= 8 || line[8] == b' ' {
                return Err(Error::Protocol("unsupported SSH identification"));
            }
            return Ok(line);
        }
        skipped_lines += 1;
        skipped_bytes += line_length;
        if server || skipped_lines > 32 || skipped_bytes > 8192 {
            return Err(Error::Protocol("expected SSH identification"));
        }
    }
}

pub(crate) fn io_error(error: Error) -> std::io::Error {
    let kind = match error {
        Error::ChannelClosed | Error::SessionClosed => std::io::ErrorKind::BrokenPipe,
        Error::Io(ref error) => error.kind(),
        _ => std::io::ErrorKind::Other,
    };
    std::io::Error::new(kind, error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{
        cipher::{CipherAlg, MacAlg},
        secret::Secret,
    };

    #[test]
    fn pending_rekey_reserves_framing_for_short_writes() -> Result<()> {
        for (cipher, mac) in [
            (CipherAlg::Aes256Gcm, None),
            (CipherAlg::Aes256Ctr, Some(MacAlg::HmacSha512)),
        ] {
            let mut transport = Transport::new(Security::Encrypted, false, Vec::new(), None);
            transport.start_kex(false)?;
            let already_encoded = transport.output_bytes;
            let mut data = Writer::message(msg::CHANNEL_DATA);
            data.u32(0).string(b"x");
            let data = data.into_inner();
            for _ in 0..128 {
                transport.send(data.clone())?;
            }
            let reserved = transport.queued_bytes();
            transport.encoder.set_keys(DirectionKeys {
                cipher,
                mac,
                iv: Secret::new(vec![1; cipher.iv_len()]),
                key: Secret::new(vec![2; cipher.key_len()]),
                mac_key: mac.map(|alg| Secret::new(vec![3; alg.key_len()])),
            })?;
            transport.flush_deferred()?;
            assert!(transport.queued_bytes() <= reserved);
            assert_eq!(transport.deferred_bytes, 0);
            assert_eq!(
                transport.queued_bytes(),
                already_encoded + 128 * transport.encoder.wire_len(data.len())
            );
        }
        Ok(())
    }
}
