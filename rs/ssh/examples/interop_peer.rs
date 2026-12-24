// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Loopback interoperability peer used by `interop/run.ps1` to exercise this
//! crate against the `Microsoft.DevTunnels.Ssh` fixture in `interop/dotnet`.
//!
//! Modes:
//! - `client <port> <host-key-b64> <bytes>`: connects as a tunnel client,
//!   opens `direct-tcpip` to port 8080 and verifies an echo.
//! - `server <port> [host-keys]`: listens for one encrypted session and
//!   echoes every accepted channel; prints `HOSTKEY <b64>` for each host key
//!   and then `READY <port>`.
//! - `tunnel-host <port> <echo-port> [host-keys]`: connects to a relay emulator with
//!   `Security::None`, serves an inner SSH server on each
//!   `client-ssh-session-stream` channel, forwards `<echo-port>` and echoes
//!   forwarded connections, like `RelayTunnelHost`.

use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tunnels_ssh::{client, server, Channel, HostKeyAlg, HostKeyPair, Incoming, Security, Session};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = tokio::time::timeout(Duration::from_secs(120), run(args)).await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            println!("FAIL {e}");
            std::process::exit(1);
        }
        Err(_) => {
            println!("FAIL timeout");
            std::process::exit(1);
        }
    }
}

async fn run(args: Vec<String>) -> Result<(), BoxError> {
    let arg = |i: usize| args.get(i).cloned().ok_or("missing argument");
    match arg(0)?.as_str() {
        "client" => run_client(arg(1)?.parse()?, arg(2)?, arg(3)?.parse()?).await,
        "server" => run_server(arg(1)?.parse()?, host_keys(args.get(2), "rsa")?).await,
        "tunnel-host" => {
            let keys = host_keys(args.get(3), "ecdsa-sha2-nistp384")?;
            run_tunnel_host(arg(1)?.parse()?, arg(2)?.parse()?, keys).await
        }
        _ => Err("unknown mode".into()),
    }
}

/// Host keys for server modes: `rsa`, `ecdsa-sha2-nistp384`,
/// `ecdsa-sha2-nistp256`, or `ecdsa+rsa` (ECDSA P-384 and RSA). The default is
/// `rsa` for `server` and `ecdsa-sha2-nistp384` for `tunnel-host`, like
/// `RelayTunnelHost`. Prints one `HOSTKEY` line for each key.
fn host_keys(kind: Option<&String>, default: &str) -> Result<Vec<HostKeyPair>, BoxError> {
    let keys = match kind.map_or(default, String::as_str) {
        "rsa" => vec![HostKeyPair::generate_rsa(2048)?],
        "ecdsa+rsa" => vec![
            HostKeyPair::generate_ecdsa(HostKeyAlg::EcdsaNistp384)?,
            HostKeyPair::generate_rsa(2048)?,
        ],
        name => vec![HostKeyPair::generate_ecdsa(
            HostKeyAlg::from_name(name).ok_or("unknown host key type")?,
        )?],
    };
    for key in &keys {
        println!("HOSTKEY {}", key.public_key().to_base64());
    }
    Ok(keys)
}

/// TUNNELS_SSH_REKEY_BYTES lowers the rekey threshold to exercise rekeying.
fn rekey_bytes() -> u64 {
    std::env::var("TUNNELS_SSH_REKEY_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(tunnels_ssh::Limits::default().rekey_bytes)
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i.wrapping_mul(31) ^ (i >> 7)) as u8)
        .collect()
}

async fn verify_echo(channel: Channel, len: usize) -> Result<(), BoxError> {
    let data = pattern(len);
    let (mut reader, mut writer) = channel.split();
    let expected = data.clone();
    let write = tokio::spawn(async move {
        writer.write_all(&data).await?;
        writer.flush().await?;
        Ok::<_, std::io::Error>(writer)
    });
    let mut received = vec![0u8; len];
    reader.read_exact(&mut received).await?;
    let _writer = write.await??;
    if received != expected {
        return Err("echo mismatch".into());
    }
    Ok(())
}

async fn echo<S: AsyncRead + AsyncWrite + Unpin>(stream: S) {
    let (mut r, mut w) = tokio::io::split(stream);
    if tokio::io::copy(&mut r, &mut w).await.is_ok() {
        let _ = w.shutdown().await;
    }
}

