// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Host keys: RSA (RFC 8332 signatures) and ECDSA P-384/P-256 (RFC 5656)
//! host key pairs for the server role, and verification of RSA, ECDSA and
//! Ed25519 (RFC 8709) server host keys for the client role.
//!
//! Key generation uses EVP_PKEY, and signatures use EVP_DigestSign/Verify.
//! Algorithm fetches use the default OpenSSL library context, so provider
//! configuration applies. Legacy RSA/EC APIs only import, export and
//! validate components; openssl 0.10.76 has no safe EVP raw-component
//! import or key-check wrapper. ECDSA_SIG only handles signature encoding.

use super::kex::parse_ec_public;
use crate::error::{Error, Result};
use crate::wire::{Reader, Writer};
use openssl::{
    bn::{BigNum, BigNumContext},
    ec::PointConversionForm,
    ecdsa::EcdsaSig,
    hash::MessageDigest,
    nid::Nid,
    pkey::{Id, PKey, Private, Public},
    pkey_ctx::PkeyCtx,
    rsa::{Padding, Rsa},
    sign::{Signer, Verifier},
};
use std::{cmp::Ordering, sync::OnceLock};

// RFC 8032 section 7.1, TEST 1 (empty message), for the provider self-test.
const ED25519_TEST_KEY: [u8; 32] = [
    0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64, 0x07, 0x3a,
    0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68, 0xf7, 0x07, 0x51, 0x1a,
];
const ED25519_TEST_SIGNATURE: [u8; 64] = [
    0xe5, 0x56, 0x43, 0x00, 0xc3, 0x60, 0xac, 0x72, 0x90, 0x86, 0xe2, 0xcc, 0x80, 0x6e, 0x82, 0x8a,
    0x84, 0x87, 0x7f, 0x1e, 0xb8, 0xe5, 0xd9, 0x74, 0xd8, 0x73, 0xe0, 0x65, 0x22, 0x49, 0x01, 0x55,
    0x5f, 0xb8, 0x82, 0x15, 0x90, 0xa3, 0x3b, 0xac, 0xc6, 0x1e, 0x39, 0x70, 0x1c, 0xf9, 0xb4, 0x6b,
    0xd2, 0x5b, 0xf5, 0xf0, 0x59, 0x5b, 0xbe, 0x24, 0x65, 0x51, 0x41, 0x43, 0x8e, 0x7a, 0x10, 0x0b,
];

/// Whether the configured OpenSSL providers permit Ed25519 verification.
/// Cached for the process; does not load providers or change properties.
pub(crate) fn ed25519_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let mut blob = Writer::new();
        blob.string(b"ssh-ed25519").string(&ED25519_TEST_KEY);
        let Ok(public) = PublicKey::from_blob(&blob.into_inner()) else {
            return false;
        };
        let mut signature = Writer::new();
        signature
            .string(b"ssh-ed25519")
            .string(&ED25519_TEST_SIGNATURE);
        let mut signature = signature.into_inner();
        if public.verify(HostKeyAlg::Ed25519, b"", &signature).is_err() {
            return false;
        }
        let last = signature.len() - 1;
        signature[last] ^= 1;
        public.verify(HostKeyAlg::Ed25519, b"", &signature).is_err()
    })
}

/// Minimum accepted RSA modulus size, in bits, for keys received from peers
/// and keys we generate.
pub const MIN_RSA_BITS: u32 = 2048;

/// Host key signature algorithms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostKeyAlg {
    RsaSha512,
    RsaSha256,
    EcdsaNistp384,
    EcdsaNistp256,
    Ed25519,
}

impl HostKeyAlg {
    /// Algorithms accepted when verifying a server, in preference order.
    /// ECDSA is preferred over RSA; RSA remains for hosts without ECDSA keys.
    pub const ALL: &'static [HostKeyAlg] = &[
        HostKeyAlg::EcdsaNistp384,
        HostKeyAlg::EcdsaNistp256,
        HostKeyAlg::RsaSha512,
        HostKeyAlg::RsaSha256,
        HostKeyAlg::Ed25519,
    ];

    /// Signature algorithm name as used in KEXINIT and signature blobs.
    pub fn name(self) -> &'static str {
        match self {
            Self::RsaSha512 => "rsa-sha2-512",
            Self::RsaSha256 => "rsa-sha2-256",
            Self::EcdsaNistp384 => "ecdsa-sha2-nistp384",
            Self::EcdsaNistp256 => "ecdsa-sha2-nistp256",
            Self::Ed25519 => "ssh-ed25519",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|alg| alg.name() == name)
    }

    /// Public key format name used in key blobs ("ssh-rsa" for both RSA
    /// signature algorithms).
    pub fn key_type(self) -> &'static str {
        match self {
            Self::RsaSha512 | Self::RsaSha256 => "ssh-rsa",
            Self::EcdsaNistp384 | Self::EcdsaNistp256 | Self::Ed25519 => self.name(),
        }
    }
}

