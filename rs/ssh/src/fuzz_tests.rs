// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Small, reproducible property tests; no external corpus or fuzzing runtime.

use crate::{
    crypto::{
        cipher::{CipherAlg, DirectionKeys, MacAlg},
        hostkey::{HostKeyAlg, PublicKey},
        secret::Secret,
    },
    kexinit::KexInit,
    packet::{PacketDecoder, PacketEncoder, MAX_PACKET_LEN},
    wire::{Reader, Writer},
};
use openssl::{
    bn::{BigNum, BigNumContext},
    ec::{EcGroup, PointConversionForm},
    nid::Nid,
    symm::{encrypt, Cipher},
};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};

const SEEDS: [u64; 4] = [
    0x0123_4567_89ab_cdef,
    0x9e37_79b9_7f4a_7c15,
    0xd1b5_4a32_d192_ed03,
    0x94d0_49bb_1331_11eb,
];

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

    fn flip(&mut self, bytes: &mut [u8]) {
        let index = self.below(bytes.len());
        bytes[index] ^= 1 << self.below(8);
    }
}

fn case(seed: u64, iteration: usize, run: impl FnOnce()) {
    if let Err(panic) = catch_unwind(AssertUnwindSafe(run)) {
        eprintln!("randomized case: seed={seed:#018x}, iteration={iteration}");
        resume_unwind(panic);
    }
}

#[test]
fn randomized_reader_accessors_remain_bounded() {
    for seed in SEEDS {
        let mut rng = Rng(seed);
        for iteration in 0..512 {
            case(seed, iteration, || {
                let mut bytes = rng.blob(2048);
                // Include plausible length prefixes, not just huge random lengths.
                if bytes.len() >= 4 && iteration % 2 == 0 {
                    let length = rng.below(bytes.len() - 3) as u32;
                    bytes[..4].copy_from_slice(&length.to_be_bytes());
                }
                let mut reader = Reader::new(&bytes);
                for _ in 0..64 {
                    let before = reader.remaining();
                    match rng.below(8) {
                        0 => {
                            let _ = reader.u8();
                        }
                        1 => {
                            let _ = reader.u32();
                        }
                        2 => {
                            let _ = reader.u64();
                        }
                        3 => {
                            if let Ok(value) = reader.string() {
                                assert!(before >= 4 && value.len() <= before - 4);
                                assert_eq!(reader.remaining(), before - 4 - value.len());
                            }
                        }
                        4 => {
                            let _ = reader.utf8();
                        }
                        5 => {
                            let _ = reader.name_list();
                        }
                        6 => {
                            let _ = reader.mpint_positive();
                        }
                        _ => {
                            let _ = reader.bool();
                        }
                    }
                    assert!(reader.remaining() <= before);
                    let _ = reader.finish();
                }
                let remaining = reader.remaining();
                assert_eq!(reader.rest().len(), remaining);
                assert!(reader.finish().is_ok());
            });
        }
    }
}

fn names(rng: &mut Rng) -> Vec<String> {
    (0..rng.below(5))
        .map(|_| {
            (0..1 + rng.below(16))
                .map(|_| {
                    let mut byte = b'!' + rng.below(93) as u8;
                    if byte >= b',' {
                        byte += 1;
                    }
                    byte as char
                })
                .collect()
        })
        .collect()
}

fn kexinit(rng: &mut Rng) -> KexInit {
    KexInit {
        cookie: rng.bytes(16).try_into().expect("cookie"),
        kex: names(rng),
        host_key: names(rng),
        cipher_c2s: names(rng),
        cipher_s2c: names(rng),
        mac_c2s: names(rng),
        mac_s2c: names(rng),
        compression_c2s: names(rng),
        compression_s2c: names(rng),
        language_c2s: names(rng),
        language_s2c: names(rng),
        first_kex_packet_follows: rng.below(2) != 0,
    }
}

