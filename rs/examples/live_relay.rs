// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Authenticated relay interoperability checks against the LIVE Dev Tunnels service.
//! Run ONLY after explicit user approval; building this example does not run it.
//! Host credentials come only from DEVTUNNELS_LIVE_HOST_TOKEN; client credentials
//! come only from DEVTUNNELS_LIVE_CONNECT_TOKEN. No secrets are printed or saved.
//!
//! Usage:
//!   live_relay host <cluster-id> <tunnel-id> <port> [--duration 300]
//!   live_relay client <cluster-id> <tunnel-id> <port> [--bytes 4194304]
//! Both modes accept --service-uri <https-uri> and --timeout <seconds> (120).
//! The client timeout covers the entire run, including shutdown. The host gets
//! duration + timeout seconds overall, with timeout reserved for setup/shutdown.
//! Idle echo connections wait until the host's active deadline, then close cleanly.
//! Host mode registers the port and its own endpoint on an EXISTING tunnel.
//! It removes its endpoint on shutdown, but leaves the tunnel and port intact.
//! Run host and client on separate machines/network environments: the SDK's local
//! forwarder binds the same port that the host's loopback echo server occupies.
//! No logger is installed, and untrusted SDK error details are never displayed.

use std::{future::Future, io, process::ExitCode, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::{sleep_until, timeout_at, Instant},
};
use tunnels::{
    connections::{RelayTunnelClient, RelayTunnelHost, TunnelError},
    contracts::{env_production, TunnelConnectionMode, TunnelPort, TUNNEL_PROTOCOL_AUTO},
    management::{
        new_tunnel_management, Authorization, HttpError, TunnelLocator, TunnelManagementClient,
        TunnelRequestOptions,
    },
};
use tunnels_ssh::PublicKey;

type LiveResult<T = ()> = Result<T, String>;

const USAGE: &str = "Usage: live_relay <host|client> <cluster-id> <tunnel-id> <port> \
    [--duration <secs> (host)] [--bytes <N> (client)] \
    [--timeout <secs>] [--service-uri <https-uri>]";
const NETWORK_WAIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Host,
    Client,
}

struct Options {
    mode: Mode,
    locator: TunnelLocator,
    port: u16,
    bytes: usize,
    duration: Duration,
    timeout: Duration,
    service_uri: Option<String>,
}

impl Options {
    fn parse() -> LiveResult<Self> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.len() < 4 {
            return Err(USAGE.to_owned());
        }
        let mode = match args[0].as_str() {
            "host" => Mode::Host,
            "client" => Mode::Client,
            _ => return Err(USAGE.to_owned()),
        };
        for id in &args[1..3] {
            if id.is_empty()
                || id.len() > 63
                || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                || !id.as_bytes()[0].is_ascii_alphanumeric()
                || !id.as_bytes()[id.len() - 1].is_ascii_alphanumeric()
            {
                return Err("Cluster ID and tunnel ID must be DNS labels".to_owned());
            }
        }
        let port = args[3]
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or("Port must be between 1 and 65535")?;
        let mut options = Self {
            mode,
            locator: TunnelLocator::ID {
                cluster: args[1].clone(),
                id: args[2].clone(),
            },
            port,
            bytes: 4 * 1024 * 1024,
            duration: Duration::from_secs(300),
            timeout: Duration::from_secs(120),
            service_uri: None,
        };
        for pair in args[4..].chunks(2) {
            if pair.len() != 2 {
                return Err(USAGE.to_owned());
            }
            match pair[0].as_str() {
                "--duration" if mode == Mode::Host => options.duration = seconds(&pair[1])?,
                "--timeout" => options.timeout = seconds(&pair[1])?,
                "--bytes" if mode == Mode::Client => {
                    options.bytes = pair[1]
                        .parse::<usize>()
                        .ok()
                        .filter(|bytes| *bytes > 0)
                        .ok_or("--bytes must be a positive integer")?;
                }
                "--service-uri" => {
                    let uri = url::Url::parse(&pair[1])
                        .map_err(|_| "Invalid --service-uri (details suppressed)")?;
                    if uri.scheme() != "https"
                        || uri.host_str().is_none()
                        || !uri.username().is_empty()
                        || uri.password().is_some()
                        || uri.query().is_some()
                        || uri.fragment().is_some()
                        || uri.path() != "/"
                    {
                        return Err(
                            "--service-uri must be an HTTPS origin without credentials".to_owned()
                        );
                    }
                    options.service_uri = Some(uri.to_string());
                }
                _ => return Err(USAGE.to_owned()),
            }
        }
        Ok(options)
    }
}

