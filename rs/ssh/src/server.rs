// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! SSH server configuration and connection establishment.

use crate::{
    crypto::hostkey::HostKeyPair,
    error::Result,
    kexinit::Security,
    session::{self, Events, Limits, Session},
};
use tokio::io::{AsyncRead, AsyncWrite};

/// Server host identity, security policy, and resource limits.
pub struct ServerConfig {
    /// SSH encryption policy.
    pub security: Security,
    /// Host keys. Encrypted sessions require at least one. The server
    /// advertises the signature algorithms of every key, in key order, and
    /// signs with the key that matches the negotiated algorithm.
    pub host_keys: Vec<HostKeyPair>,
    /// Protocol resource limits and handshake deadline.
    pub limits: Limits,
}

impl ServerConfig {
    /// Creates an encrypted server using the supplied host identity.
    pub fn new(host_key: HostKeyPair) -> Self {
        Self::with_host_keys(vec![host_key])
    }

    /// Creates an encrypted server that offers several host keys, for
    /// example ECDSA and RSA, so that each client can select a key type it
    /// supports.
    pub fn with_host_keys(host_keys: Vec<HostKeyPair>) -> Self {
        Self {
            security: Security::Encrypted,
            host_keys,
            limits: Limits::default(),
        }
    }

    /// Creates an unauthenticated outer relay transport protected by external TLS.
    pub fn insecure_none() -> Self {
        Self {
            security: Security::None,
            host_keys: Vec::new(),
            limits: Limits::default(),
        }
    }
}

/// Accepts an SSH transport and authenticates a client's `none` request.
pub async fn accept<S>(stream: S, config: ServerConfig) -> Result<(Session, Events)>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    session::establish(
        stream,
        config.security,
        true,
        config.host_keys,
        None,
        String::new(),
        config.limits,
    )
    .await
}
