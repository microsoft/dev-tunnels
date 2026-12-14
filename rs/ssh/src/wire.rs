// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Bounded encoding and decoding of SSH data types (RFC 4251 section 5).
//!
//! Every read checks bounds and returns `Error::Protocol` on truncated or
//! malformed input; nothing here panics on attacker-controlled data.

use crate::error::{Error, Result};

/// SSH message numbers used by this crate (RFC 4250 section 4.1, RFC 8308).
pub mod msg {
    pub const DISCONNECT: u8 = 1;
    pub const IGNORE: u8 = 2;
    pub const UNIMPLEMENTED: u8 = 3;
    pub const DEBUG: u8 = 4;
    pub const SERVICE_REQUEST: u8 = 5;
    pub const SERVICE_ACCEPT: u8 = 6;
    pub const EXT_INFO: u8 = 7;
    pub const KEXINIT: u8 = 20;
    pub const NEWKEYS: u8 = 21;
    /// SSH_MSG_KEXDH_INIT / SSH_MSG_KEX_ECDH_INIT.
    pub const KEX_ECDH_INIT: u8 = 30;
    /// SSH_MSG_KEXDH_REPLY / SSH_MSG_KEX_ECDH_REPLY.
    pub const KEX_ECDH_REPLY: u8 = 31;
    pub const USERAUTH_REQUEST: u8 = 50;
    pub const USERAUTH_FAILURE: u8 = 51;
    pub const USERAUTH_SUCCESS: u8 = 52;
    pub const USERAUTH_BANNER: u8 = 53;
    pub const GLOBAL_REQUEST: u8 = 80;
    pub const REQUEST_SUCCESS: u8 = 81;
    pub const REQUEST_FAILURE: u8 = 82;
    pub const CHANNEL_OPEN: u8 = 90;
    pub const CHANNEL_OPEN_CONFIRMATION: u8 = 91;
    pub const CHANNEL_OPEN_FAILURE: u8 = 92;
    pub const CHANNEL_WINDOW_ADJUST: u8 = 93;
    pub const CHANNEL_DATA: u8 = 94;
    pub const CHANNEL_EXTENDED_DATA: u8 = 95;
    pub const CHANNEL_EOF: u8 = 96;
    pub const CHANNEL_CLOSE: u8 = 97;
    pub const CHANNEL_REQUEST: u8 = 98;
    pub const CHANNEL_SUCCESS: u8 = 99;
    pub const CHANNEL_FAILURE: u8 = 100;
}

/// Cursor over a received message payload.
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }

    /// Number of unread bytes.
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// All unread bytes, consuming them.
    pub fn rest(&mut self) -> &'a [u8] {
        let r = &self.buf[self.pos..];
        self.pos = self.buf.len();
        r
    }

    /// Fails unless every byte has been consumed.
    pub fn finish(&self) -> Result<()> {
        if self.remaining() == 0 {
            Ok(())
        } else {
            Err(Error::Protocol("trailing data in message"))
        }
    }

    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.remaining() < n {
            return Err(Error::Protocol("truncated message"));
        }
        let r = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(r)
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }

    /// RFC 4251 boolean: any non-zero value is true.
    pub fn bool(&mut self) -> Result<bool> {
        Ok(self.u8()? != 0)
    }

    pub fn u32(&mut self) -> Result<u32> {
        let b = self.bytes(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn u64(&mut self) -> Result<u64> {
        let b = self.bytes(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_be_bytes(a))
    }

    /// Length-prefixed byte string.
    pub fn string(&mut self) -> Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.bytes(n)
    }

    /// Length-prefixed string that must be valid UTF-8.
    pub fn utf8(&mut self) -> Result<&'a str> {
        std::str::from_utf8(self.string()?).map_err(|_| Error::Protocol("invalid UTF-8 string"))
    }

    /// Comma-separated US-ASCII name-list. Rejects empty elements and
    /// non-printable characters.
    pub fn name_list(&mut self) -> Result<Vec<&'a str>> {
        let s = self.string()?;
        if s.is_empty() {
            return Ok(Vec::new());
        }
        if !s.iter().all(|&c| c > 0x20 && c < 0x7f) {
            return Err(Error::Protocol("invalid name-list"));
        }
        // Safe: all bytes are printable ASCII.
        let s = std::str::from_utf8(s).map_err(|_| Error::Protocol("invalid name-list"))?;
        let names: Vec<&str> = s.split(',').collect();
        if names.iter().any(|n| n.is_empty()) {
            return Err(Error::Protocol("empty name in name-list"));
        }
        Ok(names)
    }

    /// Two's-complement mpint; returns the raw (possibly zero-prefixed)
    /// big-endian bytes. Rejects negative values and non-minimal encodings.
    pub fn mpint_positive(&mut self) -> Result<&'a [u8]> {
        let b = self.string()?;
        if let Some(&first) = b.first() {
            if first & 0x80 != 0 {
                return Err(Error::Protocol("negative mpint"));
            }
            if first == 0 && (b.len() == 1 || b[1] & 0x80 == 0) {
                return Err(Error::Protocol("non-minimal mpint"));
            }
        }
        Ok(b)
    }
}

/// Builder for an outgoing message payload.
#[derive(Default)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Writer { buf: Vec::new() }
    }

    /// Starts a message with the given message number.
    pub fn message(msg: u8) -> Self {
        let mut w = Writer::new();
        w.u8(msg);
        w
    }

    pub fn into_inner(self) -> Vec<u8> {
        self.buf
    }

    #[cfg(test)]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    pub fn raw(&mut self, b: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(b);
        self
    }

    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.buf.push(v);
        self
    }

    pub fn bool(&mut self, v: bool) -> &mut Self {
        self.u8(v as u8)
    }

    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.raw(&v.to_be_bytes())
    }

    pub fn string(&mut self, b: &[u8]) -> &mut Self {
        let len = u32::try_from(b.len()).expect("SSH string longer than u32::MAX");
        self.u32(len);
        self.raw(b)
    }

    pub fn name_list(&mut self, names: &[&str]) -> &mut Self {
        self.string(names.join(",").as_bytes())
    }

    /// Encodes unsigned big-endian bytes as a positive mpint: leading zero
    /// bytes are stripped and a single zero byte is prepended when the high
    /// bit is set.
    pub fn mpint_unsigned(&mut self, be: &[u8]) -> &mut Self {
        let start = be.iter().position(|&b| b != 0).unwrap_or(be.len());
        let be = &be[start..];
        if be.first().map_or(false, |&b| b & 0x80 != 0) {
            let len = u32::try_from(be.len() + 1).expect("mpint too long");
            self.u32(len);
            self.u8(0);
            self.raw(be)
        } else {
            self.string(be)
        }
    }
}
