// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Key exchange methods: ECDH over NIST P-256/P-384 (RFC 5656) and
//! finite-field Diffie-Hellman groups 14/16 (RFC 8268, RFC 3526).
//!
//! ECDH generation/agreement use EVP_PKEY through `PkeyCtx` and `Deriver`.
//! DH uses OpenSSL 3 EVP_PKEY named groups modp_2048/modp_4096 (never
//! RFC 7919 ffdhe), component export/import and public_check through `ossl`.
//! Fetches use the default library context and NULL properties, preserving
//! provider configuration. Legacy EC APIs only import/export/validate
//! points. DH secrets are padded unsigned integers; SSH mpint encoding
//! strips leading zeroes identically for the exchange hash and SSHKDF.

use super::{
    hash::HashAlg,
    ossl::{DhGroup, DhKey},
    secret::Secret,
};
use crate::error::{Error, Result};
use crate::wire::Writer;
use openssl::{
    bn::{BigNum, BigNumContext},
    derive::Deriver,
    ec::{EcGroup, EcKey, EcPoint, PointConversionForm},
    nid::Nid,
    pkey::{Id, PKey, Private, Public},
    pkey_ctx::PkeyCtx,
};
use std::cmp::Ordering;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KexAlg {
    EcdhNistp384,
    EcdhNistp256,
    DhGroup16Sha512,
    DhGroup14Sha256,
}

impl KexAlg {
    /// Supported methods in default preference order.
    pub const ALL: &'static [KexAlg] = &[
        KexAlg::EcdhNistp384,
        KexAlg::EcdhNistp256,
        KexAlg::DhGroup16Sha512,
        KexAlg::DhGroup14Sha256,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::EcdhNistp384 => "ecdh-sha2-nistp384",
            Self::EcdhNistp256 => "ecdh-sha2-nistp256",
            Self::DhGroup16Sha512 => "diffie-hellman-group16-sha512",
            Self::DhGroup14Sha256 => "diffie-hellman-group14-sha256",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|alg| alg.name() == name)
    }

    pub fn hash(self) -> HashAlg {
        match self {
            Self::EcdhNistp384 => HashAlg::Sha384,
            Self::DhGroup16Sha512 => HashAlg::Sha512,
            Self::EcdhNistp256 | Self::DhGroup14Sha256 => HashAlg::Sha256,
        }
    }

    /// True for ECDH methods (public values are encoded as `string`),
    /// false for DH methods (public values are encoded as `mpint`).
    pub fn is_ecdh(self) -> bool {
        matches!(self, Self::EcdhNistp384 | Self::EcdhNistp256)
    }

    /// Generates a fresh ephemeral key pair using OpenSSL.
    pub fn start(self) -> Result<KexEphemeral> {
        openssl::init();
        let (private, public) = if self.is_ecdh() {
            let mut context = PkeyCtx::new_id(Id::EC)?;
            context.keygen_init()?;
            context.set_ec_paramgen_curve_nid(curve(self)?)?;
            let key = context.keygen()?;
            let ec = key.ec_key()?;
            let mut context = BigNumContext::new()?;
            let public = ec.public_key().to_bytes(
                ec.group(),
                PointConversionForm::UNCOMPRESSED,
                &mut context,
            )?;
            (EphemeralKey::Ec(key), public)
        } else {
            let group = match self {
                Self::DhGroup14Sha256 => DhGroup::Modp2048,
                Self::DhGroup16Sha512 => DhGroup::Modp4096,
                _ => return Err(Error::Crypto("invalid DH group")),
            };
            let key = DhKey::generate(group)?;
            let public = key.public_value()?;
            (EphemeralKey::Dh(key), public)
        };
        Ok(KexEphemeral {
            alg: self,
            private,
            public,
        })
    }
}

enum EphemeralKey {
    Ec(PKey<Private>),
    Dh(DhKey),
}

/// One side's ephemeral key-exchange state. Private material is held by
/// OpenSSL objects and dropped with this value.
pub struct KexEphemeral {
    alg: KexAlg,
    private: EphemeralKey,
    public: Vec<u8>,
}

impl KexEphemeral {
    pub fn alg(&self) -> KexAlg {
        self.alg
    }

    /// Our public value as it appears on the wire: the SEC1 uncompressed
    /// point for ECDH (`Q_C`/`Q_S`, encode with `Writer::string`), or the
    /// unsigned big-endian integer for DH (`e`/`f`, encode with
    /// `Writer::mpint_unsigned`).
    pub fn public_value(&self) -> &[u8] {
        &self.public
    }

