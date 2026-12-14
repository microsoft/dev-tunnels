// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Binary packet protocol (RFC 4253 section 6): framing, padding, sequence
//! numbers, encryption and integrity protection.

use crate::crypto::{
    cipher::{CipherAlg, DirectionKeys, MacAlg},
    constant_time_eq, random_bytes,
    secret::Secret,
};
use crate::error::{Error, Result};
use crate::wire::Reader;
use openssl::{
    hash::MessageDigest,
    pkey::{PKey, Private},
    sign::Signer,
    symm::{decrypt_aead, encrypt_aead, Cipher, Crypter, Mode},
};

/// Largest accepted value of the `packet_length` field of a received
/// packet. RFC 4253 requires at least 35000; channel data is limited further
/// by the advertised channel maximum packet size.
pub const MAX_PACKET_LEN: usize = 256 * 1024;

/// Largest payload `PacketEncoder::encode` accepts.
pub const MAX_PAYLOAD_LEN: usize = MAX_PACKET_LEN - 64;

// Four length bytes, one padding-length byte, up to 19 bytes of AES
// alignment padding, and up to a 64-byte SHA-512 MAC.
pub(crate) const MAX_FRAMING_OVERHEAD: usize = 4 + 1 + 19 + 64;

/// Hard per-direction, per-key packet cap, below sequence-number wrap
/// (RFC 4344 section 3.1). Cleartext epochs are exempt.
pub const MAX_PACKETS_PER_KEY: u64 = 1 << 31;

/// Hard per-direction, per-key wire-byte cap: 2^32 AES blocks
/// (RFC 4344 section 3.2). Cleartext epochs are exempt.
pub const MAX_BYTES_PER_KEY: u64 = 1 << 36;

/// Frames and protects outgoing packets.
pub struct PacketEncoder {
    protection: Protection,
    counters: Counters,
    exhausted: bool,
}

impl PacketEncoder {
    /// Creates an encoder with no encryption or MAC (before the first
    /// NEWKEYS, or for sessions that negotiated "none").
    pub fn new() -> Self {
        Self {
            protection: Protection::Clear,
            counters: Counters::default(),
            exhausted: false,
        }
    }

    /// Frames `payload` with random padding (at least 4 bytes, total length
    /// a multiple of the cipher block size or 8), encrypts and MACs it, and
    /// appends the wire bytes to `out`. Increments the sequence number
    /// (wrapping). Fails if `payload` is empty or longer than
    /// `MAX_PAYLOAD_LEN`, or if a protected key's lifetime would be exceeded.
    pub fn encode(&mut self, payload: &[u8], out: &mut Vec<u8>) -> Result<()> {
        if self.exhausted {
            return Err(Error::Crypto("key lifetime exhausted"));
        }
        if payload.is_empty() || payload.len() > MAX_PAYLOAD_LEN {
            return Err(Error::Protocol("invalid outgoing payload length"));
        }
        let padding = self.padding_len(payload.len());
        let length = 1 + payload.len() + padding;
        if length > MAX_PACKET_LEN {
            return Err(Error::Protocol("outgoing packet too large"));
        }
        let wire_len = 4 + length + self.protection.tag_len();
        if !matches!(&self.protection, Protection::Clear) && self.counters.would_exceed(wire_len) {
            self.exhausted = true;
            return Err(Error::Crypto("key lifetime exhausted"));
        }
        let header = (length as u32).to_be_bytes();
        let mut body = Vec::with_capacity(length);
        body.push(padding as u8);
        body.extend_from_slice(payload);
        body.resize(length, 0);
        random_bytes(&mut body[1 + payload.len()..])?;
        let mut packet = Vec::new();
        match &mut self.protection {
            Protection::Clear => {
                packet.extend_from_slice(&header);
                packet.extend_from_slice(&body);
            }
            Protection::Gcm(gcm) => {
                let nonce = gcm.nonce()?;
                let mut tag = [0; 16];
                let ciphertext = encrypt_aead(
                    Cipher::aes_256_gcm(),
                    gcm.key.as_bytes(),
                    Some(&nonce),
                    &header,
                    &body,
                    &mut tag,
                )?;
                packet.extend_from_slice(&header);
                packet.extend_from_slice(&ciphertext);
                packet.extend_from_slice(&tag);
                gcm.advance();
            }
            Protection::Ctr { crypter, mac } => {
                if mac.alg.is_etm() {
                    let ciphertext = crypt(crypter, &body)?;
                    packet.extend_from_slice(&header);
                    packet.extend_from_slice(&ciphertext);
                    let tag = mac.compute(self.counters.sequence, &[&packet])?;
                    packet.extend_from_slice(&tag);
                } else {
                    let mut plaintext = Vec::with_capacity(4 + length);
                    plaintext.extend_from_slice(&header);
                    plaintext.extend_from_slice(&body);
                    let tag = mac.compute(self.counters.sequence, &[&plaintext])?;
                    packet = crypt(crypter, &plaintext)?;
                    packet.extend_from_slice(&tag);
                }
            }
        }
        self.counters.record(packet.len());
        out.extend_from_slice(&packet);
        Ok(())
    }

