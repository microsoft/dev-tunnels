// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Heap buffer for secret material that is cleansed on drop.

use openssl_sys as _;

/// Secret bytes (shared secrets, derived keys). Cleansed with
/// `OPENSSL_cleanse` when dropped; `Debug` never prints the contents.
pub struct Secret(Vec<u8>);

impl Secret {
    /// Takes ownership of bytes that will be cleansed on drop.
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// Borrows the secret bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Returns the number of secret bytes.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn as_mut_bytes(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret([REDACTED])")
    }
}

impl Drop for Secret {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // openssl-sys 0.9.112 links libcrypto but does not expose this symbol.
        extern "C" {
            fn OPENSSL_cleanse(ptr: *mut std::ffi::c_void, len: usize);
        }
        if self.0.capacity() != 0 {
            // SAFETY: the Vec owns a writable allocation of capacity bytes,
            // including any spare bytes left by truncation, until Drop returns.
            unsafe {
                OPENSSL_cleanse(self.0.as_mut_ptr().cast(), self.0.capacity());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_is_redacted() {
        assert_eq!(
            format!("{:?}", Secret::new(vec![1, 2, 3])),
            "Secret([REDACTED])"
        );
    }
}
