// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! A minimal, clean-room SSH-2 implementation for the Dev Tunnels relay.
//!
//! This crate implements only the protocol surface the Dev Tunnels relay
//! needs (see `DESIGN.md` for the supported surface, threat model and
//! provenance): the SSH transport layer with a small set of modern
//! algorithms, "none" client authentication, and the connection protocol
//! (channels, `direct-tcpip`/`forwarded-tcpip`, `tcpip-forward` global
//! requests). All cryptography is provided by OpenSSL.
//!
//! Sessions run over any `AsyncRead + AsyncWrite` stream (in Dev Tunnels: a
//! TLS WebSocket, or a channel of another session). Use [`client::connect`]
//! or [`server::accept`] to establish a [`Session`].

#![deny(unsafe_code)]

mod channel;
mod crypto;
mod error;
mod kexinit;
mod packet;
mod session;
mod transport;
mod wire;

#[cfg(test)]
mod fuzz_tests;

pub mod client;
pub mod server;

pub use channel::{Channel, ChannelReader, ChannelWriter};
pub use crypto::hostkey::{HostKeyAlg, HostKeyPair, PublicKey};
pub use error::{ChannelOpenFailure, DisconnectReason, Error, Result};
pub use kexinit::Security;
pub use session::{
    Events, Incoming, IncomingChannel, IncomingGlobalRequest, Limits, Session, TcpipChannelInfo,
};