    /// Validates the peer's public value (ECDH: a valid point on the curve,
    /// not the point at infinity; DH: `1 < f < p-1`) and computes the shared
    /// secret `K` as unsigned big-endian bytes.
    pub fn compute_shared_secret(&self, peer_public: &[u8]) -> Result<Secret> {
        match &self.private {
            EphemeralKey::Ec(key) => {
                let peer = PKey::from_ec_key(parse_ec_public(curve(self.alg)?, peer_public)?)?;
                let mut deriver = Deriver::new(key)?;
                deriver.set_peer(&peer)?;
                Ok(Secret::new(deriver.derive_to_vec()?))
            }
            EphemeralKey::Dh(key) => {
                let prime = key.prime()?;
                if peer_public.len() > prime.len() + 1 {
                    return Err(Error::Protocol("DH public value too large"));
                }
                let peer = BigNum::from_slice(peer_public)?;
                let one = BigNum::from_u32(1)?;
                let mut upper = BigNum::from_slice(&prime)?;
                upper.sub_word(1)?;
                if peer.ucmp(&one) != Ordering::Greater || peer.ucmp(&upper) != Ordering::Less {
                    return Err(Error::Protocol("invalid DH public value"));
                }
                key.derive(peer_public)
            }
        }
    }
}

fn curve(alg: KexAlg) -> Result<Nid> {
    match alg {
        KexAlg::EcdhNistp256 => Ok(Nid::X9_62_PRIME256V1),
        KexAlg::EcdhNistp384 => Ok(Nid::SECP384R1),
        _ => Err(Error::Crypto("not an ECDH algorithm")),
    }
}

pub(super) fn parse_ec_public(curve: Nid, encoded: &[u8]) -> Result<EcKey<Public>> {
    let length = match curve {
        Nid::X9_62_PRIME256V1 => 65,
        Nid::SECP384R1 => 97,
        _ => return Err(Error::Crypto("unsupported curve")),
    };
    if encoded.len() != length || encoded.first() != Some(&4) {
        return Err(Error::Protocol("invalid uncompressed EC point"));
    }
    let group = EcGroup::from_curve_name(curve)?;
    let mut context = BigNumContext::new()?;
    let point = EcPoint::from_bytes(&group, encoded, &mut context)
        .map_err(|_| Error::Protocol("invalid EC point"))?;
    if point.is_infinity(&group) || !point.is_on_curve(&group, &mut context)? {
        return Err(Error::Protocol("invalid EC point"));
    }
    let key = EcKey::from_public_key(&group, &point)?;
    key.check_key()
        .map_err(|_| Error::Protocol("invalid EC public key"))?;
    Ok(key)
}

/// Inputs to the exchange hash `H` (RFC 4253 section 8, RFC 5656 section 4).
pub struct ExchangeHashInput<'a> {
    /// Client identification string without CR LF.
    pub client_version: &'a [u8],
    /// Server identification string without CR LF.
    pub server_version: &'a [u8],
    /// Client SSH_MSG_KEXINIT payload, including the message number.
    pub client_kexinit: &'a [u8],
    /// Server SSH_MSG_KEXINIT payload, including the message number.
    pub server_kexinit: &'a [u8],
    /// Server public host key blob `K_S`.
    pub host_key_blob: &'a [u8],
    /// `e` / `Q_C` as returned by `public_value` (unsigned bytes for DH).
    pub client_public: &'a [u8],
    /// `f` / `Q_S` as returned by `public_value` (unsigned bytes for DH).
    pub server_public: &'a [u8],
    pub shared_secret: &'a Secret,
}