fn seconds(value: &str) -> LiveResult<Duration> {
    let seconds = value
        .parse::<u64>()
        .ok()
        .filter(|seconds| *seconds > 0)
        .ok_or("Timeout and duration must be positive integer seconds")?;
    let duration = Duration::from_secs(seconds);
    if Instant::now().checked_add(duration).is_none() {
        return Err("Timeout or duration is too large".to_owned());
    }
    Ok(duration)
}

#[tokio::main]
async fn main() -> ExitCode {
    // Keep the large future state on the heap: debug builds can overflow the main thread's stack.
    let result = match tokio::spawn(run()).await {
        Ok(result) => result,
        Err(_) => Err("Task failed (details suppressed)".to_owned()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // All errors reaching here are constructed locally, never SDK Display/Debug output.
            eprintln!("FAILED {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> LiveResult {
    let options = Options::parse()?;
    let variable = match options.mode {
        Mode::Host => "DEVTUNNELS_LIVE_HOST_TOKEN",
        Mode::Client => "DEVTUNNELS_LIVE_CONNECT_TOKEN",
    };
    let token = std::env::var(variable).map_err(|_| format!("Missing or invalid {variable}"))?;
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "{variable} must contain a nonempty HTTP-safe token"
        ));
    }
    let started = Instant::now();
    let total = if options.mode == Mode::Host {
        options.duration.checked_add(options.timeout)
    } else {
        Some(options.timeout)
    }
    .ok_or("Overall timeout is too large")?;
    let deadline = started
        .checked_add(total)
        .ok_or("Overall timeout is too large")?;
    let cleanup = Duration::from_secs(10).min(options.timeout / 4);
    let http = reqwest::Client::builder()
        .timeout(NETWORK_WAIT)
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "HTTP client initialization failed (details suppressed)")?;
    let mut builder = new_tunnel_management("tunnels-ssh-live-interop/0.1");
    builder
        .client(http)
        .authorization(Authorization::Tunnel(token.clone()));
    if let Some(uri) = &options.service_uri {
        builder.environment(tunnels::contracts::TunnelServiceProperties {
            service_uri: uri.clone(),
            ..env_production()
        });
    }
    let management = builder.into();
    match options.mode {
        Mode::Host => host(&options, management, &token, started, deadline, cleanup).await,
        Mode::Client => client(&options, management, &token, deadline, cleanup).await,
    }
}

async fn bounded<T>(
    deadline: Instant,
    operation: &'static str,
    future: impl Future<Output = LiveResult<T>>,
) -> LiveResult<T> {
    let deadline = deadline.min(Instant::now() + NETWORK_WAIT);
    timeout_at(deadline, future)
        .await
        .map_err(|_| format!("{operation}: timed out"))?
}

fn http_error(error: HttpError) -> String {
    match error {
        HttpError::ResponseError(response) => {
            format!("HTTP status {}", response.status_code.as_u16())
        }
        HttpError::ConnectionError(error) if error.is_timeout() => "HTTP timeout".to_owned(),
        HttpError::ConnectionError(_) => "HTTP transport error (details suppressed)".to_owned(),
        HttpError::AuthorizationError(_) => {
            "HTTP authorization error (details suppressed)".to_owned()
        }
        HttpError::InvalidClusterId(_) => "invalid cluster ID (details suppressed)".to_owned(),
    }
}

/// Describes SDK errors without their Display text, which could include service responses.
fn tunnel_error(operation: &'static str, error: TunnelError) -> String {
    match error {
        TunnelError::HttpError { error, reason } => {
            format!("{operation}: {reason}: {}", http_error(error))
        }
        TunnelError::TunnelRelayDisconnected(_) => {
            format!("{operation}: relay/SSH failure (details suppressed)")
        }
        TunnelError::WebSocketError(_) => {
            format!("{operation}: WebSocket failure (details suppressed)")
        }
        other => format!("{operation}: {}", variant_name(&other)),
    }
}