/// A server host key pair: RSA (`rsa-sha2-512`/`rsa-sha2-256`) or ECDSA
/// (`ecdsa-sha2-nistp384`/`ecdsa-sha2-nistp256`).
#[derive(Clone)]
pub struct HostKeyPair {
    key: PKey<Private>,
    public: PublicKey,
}

impl HostKeyPair {
    /// Generates a new RSA key with OpenSSL. `bits` must be at least
    /// `MIN_RSA_BITS`.
    pub fn generate_rsa(bits: u32) -> Result<Self> {
        if !(MIN_RSA_BITS..=16384).contains(&bits) {
            return Err(Error::Crypto("unsupported RSA modulus size"));
        }
        openssl::init();
        let mut context = PkeyCtx::new_id(Id::RSA)?;
        context.keygen_init()?;
        context.set_rsa_keygen_bits(bits)?;
        Self::from_key(context.keygen()?)
    }

    /// Generates a new ECDSA key with OpenSSL. `alg` must be
    /// `HostKeyAlg::EcdsaNistp384` or `HostKeyAlg::EcdsaNistp256`.
    pub fn generate_ecdsa(alg: HostKeyAlg) -> Result<Self> {
        let (curve, _) = ecdsa_curve(alg)?;
        openssl::init();
        let mut context = PkeyCtx::new_id(Id::EC)?;
        context.keygen_init()?;
        context.set_ec_paramgen_curve_nid(curve)?;
        Self::from_key(context.keygen()?)
    }

    /// Loads an unencrypted RSA private key (PKCS#1 or PKCS#8) or ECDSA
    /// P-384/P-256 private key (SEC1 or PKCS#8) from PEM. Encrypted keys are
    /// rejected without requesting a passphrase.
    pub fn from_pem(pem: &[u8]) -> Result<Self> {
        let mut password_requested = false;
        let key = PKey::private_key_from_pem_callback(pem, |_| {
            password_requested = true;
            Err(openssl::error::ErrorStack::get())
        });
        if password_requested {
            return Err(Error::Crypto("encrypted private keys are unsupported"));
        }
        Self::from_key(key?)
    }

    /// Signature algorithms this key can produce, in preference order.
    pub fn algorithms(&self) -> &'static [HostKeyAlg] {
        match self.public.kind {
            HostKeyAlg::EcdsaNistp384 => &[HostKeyAlg::EcdsaNistp384],
            HostKeyAlg::EcdsaNistp256 => &[HostKeyAlg::EcdsaNistp256],
            _ => &[HostKeyAlg::RsaSha512, HostKeyAlg::RsaSha256],
        }
    }

    /// The public key.
    pub fn public_key(&self) -> PublicKey {
        self.public.clone()
    }

    /// Signs `data`, returning an SSH signature blob
    /// (`string alg-name, string signature`). Fails unless `alg` is one of
    /// `algorithms()`.
    pub fn sign(&self, alg: HostKeyAlg, data: &[u8]) -> Result<Vec<u8>> {
        if !self.algorithms().contains(&alg) {
            return Err(Error::Crypto("signature algorithm does not match key"));
        }
        let signature = match alg {
            HostKeyAlg::EcdsaNistp384 | HostKeyAlg::EcdsaNistp256 => {
                let (_, digest) = ecdsa_curve(alg)?;
                let mut signer = Signer::new(digest, &self.key)?;
                signer.update(data)?;
                // OpenSSL produces DER; RFC 5656 section 3.1.2 uses two mpints.
                let der = EcdsaSig::from_der(&signer.sign_to_vec()?)?;
                let mut components = Writer::new();
                components
                    .mpint_unsigned(&der.r().to_vec())
                    .mpint_unsigned(&der.s().to_vec());
                components.into_inner()
            }
            _ => {
                let mut signer = Signer::new(rsa_digest(alg)?, &self.key)?;
                signer.set_rsa_padding(Padding::PKCS1)?;
                signer.update(data)?;
                signer.sign_to_vec()?
            }
        };
        let mut writer = Writer::new();
        writer.string(alg.name().as_bytes()).string(&signature);
        Ok(writer.into_inner())
    }

    fn from_key(key: PKey<Private>) -> Result<Self> {
        let blob = match key.id() {
            Id::RSA => {
                if !(MIN_RSA_BITS..=16384).contains(&key.bits()) {
                    return Err(Error::Crypto("unsupported RSA private key"));
                }
                let rsa = key.rsa()?;
                if !rsa.check_key()? {
                    return Err(Error::Crypto("invalid RSA private key"));
                }
                let mut writer = Writer::new();
                writer
                    .string(b"ssh-rsa")
                    .mpint_unsigned(&rsa.e().to_vec())
                    .mpint_unsigned(&rsa.n().to_vec());
                writer.into_inner()
            }
            Id::EC => {
                let ec = key.ec_key()?;
                let alg = match ec.group().curve_name() {
                    Some(Nid::SECP384R1) => HostKeyAlg::EcdsaNistp384,
                    Some(Nid::X9_62_PRIME256V1) => HostKeyAlg::EcdsaNistp256,
                    _ => return Err(Error::Crypto("unsupported ECDSA curve")),
                };
                ec.check_key()
                    .map_err(|_| Error::Crypto("invalid ECDSA private key"))?;
                let mut context = BigNumContext::new()?;
                let point = ec.public_key().to_bytes(
                    ec.group(),
                    PointConversionForm::UNCOMPRESSED,
                    &mut context,
                )?;
                let curve_id: &[u8] = if alg == HostKeyAlg::EcdsaNistp384 {
                    b"nistp384"
                } else {
                    b"nistp256"
                };
                let mut writer = Writer::new();
                writer
                    .string(alg.key_type().as_bytes())
                    .string(curve_id)
                    .string(&point);
                writer.into_inner()
            }
            _ => return Err(Error::Crypto("unsupported private key type")),
        };
        let public = PublicKey::from_blob(&blob)?;
        Ok(Self { key, public })
    }
}