/// Computes `H`, encoding the public values as `string` for ECDH or
/// `mpint` for DH, and `K` as `mpint`.
pub fn exchange_hash(alg: KexAlg, input: &ExchangeHashInput<'_>) -> Result<Vec<u8>> {
    let strings = [
        input.client_version,
        input.server_version,
        input.client_kexinit,
        input.server_kexinit,
        input.host_key_blob,
    ];
    if strings
        .iter()
        .copied()
        .chain([
            input.client_public,
            input.server_public,
            input.shared_secret.as_bytes(),
        ])
        .any(|value| value.len() >= u32::MAX as usize)
    {
        return Err(Error::Protocol("exchange hash input too large"));
    }
    let mut writer = Writer::new();
    for value in strings {
        writer.string(value);
    }
    if alg.is_ecdh() {
        writer
            .string(input.client_public)
            .string(input.server_public);
    } else {
        writer
            .mpint_unsigned(input.client_public)
            .mpint_unsigned(input.server_public);
    }
    writer.mpint_unsigned(input.shared_secret.as_bytes());
    let encoded = Secret::new(writer.into_inner());
    alg.hash().digest(&[encoded.as_bytes()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchanges_and_hashes_agree() -> Result<()> {
        for &alg in KexAlg::ALL {
            let client = alg.start()?;
            let server = alg.start()?;
            let client_secret = client.compute_shared_secret(server.public_value())?;
            let server_secret = server.compute_shared_secret(client.public_value())?;
            assert!(crate::crypto::constant_time_eq(
                client_secret.as_bytes(),
                server_secret.as_bytes()
            ));
            let hash = |shared_secret| {
                exchange_hash(
                    alg,
                    &ExchangeHashInput {
                        client_version: b"SSH-2.0-client",
                        server_version: b"SSH-2.0-server",
                        client_kexinit: b"\x14client",
                        server_kexinit: b"\x14server",
                        host_key_blob: b"host key",
                        client_public: client.public_value(),
                        server_public: server.public_value(),
                        shared_secret,
                    },
                )
            };
            assert_eq!(hash(&client_secret)?, hash(&server_secret)?);
        }
        Ok(())
    }

    #[test]
    fn dh_named_groups_are_rfc3526_not_rfc7919() -> Result<()> {
        for (alg, expected, other_group) in [
            (
                KexAlg::DhGroup14Sha256,
                BigNum::get_rfc3526_prime_2048()?,
                DhGroup::Ffdhe2048,
            ),
            (
                KexAlg::DhGroup16Sha512,
                BigNum::get_rfc3526_prime_4096()?,
                DhGroup::Ffdhe4096,
            ),
        ] {
            let ephemeral = alg.start()?;
            let key = match &ephemeral.private {
                EphemeralKey::Dh(key) => key,
                _ => return Err(Error::Crypto("expected DH key")),
            };
            assert_eq!(
                (key.prime()?, key.generator()?),
                (expected.to_vec(), vec![2])
            );
            assert_ne!(key.prime()?, DhKey::generate(other_group)?.prime()?);
        }
        Ok(())
    }

    #[test]
    fn dh_padding_does_not_change_exchange_hash_or_kdf() -> Result<()> {
        let secret = Secret::new(vec![0x80; 256]);
        let mut padded = Secret::new(vec![0; 258]);
        padded.as_mut_bytes()[2..].copy_from_slice(secret.as_bytes());
        for alg in [KexAlg::DhGroup14Sha256, KexAlg::DhGroup16Sha512] {
            let hash = |shared_secret| {
                exchange_hash(
                    alg,
                    &ExchangeHashInput {
                        client_version: b"SSH-2.0-client",
                        server_version: b"SSH-2.0-server",
                        client_kexinit: b"\x14client",
                        server_kexinit: b"\x14server",
                        host_key_blob: b"host key",
                        client_public: &[2],
                        server_public: &[4],
                        shared_secret,
                    },
                )
            };
            let h = hash(&secret)?;
            assert_eq!(h, hash(&padded)?);
            assert_eq!(
                crate::crypto::kdf::derive_key(alg.hash(), &secret, &h, b'C', &h, 80)?.as_bytes(),
                crate::crypto::kdf::derive_key(alg.hash(), &padded, &h, b'C', &h, 80)?.as_bytes(),
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_points() -> Result<()> {
        for alg in [KexAlg::EcdhNistp256, KexAlg::EcdhNistp384] {
            let key = alg.start()?;
            let mut off_curve = vec![0; key.public_value().len()];
            off_curve[0] = 4;
            let mut compressed = key.public_value()[..(key.public_value().len() + 1) / 2].to_vec();
            compressed[0] = 2;
            for value in [
                vec![],
                vec![0],
                off_curve,
                compressed,
                key.public_value()[1..].to_vec(),
            ] {
                assert!(key.compute_shared_secret(&value).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn rejects_dh_boundaries() -> Result<()> {
        for alg in [KexAlg::DhGroup14Sha256, KexAlg::DhGroup16Sha512] {
            let key = alg.start()?;
            let prime = match &key.private {
                EphemeralKey::Dh(key) => BigNum::from_slice(&key.prime()?)?,
                _ => return Err(Error::Crypto("expected DH key")),
            };
            let mut below = prime.to_owned()?;
            below.sub_word(1)?;
            let mut above = prime.to_owned()?;
            above.add_word(1)?;
            for value in [
                vec![],
                vec![0],
                vec![1],
                below.to_vec(),
                prime.to_vec(),
                above.to_vec(),
            ] {
                assert!(key.compute_shared_secret(&value).is_err());
            }
        }
        Ok(())
    }
}
