// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Relay connections with authenticated channel EOF and opaque protocol errors.
//!
//! Encrypted Rust-to-Rust sessions rotate keys after 1 GiB or 2^30 packets in
//! either direction, or one hour. The transport never initiates rekey toward
//! peers identified by `SSH-2.0-Microsoft.DevTunnels.Ssh_` or
//! `SSH-2.0-dev-tunnels-ssh_`; peer-initiated rekey is accepted.
//! Hard per-direction key lifetimes always apply: if a peer never
//! rotates keys, the session ends at 2^31 packets or 2^36 wire bytes, whichever
//! comes first (or earlier on GCM nonce exhaustion). No DISCONNECT is sent under
//! an exhausted key. Unfinished channel readers drain authenticated buffered
//! data, then report an error rather than clean EOF.

mod errors;
mod io;
mod relay_tunnel_client;
mod relay_tunnel_host;
mod ws;

pub use errors::{RelayError, TunnelError};
pub use relay_tunnel_client::*;
pub use relay_tunnel_host::*;

/// Preserve the transport's default soft rekey policy and hard key lifetimes.
/// Peer-identification compatibility suppresses initiation toward C#/TS only.
fn ssh_limits(window_size: u32) -> tunnels_ssh::Limits {
    tunnels_ssh::Limits {
        window_size,
        ..Default::default()
    }
}