#[test]
fn randomized_kexinit_round_trips_truncations_and_mutations() {
    for seed in SEEDS {
        let mut rng = Rng(seed);
        for iteration in 0..256 {
            case(seed, iteration, || {
                let init = kexinit(&mut rng);
                let encoded = init.encode();
                assert_eq!(KexInit::parse(&encoded).expect("round trip"), init);
                let _ = KexInit::parse(&rng.blob(2048));
                for _ in 0..4 {
                    let length = rng.below(encoded.len());
                    assert!(KexInit::parse(&encoded[..length]).is_err());
                    let mut mutated = encoded.clone();
                    let index = rng.below(mutated.len());
                    mutated[index] ^= 1 + rng.below(255) as u8;
                    if let Ok(parsed) = KexInit::parse(&mutated) {
                        assert_eq!(KexInit::parse(&parsed.encode()).expect("re-encode"), parsed);
                    }
                }
            });
        }
    }
}

type PacketMode = Option<(CipherAlg, Option<MacAlg>)>;

fn modes() -> Vec<PacketMode> {
    let mut modes = vec![None, Some((CipherAlg::Aes256Gcm, None))];
    modes.extend(
        MacAlg::ALL
            .iter()
            .map(|&mac| Some((CipherAlg::Aes256Ctr, Some(mac)))),
    );
    modes
}

fn keys(cipher: CipherAlg, mac: Option<MacAlg>, seed: u8) -> DirectionKeys {
    DirectionKeys {
        cipher,
        mac,
        key: Secret::new(vec![seed; cipher.key_len()]),
        iv: Secret::new(vec![seed.wrapping_add(1); cipher.iv_len()]),
        mac_key: mac.map(|alg| Secret::new(vec![seed.wrapping_add(2); alg.key_len()])),
    }
}

fn codecs(mode: PacketMode, seed: u8) -> (PacketEncoder, PacketDecoder) {
    let mut encoder = PacketEncoder::new();
    let mut decoder = PacketDecoder::new();
    if let Some((cipher, mac)) = mode {
        encoder
            .set_keys(keys(cipher, mac, seed))
            .expect("encode keys");
        decoder
            .set_keys(keys(cipher, mac, seed))
            .expect("decode keys");
    }
    (encoder, decoder)
}

fn stays_failed(decoder: &mut PacketDecoder) {
    for _ in 0..3 {
        decoder.feed(&[0; 16]);
        assert!(
            decoder.next_packet().is_err(),
            "decoder recovered after error"
        );
    }
}

#[test]
fn randomized_packet_streams_never_authenticate_noise() {
    for seed in SEEDS {
        let mut rng = Rng(seed);
        for (mode_index, mode) in modes().into_iter().enumerate() {
            for iteration in 0..64 {
                case(seed, mode_index * 64 + iteration, || {
                    let (_, mut decoder) = codecs(mode, rng.next() as u8);
                    let mut bytes = rng.blob(8192);
                    if bytes.len() >= 4 && iteration % 2 == 0 {
                        let length: u32 = if mode.is_none() { 124 } else { 128 };
                        bytes[..4].copy_from_slice(&length.to_be_bytes());
                    }
                    let mut offset = 0;
                    while offset < bytes.len() {
                        let end = (offset + 1 + rng.below(257)).min(bytes.len());
                        decoder.feed(&bytes[offset..end]);
                        offset = end;
                        loop {
                            match decoder.next_packet() {
                                Ok(Some(_)) => {
                                    assert!(mode.is_none(), "authenticated noise: {mode:?}");
                                }
                                Ok(None) => break,
                                Err(_) => {
                                    stays_failed(&mut decoder);
                                    return;
                                }
                            }
                        }
                        assert!(decoder.buffered_len() <= MAX_PACKET_LEN + 4 + 64 + 257);
                    }
                });
            }
        }
    }
}

