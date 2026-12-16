// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

use thiserror::Error;

/// An opaque relay protocol failure.
///
/// The underlying protocol implementation is not part of the SDK contract.
#[derive(Debug, Error)]
#[error("{0}")]
pub struct RelayError(#[source] tunnels_ssh::Error);

impl RelayError {
    pub(crate) fn new(error: tunnels_ssh::Error) -> Self {
        Self(error)
    }

    /// Returns whether the tunnel host's public key was rejected.
    pub fn is_host_key_rejected(&self) -> bool {
        matches!(self.0, tunnels_ssh::Error::HostKeyRejected)
    }
}

/// Type of error returned from tunnel operations.
#[derive(Debug, Error)]
pub enum TunnelError {
    #[error("{reason}: {error}")]
    HttpError {
        error: crate::management::HttpError,
        reason: &'static str,
    },

    #[error("the tunnel relay was disconnected: {0}")]
    TunnelRelayDisconnected(#[from] RelayError),

    #[error("the tunnel host relay endpoint URI is missing")]
    MissingHostEndpoint,

    #[error("invalid host relay uri: {0}")]
    InvalidHostEndpoint(String),

    #[error("websocket error: {0}")]
    WebSocketError(#[from] tokio_tungstenite::tungstenite::error::Error),

    #[error("port {0} already exists in the relay")]
    PortAlreadyExists(u32),

    #[error("proxy connection failed: {0}")]
    ProxyConnectionFailed(std::io::Error),

    #[error("proxy address invalid: {0}")]
    ProxyAddressInvalid(url::ParseError),

    #[error("proxy handshake failed: {0}")]
    ProxyHandshakeFailed(hyper::Error),

    #[error("proxy connect request failed: {0}")]
    ProxyConnectRequestFailed(hyper::Error),

    #[error("no tunnel endpoint has a client relay URI")]
    MissingClientEndpoint,

    #[error("error listening on address: {0}")]
    ErrorListeningOnAddress(std::io::Error),
}

impl TunnelError {
    pub(crate) fn relay_disconnected(error: tunnels_ssh::Error) -> Self {
        Self::TunnelRelayDisconnected(RelayError::new(error))
    }
}
