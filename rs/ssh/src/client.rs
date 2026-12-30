// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! SSH client configuration and connection establishment.

use crate::{
    crypto::hostkey::PublicKey,
    error::Result,
    kexinit::Security,
    session::{self, Events, Limits, Session},
};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};

/// Client security policy, identity, and resource limits.
pub struct ClientConfig {
    /// SSH encryption policy; defaults to encrypted.
    pub security: Security,
    /// User name sent with `none` authentication.
    pub username: String,
    /// Verifies the authenticated server key against the application's trust policy.
    pub host_key_verifier: Arc<dyn Fn(&PublicKey) -> bool + Send + Sync>,
    /// Protocol resource limits and handshake deadline.
    pub limits: Limits,
}

impl ClientConfig {
    /// Creates an encrypted configuration with an explicit host trust decision.
    pub fn new(host_key_verifier: impl Fn(&PublicKey) -> bool + Send + Sync + 'static) -> Self {
        Self {
            security: Security::Encrypted,
            username: "tunnel".into(),
            host_key_verifier: Arc::new(host_key_verifier),
            limits: Limits::default(),
        }
    }
}

/// Establishes an SSH client transport and completes `none` authentication.
///
/// With explicit [`Security::None`], only identification and KEXINIT are exchanged.
pub async fn connect<S>(stream: S, config: ClientConfig) -> Result<(Session, Events)>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    session::establish(
        stream,
        config.security,
        false,
        Vec::new(),
        Some(config.host_key_verifier),
        config.username,
        config.limits,
    )
    .await
}
