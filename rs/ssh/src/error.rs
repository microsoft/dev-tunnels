// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

use thiserror::Error;

/// SSH disconnect reason codes (RFC 4253 section 11.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DisconnectReason {
    HostNotAllowedToConnect,
    ProtocolError,
    KeyExchangeFailed,
    MacError,
    ServiceNotAvailable,
    HostKeyNotVerifiable,
    ConnectionLost,
    ByApplication,
    TooManyConnections,
    AuthCancelledByUser,
    NoMoreAuthMethodsAvailable,
    /// Any other code received from the peer.
    Other(u32),
}

impl DisconnectReason {
    pub fn code(self) -> u32 {
        match self {
            DisconnectReason::HostNotAllowedToConnect => 1,
            DisconnectReason::ProtocolError => 2,
            DisconnectReason::KeyExchangeFailed => 3,
            DisconnectReason::MacError => 5,
            DisconnectReason::ServiceNotAvailable => 7,
            DisconnectReason::HostKeyNotVerifiable => 9,
            DisconnectReason::ConnectionLost => 10,
            DisconnectReason::ByApplication => 11,
            DisconnectReason::TooManyConnections => 12,
            DisconnectReason::AuthCancelledByUser => 13,
            DisconnectReason::NoMoreAuthMethodsAvailable => 14,
            DisconnectReason::Other(c) => c,
        }
    }

    pub fn from_code(code: u32) -> Self {
        match code {
            1 => DisconnectReason::HostNotAllowedToConnect,
            2 => DisconnectReason::ProtocolError,
            3 => DisconnectReason::KeyExchangeFailed,
            5 => DisconnectReason::MacError,
            7 => DisconnectReason::ServiceNotAvailable,
            9 => DisconnectReason::HostKeyNotVerifiable,
            10 => DisconnectReason::ConnectionLost,
            11 => DisconnectReason::ByApplication,
            12 => DisconnectReason::TooManyConnections,
            13 => DisconnectReason::AuthCancelledByUser,
            14 => DisconnectReason::NoMoreAuthMethodsAvailable,
            c => DisconnectReason::Other(c),
        }
    }
}

/// Channel open failure reason codes (RFC 4254 section 5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChannelOpenFailure {
    AdministrativelyProhibited,
    ConnectFailed,
    UnknownChannelType,
    ResourceShortage,
    Other(u32),
}

impl ChannelOpenFailure {
    pub fn code(self) -> u32 {
        match self {
            ChannelOpenFailure::AdministrativelyProhibited => 1,
            ChannelOpenFailure::ConnectFailed => 2,
            ChannelOpenFailure::UnknownChannelType => 3,
            ChannelOpenFailure::ResourceShortage => 4,
            ChannelOpenFailure::Other(c) => c,
        }
    }

    pub fn from_code(code: u32) -> Self {
        match code {
            1 => ChannelOpenFailure::AdministrativelyProhibited,
            2 => ChannelOpenFailure::ConnectFailed,
            3 => ChannelOpenFailure::UnknownChannelType,
            4 => ChannelOpenFailure::ResourceShortage,
            c => ChannelOpenFailure::Other(c),
        }
    }
}

/// Errors produced by this crate.
///
/// Error messages never include key material or channel data.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// The peer violated the protocol, or sent malformed or oversized data.
    #[error("SSH protocol error: {0}")]
    Protocol(&'static str),

    /// A cryptographic operation failed (including MAC/AEAD verification).
    #[error("SSH cryptographic error: {0}")]
    Crypto(&'static str),

    #[error("OpenSSL error: {0}")]
    OpenSsl(#[from] openssl::error::ErrorStack),

    /// No mutually supported algorithm for the named negotiation category.
    #[error("no common SSH algorithm for {0}")]
    NoCommonAlgorithm(&'static str),

    /// The server host key was rejected by the configured verifier.
    #[error("SSH server host key was not accepted")]
    HostKeyRejected,

    /// The server rejected client authentication.
    #[error("SSH authentication failed")]
    AuthenticationFailed,

    /// The peer sent SSH_MSG_DISCONNECT.
    #[error("SSH peer disconnected ({reason:?}): {description}")]
    Disconnected {
        reason: DisconnectReason,
        description: String,
    },

    /// The peer refused to open a channel.
    #[error("SSH channel open failed ({reason:?}): {description}")]
    ChannelOpenFailed {
        reason: ChannelOpenFailure,
        description: String,
    },

    /// The session has already closed.
    #[error("SSH session closed")]
    SessionClosed,

    /// The channel has already been closed.
    #[error("SSH channel closed")]
    ChannelClosed,

    /// A handshake or protocol operation exceeded its deadline.
    #[error("SSH operation timed out")]
    Timeout,
}

pub type Result<T> = std::result::Result<T, Error>;
