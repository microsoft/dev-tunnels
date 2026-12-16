// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Narrow OpenSSL 3 provider boundary for EVP_KDF SSHKDF and named-group
//! EVP_PKEY DH. All fetches use the default library context and NULL
//! properties: configuration, including fips=yes, is never overridden.
//!
//! Every allocation has a single RAII owner, including partially written
//! outputs on error. OSSL_PARAM arrays are terminated; their backing bytes
//! remain live until each synchronous call returns. Input parameters are
//! read-only despite OpenSSL's mutable C signatures. Private keys never
//! leave EVP_PKEY; derived bytes are written directly into cleansed Secret
//! allocations. Only public integers cross the BN boundary.
//!
//! Missing openssl-sys 0.9.112 declarations below follow the OpenSSL 3.0
//! public headers evp.h and params.h. No provider is loaded here and no
//! non-provider fallback is permitted. This is not a FIPS certification.

#![allow(unsafe_code)]

use super::{hash::HashAlg, secret::Secret};
use crate::error::{Error, Result};
use openssl::error::ErrorStack;
use openssl_sys as ffi;
use std::{
    ffi::{c_char, c_int},
    ptr,
};

extern "C" {
    // OpenSSL 3.0 include/openssl/evp.h.
    fn EVP_PKEY_CTX_new_from_pkey(
        libctx: *mut ffi::OSSL_LIB_CTX,
        pkey: *mut ffi::EVP_PKEY,
        propquery: *const c_char,
    ) -> *mut ffi::EVP_PKEY_CTX;
    // OpenSSL 3.0 include/openssl/params.h.
    fn OSSL_PARAM_construct_utf8_string(
        key: *const c_char,
        buf: *mut c_char,
        bsize: usize,
    ) -> ffi::OSSL_PARAM;
    fn OSSL_PARAM_construct_BN(key: *const c_char, buf: *mut u8, bsize: usize) -> ffi::OSSL_PARAM;
}

fn check(status: c_int) -> Result<()> {
    if status > 0 {
        Ok(())
    } else {
        Err(ErrorStack::get().into())
    }
}

// Each free function accepts NULL. Keeping NULL owners for out-parameters
// also frees an object if OpenSSL assigns it before returning an error.
macro_rules! owner {
    ($name:ident, $ty:ty, $free:ident) => {
        struct $name(*mut $ty);

        impl $name {
            fn checked(self) -> Result<Self> {
                if self.0.is_null() {
                    Err(ErrorStack::get().into())
                } else {
                    Ok(self)
                }
            }
        }

        impl Drop for $name {
            fn drop(&mut self) {
                // SAFETY: this owner holds its sole OpenSSL reference, or NULL;
                // the matching free releases it exactly once.
                unsafe { ffi::$free(self.0) };
            }
        }
    };
}

owner!(Kdf, ffi::EVP_KDF, EVP_KDF_free);
owner!(KdfCtx, ffi::EVP_KDF_CTX, EVP_KDF_CTX_free);
owner!(PkeyCtx, ffi::EVP_PKEY_CTX, EVP_PKEY_CTX_free);
owner!(Pkey, ffi::EVP_PKEY, EVP_PKEY_free);
owner!(Bn, ffi::BIGNUM, BN_free);

fn secret_buffer(len: usize) -> Result<Secret> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| Error::Crypto("key material too large"))?;
    bytes.resize(len, 0);
    Ok(Secret::new(bytes))
}