    pub(crate) fn wire_len(&self, payload_len: usize) -> usize {
        5 + payload_len + self.padding_len(payload_len) + self.protection.tag_len()
    }

    fn padding_len(&self, payload_len: usize) -> usize {
        let block = self.protection.block_size();
        let aligned = 1
            + payload_len
            + if self.protection.separate_length() {
                0
            } else {
                4
            };
        let padding = block - aligned % block;
        if padding < 4 {
            padding + block
        } else {
            padding
        }
    }

    /// Switches to new keys (after sending NEWKEYS) and resets the rekey
    /// counters.
    pub fn set_keys(&mut self, keys: DirectionKeys) -> Result<()> {
        self.protection = Protection::new(keys, Mode::Encrypt)?;
        self.counters.reset_rekey();
        self.exhausted = false;
        Ok(())
    }

    /// Resets the sequence number to zero ("strict kex").
    pub fn reset_sequence(&mut self) {
        self.counters.sequence = 0;
    }

    /// Sequence number of the next packet.
    #[cfg(test)]
    pub fn sequence(&self) -> u32 {
        self.counters.sequence
    }

    /// Bytes (on the wire) sent since the last `set_keys`.
    pub fn bytes_since_rekey(&self) -> u64 {
        self.counters.bytes
    }

    /// Packets sent since the last `set_keys`.
    pub fn packets_since_rekey(&self) -> u64 {
        self.counters.packets
    }

    pub(crate) fn key_exhausted(&self) -> bool {
        self.exhausted
            || (!matches!(&self.protection, Protection::Clear) && self.counters.would_exceed(1))
            || matches!(&self.protection, Protection::Gcm(gcm) if gcm.exhausted)
    }

    #[cfg(test)]
    pub(crate) fn set_key_lifetime(&mut self, packets: u64, bytes: u64) {
        self.counters.limits = Some((packets, bytes));
    }
}

/// Parses and verifies incoming packets.
pub struct PacketDecoder {
    protection: Protection,
    counters: Counters,
    buffer: Vec<u8>,
    pending: Option<Pending>,
    failed: bool,
}

impl PacketDecoder {
    /// Creates a decoder with no decryption or MAC.
    pub fn new() -> Self {
        Self {
            protection: Protection::Clear,
            counters: Counters::default(),
            buffer: Vec::new(),
            pending: None,
            failed: false,
        }
    }

    /// Appends received bytes to the internal buffer. Callers should drain
    /// `next_packet` before feeding more, so the buffer stays bounded by
    /// one packet plus one read.
    pub fn feed(&mut self, data: &[u8]) {
        self.buffer.extend_from_slice(data);
    }

