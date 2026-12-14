// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Cryptographic building blocks. All primitives (hashes, HMAC, AES, RSA,
//! ECDSA, ECDH, finite-field DH, randomness) come from OpenSSL; this module
//! only implements SSH-specific encodings and protocol compositions.
//! OpenSSL >= 3.0 is required: SSHKDF uses EVP_KDF and RFC 3526 DH uses
//! named-group EVP_PKEY generation/import/agreement through `ossl`.
//! Fetches preserve the default library context and configured properties;
//! no providers are loaded and no FIPS certification is claimed.

pub mod cipher;
pub mod hash;
pub mod hostkey;
pub mod kdf;
pub mod kex;
mod ossl;
pub mod secret;

use crate::error::Result;

/// Fills `buf` with cryptographically secure random bytes from OpenSSL.
pub fn random_bytes(buf: &mut [u8]) -> Result<()> {
    openssl::rand::rand_bytes(buf)?;
    Ok(())
}

/// Constant-time equality for equal-length inputs. Returns false when the
/// lengths differ (lengths are not secret).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && openssl::memcmp::eq(a, b)
}