fn variant_name(error: &TunnelError) -> &'static str {
    match error {
        TunnelError::MissingHostEndpoint => "missing host endpoint",
        TunnelError::MissingClientEndpoint => "missing client endpoint",
        TunnelError::PortAlreadyExists(_) => "port already exists",
        _ => "other SDK error (details suppressed)",
    }
}

fn io_error(operation: &'static str, error: io::Error) -> String {
    format!("{operation}: {:?}", error.kind())
}

async fn host(
    options: &Options,
    management: TunnelManagementClient,
    token: &str,
    started: Instant,
    deadline: Instant,
    cleanup: Duration,
) -> LiveResult {
    let setup_deadline = started + options.timeout - cleanup;
    let listener = bounded(setup_deadline, "bind echo server", async {
        TcpListener::bind(("127.0.0.1", options.port))
            .await
            .map_err(|error| {
                if error.kind() == io::ErrorKind::AddrInUse {
                    "Echo server port is already in use; choose a free port".to_owned()
                } else {
                    io_error("bind echo server", error)
                }
            })
    })
    .await?;
    let mut relay = RelayTunnelHost::new(options.locator.clone(), management);
    let result: LiveResult = async {
        bounded(setup_deadline, "add host port", async {
            relay
                .add_port(&TunnelPort {
                    port_number: options.port,
                    protocol: Some(TUNNEL_PROTOCOL_AUTO.to_owned()),
                    ..Default::default()
                })
                .await
                .map_err(|error| tunnel_error("add host port", error))
        })
        .await?;
        let mut handle = bounded(setup_deadline, "connect host relay", async {
            relay
                .connect(token)
                .await
                .map_err(|error| tunnel_error("connect host relay", error))
        })
        .await?;
        let active_deadline = (Instant::now() + options.duration).min(deadline - cleanup);
        let echo = serve_echo(listener, active_deadline);
        tokio::pin!(echo);
        println!("HOST_READY");
        let (result, relay_ended) = tokio::select! {
            _ = sleep_until(active_deadline) => (Ok(()), false),
            signal = tokio::signal::ctrl_c() =>
                (signal.map_err(|error| io_error("Ctrl+C handler", error)), false),
            _ = &mut handle => (Err("Host relay ended before shutdown".to_owned()), true),
            result = &mut echo => (result, false),
        };
        // A completed RelayHandle has already consumed its internal join handle.
        let closed = if relay_ended {
            Ok(())
        } else {
            bounded(deadline - cleanup / 2, "close host relay", async {
                handle
                    .close()
                    .await
                    .map_err(|_| "close host relay failed (details suppressed)".to_owned())
            })
            .await
        };
        result.and(closed)
    }
    .await;
    // connect() can register an endpoint before failing, so also clean up on setup failure.
    let unregistered = bounded(deadline, "unregister host endpoint", async {
        relay
            .unregister()
            .await
            .map(|_| ())
            .map_err(|_| "unregister host endpoint failed (details suppressed)".to_owned())
    })
    .await;
    if let Err(error) = &unregistered {
        eprintln!("UNREGISTER_FAILED {error}");
    }
    result.and(unregistered)
}

async fn serve_echo(listener: TcpListener, deadline: Instant) -> LiveResult {
    let mut connections: JoinSet<LiveResult> = JoinSet::new();
    loop {
        tokio::select! {
            _ = sleep_until(deadline) => return Ok(()),
            accepted = listener.accept(), if connections.len() < 64 => {
                let (stream, _) = accepted.map_err(|error| io_error("echo accept", error))?;
                connections.spawn(serve_echo_connection(stream, deadline));
            }
            finished = connections.join_next(), if !connections.is_empty() => {
                finished
                    .ok_or("Echo task missing")?
                    .map_err(|_| "Echo task failed (details suppressed)")??;
            }
        }
    }
}