#[test]
fn randomized_packet_round_trips_preserve_payloads_and_sequences() {
    for seed in SEEDS {
        let mut rng = Rng(seed);
        for (mode_index, mode) in modes().into_iter().enumerate() {
            case(seed, mode_index, || {
                let (mut encoder, mut decoder) = codecs(mode, rng.next() as u8);
                let mut sequence = 0;
                for iteration in 0..24 {
                    case(seed, mode_index * 24 + iteration, || {
                        let mut wire = Vec::new();
                        let mut expected = Vec::new();
                        for packet in 0..1 + rng.below(3) {
                            let length = match (iteration, packet) {
                                (0, 0) => 1,
                                (1, 0) => 32 * 1024,
                                _ => 1 + rng.below(32 * 1024),
                            };
                            let payload = rng.bytes(length);
                            encoder.encode(&payload, &mut wire).expect("encode");
                            expected.push((sequence, payload));
                            sequence += 1;
                        }
                        let mut decoded = Vec::new();
                        let mut offset = 0;
                        while offset < wire.len() {
                            let end = (offset + 1 + rng.below(2048)).min(wire.len());
                            decoder.feed(&wire[offset..end]);
                            offset = end;
                            while let Some(packet) = decoder.next_packet().expect("decode") {
                                decoded.push(packet);
                            }
                        }
                        assert_eq!(decoded, expected, "{mode:?}");
                        assert_eq!(
                            (
                                encoder.sequence(),
                                decoder.packets_since_rekey(),
                                decoder.bytes_since_rekey(),
                                decoder.buffered_len(),
                            ),
                            (sequence, sequence as u64, encoder.bytes_since_rekey(), 0),
                            "{mode:?}",
                        );
                    });
                }
            });
        }
    }
}

#[test]
fn randomized_encrypted_bit_flips_fail_and_poison_the_decoder() {
    for seed in SEEDS {
        let mut rng = Rng(seed);
        for (mode_index, mode) in modes().into_iter().skip(1).enumerate() {
            for iteration in 0..32 {
                case(seed, mode_index * 32 + iteration, || {
                    let (mut encoder, mut decoder) = codecs(mode, rng.next() as u8);
                    let length = 1 + rng.below(4096);
                    let payload = rng.bytes(length);
                    let mut wire = Vec::new();
                    encoder.encode(&payload, &mut wire).expect("encode");
                    let tag_length = match mode.expect("keyed") {
                        (CipherAlg::Aes256Gcm, _) => 16,
                        (_, Some(mac)) => mac.mac_len(),
                        _ => unreachable!("CTR requires MAC"),
                    };
                    let index = match iteration % 4 {
                        0 => rng.below(4),
                        1 => 4 + rng.below(wire.len() - 4 - tag_length),
                        2 => wire.len() - tag_length + rng.below(tag_length),
                        _ => rng.below(wire.len()),
                    };
                    wire[index] ^= 1 << rng.below(8);
                    let mut offset = 0;
                    let mut failed = false;
                    while offset < wire.len() {
                        let end = (offset + 1 + rng.below(1024)).min(wire.len());
                        decoder.feed(&wire[offset..end]);
                        offset = end;
                        match decoder.next_packet() {
                            Err(_) => {
                                failed = true;
                                break;
                            }
                            Ok(None) => {}
                            Ok(Some(_)) => panic!("accepted bit flip: {mode:?}, byte={index}"),
                        }
                    }
                    // A changed length can ask for more input before authentication.
                    for _ in 0..(MAX_PACKET_LEN + 80 + 1023) / 1024 {
                        if failed {
                            break;
                        }
                        decoder.feed(&[0; 1024]);
                        match decoder.next_packet() {
                            Err(_) => failed = true,
                            Ok(None) => {}
                            Ok(Some(_)) => panic!("accepted bit flip with filler: {mode:?}"),
                        }
                    }
                    assert!(failed, "no error for bit flip: {mode:?}, byte={index}");
                    stays_failed(&mut decoder);
                });
            }
        }
    }
}

#[test]
fn randomized_huge_packet_lengths_fail_within_one_bounded_read() {
    for seed in SEEDS {
        let mut rng = Rng(seed);
        for (mode_index, mode) in modes().into_iter().enumerate() {
            for iteration in 0..32 {
                case(seed, mode_index * 32 + iteration, || {
                    let key_seed = rng.next() as u8;
                    let (_, mut decoder) = codecs(mode, key_seed);
                    let length = u32::MAX - rng.below(65536) as u32;
                    let read_size = 16 + rng.below(4096 - 15);
                    let mut bytes = rng.bytes(read_size);
                    bytes[..4].copy_from_slice(&length.to_be_bytes());
                    if let Some((CipherAlg::Aes256Ctr, Some(mac))) = mode {
                        if !mac.is_etm() {
                            let key = keys(CipherAlg::Aes256Ctr, Some(mac), key_seed);
                            bytes = encrypt(
                                Cipher::aes_256_ctr(),
                                key.key.as_bytes(),
                                Some(key.iv.as_bytes()),
                                &bytes,
                            )
                            .expect("encrypted length");
                        }
                    }
                    decoder.feed(&bytes);
                    assert!(decoder.next_packet().is_err(), "{mode:?}, length={length}");
                    assert!(decoder.buffered_len() <= read_size);
                    stays_failed(&mut decoder);
                });
            }
        }
    }
}

