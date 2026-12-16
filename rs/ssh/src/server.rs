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
    /// Required for encrypted sessions.
    pub host_key: Option<HostKeyPair>,
    /// Protocol resource limits and handshake deadline.
    pub limits: Limits,
}

impl ServerConfig {
    /// Creates an encrypted server using the supplied host identity.
    pub fn new(host_key: HostKeyPair) -> Self {
        Self {
            security: Security::Encrypted,
            host_key: Some(host_key),
            limits: Limits::default(),
        }
    }

    /// Creates an unauthenticated outer relay transport protected by external TLS.
    pub fn insecure_none() -> Self {
        Self {
            security: Security::None,
            host_key: None,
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
        config.host_key,
        None,
        String::new(),
        config.limits,
    )
    .await
}