    /// Decodes the next complete packet, if any, returning its sequence
    /// number and payload. Only one packet is decrypted per call, so keys
    /// may be changed with `set_keys` between calls (after NEWKEYS).
    ///
    /// Fails on a `packet_length` above `MAX_PACKET_LEN` or too small, a
    /// length not aligned to the block size, padding shorter than 4 bytes,
    /// an empty payload, or a MAC/tag mismatch (compared in constant time;
    /// for encrypt-then-MAC and AEAD modes nothing is decrypted before the
    /// integrity check), or an exceeded protected-key lifetime.
    /// After an error the decoder must not be used again.
    pub fn next_packet(&mut self) -> Result<Option<(u32, Vec<u8>)>> {
        if self.failed {
            return Err(Error::Protocol("packet decoder already failed"));
        }
        let result = (|| {
            if !self.buffer.is_empty() {
                self.check_key_lifetime(1)?;
            }
            if matches!(&self.protection, Protection::Ctr { mac, .. } if !mac.alg.is_etm()) {
                self.next_legacy()
            } else {
                self.next_clear_length()
            }
        })();
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    /// Switches to new keys (after receiving NEWKEYS) and resets the rekey
    /// counters.
    pub fn set_keys(&mut self, keys: DirectionKeys) -> Result<()> {
        if self.failed || self.pending.is_some() {
            return Err(Error::Protocol("cannot change keys inside a packet"));
        }
        self.protection = Protection::new(keys, Mode::Decrypt)?;
        self.counters.reset_rekey();
        Ok(())
    }

    /// Resets the sequence number to zero ("strict kex").
    pub fn reset_sequence(&mut self) {
        self.counters.sequence = 0;
    }

    /// Number of buffered, not yet decoded bytes.
    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    /// Bytes (on the wire) received since the last `set_keys`.
    pub fn bytes_since_rekey(&self) -> u64 {
        self.counters.bytes
    }

    /// Packets received since the last `set_keys`.
    pub fn packets_since_rekey(&self) -> u64 {
        self.counters.packets
    }

    #[cfg(test)]
    pub(crate) fn set_key_lifetime(&mut self, packets: u64, bytes: u64) {
        self.counters.limits = Some((packets, bytes));
    }

    fn check_key_lifetime(&self, wire_len: usize) -> Result<()> {
        if !matches!(&self.protection, Protection::Clear) && self.counters.would_exceed(wire_len) {
            Err(Error::Protocol("peer exceeded key lifetime"))
        } else {
            Ok(())
        }
    }

    fn next_clear_length(&mut self) -> Result<Option<(u32, Vec<u8>)>> {
        if self.buffer.len() < 4 {
            return Ok(None);
        }
        let length = Reader::new(&self.buffer).u32()? as usize;
        validate_length(length, &self.protection)?;
        let end = 4 + length;
        let wire_len = end + self.protection.tag_len();
        self.check_key_lifetime(wire_len)?;
        if self.buffer.len() < wire_len {
            return Ok(None);
        }
        let body = match &mut self.protection {
            Protection::Clear => self.buffer[4..end].to_vec(),
            Protection::Gcm(gcm) => {
                let nonce = gcm.nonce()?;
                let body = decrypt_aead(
                    Cipher::aes_256_gcm(),
                    gcm.key.as_bytes(),
                    Some(&nonce),
                    &self.buffer[..4],
                    &self.buffer[4..end],
                    &self.buffer[end..wire_len],
                )
                .map_err(|_| Error::Crypto("packet authentication failed"))?;
                gcm.advance();
                body
            }
            Protection::Ctr { crypter, mac } => {
                let tag = mac.compute(self.counters.sequence, &[&self.buffer[..end]])?;
                if !constant_time_eq(&tag, &self.buffer[end..wire_len]) {
                    return Err(Error::Crypto("packet authentication failed"));
                }
                crypt(crypter, &self.buffer[4..end])?
            }
        };
        self.complete(&body, wire_len).map(Some)
    }

    fn next_legacy(&mut self) -> Result<Option<(u32, Vec<u8>)>> {
        if self.pending.is_none() {
            let block = self.protection.block_size();
            if self.buffer.len() < block {
                return Ok(None);
            }
            self.check_key_lifetime(block + self.protection.tag_len())?;
            let first = match &mut self.protection {
                Protection::Ctr { crypter, .. } => crypt(crypter, &self.buffer[..block])?,
                _ => return Err(Error::Crypto("invalid packet cipher state")),
            };
            let length = Reader::new(&first).u32()? as usize;
            validate_length(length, &self.protection)?;
            self.pending = Some(Pending { length, first });
        }
        let pending = self
            .pending
            .as_ref()
            .ok_or(Error::Crypto("missing packet state"))?;
        let end = 4 + pending.length;
        let wire_len = end + self.protection.tag_len();
        self.check_key_lifetime(wire_len)?;
        if self.buffer.len() < wire_len {
            return Ok(None);
        }
        let mut plaintext = pending.first.clone();
        match &mut self.protection {
            Protection::Ctr { crypter, mac } => {
                plaintext.extend_from_slice(&crypt(crypter, &self.buffer[plaintext.len()..end])?);
                let tag = mac.compute(self.counters.sequence, &[&plaintext])?;
                if !constant_time_eq(&tag, &self.buffer[end..wire_len]) {
                    return Err(Error::Crypto("packet authentication failed"));
                }
            }
            _ => return Err(Error::Crypto("invalid packet cipher state")),
        }
        self.pending = None;
        self.complete(&plaintext[4..], wire_len).map(Some)
    }

    fn complete(&mut self, body: &[u8], wire_len: usize) -> Result<(u32, Vec<u8>)> {
        let padding = body
            .first()
            .copied()
            .ok_or(Error::Protocol("empty packet"))? as usize;
        if padding < 4 || padding >= body.len() {
            return Err(Error::Protocol("invalid packet padding"));
        }
        let payload_end = body.len() - padding;
        if payload_end <= 1 {
            return Err(Error::Protocol("empty packet payload"));
        }
        let payload = body[1..payload_end].to_vec();
        let sequence = self.counters.sequence;
        self.buffer.drain(..wire_len);
        self.counters.record(wire_len);
        Ok((sequence, payload))
    }
}

#[derive(Default)]
struct Counters {
    sequence: u32,
    bytes: u64,
    packets: u64,
    #[cfg(test)]
    limits: Option<(u64, u64)>,
}

impl Counters {
    fn would_exceed(&self, bytes: usize) -> bool {
        let limits = (MAX_PACKETS_PER_KEY, MAX_BYTES_PER_KEY);
        #[cfg(test)]
        let limits = self.limits.unwrap_or(limits);
        self.packets
            .checked_add(1)
            .map_or(true, |packets| packets > limits.0)
            || self
                .bytes
                .checked_add(bytes as u64)
                .map_or(true, |bytes| bytes > limits.1)
    }