fn public_keys() -> Vec<(HostKeyAlg, PublicKey)> {
    // Fixed public primes make a reproducible test-only RSA modulus. No secrets.
    let mut context = BigNumContext::new().expect("BN context");
    let mut modulus = BigNum::new().expect("RSA modulus");
    modulus
        .checked_mul(
            &BigNum::get_rfc2409_prime_1024().expect("public prime"),
            &BigNum::get_rfc3526_prime_2048().expect("public prime"),
            &mut context,
        )
        .expect("RSA modulus");
    let mut blob = Writer::new();
    blob.string(b"ssh-rsa")
        .mpint_unsigned(&[1, 0, 1])
        .mpint_unsigned(&modulus.to_vec());
    let rsa = PublicKey::from_blob(blob.as_slice()).expect("RSA public key");
    let mut keys = vec![
        (HostKeyAlg::RsaSha256, rsa.clone()),
        (HostKeyAlg::RsaSha512, rsa),
    ];
    for (alg, curve, id) in [
        (HostKeyAlg::EcdsaNistp256, Nid::X9_62_PRIME256V1, "nistp256"),
        (HostKeyAlg::EcdsaNistp384, Nid::SECP384R1, "nistp384"),
    ] {
        let group = EcGroup::from_curve_name(curve).expect("curve");
        let point = group
            .generator_opt()
            .expect("named curve generator")
            .to_bytes(&group, PointConversionForm::UNCOMPRESSED, &mut context)
            .expect("fixed EC public point");
        let mut blob = Writer::new();
        blob.string(alg.name().as_bytes())
            .string(id.as_bytes())
            .string(&point);
        keys.push((alg, PublicKey::from_blob(blob.as_slice()).expect("EC key")));
    }
    keys
}

#[test]
fn randomized_host_key_blobs_and_signatures_never_panic() {
    let keys = public_keys();
    for seed in SEEDS {
        let mut rng = Rng(seed);
        for iteration in 0..128 {
            case(seed, iteration, || {
                let _ = PublicKey::from_blob(&rng.blob(9216));
                for (alg, key) in &keys {
                    let mut mutated = key.blob().to_vec();
                    rng.flip(&mut mutated);
                    let _ = PublicKey::from_blob(&mutated);
                    let length = rng.below(key.blob().len());
                    assert!(PublicKey::from_blob(&key.blob()[..length]).is_err());
                    let data = rng.blob(256);
                    let signature = match iteration % 3 {
                        0 => rng.blob(512),
                        1 => {
                            let mut blob = Writer::new();
                            blob.string(alg.name().as_bytes()).string(&rng.blob(512));
                            blob.into_inner()
                        }
                        _ => {
                            let raw = match alg {
                                HostKeyAlg::RsaSha256 | HostKeyAlg::RsaSha512 => rng.bytes(384),
                                _ => {
                                    let length = if *alg == HostKeyAlg::EcdsaNistp256 {
                                        32
                                    } else {
                                        48
                                    };
                                    let mut components = Writer::new();
                                    components
                                        .mpint_unsigned(&rng.bytes(length))
                                        .mpint_unsigned(&rng.bytes(length));
                                    components.into_inner()
                                }
                            };
                            let mut blob = Writer::new();
                            blob.string(alg.name().as_bytes()).string(&raw);
                            blob.into_inner()
                        }
                    };
                    assert!(
                        key.verify(*alg, &data, &signature).is_err(),
                        "accepted random signature: {alg:?}",
                    );
                }
            });
        }
    }
}