/// `encoded_key` includes the four-byte SSH mpint length and sign padding.
pub(super) fn sshkdf(
    hash: HashAlg,
    encoded_key: &Secret,
    exchange_hash: &[u8],
    letter: u8,
    session_id: &[u8],
    len: usize,
) -> Result<Secret> {
    if !(b'A'..=b'F').contains(&letter) {
        return Err(Error::Crypto("invalid SSHKDF key type"));
    }
    openssl::init();
    let digest: &[u8] = match hash {
        HashAlg::Sha256 => b"SHA256\0",
        HashAlg::Sha384 => b"SHA384\0",
        HashAlg::Sha512 => b"SHA512\0",
    };
    let mut key_type = [letter, 0];
    // OpenSSL rejects a zero-length derivation. Derive and cleanse one
    // byte even for an empty SSH key, so provider failures still propagate.
    let mut output = secret_buffer(len.max(1))?;
    // SAFETY: all names are NUL-terminated static strings. Every input
    // buffer outlives the terminated params array and derive call; setters
    // only read/copy input buffers. output is uniquely writable for its
    // advertised length. RAII owns the fetched algorithm and context.
    unsafe {
        let kdf = Kdf(ffi::EVP_KDF_fetch(
            ptr::null_mut(),
            b"SSHKDF\0".as_ptr().cast(),
            ptr::null(),
        ))
        .checked()?;
        let ctx = KdfCtx(ffi::EVP_KDF_CTX_new(kdf.0)).checked()?;
        let params = [
            OSSL_PARAM_construct_utf8_string(
                b"digest\0".as_ptr().cast(),
                digest.as_ptr() as *mut c_char,
                digest.len() - 1,
            ),
            ffi::OSSL_PARAM_construct_octet_string(
                b"key\0".as_ptr().cast(),
                encoded_key.as_bytes().as_ptr() as *mut _,
                encoded_key.len(),
            ),
            ffi::OSSL_PARAM_construct_octet_string(
                b"xcghash\0".as_ptr().cast(),
                exchange_hash.as_ptr() as *mut _,
                exchange_hash.len(),
            ),
            ffi::OSSL_PARAM_construct_octet_string(
                b"session_id\0".as_ptr().cast(),
                session_id.as_ptr() as *mut _,
                session_id.len(),
            ),
            OSSL_PARAM_construct_utf8_string(
                b"type\0".as_ptr().cast(),
                key_type.as_mut_ptr().cast(),
                1,
            ),
            ffi::OSSL_PARAM_construct_end(),
        ];
        check(ffi::EVP_KDF_derive(
            ctx.0,
            output.as_mut_bytes().as_mut_ptr(),
            output.len(),
            params.as_ptr(),
        ))?;
    }
    if len == 0 {
        Ok(Secret::new(Vec::new()))
    } else {
        Ok(output)
    }
}

#[derive(Clone, Copy)]
pub(super) enum DhGroup {
    Modp2048,
    Modp4096,
    #[cfg(test)]
    Ffdhe2048,
    #[cfg(test)]
    Ffdhe4096,
}

impl DhGroup {
    fn name(self) -> &'static [u8] {
        match self {
            Self::Modp2048 => b"modp_2048\0",
            Self::Modp4096 => b"modp_4096\0",
            #[cfg(test)]
            Self::Ffdhe2048 => b"ffdhe2048\0",
            #[cfg(test)]
            Self::Ffdhe4096 => b"ffdhe4096\0",
        }
    }
}

/// Immutable provider-owned DH key. Each operation creates a fresh context.
pub(super) struct DhKey {
    key: Pkey,
    group: DhGroup,
}

// SAFETY: EVP_PKEY supports cross-thread ownership; no context or borrowed
// parameter storage is retained in this object.
unsafe impl Send for DhKey {}
// SAFETY: the key is immutable after publication. Concurrent operations only
// read it and use independently owned EVP_PKEY_CTX and output allocations.
unsafe impl Sync for DhKey {}

impl DhKey {
    pub(super) fn generate(group: DhGroup) -> Result<Self> {
        openssl::init();
        // SAFETY: static, NUL-terminated names and a terminated input-only
        // params array live through set_params. ctx and the initially NULL
        // output key are owned immediately, including on failure.
        unsafe {
            let ctx = PkeyCtx(ffi::EVP_PKEY_CTX_new_from_name(
                ptr::null_mut(),
                b"DH\0".as_ptr().cast(),
                ptr::null(),
            ))
            .checked()?;
            check(ffi::EVP_PKEY_keygen_init(ctx.0))?;
            let params = [
                OSSL_PARAM_construct_utf8_string(
                    b"group\0".as_ptr().cast(),
                    group.name().as_ptr() as *mut c_char,
                    0,
                ),
                ffi::OSSL_PARAM_construct_end(),
            ];
            check(ffi::EVP_PKEY_CTX_set_params(ctx.0, params.as_ptr()))?;
            let mut key = Pkey(ptr::null_mut());
            check(ffi::EVP_PKEY_generate(ctx.0, &mut key.0))?;
            Ok(Self {
                key: key.checked()?,
                group,
            })
        }
    }