    fn record(&mut self, bytes: usize) {
        self.sequence = self.sequence.wrapping_add(1);
        self.bytes = self.bytes.saturating_add(bytes as u64);
        self.packets = self.packets.saturating_add(1);
    }

    fn reset_rekey(&mut self) {
        self.bytes = 0;
        self.packets = 0;
    }
}

struct Pending {
    length: usize,
    first: Vec<u8>,
}

enum Protection {
    Clear,
    Gcm(GcmState),
    Ctr { crypter: Crypter, mac: MacState },
}

impl Protection {
    fn new(keys: DirectionKeys, mode: Mode) -> Result<Self> {
        if keys.key.len() != keys.cipher.key_len() || keys.iv.len() != keys.cipher.iv_len() {
            return Err(Error::Crypto("incorrect cipher key or IV length"));
        }
        match keys.cipher {
            CipherAlg::Aes256Gcm => {
                if keys.mac.is_some() || keys.mac_key.is_some() {
                    return Err(Error::Crypto("AEAD does not use a separate MAC"));
                }
                let counter = Reader::new(&keys.iv.as_bytes()[4..]).u64()?;
                Ok(Self::Gcm(GcmState {
                    key: keys.key,
                    iv: keys.iv,
                    counter,
                    exhausted: false,
                }))
            }
            CipherAlg::Aes256Ctr => {
                let alg = keys.mac.ok_or(Error::Crypto("missing packet MAC"))?;
                let key = keys.mac_key.ok_or(Error::Crypto("missing MAC key"))?;
                if key.len() != alg.key_len() {
                    return Err(Error::Crypto("incorrect MAC key length"));
                }
                let mac = MacState {
                    alg,
                    key: PKey::hmac(key.as_bytes())?,
                };
                let mut crypter = Crypter::new(
                    Cipher::aes_256_ctr(),
                    mode,
                    keys.key.as_bytes(),
                    Some(keys.iv.as_bytes()),
                )?;
                crypter.pad(false);
                Ok(Self::Ctr { crypter, mac })
            }
        }
    }

    fn block_size(&self) -> usize {
        match self {
            Self::Clear => 8,
            _ => 16,
        }
    }

    fn separate_length(&self) -> bool {
        match self {
            Self::Clear => false,
            Self::Gcm(_) => true,
            Self::Ctr { mac, .. } => mac.alg.is_etm(),
        }
    }

