// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Packet ciphers and MACs (RFC 4253 section 6, RFC 4344, RFC 5647 as
//! profiled by "aes256-gcm@openssh.com", RFC 6668 and the OpenSSH
//! encrypt-then-MAC variants).

use super::secret::Secret;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CipherAlg {
    Aes256Gcm,
    Aes256Ctr,
}

impl CipherAlg {
    pub const ALL: &'static [CipherAlg] = &[CipherAlg::Aes256Gcm, CipherAlg::Aes256Ctr];

    pub fn name(self) -> &'static str {
        match self {
            Self::Aes256Gcm => "aes256-gcm@openssh.com",
            Self::Aes256Ctr => "aes256-ctr",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|alg| alg.name() == name)
    }

    pub fn key_len(self) -> usize {
        32
    }

    /// Number of IV bytes to derive with the KDF.
    pub fn iv_len(self) -> usize {
        match self {
            Self::Aes256Gcm => 12,
            Self::Aes256Ctr => 16,
        }
    }

    /// AEAD ciphers authenticate packets themselves; no MAC is used.
    pub fn is_aead(self) -> bool {
        self == Self::Aes256Gcm
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacAlg {
    HmacSha512Etm,
    HmacSha256Etm,
    HmacSha512,
    HmacSha256,
}

impl MacAlg {
    pub const ALL: &'static [MacAlg] = &[
        MacAlg::HmacSha512Etm,
        MacAlg::HmacSha256Etm,
        MacAlg::HmacSha512,
        MacAlg::HmacSha256,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::HmacSha512Etm => "hmac-sha2-512-etm@openssh.com",
            Self::HmacSha256Etm => "hmac-sha2-256-etm@openssh.com",
            Self::HmacSha512 => "hmac-sha2-512",
            Self::HmacSha256 => "hmac-sha2-256",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|alg| alg.name() == name)
    }

    pub fn key_len(self) -> usize {
        self.mac_len()
    }

    pub fn mac_len(self) -> usize {
        match self {
            Self::HmacSha512Etm | Self::HmacSha512 => 64,
            Self::HmacSha256Etm | Self::HmacSha256 => 32,
        }
    }

    pub fn is_etm(self) -> bool {
        matches!(self, Self::HmacSha512Etm | Self::HmacSha256Etm)
    }
}

/// Keys for one direction of the connection, derived after key exchange.
pub struct DirectionKeys {
    pub cipher: CipherAlg,
    /// `None` when `cipher` is an AEAD.
    pub mac: Option<MacAlg>,
    pub iv: Secret,
    pub key: Secret,
    /// `None` when `cipher` is an AEAD.
    pub mac_key: Option<Secret>,
}