async fn serve_echo_connection(mut stream: TcpStream, deadline: Instant) -> LiveResult {
    let mut buffer = [0u8; 32768];
    loop {
        let count = match timeout_at(deadline, stream.read(&mut buffer)).await {
            Ok(result) => result.map_err(|error| io_error("echo read", error))?,
            Err(_) => return Ok(()),
        };
        if count == 0 {
            return Ok(());
        }
        bounded(deadline, "echo write", async {
            stream
                .write_all(&buffer[..count])
                .await
                .map_err(|error| io_error("echo write", error))
        })
        .await?;
    }
}

async fn client(
    options: &Options,
    management: TunnelManagementClient,
    token: &str,
    deadline: Instant,
    cleanup: Duration,
) -> LiveResult {
    let work_deadline = deadline - cleanup;
    let tunnel = bounded(work_deadline, "get tunnel endpoints", async {
        management
            .get_tunnel(
                &options.locator,
                &TunnelRequestOptions {
                    authorization: Some(Authorization::Tunnel(token.to_owned())),
                    include_ports: true,
                    ..Default::default()
                },
            )
            .await
            .map_err(http_error)
    })
    .await?;
    let mut endpoint = tunnel
        .endpoints
        .into_iter()
        .find(|endpoint| {
            matches!(endpoint.connection_mode, TunnelConnectionMode::TunnelRelay)
                && endpoint
                    .tunnel_relay_tunnel_endpoint
                    .client_relay_uri
                    .as_ref()
                    .is_some_and(|uri| !uri.is_empty())
        })
        .ok_or("No TunnelRelay endpoint with a client relay URI; is the host ready?")?;
    let uri = url::Url::parse(
        endpoint
            .tunnel_relay_tunnel_endpoint
            .client_relay_uri
            .as_deref()
            .ok_or("Missing client relay URI")?,
    )
    .map_err(|_| "Invalid client relay URI (details suppressed)")?;
    if uri.scheme() != "wss"
        || uri.host_str().is_none()
        || !uri.username().is_empty()
        || uri.password().is_some()
    {
        return Err(
            "The live client requires a secure WSS relay URI without credentials".to_owned(),
        );
    }

    // ClientRelayHandle exposes no negotiated key. Pin exactly ONE advertised key:
    // a successful SDK handshake then proves this is the negotiated host key.
    let encoded = endpoint
        .host_public_keys
        .first()
        .ok_or("Endpoint has no host public key; refusing an unverified connection")?;
    let blob = decode_key_blob(encoded)?;
    let key = PublicKey::from_blob(&blob)
        .map_err(|_| "Endpoint host key is unsupported or invalid (details suppressed)")?;
    if key.to_base64() != *encoded {
        return Err("Endpoint host key is not canonical base64".to_owned());
    }
    endpoint.host_public_keys = vec![key.to_base64()];
    let fingerprint = sha256_hex(key.blob());
    let relay = RelayTunnelClient::new(management);
    let handle = bounded(work_deadline, "connect client relay", async {
        relay
            .connect(&endpoint, token)
            .await
            .map_err(|_| "connect client relay failed (details suppressed)".to_owned())
    })
    .await?;
    // Raw SDK connections use the advertised forwarded-tcpip flow, just like
    // local forwarding; this is not a request for a direct-tcpip channel.
    let raw = bounded(work_deadline, "raw port echo", async {
        let connection = handle
            .connect_to_port(options.port)
            .await
            .map_err(|_| "open raw port failed (details suppressed)")?;
        let mut stream = connection.into_rw();
        verify_echo(&mut stream, options.bytes, work_deadline).await?;
        stream
            .shutdown()
            .await
            .map_err(|error| io_error("raw port shutdown", error))
    })
    .await;
    match &raw {
        Ok(()) => println!("RAW_ECHO_OK {}", options.bytes),
        Err(error) => println!("RAW_FAILED {error}"),
    }
    let forwarded = bounded(work_deadline, "local forward echo", async {
        let address = handle
            .forward_port_locally(options.port)
            .await
            .map_err(|_| {
                "Local forward listener failed; the requested port must be free on the client"
            })?;
        if !address.ip().is_loopback() {
            return Err("Local forward listener is not loopback".to_owned());
        }
        let mut stream = TcpStream::connect(address)
            .await
            .map_err(|error| io_error("local forward connect", error))?;
        verify_echo(&mut stream, options.bytes, work_deadline).await?;
        stream
            .shutdown()
            .await
            .map_err(|error| io_error("local forward shutdown", error))
    })
    .await;
    match &forwarded {
        Ok(()) => println!("LOCAL_FORWARD_OK"),
        Err(error) => println!("LOCAL_FORWARD_FAILED {error}"),
    }
    println!("HOST_KEY_SHA256 {fingerprint}");
    let closed = bounded(deadline, "close client relay", async {
        handle
            .close()
            .await
            .map_err(|_| "close client relay failed (details suppressed)".to_owned())
    })
    .await;
    raw.and(forwarded).and(closed)
}