async fn run_client(port: u16, host_key: String, bytes: usize) -> Result<(), BoxError> {
    let stream = TcpStream::connect(("127.0.0.1", port)).await?;
    let mut config = client::ClientConfig::new(move |key| key.to_base64() == host_key);
    config.limits.rekey_bytes = rekey_bytes();
    let (session, mut events) = client::connect(stream, config).await?;
    println!("CONNECTED");
    let (forwarded_tx, forwarded_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let mut forwarded_tx = Some(forwarded_tx);
        while let Some(incoming) = events.recv().await {
            if let Incoming::GlobalRequest(request) = incoming {
                println!(
                    "GLOBAL_REQUEST {} {:?}",
                    request.name(),
                    request.tcpip_forward_info()
                );
                // Like the C# SDK client: acknowledge port forwards without listening locally.
                let forward = request.tcpip_forward_info().is_some();
                request.reply(forward);
                if let (true, Some(tx)) = (forward, forwarded_tx.take()) {
                    let _ = tx.send(());
                }
            }
        }
    });
    // The C# host only accepts connections to ports it has forwarded, so
    // wait for the forward (plain servers never send one).
    let _ = tokio::time::timeout(Duration::from_secs(2), forwarded_rx).await;
    match session
        .open_direct_tcpip("127.0.0.1", 8080, "127.0.0.1", 0)
        .await
    {
        Ok(channel) => {
            verify_echo(channel, bytes).await?;
            println!("ECHO_OK {bytes}");
        }
        Err(tunnels_ssh::Error::ChannelOpenFailed { reason, .. }) => {
            println!("DIRECT_REFUSED {reason:?}");
            // The session must survive a refused channel (and the peer's
            // trailing CLOSE for it).
            let reply = session
                .global_request("keepalive@openssh.com", &[], true)
                .await?;
            println!("SESSION_ALIVE {reply}");
        }
        Err(e) => return Err(e.into()),
    }
    session
        .disconnect(tunnels_ssh::DisconnectReason::ByApplication, "done")
        .await?;
    Ok(())
}

async fn run_server(port: u16, keys: Vec<HostKeyPair>) -> Result<(), BoxError> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    println!("READY {}", listener.local_addr()?.port());
    let (stream, _) = listener.accept().await?;
    let mut config = server::ServerConfig::with_host_keys(keys);
    config.limits.rekey_bytes = rekey_bytes();
    let (session, events) = server::accept(stream, config).await?;
    println!("AUTHENTICATED");
    serve_echo(events);
    session.closed().await?;
    println!("CLOSED");
    Ok(())
}

fn serve_echo(mut events: tunnels_ssh::Events) {
    tokio::spawn(async move {
        while let Some(incoming) = events.recv().await {
            match incoming {
                Incoming::ChannelOpen(open) => {
                    println!(
                        "CHANNEL_OPEN {} {:?}",
                        open.channel_type(),
                        open.tcpip_info()
                    );
                    if let Ok(channel) = open.accept().await {
                        tokio::spawn(echo(channel));
                    }
                }
                Incoming::GlobalRequest(request) => request.reply(false),
            }
        }
    });
}

async fn run_tunnel_host(
    port: u16,
    echo_port: u32,
    keys: Vec<HostKeyPair>,
) -> Result<(), BoxError> {
    let stream = TcpStream::connect(("127.0.0.1", port)).await?;
    let mut config = client::ClientConfig::new(|_| true);
    config.security = Security::None;
    config.limits.window_size = 5 * 1024 * 1024;
    let (outer, mut events): (Session, _) = client::connect(stream, config).await?;
    println!("OUTER_CONNECTED");
    while let Some(incoming) = events.recv().await {
        let Incoming::ChannelOpen(open) = incoming else {
            continue;
        };
        if open.channel_type() != "client-ssh-session-stream" {
            open.reject(
                tunnels_ssh::ChannelOpenFailure::UnknownChannelType,
                "unknown",
            )
            .await;
            continue;
        }
        let stream = open.accept().await?;
        let keys = keys.clone();
        tokio::spawn(async move {
            let result = async {
                let (inner, inner_events) =
                    server::accept(stream, server::ServerConfig::with_host_keys(keys)).await?;
                println!("INNER_AUTHENTICATED");
                serve_echo(inner_events);
                let forwarded = inner.tcpip_forward("127.0.0.1", echo_port).await?;
                println!("FORWARD_REPLY {forwarded}");
                inner.closed().await?;
                Ok::<_, BoxError>(())
            }
            .await;
            println!("INNER_DONE {result:?}");
        });
    }
    outer.closed().await?;
    Ok(())
}