    fn tag_len(&self) -> usize {
        match self {
            Self::Clear => 0,
            Self::Gcm(_) => 16,
            Self::Ctr { mac, .. } => mac.alg.mac_len(),
        }
    }
}

struct GcmState {
    key: Secret,
    iv: Secret,
    counter: u64,
    exhausted: bool,
}

impl GcmState {
    fn nonce(&self) -> Result<[u8; 12]> {
        if self.exhausted {
            return Err(Error::Crypto("GCM invocation counter exhausted"));
        }
        let mut nonce = [0; 12];
        nonce.copy_from_slice(self.iv.as_bytes());
        nonce[4..].copy_from_slice(&self.counter.to_be_bytes());
        Ok(nonce)
    }

    fn advance(&mut self) {
        match self.counter.checked_add(1) {
            Some(next) => self.counter = next,
            None => self.exhausted = true,
        }
    }
}

struct MacState {
    alg: MacAlg,
    key: PKey<Private>,
}

impl MacState {
    fn compute(&self, sequence: u32, parts: &[&[u8]]) -> Result<Vec<u8>> {
        let digest = match self.alg {
            MacAlg::HmacSha512Etm | MacAlg::HmacSha512 => MessageDigest::sha512(),
            MacAlg::HmacSha256Etm | MacAlg::HmacSha256 => MessageDigest::sha256(),
        };
        let mut signer = Signer::new(digest, &self.key)?;
        signer.update(&sequence.to_be_bytes())?;
        for part in parts {
            signer.update(part)?;
        }
        Ok(signer.sign_to_vec()?)
    }
}

fn crypt(crypter: &mut Crypter, input: &[u8]) -> Result<Vec<u8>> {
    let mut output = vec![0; input.len() + 16];
    let count = crypter.update(input, &mut output)?;
    if count != input.len() {
        return Err(Error::Crypto("unexpected CTR output length"));
    }
    output.truncate(count);
    Ok(output)
}

fn validate_length(length: usize, protection: &Protection) -> Result<()> {
    if !(6..=MAX_PACKET_LEN).contains(&length) {
        return Err(Error::Protocol("invalid packet length"));
    }
    let encrypted = length + if protection.separate_length() { 0 } else { 4 };
    if encrypted < protection.block_size() || encrypted % protection.block_size() != 0 {
        return Err(Error::Protocol("unaligned packet length"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(cipher: CipherAlg, mac: Option<MacAlg>, seed: u8) -> DirectionKeys {
        DirectionKeys {
            cipher,
            mac,
            key: Secret::new(vec![seed; cipher.key_len()]),
            iv: Secret::new(vec![seed.wrapping_add(1); cipher.iv_len()]),
            mac_key: mac.map(|alg| Secret::new(vec![seed.wrapping_add(2); alg.key_len()])),
        }
    }

    fn modes() -> Vec<Option<(CipherAlg, Option<MacAlg>)>> {
        let mut modes = vec![None, Some((CipherAlg::Aes256Gcm, None))];
        modes.extend(
            MacAlg::ALL
                .iter()
                .map(|&mac| Some((CipherAlg::Aes256Ctr, Some(mac)))),
        );
        modes
    }

    fn codecs(mode: Option<(CipherAlg, Option<MacAlg>)>) -> Result<(PacketEncoder, PacketDecoder)> {
        let mut encoder = PacketEncoder::new();
        let mut decoder = PacketDecoder::new();
        if let Some((cipher, mac)) = mode {
            encoder.set_keys(keys(cipher, mac, 7))?;
            decoder.set_keys(keys(cipher, mac, 7))?;
        }
        Ok((encoder, decoder))
    }

    #[test]
    fn streaming_round_trip_and_counters() -> Result<()> {
        for mode in modes() {
            for bytewise in [false, true] {
                let (mut encoder, mut decoder) = codecs(mode)?;
                let mut wire = Vec::new();
                let payloads = [vec![21], vec![94; 29], vec![2; 300]];
                for payload in &payloads {
                    encoder.encode(payload, &mut wire)?;
                }
                let mut decoded = Vec::new();
                if bytewise {
                    for byte in &wire {
                        decoder.feed(&[*byte]);
                        if let Some(packet) = decoder.next_packet()? {
                            decoded.push(packet);
                        }
                    }
                } else {
                    decoder.feed(&wire);
                    while let Some(packet) = decoder.next_packet()? {
                        decoded.push(packet);
                    }
                }
                assert_eq!(
                    decoded,
                    payloads
                        .into_iter()
                        .enumerate()
                        .map(|(sequence, payload)| (sequence as u32, payload))
                        .collect::<Vec<_>>()
                );
                assert_eq!(
                    (
                        encoder.sequence(),
                        encoder.bytes_since_rekey(),
                        encoder.packets_since_rekey(),
                        decoder.bytes_since_rekey(),
                        decoder.packets_since_rekey(),
                        decoder.buffered_len(),
                    ),
                    (3, wire.len() as u64, 3, wire.len() as u64, 3, 0)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn protected_packets_reject_tampering() -> Result<()> {
        for mode in modes().into_iter().flatten() {
            let (mut encoder, _) = codecs(Some(mode))?;
            let mut wire = Vec::new();
            encoder.encode(b"authenticated payload", &mut wire)?;
            for position in 0..wire.len() {
                let (_, mut decoder) = codecs(Some(mode))?;
                let mut tampered = wire.clone();
                tampered[position] ^= 1;
                decoder.feed(&tampered);
                // A modified clear length may describe a larger frame; supply
                // bounded filler so that authentication can actually run.
                decoder.feed(&vec![0; MAX_PACKET_LEN + 80]);
                assert!(decoder.next_packet().is_err(), "{mode:?}, byte {position}");
                assert!(decoder.next_packet().is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn rejects_lengths_padding_and_empty_payload() -> Result<()> {
        for mode in modes() {
            let (_, mut decoder) = codecs(mode)?;
            let length = ((MAX_PACKET_LEN + 16) as u32).to_be_bytes();
            let mut header = vec![0; 16];
            header[..4].copy_from_slice(&length);
            if let Some((CipherAlg::Aes256Ctr, Some(mac))) = mode {
                if !mac.is_etm() {
                    let mut protection =
                        Protection::new(keys(CipherAlg::Aes256Ctr, Some(mac), 7), Mode::Encrypt)?;
                    if let Protection::Ctr { crypter, .. } = &mut protection {
                        header = crypt(crypter, &header)?;
                    }
                    decoder.feed(&header);
                } else {
                    decoder.feed(&length);
                }
            } else {
                decoder.feed(&length);
            }
            assert!(decoder.next_packet().is_err());
        }
        for padding in [0, 3, 11, 12, 255] {
            let mut decoder = PacketDecoder::new();
            let mut packet = vec![0; 16];
            packet[..4].copy_from_slice(&12_u32.to_be_bytes());
            packet[4] = padding;
            decoder.feed(&packet);
            assert!(decoder.next_packet().is_err());
        }
        let mut encoder = PacketEncoder::new();
        assert!(encoder.encode(&[], &mut Vec::new()).is_err());
        assert!(encoder
            .encode(&vec![0; MAX_PAYLOAD_LEN + 1], &mut Vec::new())
            .is_err());
        Ok(())
    }

    #[test]
    fn concatenated_packets_allow_key_changes() -> Result<()> {
        for old in modes() {
            for (cipher, mac) in [
                (CipherAlg::Aes256Gcm, None),
                (CipherAlg::Aes256Ctr, Some(MacAlg::HmacSha256)),
                (CipherAlg::Aes256Ctr, Some(MacAlg::HmacSha512Etm)),
            ] {
                let (mut encoder, mut decoder) = codecs(old)?;
                let mut wire = Vec::new();
                encoder.encode(&[21], &mut wire)?;
                let first_length = wire.len();
                encoder.set_keys(keys(cipher, mac, 19))?;
                encoder.encode(b"new keys", &mut wire)?;
                decoder.feed(&wire);
                assert_eq!(decoder.next_packet()?, Some((0, vec![21])));
                assert_eq!(decoder.buffered_len(), wire.len() - first_length);
                decoder.set_keys(keys(cipher, mac, 19))?;
                assert_eq!(decoder.next_packet()?, Some((1, b"new keys".to_vec())));
                assert_eq!(
                    (decoder.bytes_since_rekey(), decoder.packets_since_rekey()),
                    ((wire.len() - first_length) as u64, 1)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn sequence_wrap_and_strict_reset() -> Result<()> {
        let (mut encoder, mut decoder) =
            codecs(Some((CipherAlg::Aes256Ctr, Some(MacAlg::HmacSha256))))?;
        encoder.counters.sequence = u32::MAX;
        decoder.counters.sequence = u32::MAX;
        let mut wire = Vec::new();
        encoder.encode(&[2], &mut wire)?;
        encoder.encode(&[3], &mut wire)?;
        decoder.feed(&wire);
        assert_eq!(decoder.next_packet()?, Some((u32::MAX, vec![2])));
        assert_eq!(decoder.next_packet()?, Some((0, vec![3])));
        encoder.reset_sequence();
        decoder.reset_sequence();
        wire.clear();
        encoder.encode(&[4], &mut wire)?;
        decoder.feed(&wire);
        assert_eq!(decoder.next_packet()?, Some((0, vec![4])));
        assert_eq!(encoder.sequence(), 1);
        Ok(())
    }

    #[test]
    fn protected_key_lifetimes_fail_closed() -> Result<()> {
        for mode in modes().into_iter().flatten() {
            for byte_limit in [false, true] {
                let (mut reference, _) = codecs(Some(mode))?;
                let mut wire = Vec::new();
                reference.encode(&[2], &mut wire)?;
                let packet_len = wire.len();
                reference.encode(&[2], &mut wire)?;
                reference.encode(&[2], &mut wire)?;
                let (packets, bytes) = if byte_limit {
                    (u64::MAX, (packet_len * 2) as u64)
                } else {
                    (2, u64::MAX)
                };
                let (mut encoder, mut decoder) = codecs(Some(mode))?;
                encoder.set_key_lifetime(packets, bytes);
                decoder.set_key_lifetime(packets, bytes);
                let mut encoded = Vec::new();
                encoder.encode(&[2], &mut encoded)?;
                encoder.encode(&[2], &mut encoded)?;
                let prefix = encoded.clone();
                assert!(matches!(
                    encoder.encode(&[2], &mut encoded),
                    Err(Error::Crypto("key lifetime exhausted"))
                ));
                assert!(matches!(
                    encoder.encode(&[2], &mut encoded),
                    Err(Error::Crypto("key lifetime exhausted"))
                ));
                assert_eq!(
                    (
                        encoded,
                        encoder.packets_since_rekey(),
                        encoder.bytes_since_rekey(),
                    ),
                    (prefix, 2, (packet_len * 2) as u64)
                );
                decoder.feed(&wire);
                assert_eq!(
                    (decoder.next_packet()?, decoder.next_packet()?),
                    (Some((0, vec![2])), Some((1, vec![2])))
                );
                assert!(matches!(
                    decoder.next_packet(),
                    Err(Error::Protocol("peer exceeded key lifetime"))
                ));
                assert!(decoder.next_packet().is_err());
                assert_eq!(
                    (decoder.packets_since_rekey(), decoder.bytes_since_rekey()),
                    (2, (packet_len * 2) as u64)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn new_keys_reset_lifetimes_and_cleartext_is_exempt() -> Result<()> {
        for mode in modes() {
            let (mut encoder, mut decoder) = codecs(mode)?;
            encoder.set_key_lifetime(1, u64::MAX);
            decoder.set_key_lifetime(1, u64::MAX);
            for seed in [19, 31] {
                let mut wire = Vec::new();
                encoder.encode(&[2], &mut wire)?;
                decoder.feed(&wire);
                assert_eq!(
                    decoder.next_packet()?.map(|(_, payload)| payload),
                    Some(vec![2])
                );
                if let Some((cipher, mac)) = mode {
                    assert!(encoder.encode(&[2], &mut Vec::new()).is_err());
                    encoder.set_keys(keys(cipher, mac, seed))?;
                    decoder.set_keys(keys(cipher, mac, seed))?;
                    assert_eq!(
                        (
                            encoder.packets_since_rekey(),
                            encoder.bytes_since_rekey(),
                            decoder.packets_since_rekey(),
                            decoder.bytes_since_rekey(),
                        ),
                        (0, 0, 0, 0)
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn gcm_counter_never_wraps() -> Result<()> {
        let mut encoder = PacketEncoder::new();
        let mut direction = keys(CipherAlg::Aes256Gcm, None, 7);
        direction.iv = Secret::new(vec![255; 12]);
        encoder.set_keys(direction)?;
        encoder.encode(&[2], &mut Vec::new())?;
        assert!(encoder.encode(&[2], &mut Vec::new()).is_err());
        Ok(())
    }
}