async fn verify_echo<T: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut T,
    size: usize,
    deadline: Instant,
) -> LiveResult {
    let mut sent = [0u8; 32768];
    let mut received = [0u8; 32768];
    let mut state = 0x1357_2468u32;
    let mut offset = 0;
    while offset < size {
        let count = sent.len().min(size - offset);
        for byte in &mut sent[..count] {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *byte = state as u8;
        }
        bounded(deadline, "echo exchange", async {
            stream
                .write_all(&sent[..count])
                .await
                .map_err(|error| io_error("echo send", error))?;
            stream
                .flush()
                .await
                .map_err(|error| io_error("echo flush", error))?;
            stream
                .read_exact(&mut received[..count])
                .await
                .map_err(|error| io_error("echo receive", error))?;
            if received[..count] != sent[..count] {
                return Err(format!("Echo mismatch at offset {offset}"));
            }
            Ok(())
        })
        .await?;
        offset += count;
    }
    Ok(())
}

fn decode_key_blob(encoded: &str) -> LiveResult<Vec<u8>> {
    if encoded.len() > 16384 {
        return Err("Endpoint host key is too large".to_owned());
    }
    let mut blob = Vec::new();
    let mut accumulator = 0u32;
    let mut bits = 0;
    for byte in encoded.bytes().take_while(|byte| *byte != b'=') {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err("Endpoint host key is not base64".to_owned()),
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            blob.push((accumulator >> bits) as u8);
        }
    }
    Ok(blob)
}

// Diagnostic-only SHA-256 of a PUBLIC SSH key blob. Kept self-contained so this
// example needs no additional dependencies; never used for protocol cryptography.
fn sha256_hex(blob: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut padded = blob.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&((blob.len() as u64) * 8).to_be_bytes());
    for block in padded.chunks_exact(64) {
        let mut words = [0u32; 64];
        for (index, word) in block.chunks_exact(4).enumerate() {
            words[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let x = words[i - 15];
            let y = words[i - 2];
            let s0 = x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3);
            let s1 = y.rotate_right(17) ^ y.rotate_right(19) ^ (y >> 10);
            words[i] = words[i - 16]
                .wrapping_add(s0)
                .wrapping_add(words[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let sum1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(sum1)
                .wrapping_add(choice)
                .wrapping_add(K[i])
                .wrapping_add(words[i]);
            let sum0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let t2 = sum0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (value, increment) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *value = value.wrapping_add(increment);
        }
    }
    state.iter().map(|word| format!("{word:08x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn idle_echo_connection_completes_cleanly_at_deadline() -> io::Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let client = TcpStream::connect(listener.local_addr()?).await?;
        let (stream, _) = listener.accept().await?;
        let deadline = Instant::now() + Duration::from_millis(25);

        // Test the worker directly so the server's deadline branch cannot mask a read error.
        let result = serve_echo_connection(stream, deadline).await;
        drop(client);
        assert_eq!(result, Ok(()));
        Ok(())
    }

    #[tokio::test]
    async fn idle_echo_server_completes_cleanly_at_deadline() -> io::Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let client = TcpStream::connect(listener.local_addr()?).await?;
        let deadline = Instant::now() + Duration::from_millis(25);

        let result = serve_echo(listener, deadline).await;
        drop(client);
        assert_eq!(result, Ok(()));
        Ok(())
    }
}