/// A parsed, validated public host key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicKey {
    blob: Vec<u8>,
    kind: HostKeyAlg,
}

impl PublicKey {
    /// Strictly parses an SSH public key blob ("ssh-rsa" with a modulus of at
    /// least `MIN_RSA_BITS`, or "ecdsa-sha2-nistp256"/"ecdsa-sha2-nistp384"
    /// with a valid curve point, or "ssh-ed25519" with exactly 32 key
    /// bytes accepted by OpenSSL). Rejects trailing data.
    pub fn from_blob(blob: &[u8]) -> Result<Self> {
        let (kind, _) = parse_public(blob)?;
        Ok(Self {
            blob: blob.to_vec(),
            kind,
        })
    }

    /// The SSH wire encoding of the key.
    pub fn blob(&self) -> &[u8] {
        &self.blob
    }

    /// Standard (padded) base64 of the blob. This is the form published in
    /// Dev Tunnels endpoints (`hostPublicKeys`).
    pub fn to_base64(&self) -> String {
        openssl::base64::encode_block(&self.blob)
    }

    /// Key format name, e.g. "ssh-rsa".
    pub fn key_type(&self) -> &'static str {
        self.kind.key_type()
    }

    /// Verifies `signature_blob` over `data`. Fails unless `alg` is
    /// compatible with this key and the blob names exactly `alg`.
    pub fn verify(&self, alg: HostKeyAlg, data: &[u8], signature_blob: &[u8]) -> Result<()> {
        if alg.key_type() != self.key_type() {
            return Err(Error::Crypto("signature algorithm does not match key"));
        }
        let mut reader = Reader::new(signature_blob);
        if reader.string()? != alg.name().as_bytes() {
            return Err(Error::Crypto("incorrect signature algorithm"));
        }
        let signature = reader.string()?;
        reader.finish()?;
        let (_, key) = parse_public(&self.blob)?;
        let valid = match alg {
            HostKeyAlg::RsaSha512 | HostKeyAlg::RsaSha256 => {
                if signature.len() != key.rsa()?.size() as usize {
                    return Err(Error::Crypto("incorrect RSA signature length"));
                }
                let mut verifier = Verifier::new(rsa_digest(alg)?, &key)?;
                verifier.set_rsa_padding(Padding::PKCS1)?;
                verifier.update(data)?;
                verifier
                    .verify(signature)
                    .map_err(|_| Error::Crypto("invalid RSA signature"))?
            }
            HostKeyAlg::EcdsaNistp384 | HostKeyAlg::EcdsaNistp256 => {
                let (digest, max_component) = match alg {
                    HostKeyAlg::EcdsaNistp384 => (MessageDigest::sha384(), 49),
                    _ => (MessageDigest::sha256(), 33),
                };
                let mut components = Reader::new(signature);
                let r = components.mpint_positive()?;
                let s = components.mpint_positive()?;
                components.finish()?;
                if r.is_empty()
                    || s.is_empty()
                    || r.len() > max_component
                    || s.len() > max_component
                {
                    return Err(Error::Crypto("invalid ECDSA signature components"));
                }
                let signature = EcdsaSig::from_private_components(
                    BigNum::from_slice(r)?,
                    BigNum::from_slice(s)?,
                )?
                .to_der()?;
                let mut verifier = Verifier::new(digest, &key)?;
                verifier.update(data)?;
                verifier
                    .verify(&signature)
                    .map_err(|_| Error::Crypto("invalid ECDSA signature"))?
            }
            HostKeyAlg::Ed25519 => {
                if signature.len() != 64 {
                    return Err(Error::Crypto("incorrect Ed25519 signature length"));
                }
                // Pure Ed25519 verifies the raw data, without a prehash.
                Verifier::new_without_digest(&key)?
                    .verify_oneshot(signature, data)
                    .map_err(|_| Error::Crypto("invalid Ed25519 signature"))?
            }
        };
        if valid {
            Ok(())
        } else {
            Err(Error::Crypto("host signature verification failed"))
        }
    }
}