    fn public_integer(&self, name: &'static [u8]) -> Result<Vec<u8>> {
        // SAFETY: callers supply static NUL-terminated public parameter
        // names. self owns a live key. get_bn_param allocates a public BN
        // into its RAII owner; BN_bn2bin writes exactly ceil(bits/8) bytes.
        unsafe {
            let mut bn = Bn(ptr::null_mut());
            check(ffi::EVP_PKEY_get_bn_param(
                self.key.0,
                name.as_ptr().cast(),
                &mut bn.0,
            ))?;
            let bn = bn.checked()?;
            let bits = ffi::BN_num_bits(bn.0);
            if bits < 0 {
                return Err(Error::Crypto("invalid DH parameter size"));
            }
            let mut bytes = vec![0; (bits as usize + 7) / 8];
            if ffi::BN_bn2bin(bn.0, bytes.as_mut_ptr()) as usize != bytes.len() {
                return Err(ErrorStack::get().into());
            }
            Ok(bytes)
        }
    }

    pub(super) fn public_value(&self) -> Result<Vec<u8>> {
        self.public_integer(b"pub\0")
    }

    pub(super) fn prime(&self) -> Result<Vec<u8>> {
        self.public_integer(b"p\0")
    }

    #[cfg(test)]
    pub(super) fn generator(&self) -> Result<Vec<u8>> {
        self.public_integer(b"g\0")
    }

    /// The caller checks 1 < peer < p-1 before invoking provider validation.
    pub(super) fn derive(&self, peer_public: &[u8]) -> Result<Secret> {
        // OSSL_PARAM unsigned integers use native-endian, not wire-endian,
        // bytes. This buffer contains only the peer's public integer.
        let mut public = peer_public.to_vec();
        if cfg!(target_endian = "little") {
            public.reverse();
        }
        // SAFETY: self owns a live immutable key. All input buffers and the
        // terminated params arrays live until the synchronous calls finish.
        // Imported keys and every context are owned on all error paths.
        // The size query precedes the only secret write, into a uniquely
        // writable Secret allocation; the returned length is checked.
        unsafe {
            let import = PkeyCtx(ffi::EVP_PKEY_CTX_new_from_name(
                ptr::null_mut(),
                b"DH\0".as_ptr().cast(),
                ptr::null(),
            ))
            .checked()?;
            check(ffi::EVP_PKEY_fromdata_init(import.0))?;
            let mut params = [
                OSSL_PARAM_construct_utf8_string(
                    b"group\0".as_ptr().cast(),
                    self.group.name().as_ptr() as *mut c_char,
                    0,
                ),
                OSSL_PARAM_construct_BN(
                    b"pub\0".as_ptr().cast(),
                    public.as_mut_ptr(),
                    public.len(),
                ),
                ffi::OSSL_PARAM_construct_end(),
            ];
            let mut peer = Pkey(ptr::null_mut());
            check(ffi::EVP_PKEY_fromdata(
                import.0,
                &mut peer.0,
                ffi::EVP_PKEY_PUBLIC_KEY,
                params.as_mut_ptr(),
            ))?;
            let peer = peer.checked()?;
            let validation = PkeyCtx(EVP_PKEY_CTX_new_from_pkey(
                ptr::null_mut(),
                peer.0,
                ptr::null(),
            ))
            .checked()?;
            check(ffi::EVP_PKEY_public_check(validation.0))?;
            let ctx = PkeyCtx(EVP_PKEY_CTX_new_from_pkey(
                ptr::null_mut(),
                self.key.0,
                ptr::null(),
            ))
            .checked()?;
            check(ffi::EVP_PKEY_derive_init(ctx.0))?;
            // Explicitly request fixed-width padding, independently of
            // provider defaults (EVP_KEYEXCH-DH(7)). SSH mpint encoding
            // removes these leading zeroes for both H and SSHKDF.
            let mut pad = 1;
            let params = [
                ffi::OSSL_PARAM_construct_uint(b"pad\0".as_ptr().cast(), &mut pad),
                ffi::OSSL_PARAM_construct_end(),
            ];
            check(ffi::EVP_PKEY_CTX_set_params(ctx.0, params.as_ptr()))?;
            check(ffi::EVP_PKEY_derive_set_peer(ctx.0, peer.0))?;
            let mut len = 0;
            check(ffi::EVP_PKEY_derive(ctx.0, ptr::null_mut(), &mut len))?;
            if len == 0 {
                return Err(Error::Crypto("empty DH shared secret"));
            }
            let mut secret = secret_buffer(len)?;
            check(ffi::EVP_PKEY_derive(
                ctx.0,
                secret.as_mut_bytes().as_mut_ptr(),
                &mut len,
            ))?;
            if len != secret.len() {
                return Err(Error::Crypto("unexpected padded DH secret length"));
            }
            Ok(secret)
        }
    }
}