fn rsa_digest(alg: HostKeyAlg) -> Result<MessageDigest> {
    match alg {
        HostKeyAlg::RsaSha512 => Ok(MessageDigest::sha512()),
        HostKeyAlg::RsaSha256 => Ok(MessageDigest::sha256()),
        _ => Err(Error::Crypto("not an RSA signature algorithm")),
    }
}

/// Curve and digest for an ECDSA host key algorithm (RFC 5656 section 6.2.1).
fn ecdsa_curve(alg: HostKeyAlg) -> Result<(Nid, MessageDigest)> {
    match alg {
        HostKeyAlg::EcdsaNistp384 => Ok((Nid::SECP384R1, MessageDigest::sha384())),
        HostKeyAlg::EcdsaNistp256 => Ok((Nid::X9_62_PRIME256V1, MessageDigest::sha256())),
        _ => Err(Error::Crypto("not an ECDSA signature algorithm")),
    }
}

fn parse_public(blob: &[u8]) -> Result<(HostKeyAlg, PKey<Public>)> {
    if blob.len() > 8192 {
        return Err(Error::Protocol("host key blob too large"));
    }
    let mut reader = Reader::new(blob);
    let kind = reader.string()?;
    let result = match kind {
        b"ssh-rsa" => {
            let e = reader.mpint_positive()?;
            let n = reader.mpint_positive()?;
            if e.len() > 2049 || n.len() > 2049 {
                return Err(Error::Protocol("RSA component too large"));
            }
            let e = BigNum::from_slice(e)?;
            let n = BigNum::from_slice(n)?;
            let one = BigNum::from_u32(1)?;
            if !(MIN_RSA_BITS as i32..=16384).contains(&n.num_bits())
                || !e.is_bit_set(0)
                || e.ucmp(&one) != Ordering::Greater
            {
                return Err(Error::Protocol("invalid RSA public key"));
            }
            (
                HostKeyAlg::RsaSha512,
                PKey::from_rsa(Rsa::from_public_components(n, e)?)?,
            )
        }
        b"ecdsa-sha2-nistp384" | b"ecdsa-sha2-nistp256" => {
            let (alg, curve, id) = if kind == b"ecdsa-sha2-nistp384" {
                (HostKeyAlg::EcdsaNistp384, Nid::SECP384R1, b"nistp384")
            } else {
                (
                    HostKeyAlg::EcdsaNistp256,
                    Nid::X9_62_PRIME256V1,
                    b"nistp256",
                )
            };
            if reader.string()? != id {
                return Err(Error::Protocol("ECDSA curve does not match key type"));
            }
            let key = parse_ec_public(curve, reader.string()?)?;
            (alg, PKey::from_ec_key(key)?)
        }
        b"ssh-ed25519" => {
            let key = reader.string()?;
            if key.len() != 32 {
                return Err(Error::Protocol("incorrect Ed25519 public key length"));
            }
            (
                HostKeyAlg::Ed25519,
                PKey::public_key_from_raw_bytes(key, Id::ED25519)?,
            )
        }
        _ => return Err(Error::Protocol("unsupported host key type")),
    };
    reader.finish()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::{bn::BigNumContext, ec::PointConversionForm};

    fn hex<const N: usize>(text: &str) -> [u8; N] {
        assert_eq!(text.len(), N * 2);
        std::array::from_fn(|i| {
            u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).expect("RFC 8032 hex")
        })
    }

    fn ed25519_vectors() -> [([u8; 32], &'static [u8], [u8; 64]); 3] {
        [
            (ED25519_TEST_KEY, b"", ED25519_TEST_SIGNATURE),
            (
                hex(concat!(
                    "3d4017c3e843895a92b70aa74d1b7ebc",
                    "9c982ccf2ec4968cc0cd55f12af4660c"
                )),
                b"\x72",
                hex(concat!(
                    "92a009a9f0d4cab8720e820b5f642540",
                    "a2b27b5416503f8fb3762223ebdb69da",
                    "085ac1e43e15996e458f3613d0f11d8c",
                    "387b2eaeb4302aeeb00d291612bb0c00"
                )),
            ),
            (
                hex(concat!(
                    "fc51cd8e6218a1a38da47ed00230f058",
                    "0816ed13ba3303ac5deb911548908025"
                )),
                b"\xaf\x82",
                hex(concat!(
                    "6291d657deec24024827e69c3abe01a3",
                    "0ce548a284743a445e3680d7db5ac3ac",
                    "18ff9b538d16f290ae67f760984dc659",
                    "4a7c15e9716ed28dc027beceea1ec40a"
                )),
            ),
        ]
    }

    fn blob(kind: &[u8], bytes: &[u8]) -> Vec<u8> {
        let mut writer = Writer::new();
        writer.string(kind).string(bytes);
        writer.into_inner()
    }

    #[test]
    fn ed25519_rfc8032_vectors() {
        let available = ed25519_available();
        eprintln!("OpenSSL Ed25519 verification available: {available}");
        for (index, (key, message, signature)) in ed25519_vectors().into_iter().enumerate() {
            let result = PublicKey::from_blob(&blob(b"ssh-ed25519", &key)).and_then(|public| {
                public.verify(
                    HostKeyAlg::Ed25519,
                    message,
                    &blob(b"ssh-ed25519", &signature),
                )
            });
            assert_eq!(
                result.is_ok(),
                available,
                "RFC 8032 section 7.1 TEST {}: {result:?}",
                index + 1
            );
        }
    }

    #[test]
    fn ed25519_wire_lengths_types_and_trailing_data() -> Result<()> {
        for length in [0, 31, 33] {
            assert!(PublicKey::from_blob(&blob(b"ssh-ed25519", &vec![0; length])).is_err());
        }
        let key_blob = blob(b"ssh-ed25519", &ED25519_TEST_KEY);
        for length in 0..key_blob.len() {
            assert!(PublicKey::from_blob(&key_blob[..length]).is_err());
        }
        let mut trailing = key_blob.clone();
        trailing.push(0);
        assert!(PublicKey::from_blob(&trailing).is_err());
        for kind in [b"ssh-ed448".as_slice(), b"ssh-rsa", b"ecdsa-sha2-nistp256"] {
            assert!(PublicKey::from_blob(&blob(kind, &ED25519_TEST_KEY)).is_err());
        }
        let signature_blob = blob(b"ssh-ed25519", &ED25519_TEST_SIGNATURE);
        assert!(PublicKey::from_blob(&signature_blob).is_err());
        let public = match PublicKey::from_blob(&key_blob) {
            Ok(public) => public,
            Err(_) if !ed25519_available() => return Ok(()),
            Err(error) => return Err(error),
        };
        for length in [0, 63, 65] {
            assert!(public
                .verify(
                    HostKeyAlg::Ed25519,
                    b"",
                    &blob(b"ssh-ed25519", &vec![0; length]),
                )
                .is_err());
        }
        for length in 0..signature_blob.len() {
            assert!(public
                .verify(HostKeyAlg::Ed25519, b"", &signature_blob[..length])
                .is_err());
        }
        let mut trailing = signature_blob;
        trailing.push(0);
        assert!(public.verify(HostKeyAlg::Ed25519, b"", &trailing).is_err());
        for name in [b"ssh-rsa".as_slice(), b"rsa-sha2-512", b"ssh-ed448", b""] {
            assert!(public
                .verify(
                    HostKeyAlg::Ed25519,
                    b"",
                    &blob(name, &ED25519_TEST_SIGNATURE),
                )
                .is_err());
        }
        assert!(public.verify(HostKeyAlg::Ed25519, b"", &key_blob).is_err());
        Ok(())
    }

    #[test]
    fn ed25519_rejects_tampered_signatures_messages_and_keys() -> Result<()> {
        let (key, message, signature) = ed25519_vectors()[1];
        let key_blob = blob(b"ssh-ed25519", &key);
        let signature_blob = blob(b"ssh-ed25519", &signature);
        if !ed25519_available() {
            assert!(PublicKey::from_blob(&key_blob)
                .and_then(|public| public.verify(HostKeyAlg::Ed25519, message, &signature_blob))
                .is_err());
            return Ok(());
        }
        let public = PublicKey::from_blob(&key_blob)?;
        public.verify(HostKeyAlg::Ed25519, message, &signature_blob)?;
        for index in [0, 31, 32, 63] {
            let mut tampered = signature;
            tampered[index] ^= 1;
            assert!(public
                .verify(
                    HostKeyAlg::Ed25519,
                    message,
                    &blob(b"ssh-ed25519", &tampered)
                )
                .is_err());
        }
        for invalid in [[0; 64], [0xff; 64]] {
            assert!(public
                .verify(
                    HostKeyAlg::Ed25519,
                    message,
                    &blob(b"ssh-ed25519", &invalid)
                )
                .is_err());
        }
        assert!(public
            .verify(HostKeyAlg::Ed25519, &[message[0] ^ 1], &signature_blob)
            .is_err());
        let mut tampered = key;
        tampered[0] ^= 1;
        assert!(PublicKey::from_blob(&blob(b"ssh-ed25519", &tampered))
            .and_then(|public| public.verify(HostKeyAlg::Ed25519, message, &signature_blob))
            .is_err());
        Ok(())
    }

    #[test]
    fn ed25519_and_rsa_algorithms_cannot_be_substituted() -> Result<()> {
        if !ed25519_available() {
            return Ok(());
        }
        let ed = PublicKey::from_blob(&blob(b"ssh-ed25519", &ED25519_TEST_KEY))?;
        let ed_signature = blob(b"ssh-ed25519", &ED25519_TEST_SIGNATURE);
        let pair = HostKeyPair::generate_rsa(2048)?;
        let rsa = pair.public_key();
        assert!(pair.sign(HostKeyAlg::Ed25519, b"").is_err());
        for &alg in pair.algorithms() {
            let signature = pair.sign(alg, b"")?;
            assert!(ed.verify(alg, b"", &ed_signature).is_err());
            assert!(rsa.verify(HostKeyAlg::Ed25519, b"", &signature).is_err());
            assert!(rsa.verify(alg, b"", &ed_signature).is_err());
            assert!(ed.verify(HostKeyAlg::Ed25519, b"", &signature).is_err());
            assert!(rsa
                .verify(
                    alg,
                    b"",
                    &blob(alg.name().as_bytes(), &ED25519_TEST_SIGNATURE)
                )
                .is_err());
            let mut reader = Reader::new(&signature);
            reader.string()?;
            assert!(ed
                .verify(
                    HostKeyAlg::Ed25519,
                    b"",
                    &blob(b"ssh-ed25519", reader.string()?),
                )
                .is_err());
        }
        Ok(())
    }

    fn ec_key(nid: Nid) -> Result<PKey<Private>> {
        openssl::init();
        let mut context = PkeyCtx::new_id(Id::EC)?;
        context.keygen_init()?;
        context.set_ec_paramgen_curve_nid(nid)?;
        Ok(context.keygen()?)
    }

    #[test]
    fn rsa_signatures_and_blob_validation() -> Result<()> {
        let pair = HostKeyPair::generate_rsa(2048)?;
        let public = pair.public_key();
        for &alg in pair.algorithms() {
            let signature = pair.sign(alg, b"exchange hash")?;
            public.verify(alg, b"exchange hash", &signature)?;
            assert!(public.verify(alg, b"tampered", &signature).is_err());
            let other = if alg == HostKeyAlg::RsaSha512 {
                HostKeyAlg::RsaSha256
            } else {
                HostKeyAlg::RsaSha512
            };
            assert!(public.verify(other, b"exchange hash", &signature).is_err());
            assert!(public
                .verify(HostKeyAlg::EcdsaNistp256, b"exchange hash", &signature)
                .is_err());
            let mut reader = Reader::new(&signature);
            reader.string()?;
            let raw = reader.string()?;
            let mut short = Writer::new();
            short.string(alg.name().as_bytes()).string(&raw[1..]);
            assert!(public
                .verify(alg, b"exchange hash", &short.into_inner())
                .is_err());
        }
        assert_eq!(
            openssl::base64::decode_block(&public.to_base64())?,
            public.blob()
        );
        let mut trailing = public.blob().to_vec();
        trailing.push(0);
        assert!(PublicKey::from_blob(&trailing).is_err());
        let mut blob = Writer::new();
        blob.string(b"ssh-rsa")
            .mpint_unsigned(&[1, 0, 1])
            .mpint_unsigned(&[0xff; 128]);
        assert!(PublicKey::from_blob(&blob.into_inner()).is_err());
        assert!(HostKeyPair::generate_rsa(1024).is_err());
        Ok(())
    }

    #[test]
    fn pem_formats_and_key_types() -> Result<()> {
        let key = HostKeyPair::generate_rsa(2048)?.key;
        let pkcs1 = key.rsa()?.private_key_to_pem()?;
        for pem in [pkcs1, key.private_key_to_pem_pkcs8()?] {
            let pair = HostKeyPair::from_pem(&pem)?;
            pair.public_key().verify(
                HostKeyAlg::RsaSha256,
                b"test",
                &pair.sign(HostKeyAlg::RsaSha256, b"test")?,
            )?;
        }
        // Import a tiny fixture instead of generating an unapproved-size key.
        let small = Rsa::from_private_components(
            BigNum::from_u32(3233)?,
            BigNum::from_u32(17)?,
            BigNum::from_u32(2753)?,
            BigNum::from_u32(61)?,
            BigNum::from_u32(53)?,
            BigNum::from_u32(53)?,
            BigNum::from_u32(49)?,
            BigNum::from_u32(38)?,
        )?
        .private_key_to_pem()?;
        assert!(HostKeyPair::from_pem(&small).is_err());
        let ec = ec_key(Nid::X9_62_PRIME256V1)?;
        let pair = HostKeyPair::from_pem(&ec.private_key_to_pem_pkcs8()?)?;
        assert_eq!(pair.algorithms(), [HostKeyAlg::EcdsaNistp256]);
        let p384 = ec_key(Nid::SECP384R1)?;
        let sec1 = p384.ec_key()?.private_key_to_pem()?;
        for pem in [sec1, p384.private_key_to_pem_pkcs8()?] {
            let pair = HostKeyPair::from_pem(&pem)?;
            pair.public_key().verify(
                HostKeyAlg::EcdsaNistp384,
                b"test",
                &pair.sign(HostKeyAlg::EcdsaNistp384, b"test")?,
            )?;
        }
        let p521 = ec_key(Nid::SECP521R1)?;
        assert!(HostKeyPair::from_pem(&p521.private_key_to_pem_pkcs8()?).is_err());
        Ok(())
    }

    #[test]
    fn ecdsa_host_keys_sign_rfc5656_signatures() -> Result<()> {
        for (alg, curve_id, point_length) in [
            (HostKeyAlg::EcdsaNistp384, b"nistp384".as_slice(), 97),
            (HostKeyAlg::EcdsaNistp256, b"nistp256".as_slice(), 65),
        ] {
            let pair = HostKeyPair::generate_ecdsa(alg)?;
            assert_eq!(pair.algorithms(), [alg]);
            let public = pair.public_key();
            assert_eq!(public.key_type(), alg.name());
            let mut reader = Reader::new(public.blob());
            assert_eq!(reader.string()?, alg.name().as_bytes());
            assert_eq!(reader.string()?, curve_id);
            let point = reader.string()?;
            assert_eq!((point.len(), point[0]), (point_length, 4));
            reader.finish()?;

            // ECDSA signatures vary; repeat so that r and s cover values with
            // and without the high bit set (which needs an mpint zero prefix).
            for message in 0u8..64 {
                let signature = pair.sign(alg, &[message])?;
                public.verify(alg, &[message], &signature)?;
                assert!(public.verify(alg, &[message, 0], &signature).is_err());
            }
            for other in [
                HostKeyAlg::RsaSha512,
                HostKeyAlg::RsaSha256,
                HostKeyAlg::Ed25519,
                if alg == HostKeyAlg::EcdsaNistp384 {
                    HostKeyAlg::EcdsaNistp256
                } else {
                    HostKeyAlg::EcdsaNistp384
                },
            ] {
                assert!(matches!(
                    pair.sign(other, b"hash"),
                    Err(Error::Crypto("signature algorithm does not match key"))
                ));
            }
        }
        let rsa = HostKeyPair::generate_rsa(2048)?;
        assert!(rsa.sign(HostKeyAlg::EcdsaNistp384, b"hash").is_err());
        for alg in [
            HostKeyAlg::RsaSha512,
            HostKeyAlg::RsaSha256,
            HostKeyAlg::Ed25519,
        ] {
            assert!(HostKeyPair::generate_ecdsa(alg).is_err());
        }
        Ok(())
    }

    #[test]
    fn encrypted_pem_keys_are_rejected_without_prompting() -> Result<()> {
        use openssl::symm::Cipher;
        use std::{
            io::Read,
            process::{Child, Command, Stdio},
            thread,
            time::{Duration, Instant},
        };

        const CHILD_ENV: &str = "TUNNELS_SSH_ENCRYPTED_PEM_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            let key = HostKeyPair::generate_rsa(2048)?.key;
            // MD5(b"12345678"): the legacy PEM key for an empty password and this salt.
            // Avoid fetching MD5 just to create a fixture under FIPS-only providers.
            let legacy_key = [
                0x25, 0xd5, 0x5a, 0xd2, 0x83, 0xaa, 0x40, 0x0a, 0xf4, 0x64, 0xc7, 0x6d, 0x71, 0x3c,
                0x07, 0xad,
            ];
            let encrypted = openssl::symm::encrypt(
                Cipher::aes_128_cbc(),
                &legacy_key,
                Some(b"1234567812345678"),
                &key.rsa()?.private_key_to_der()?,
            )?;
            let base64 = openssl::base64::encode_block(&encrypted);
            let mut pkcs1 = b"-----BEGIN RSA PRIVATE KEY-----\n\
                Proc-Type: 4,ENCRYPTED\n\
                DEK-Info: AES-128-CBC,31323334353637383132333435363738\n\n"
                .to_vec();
            for line in base64.as_bytes().chunks(64) {
                pkcs1.extend_from_slice(line);
                pkcs1.push(b'\n');
            }
            pkcs1.extend_from_slice(b"-----END RSA PRIVATE KEY-----\n");
            let mut pems = vec![pkcs1];
            for password in [b"test passphrase".as_slice(), b""] {
                pems.push(
                    key.private_key_to_pem_pkcs8_passphrase(Cipher::aes_256_cbc(), password)?,
                );
            }
            for pem in pems {
                assert!(matches!(
                    HostKeyPair::from_pem(&pem),
                    Err(Error::Crypto("encrypted private keys are unsupported"))
                ));
            }
            return Ok(());
        }

        // Bound even the old console-password path, and reap the child on failure.
        struct PemChild(Child);
        impl Drop for PemChild {
            fn drop(&mut self) {
                self.0.kill().ok();
                self.0.wait().ok();
            }
        }

        const OUTPUT_LIMIT: u64 = 4096;
        fn read_output(stream: impl Read) -> std::io::Result<Vec<u8>> {
            let mut output = Vec::new();
            stream.take(OUTPUT_LIMIT + 1).read_to_end(&mut output)?;
            Ok(output)
        }

        thread::scope(|scope| {
            let mut child = PemChild(
                Command::new(std::env::current_exe()?)
                    .args([
                        "--exact",
                        "crypto::hostkey::tests::encrypted_pem_keys_are_rejected_without_prompting",
                        "--nocapture",
                    ])
                    .env(CHILD_ENV, "1")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()?,
            );
            // Drain both pipes concurrently with bounded capture, including on failure.
            let stdout = child.0.stdout.take().expect("piped child stdout");
            let stderr = child.0.stderr.take().expect("piped child stderr");
            let stdout_reader = scope.spawn(move || read_output(stdout));
            let stderr_reader = scope.spawn(move || read_output(stderr));
            let deadline = Instant::now() + Duration::from_secs(30);
            let status = loop {
                if let Some(status) = child.0.try_wait()? {
                    break status;
                }
                assert!(Instant::now() < deadline, "encrypted PEM child timed out");
                thread::sleep(Duration::from_millis(10));
            };
            let stdout = stdout_reader.join().expect("child stdout reader")?;
            let stderr = stderr_reader.join().expect("child stderr reader")?;
            let within_limit = stdout.len() as u64 <= OUTPUT_LIMIT;
            let stdout = String::from_utf8_lossy(&stdout);
            let summaries: Vec<_> = stdout
                .lines()
                .filter(|line| line.starts_with("test result:"))
                .collect();
            assert!(
                status.success()
                    && stderr.is_empty()
                    && within_limit
                    && summaries.len() == 1
                    && summaries[0].starts_with(
                        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; "
                    ),
                "encrypted PEM child {status}: expected exactly one passing test and no stderr"
            );
            Ok(())
        })
    }

    #[test]
    fn ecdsa_signatures_and_invalid_components() -> Result<()> {
        for (alg, nid, id, digest) in [
            (
                HostKeyAlg::EcdsaNistp256,
                Nid::X9_62_PRIME256V1,
                "nistp256",
                MessageDigest::sha256(),
            ),
            (
                HostKeyAlg::EcdsaNistp384,
                Nid::SECP384R1,
                "nistp384",
                MessageDigest::sha384(),
            ),
        ] {
            let key = ec_key(nid)?;
            let ec = key.ec_key()?;
            let mut context = BigNumContext::new()?;
            let point = ec.public_key().to_bytes(
                ec.group(),
                PointConversionForm::UNCOMPRESSED,
                &mut context,
            )?;
            let mut blob = Writer::new();
            blob.string(alg.key_type().as_bytes())
                .string(id.as_bytes())
                .string(&point);
            let public = PublicKey::from_blob(&blob.into_inner())?;
            let mut signer = Signer::new(digest, &key)?;
            signer.update(b"exchange hash")?;
            let signature = EcdsaSig::from_der(&signer.sign_to_vec()?)?;
            let mut components = Writer::new();
            components
                .mpint_unsigned(&signature.r().to_vec())
                .mpint_unsigned(&signature.s().to_vec());
            let mut encoded = Writer::new();
            encoded
                .string(alg.name().as_bytes())
                .string(components.as_slice());
            public.verify(alg, b"exchange hash", encoded.as_slice())?;
            assert!(public.verify(alg, b"tampered", encoded.as_slice()).is_err());
            for r in [vec![], vec![0x80], vec![0]] {
                let mut components = Writer::new();
                components
                    .string(&r)
                    .mpint_unsigned(&signature.s().to_vec());
                let mut encoded = Writer::new();
                encoded
                    .string(alg.name().as_bytes())
                    .string(components.as_slice());
                assert!(public
                    .verify(alg, b"exchange hash", encoded.as_slice())
                    .is_err());
            }
            let out_of_range = vec![0xff; (point.len() - 1) / 2];
            for (r, s) in [
                (out_of_range.clone(), signature.s().to_vec()),
                (signature.r().to_vec(), out_of_range),
            ] {
                let mut components = Writer::new();
                components.mpint_unsigned(&r).mpint_unsigned(&s);
                let mut encoded = Writer::new();
                encoded
                    .string(alg.name().as_bytes())
                    .string(components.as_slice());
                assert!(public
                    .verify(alg, b"exchange hash", encoded.as_slice())
                    .is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn malformed_public_keys_and_signature_trailing_data() -> Result<()> {
        let pair = HostKeyPair::generate_rsa(2048)?;
        let public = pair.public_key();
        let rsa = pair.key.rsa()?;
        for exponent in [vec![], vec![1], vec![2], vec![4], vec![0x80], vec![0, 3]] {
            let mut blob = Writer::new();
            blob.string(b"ssh-rsa")
                .string(&exponent)
                .mpint_unsigned(&rsa.n().to_vec());
            assert!(PublicKey::from_blob(blob.as_slice()).is_err());
        }
        let mut oversized = Writer::new();
        oversized
            .string(b"ssh-rsa")
            .mpint_unsigned(&[3])
            .mpint_unsigned(&vec![1; 2049]);
        assert!(PublicKey::from_blob(oversized.as_slice()).is_err());
        let mut signature = pair.sign(HostKeyAlg::RsaSha512, b"hash")?;
        signature.push(0);
        assert!(public
            .verify(HostKeyAlg::RsaSha512, b"hash", &signature)
            .is_err());
        let mut wrong_curve = Writer::new();
        wrong_curve
            .string(b"ecdsa-sha2-nistp384")
            .string(b"nistp256")
            .string(&[4; 97]);
        assert!(PublicKey::from_blob(wrong_curve.as_slice()).is_err());
        Ok(())
    }
}
