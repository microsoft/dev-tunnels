// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

use std::{
    collections::{HashMap, HashSet},
    env, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    task::Poll,
    time::Duration,
};

use crate::{
    contracts::{TunnelConnectionMode, TunnelEndpoint, TunnelPort},
    management::{
        Authorization, HttpError, TunnelLocator, TunnelManagementClient, TunnelRequestOptions,
        NO_REQUEST_OPTIONS,
    },
};
use futures_util::{stream::FuturesUnordered, StreamExt};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    sync::{mpsc, watch},
    task::JoinHandle,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tunnels_ssh::{
    client::{self, ClientConfig},
    server::{self, ServerConfig},
    Channel, ChannelOpenFailure, ChannelReader, ChannelWriter, DisconnectReason, HostKeyAlg,
    HostKeyPair, Incoming, Security, Session,
};
use uuid::Uuid;

use super::{
    errors::TunnelError,
    ws::{build_websocket_request, connect_directly, connect_via_proxy, AsyncRWWebSocket},
};

/// Mapping of port numbers to senders to which new port connections should be
/// sent. Shared by the host relay to each connected session.
type PortMap = HashMap<u32, mpsc::UnboundedSender<ForwardedPortConnection>>;

// Identifies the host process to the relay, so it can tell a host reconnecting
// from a genuinely different host competing for the same tunnel. The value is
// the same `host_id` reported on the TunnelEndpoint and stays constant for the
// lifetime of a RelayTunnelHost. Only host connections send it; clients do not.
const HOST_ID_HEADER_NAME: &str = "X-Tunnels-Host-Process-Id";
const HOST_RELAY_PROTOCOL: &str = "tunnel-relay-host";

/// The RelayTunnelHost can host connections via the tunneling service. After
/// creating it, you will generally want to run `connect()` to create a new
/// a new connection.
///
/// Note that, while ports can be added and remove dynamically from running
/// tunnels via the appropriate methods on the RelayTunnelHost, no ports will be
/// hosted until those methods are called.
pub struct RelayTunnelHost {
    pub proxy: Option<String>,
    locator: TunnelLocator,
    host_id: Uuid,
    ports_tx: watch::Sender<PortMap>,
    ports_rx: watch::Receiver<PortMap>,
    mgmt: TunnelManagementClient,
    host_keypair: HostKeyPair,
}

/// Hello friend. You're probably here because you want to change how tunnel
/// connections work! Here's how it works.
///
/// ## Overall Communication
///
/// Tunneling communicates via SSH over websockets. Data is sent fairly opaquely in
/// binary websocket messages. We use Tungstenite for the websocket, and then
/// wrap it into an AsyncRead/AsyncWrite stream for tunnels-ssh.
///
/// The outer SSH session uses Security::None: there is no SSH encryption,
/// host key, or user authentication. The TLS websocket protects this session,
/// and the tunnel host access token authorizes it. For each connecting client,
/// the relay opens a "client-ssh-session-stream" channel.
///
/// The stream of data over this channel is actually an SSH client connection.
/// So, for each client, we create an encrypted SSH server over that channel,
/// which already implements AsyncRead/AsyncWrite. Clients pin the host's public
/// key and authenticate with "none"; client authorization is handled by the relay.
/// Once established, the host requests port forwarding via `tcpip-forward`
/// requests. Clients then open `forwarded-tcpip` or `direct-tcpip` channels
/// for each new connection.
///
/// ```text
///        ┌───────────┐     ┌───────┐      ┌───────┐
///        │Host (this)│     │Service│      │Client │
///        └─────┬─────┘     └───┬───┘      └───┬───┘
///              │ Connect as    │              │
///              ├─SSH client────▶              │
///              │               │  Connect to  │
///              │               ◀──service ws──┤
///              │   Create new  │              │
///              ◀───SSH tunnel──┤              │
///              │               │              │
///              │    SSH server handshake.     │
///              ├────(Service just proxies ────▶
///              │      traffic through)        │
///              │               │              │
///              ├────tcpip-forward for ports───▶
///              │               │              │
///              │               │              ◀───asked to
///              │               │              │   connect
///              ◀────create forwarded-tcpip ───┤
///      make    │            channel           │
/// local tcp ◀──┤               │              │
/// connection   │               │              │
///              ◀ ─ ─ ─ ─forward traffic─ ─ ─ ─▶
///              │               │              │
///              │               │              │
///              ▼               ▼              ▼
/// ```
///
/// ## How this Package Works
///
/// The RelayTunnelHost allows the consumer to `connect()` to a tunnel. It's legal
/// to call this in parallel (though not generally useful...) The host keeps
/// a map of the forwarded ports in a tokio watch channel, which allows
/// connected channels to update them in realtime. Each port also has a channel
/// on which incoming connections can be received.
///
/// Incoming client streams arrive through tunnels-ssh Events, and each inner
/// SSH server runs in its own Tokio task.
///
/// It watches the ports list, and when new forwarded channels are made, it
/// wraps those in a ForwardedPortConnection struct, and sends those to the
/// channel on the port record.
///
/// Ports are handled by a client calling `add_port()` or `add_port_raw()`,
/// which either forward to a local TCP connection or return the
/// ForwardedPortConnection directly, respectively.
#[allow(dead_code)]
impl RelayTunnelHost {
    pub fn new(locator: TunnelLocator, mgmt: TunnelManagementClient) -> Self {
        let host_id = Uuid::new_v4();
        let (ports_tx, ports_rx) = watch::channel(HashMap::new());
        RelayTunnelHost {
            proxy: env::var("HTTPS_PROXY").or(env::var("https_proxy")).ok(),
            host_id,
            locator,
            ports_tx,
            ports_rx,
            mgmt,
            host_keypair: generate_host_keypair(),
        }
    }

    /// Creates a connection and returns a handle to the tunnel relay. When
    /// created, the tunnel will forward all ports currently on the tunnel.
    /// The returned handle is a future that completes when the tunnel closes.
    /// For example:
    ///
    /// ```ignore
    /// let handle = relay.connect("host_token").await?;
    ///
    /// tokio::spawn(async move || {
    ///     loop {
    ///       tokio::select! {
    ///         port = add_port.recv() => handle.add_port(port).await?;
    ///         handle => break,
    ///       }
    ///     }
    /// });
    /// ```
    ///
    /// The handle may be dropped in order to disconnect from the relay, and
    /// will be closed if connection to the relay fails. Consumers should
    /// reconnect if this happens, and they can reconnect using the same
    /// RelayTunnelHost.
    pub async fn connect(&mut self, host_token: &str) -> Result<RelayHandle, TunnelError> {
        let (cnx, endpoint) = self.create_websocket(host_token).await?;
        self.connect_outer(cnx, endpoint).await
    }

    async fn connect_outer(
        &self,
        cnx: WebSocketStream<MaybeTlsStream<TcpStream>>,
        endpoint: TunnelEndpoint,
    ) -> Result<RelayHandle, TunnelError> {
        let cnx = AsyncRWWebSocket::new(super::ws::AsyncRWWebSocketOptions {
            websocket: cnx,
            ping_interval: Duration::from_secs(60),
            ping_timeout: Duration::from_secs(10),
        });

        // The outer session is protected by the TLS websocket and has no host key.
        let mut config = ClientConfig::new(|_| true);
        config.security = Security::None;
        config.limits = super::ssh_limits(5 * 1024 * 1024);
        let (session, mut events) = client::connect(cnx, config)
            .await
            .map_err(TunnelError::relay_disconnected)?;

        log::debug!("established host relay primary session");

        let ports_rx = self.ports_rx.clone();
        let host_keypair = self.host_keypair.clone();
        let outer_session = session.clone();
        let join = tokio::spawn(async move {
            while let Some(incoming) = events.recv().await {
                match incoming {
                    Incoming::ChannelOpen(open) => {
                        if open.channel_type() != "client-ssh-session-stream" {
                            open.reject(
                                ChannelOpenFailure::UnknownChannelType,
                                "unknown channel type",
                            )
                            .await;
                            continue;
                        }

                        if let Ok(channel) = open.accept().await {
                            log::info!("Opened new client on channel {}", channel.id());
                            let key = host_keypair.clone();
                            let ports = ports_rx.clone();
                            tokio::spawn(async move {
                                let result = serve_client_session(channel, key, ports).await;
                                log::debug!("host relay client session ended: {:?}", result);
                            });
                        }
                    }
                    Incoming::GlobalRequest(request) => request.reply(false),
                }
            }

            let result = outer_session.closed().await;
            log::debug!("disconnected primary session after EOF");
            result
        });

        Ok(RelayHandle {
            endpoint,
            join,
            session,
        })
    }

    /// Unregisters relay from the tunnel's list of hosts.
    pub async fn unregister(&self) -> Result<bool, TunnelError> {
        self.mgmt
            .delete_tunnel_endpoints(
                &self.locator,
                &format!("{}-relay", &self.host_id.to_string()),
                NO_REQUEST_OPTIONS,
            )
            .await
            .map_err(|e| TunnelError::HttpError {
                error: e,
                reason: "could not unregister relay",
            })
    }

    /// Adds a new port to the relay and returns a receiver for connections
    /// that are made to that port. This is a "low level" type that you can use
    /// if you want to deal with forwarding manually, but the `add_port` method
    /// is appropriate and simpler for most use cases.
    ///
    /// Calling this method multiple times with the same port will result in
    /// an error. Dropping the receiver **will not** remove the port, you must
    /// call `remove_port()` to do that.
    pub async fn add_port_raw(
        &self,
        port_to_add: &TunnelPort,
    ) -> Result<mpsc::UnboundedReceiver<ForwardedPortConnection>, TunnelError> {
        let n = port_to_add.port_number as u32;
        if self.ports_tx.borrow().get(&n).is_some() {
            return Err(TunnelError::PortAlreadyExists(n));
        }

        let tunnel_port = self
            .mgmt
            .create_tunnel_port(&self.locator, port_to_add, NO_REQUEST_OPTIONS)
            .await;

        match tunnel_port {
            // created the port:
            Ok(_) => {}
            // the port's already registered, nothing we need to do:
            Err(HttpError::ResponseError(e)) if e.status_code == 409 => {}
            Err(e) => {
                return Err(TunnelError::HttpError {
                    error: e,
                    reason: "failed to add port to tunnel",
                })
            }
        }

        let (tx, rx) = mpsc::unbounded_channel();
        self.ports_tx.send_modify(|v| {
            v.insert(n, tx);
        });

        Ok(rx)
    }

    /// Adds a new port to the tunnel and forwards TCP/IP connections made
    /// over that port to the local machine. Calling this method multiple times
    /// with the same port will result in an error.
    /// TCP half-closes are forwarded without interrupting the opposite direction.
    pub async fn add_port(&self, port_to_add: &TunnelPort) -> Result<(), TunnelError> {
        let rx = self.add_port_raw(port_to_add).await?;
        tokio::spawn(forward_port_to_tcp(port_to_add.port_number, rx));
        Ok(())
    }

    /// Removes a port from the tunnel connection. Any channel returned from
    /// `add_port_raw`, and any connections made within `add_port`, will close
    /// shortly after this is called.
    pub async fn remove_port(&self, port_number: u16) -> Result<(), TunnelError> {
        self.mgmt
            .delete_tunnel_port(&self.locator, port_number, NO_REQUEST_OPTIONS)
            .await
            .map_err(|e| TunnelError::HttpError {
                error: e,
                reason: "failed to remove port from tunnel",
            })?;

        self.ports_tx.send_modify(|v| {
            v.remove(&(port_number as u32));
        });

        Ok(())
    }

    fn host_public_keys_for_endpoint(&self) -> Vec<String> {
        encode_host_public_keys(&self.host_keypair)
    }

    async fn create_websocket(
        &self,
        host_token: &str,
    ) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, TunnelEndpoint), TunnelError> {
        let endpoint = self
            .mgmt
            .update_tunnel_relay_endpoints(
                &self.locator,
                &TunnelEndpoint {
                    id: Some(format!("{}-relay", self.host_id)),
                    connection_mode: TunnelConnectionMode::TunnelRelay,
                    host_id: self.host_id.to_string(),
                    host_public_keys: self.host_public_keys_for_endpoint(),
                    port_uri_format: None,
                    port_ssh_command_format: None,
                    ssh_gateway_public_key: None,
                    tunnel_ssh_command: None,
                    tunnel_uri: None,
                    local_network_tunnel_endpoint: Default::default(),
                    tunnel_relay_tunnel_endpoint: Default::default(),
                },
                &TunnelRequestOptions {
                    authorization: Some(Authorization::Tunnel(host_token.to_string())),
                    ..TunnelRequestOptions::default()
                },
            )
            .await
            .map_err(|e| TunnelError::HttpError {
                error: e,
                reason: "failed to update tunnel endpoint for hosting",
            })?;

        let url = endpoint
            .tunnel_relay_tunnel_endpoint
            .host_relay_uri
            .as_deref()
            .ok_or(TunnelError::MissingHostEndpoint)?;

        let mut headers = vec![
            (
                "Authorization".to_string(),
                format!("tunnel {}", host_token),
            ),
            (
                "User-Agent".to_string(),
                self.mgmt.user_agent.to_str().unwrap().to_string(),
            ),
        ];
        headers.extend(
            self.mgmt
                .request_headers()
                .into_iter()
                .filter_map(|(name, value)| {
                    value
                        .to_str()
                        .ok()
                        .map(|value| (name.as_str().to_string(), value.to_string()))
                }),
        );
        headers.push((HOST_ID_HEADER_NAME.to_string(), self.host_id.to_string()));
        let header_refs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        let req = build_host_websocket_request(url, &header_refs)?;

        let cnx = if let Some(proxy) = &self.proxy {
            log::debug!("connecting via http_proxy on {}", proxy);
            connect_via_proxy(req, proxy).await?
        } else {
            connect_directly(req).await?
        };

        Ok((cnx, endpoint))
    }
}

fn build_host_websocket_request(
    url: &str,
    headers: &[(&str, &str)],
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, TunnelError> {
    let mut request = build_websocket_request(url, headers)?;
    if request.uri().scheme_str() != Some("wss") {
        return Err(TunnelError::InvalidHostEndpoint(
            "expected a wss relay URI".into(),
        ));
    }
    // Tungstenite requires the relay to select the requested protocol.
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        tokio_tungstenite::tungstenite::http::HeaderValue::from_static(HOST_RELAY_PROTOCOL),
    );
    Ok(request)
}

/// Generates the host key: ECDSA P-384, the same key type as the C# and
/// TypeScript SDK hosts.
fn generate_host_keypair() -> HostKeyPair {
    HostKeyPair::generate_ecdsa(HostKeyAlg::EcdsaNistp384)
        .expect("expected to generate ecdsa keypair")
}

/// Encodes the host's public key(s) for advertisement in a TunnelEndpoint.
///
/// We use the canonical SSH wire-format encoding of the public key (for RSA,
/// this is the "ssh-rsa" blob, regardless of which signature-hash variant the
/// peer negotiates; for ECDSA P-384, the "ecdsa-sha2-nistp384" blob). This is
/// the same form `RelayTunnelClient` compares against using
/// `PublicKey::to_base64()` during key exchange.
fn encode_host_public_keys(keypair: &HostKeyPair) -> Vec<String> {
    vec![keypair.public_key().to_base64()]
}

/// Type returned in a channel from `add_port_raw`. Use `into_rw` or
/// `into_split` for `AsyncRead` and `AsyncWrite` implementations.
///
/// All readers drain authenticated buffered data, then report clean EOF only
/// after the peer's authenticated EOF/CLOSE. Relay or transport failure is an
/// error, including when the session ends without authenticating channel EOF.
pub struct ForwardedPortConnection {
    port: u32,
    channel: Channel,
}

impl ForwardedPortConnection {
    /// Sends data on the connection.
    pub async fn send(&mut self, d: &[u8]) -> Result<(), ()> {
        self.channel.send(d).await.map_err(|_| ())
    }

    /// Receives buffered data, then `Ok(None)` only after the peer's
    /// authenticated EOF or CLOSE. Relay or transport failure returns
    /// `TunnelError::TunnelRelayDisconnected` after buffered data is drained.
    pub async fn recv(&mut self) -> Result<Option<Vec<u8>>, TunnelError> {
        self.channel
            .recv()
            .await
            .map_err(TunnelError::relay_disconnected)
    }

    /// Closes the forwarded connection.
    pub async fn close(self) {
        self.channel.close().await;
    }

    /// Returns an AsyncRead/AsyncWrite implementation for the connection.
    pub fn into_rw(self) -> ForwardedPortRW {
        let (w, r) = self.into_split();
        ForwardedPortRW(r, w)
    }

    /// Returns a split AsyncRead/AsyncWrite half for the connection.
    pub fn into_split(self) -> (ForwardedPortWriter, ForwardedPortReader) {
        let (reader, writer) = self.channel.split();
        (ForwardedPortWriter(writer), ForwardedPortReader(reader))
    }
}

/// AsyncWrite implementation that can be obtained from the ForwardedPortConnection.
pub struct ForwardedPortWriter(ChannelWriter);

impl AsyncWrite for ForwardedPortWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// AsyncRead implementation that can be obtained from the ForwardedPortConnection.
/// Reads propagate channel failures instead of reporting a clean EOF.
pub struct ForwardedPortReader(ChannelReader);

impl AsyncRead for ForwardedPortReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

pub struct ForwardedPortRW(ForwardedPortReader, ForwardedPortWriter);

impl AsyncRead for ForwardedPortRW {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for ForwardedPortRW {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        Pin::new(&mut self.1).poll_write(cx, buf)
    }
    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        Pin::new(&mut self.1).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        Pin::new(&mut self.1).poll_shutdown(cx)
    }
}

async fn serve_client_session(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    host_key: HostKeyPair,
    ports: watch::Receiver<PortMap>,
) -> Result<(), tunnels_ssh::Error> {
    let mut config = ServerConfig::new(host_key);
    config.limits = super::ssh_limits(1024 * 1024);
    serve_client_session_configured(stream, config, ports).await
}

async fn serve_client_session_configured(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    config: ServerConfig,
    ports: watch::Receiver<PortMap>,
) -> Result<(), tunnels_ssh::Error> {
    log::debug!("starting to serve host relay client session");
    let (session, mut events) = server::accept(stream, config).await?;
    log::debug!("host relay client session successfully authed");

    let announcements = advertise_ports(&session, ports.clone());
    tokio::pin!(announcements);
    let mut announcing = true;
    loop {
        tokio::select! {
            incoming = events.recv() => match incoming {
                Some(Incoming::ChannelOpen(open)) => {
                    // Unlike the C# and TypeScript hosts, which reject `direct-tcpip`,
                    // this host accepts it for the client's fallback to ports that were
                    // not announced in time. Both channel types use only the requested
                    // port: the requested host address is ignored, only ports in the
                    // forwarded port map are accepted, and the connection is passed to
                    // that port's local handler. A client cannot use either channel type
                    // to connect to other addresses or ports.
                    if !matches!(open.channel_type(), "forwarded-tcpip" | "direct-tcpip") {
                        open.reject(ChannelOpenFailure::UnknownChannelType, "unknown channel type")
                            .await;
                        continue;
                    }

                    let port = match open.tcpip_info() {
                        Some(info) => info.port,
                        None => {
                            open.reject(
                                ChannelOpenFailure::AdministrativelyProhibited,
                                "invalid TCP/IP channel",
                            )
                            .await;
                            continue;
                        }
                    };
                    let sender = ports.borrow().get(&port).cloned();
                    if let Some(sender) = sender {
                        let channel = open.accept().await?;
                        let connection = ForwardedPortConnection { port, channel };
                        log::debug!("Opened connection to port {}", connection.port);
                        // Dropping a failed send closes the connection if the receiver is gone.
                        sender.send(connection).ok();
                    } else {
                        log::debug!("rejecting connection to unknown port {}", port);
                        open.reject(
                            ChannelOpenFailure::AdministrativelyProhibited,
                            "unknown port",
                        )
                        .await;
                    }
                }
                Some(Incoming::GlobalRequest(request)) => request.reply(false),
                None => return session.closed().await,
            },
            result = &mut announcements, if announcing => {
                if let Err(error) = result {
                    session.request_disconnect(DisconnectReason::ByApplication, "port announcement failed").ok();
                    return Err(error);
                }
                announcing = false;
            },
        }
    }
}

async fn advertise_ports(
    session: &Session,
    mut ports: watch::Receiver<PortMap>,
) -> tunnels_ssh::Result<()> {
    // Keep requests below the driver's pending reply limit and keep peer
    // acknowledgements out of the channel-accept path.
    const CONCURRENT_ANNOUNCEMENTS: usize = 32;
    let mut advertised = HashSet::new();
    let mut replies = FuturesUnordered::new();
    let mut current: HashSet<_> = ports.borrow_and_update().keys().copied().collect();
    loop {
        let removed: Vec<_> = advertised.difference(&current).copied().collect();
        for port in removed {
            session
                .cancel_tcpip_forward_no_reply("127.0.0.1", port)
                .await?;
            advertised.remove(&port);
        }
        let added: Vec<_> = current
            .difference(&advertised)
            .take(CONCURRENT_ANNOUNCEMENTS - replies.len())
            .copied()
            .collect();
        for port in added {
            let reply = session.begin_tcpip_forward("127.0.0.1", port).await?;
            advertised.insert(port);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            replies.push(async move { (port, tokio::time::timeout_at(deadline, reply).await) });
        }
        tokio::select! {
            changed = ports.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                current = ports.borrow_and_update().keys().copied().collect();
            }
            Some((port, reply)) = replies.next(), if !replies.is_empty() => {
                if !reply.map_err(|_| tunnels_ssh::Error::Timeout)?? {
                    log::debug!("client declined port announcement for {port}");
                }
            }
        }
    }
}

/// Connects connections that are sent to the receiver to TCP services locally.
/// Runs until the receiver is closed (usually via `delete_port()`).
async fn forward_port_to_tcp(port: u16, mut rx: mpsc::UnboundedReceiver<ForwardedPortConnection>) {
    let ipv4_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let ipv6_addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port);
    while let Some(conn) = rx.recv().await {
        // Try connecting to ipv4 and ipv6 in parallel, using the first successful
        // connection in the stream. A downside is that it means if different sevices
        // are listening on the ports, the forwarded application is non-deterministic.
        //
        // But that's rare, and in other cases, one interface will time out and
        // one interface will work, so this lets us respond as quickly as possible.
        let mut futs = FuturesUnordered::new();
        futs.push(TcpStream::connect(&ipv4_addr));
        futs.push(TcpStream::connect(&ipv6_addr));

        let mut last_result = None;
        while let Some(r) = futs.next().await {
            let ok = r.is_ok();
            last_result = Some(r);
            // stop on first successful:
            if ok {
                break;
            }
        }

        // unwrap is safe since we know there will be at least one result:
        let mut stream = match last_result.unwrap() {
            Ok(s) => s,
            Err(e) => {
                log::info!("Error connecting forwarding to port {}, {}", port, e);
                conn.close().await;
                continue;
            }
        };

        log::debug!("Forwarded connection to port {}", port);

        tokio::spawn(async move {
            let mut conn = conn.into_rw();
            if let Err(error) = tokio::io::copy_bidirectional(&mut stream, &mut conn).await {
                log::debug!(
                    "error forwarding TCP connection on port {}: {}",
                    port,
                    error
                );
                // A zero linger time resets the connection without blocking on drop.
                #[allow(deprecated)]
                let _ = stream.set_linger(Some(Duration::ZERO));
            }
        });
    }
}

pub struct RelayHandle {
    endpoint: TunnelEndpoint,
    session: Session,
    join: JoinHandle<Result<(), tunnels_ssh::Error>>,
}

impl RelayHandle {
    /// Gets the endpoint this relay is connected to.
    pub fn endpoint(&self) -> &TunnelEndpoint {
        &self.endpoint
    }

    /// Closes the tunnel and waits for all associated tasks to end.
    pub async fn close(mut self) -> Result<(), TunnelError> {
        let result = self
            .session
            .disconnect(DisconnectReason::ByApplication, "disconnect")
            .await;
        (&mut self.join).await.ok();
        result.map_err(TunnelError::relay_disconnected)
    }
}

impl Drop for RelayHandle {
    fn drop(&mut self) {
        self.session
            .request_disconnect(DisconnectReason::ByApplication, "host handle dropped")
            .ok();
        self.join.abort();
    }
}

impl std::future::Future for RelayHandle {
    type Output = Result<(), TunnelError>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        match std::future::Future::poll(Pin::new(&mut self.join), cx) {
            Poll::Ready(r) => Poll::Ready(match r {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(e)) => Err(TunnelError::relay_disconnected(e)),
                Err(_) => Ok(()),
            }),
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::relay_tunnel_client::{
        tests::{loopback_forwarder, receive_prefix, ReceiveEnd, ReceiveProxy},
        ClientRelayHandle,
    };
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn host_websocket_requires_tls() {
        assert!(matches!(
            build_host_websocket_request(
                "ws://relay.example.invalid/",
                &[("Authorization", "tunnel test")],
            ),
            Err(TunnelError::InvalidHostEndpoint(_))
        ));
    }

    #[tokio::test]
    async fn host_websocket_requires_the_legacy_subprotocol() {
        use tokio_tungstenite::tungstenite::{
            handshake::server::{Request, Response},
            http::HeaderValue,
        };

        for selected in [
            None,
            Some("tunnel-relay-host-v1-ssh"),
            Some(HOST_RELAY_PROTOCOL),
        ] {
            let request = build_host_websocket_request(
                "wss://relay.example.invalid/",
                &[("Sec-WebSocket-Protocol", "overridden")],
            )
            .unwrap();
            let (client, server) = tokio::io::duplex(4096);
            let (result, server) = tokio::join!(
                tokio_tungstenite::client_async(request, client),
                tokio_tungstenite::accept_hdr_async(
                    server,
                    |request: &Request, mut response: Response| {
                        assert_eq!(
                            request.headers()["Sec-WebSocket-Protocol"],
                            HOST_RELAY_PROTOCOL
                        );
                        if let Some(protocol) = selected {
                            response.headers_mut().insert(
                                "Sec-WebSocket-Protocol",
                                HeaderValue::from_static(protocol),
                            );
                        }
                        Ok(response)
                    }
                ),
            );
            assert!(server.is_ok());
            assert_eq!(result.is_ok(), selected == Some(HOST_RELAY_PROTOCOL));
        }
    }

    #[tokio::test]
    #[ignore = "requires the .NET 10 SDK for the independent TLS relay fixture"]
    async fn legacy_outer_ssh_forwards_an_encrypted_inner_session() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        use tokio::{io::AsyncBufReadExt, process::Command};

        tokio::time::timeout(Duration::from_secs(120), async {
            let host = RelayTunnelHost::new(
                TunnelLocator::Name("offline".to_string()),
                crate::management::new_tunnel_management("offline-relay-interop").into(),
            );
            let (tx, mut forwarded) = mpsc::unbounded_channel();
            host.ports_tx.send_modify(|ports| {
                ports.insert(8080, tx);
            });
            let project = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/test/relay-ssh/RelaySsh.csproj"
            );
            let mut fixture = Command::new("dotnet")
                .args(["run", "--project", project, "--verbosity", "quiet", "--"])
                .arg(host.host_keypair.public_key().to_base64())
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut output = tokio::io::BufReader::new(fixture.stdout.take().unwrap()).lines();
            let mut ca = None;
            let port = loop {
                let line = output
                    .next_line()
                    .await
                    .unwrap()
                    .expect("relay fixture exited before listening");
                if let Some(der) = line.strip_prefix("CA=") {
                    ca = Some(STANDARD.decode(der).unwrap());
                } else if let Some(port) = line.strip_prefix("PORT=") {
                    break port.parse::<u16>().unwrap();
                } else {
                    eprintln!("{line}");
                }
            };
            let ca = native_tls::Certificate::from_der(&ca.expect("missing TLS test CA")).unwrap();
            let connector = native_tls::TlsConnector::builder()
                .disable_built_in_roots(true)
                .add_root_certificate(ca)
                .build()
                .unwrap();
            let request = build_host_websocket_request(
                &format!("wss://localhost:{port}/relay"),
                &[("Authorization", "tunnel loopback-test")],
            )
            .unwrap();
            let (websocket, _) = tokio_tungstenite::connect_async_tls_with_config(
                request,
                None,
                false,
                Some(tokio_tungstenite::Connector::NativeTls(connector)),
            )
            .await
            .unwrap();
            let endpoint = serde_json::from_value(serde_json::json!({
                "connectionMode": "TunnelRelay",
                "hostId": "offline",
            }))
            .unwrap();
            let mut relay = host.connect_outer(websocket, endpoint).await.unwrap();
            let mut channel = tokio::select! {
                connection = forwarded.recv() => connection.expect("forwarded port was removed"),
                status = fixture.wait() => panic!("relay fixture exited before forwarding: {status:?}"),
                status = &mut relay => panic!("outer SSH session ended before forwarding: {status:?}"),
            };
            let mut count = 0;
            while let Some(data) = channel.recv().await.unwrap() {
                count += data.len();
                channel.send(&data).await.unwrap();
            }
            assert_eq!(count, 4 * 1024 * 1024);
            assert!(fixture.wait().await.unwrap().success());
            relay.await.unwrap();
        })
        .await
        .expect("legacy outer SSH fixture did not complete");
    }

    fn run_builtin_forwarder_regression(scenario: impl std::future::Future<Output = ()>) {
        // A private runtime also owns the SDK's detached per-connection tasks.
        // Dropping it cleans up every task and socket on success, panic or timeout.
        let result = {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime
                .block_on(async { tokio::time::timeout(Duration::from_secs(30), scenario).await })
        };
        result.expect("built-in TCP forwarders exceeded the overall 30-second deadline");
    }

    async fn builtin_forwarders() -> (TcpStream, TcpStream, impl std::future::Future<Output = ()>) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (port_tx, port_rx) = mpsc::unbounded_channel();
        let (ports_tx, ports_rx) = watch::channel(HashMap::from([(port as u32, port_tx)]));
        let forwarder = tokio::spawn(forward_port_to_tcp(port, port_rx));
        let key = HostKeyPair::generate_rsa(2048).unwrap();
        let pin = key.public_key().to_base64();
        let (host_stream, client_stream) = tokio::io::duplex(64 * 1024);
        let host = tokio::spawn(serve_client_session(host_stream, key, ports_rx));
        let mut config = ClientConfig::new(move |key| key.to_base64() == pin);
        config.security = Security::Encrypted;
        config.limits = super::super::ssh_limits(1024 * 1024);
        let (session, events) = client::connect(client_stream, config).await.unwrap();
        let handle = ClientRelayHandle::new(session, events);
        let (local, local_forwarder) = loopback_forwarder(&handle, port).await;
        let (remote, _) = listener.accept().await.unwrap();
        let cleanup = async move {
            handle.close().await.unwrap();
            host.await.unwrap().unwrap();
            drop(ports_tx);
            forwarder.await.unwrap();
            local_forwarder.await.unwrap().unwrap();
        };
        (local, remote, cleanup)
    }

    fn forwarder_payload(length: usize, seed: u8) -> Vec<u8> {
        (0..length)
            .map(|index| ((index * 31) ^ (index >> 8) ^ (index >> 16)) as u8 ^ seed)
            .collect()
    }

    async fn exchange_full_duplex(
        stream: TcpStream,
        sent: &[u8],
        expected: &[u8],
        start: &tokio::sync::Barrier,
        finished: &tokio::sync::Barrier,
        direction: &str,
    ) -> io::Result<()> {
        let (mut reader, mut writer) = stream.into_split();
        let mut received = vec![0; expected.len()];
        start.wait().await;
        tokio::try_join!(writer.write_all(sent), async {
            reader.read_exact(&mut received).await?;
            Ok::<_, io::Error>(())
        })?;
        assert!(
            received == expected,
            "{direction}: full-duplex payload was corrupted"
        );
        // Neither application half-closes until both complete payloads arrived.
        finished.wait().await;
        writer.shutdown().await
    }

    #[test]
    fn sdk_builtin_forwarders_full_duplex_exceeds_ssh_window() {
        run_builtin_forwarder_regression(async {
            let (local, remote, cleanup) = builtin_forwarders().await;
            let to_host = forwarder_payload(16 * 1024 * 1024, 0x37);
            let to_client = forwarder_payload(16 * 1024 * 1024, 0xa9);
            let start = tokio::sync::Barrier::new(2);
            let finished = tokio::sync::Barrier::new(2);
            tokio::try_join!(
                exchange_full_duplex(
                    local,
                    &to_host,
                    &to_client,
                    &start,
                    &finished,
                    "host to client",
                ),
                exchange_full_duplex(
                    remote,
                    &to_client,
                    &to_host,
                    &start,
                    &finished,
                    "client to host",
                ),
            )
            .unwrap();
            cleanup.await;
        });
    }

    #[test]
    fn sdk_builtin_forwarders_tcp_half_close_preserves_reply() {
        run_builtin_forwarder_regression(async {
            let (mut local, mut remote, cleanup) = builtin_forwarders().await;
            let request = b"reply only after request EOF";
            let reply = forwarder_payload(2 * 1024 * 1024, 0x63);
            tokio::try_join!(
                async {
                    local.write_all(request).await?;
                    local.shutdown().await?;
                    let mut received = Vec::new();
                    local.read_to_end(&mut received).await?;
                    assert!(
                        received == reply,
                        "TCP half-close truncated the server reply"
                    );
                    Ok::<_, io::Error>(())
                },
                async {
                    let mut received = Vec::new();
                    remote.read_to_end(&mut received).await?;
                    assert_eq!(received, request);
                    remote.write_all(&reply).await?;
                    remote.shutdown().await?;
                    Ok::<_, io::Error>(())
                },
            )
            .unwrap();
            drop((local, remote));
            cleanup.await;
        });
    }

    async fn check_forwarded_port_recv(end: ReceiveEnd) {
        tokio::time::timeout(Duration::from_secs(30), async {
            let key = HostKeyPair::generate_rsa(2048).unwrap();
            let pin = key.public_key().to_base64();
            let (port_tx, mut port_rx) = mpsc::unbounded_channel();
            let (_ports_tx, ports_rx) = watch::channel(HashMap::from([(8080, port_tx)]));
            let (receiver, peer, mut proxy) = ReceiveProxy::new();
            let mut host_config = ServerConfig::new(key);
            host_config.security = Security::Encrypted;
            host_config.limits = super::super::ssh_limits(1024 * 1024);
            let host = tokio::spawn(serve_client_session_configured(
                receiver,
                host_config,
                ports_rx,
            ));
            let mut client_config = ClientConfig::new(move |key| key.to_base64() == pin);
            client_config.security = Security::Encrypted;
            let (session, events) = client::connect(peer, client_config).await.unwrap();
            let handle = ClientRelayHandle::new(session.clone(), events);
            let mut channel = session
                .open_direct_tcpip("127.0.0.1", 8080, "127.0.0.1", 0)
                .await
                .unwrap();
            let mut connection = port_rx.recv().await.unwrap();
            let chunks = receive_prefix();
            for chunk in &chunks {
                channel.send(chunk).await.unwrap();
            }
            // The serving loop replies only after dispatching the complete prefix.
            assert!(!session
                .global_request("recv-prefix-barrier", &[], true)
                .await
                .unwrap());
            match end {
                ReceiveEnd::Truncated => proxy.cut().await,
                ReceiveEnd::BadTag => {
                    proxy.corrupt_next_packet();
                    channel.send(b"unauthenticated suffix").await.unwrap();
                }
                ReceiveEnd::Eof => channel.eof().await.unwrap(),
                ReceiveEnd::Close => channel.close().await,
            }
            let failed = matches!(end, ReceiveEnd::Truncated | ReceiveEnd::BadTag);
            let mut host = Some(host);
            if failed {
                assert!(host.take().unwrap().await.unwrap().is_err());
                if matches!(end, ReceiveEnd::BadTag) {
                    proxy.assert_corrupted();
                }
            }
            let expected: Vec<u8> = chunks.concat();
            let mut received = Vec::new();
            while received.len() < expected.len() {
                let data = connection
                    .recv()
                    .await
                    .expect("authenticated prefix must precede the terminal result")
                    .expect("prefix must not end early");
                assert!(!data.is_empty());
                received.extend(data);
            }
            assert_eq!(received, expected);
            for _ in 0..2 {
                let result = connection.recv().await;
                if failed {
                    assert!(
                        matches!(result, Err(TunnelError::TunnelRelayDisconnected(_))),
                        "expected sticky relay failure after {end:?}, got {result:?}"
                    );
                } else {
                    assert_eq!(result.unwrap(), None, "authenticated {end:?}");
                }
            }
            if let Some(host) = host {
                handle.close().await.unwrap();
                host.await.unwrap().unwrap();
            }
        })
        .await
        .expect("ForwardedPortConnection::recv regression deadline");
    }

    #[tokio::test]
    async fn forwarded_port_recv_drains_prefix_before_sticky_transport_truncation() {
        check_forwarded_port_recv(ReceiveEnd::Truncated).await;
    }

    #[tokio::test]
    async fn forwarded_port_recv_drains_prefix_before_sticky_bad_tag() {
        check_forwarded_port_recv(ReceiveEnd::BadTag).await;
    }

    #[tokio::test]
    async fn forwarded_port_recv_drains_prefix_before_authenticated_eof() {
        check_forwarded_port_recv(ReceiveEnd::Eof).await;
    }

    #[tokio::test]
    async fn forwarded_port_recv_drains_prefix_before_authenticated_close() {
        check_forwarded_port_recv(ReceiveEnd::Close).await;
    }

    #[tokio::test]
    async fn sdk_client_connects_to_announced_port_and_recv_distinguishes_failure() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let key = HostKeyPair::generate_rsa(2048).unwrap();
            let pin = key.public_key().to_base64();
            let (port_tx, mut port_rx) = mpsc::unbounded_channel();
            let (_ports_tx, ports_rx) = watch::channel(HashMap::from([(8080, port_tx)]));
            let (host_stream, client_stream) = tokio::io::duplex(64 * 1024);
            let host = tokio::spawn(serve_client_session(host_stream, key, ports_rx));
            let (session, events) = client::connect(
                client_stream,
                ClientConfig::new(move |key| key.to_base64() == pin),
            )
            .await
            .unwrap();
            let handle = ClientRelayHandle::new(session, events);
            let mut client = handle.connect_to_port(8080).await.unwrap();
            let mut connection = port_rx.recv().await.unwrap();
            client.send(b"echo").await.unwrap();
            let data = connection.recv().await.unwrap().unwrap();
            connection.send(&data).await.unwrap();
            assert_eq!(client.recv().await.unwrap(), Some(b"echo".to_vec()));
            client.close().await;
            assert_eq!(connection.recv().await.unwrap(), None);
            connection.close().await;

            let mut client = handle.connect_to_port(8080).await.unwrap();
            let mut connection = port_rx.recv().await.unwrap();
            client.send(b"prefix").await.unwrap();
            assert_eq!(connection.recv().await.unwrap(), Some(b"prefix".to_vec()));
            handle.close().await.unwrap();
            assert!(matches!(
                connection.recv().await,
                Err(TunnelError::TunnelRelayDisconnected(_))
            ));
            host.await.unwrap().unwrap();
        })
        .await
        .expect("SDK client/host deadline");
    }

    #[tokio::test]
    async fn sdk_inner_session_rekeys_mid_transfer_in_both_roles() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        tokio::time::timeout(Duration::from_secs(30), async {
            for host_initiates in [true, false] {
                let key = HostKeyPair::generate_rsa(2048).unwrap();
                let pin = key.public_key().to_base64();
                let verifications = Arc::new(AtomicUsize::new(0));
                let observed = verifications.clone();
                let (port_tx, mut port_rx) = mpsc::unbounded_channel();
                let (_ports_tx, ports_rx) = watch::channel(HashMap::from([(8080, port_tx)]));
                let (host_stream, client_stream) = tokio::io::duplex(64 * 1024);
                let mut host_config = ServerConfig::new(key);
                host_config.limits = super::super::ssh_limits(1024 * 1024);
                let mut client_config = ClientConfig::new(move |key| {
                    observed.fetch_add(1, Ordering::SeqCst);
                    key.to_base64() == pin
                });
                client_config.limits = super::super::ssh_limits(1024 * 1024);
                // Lower only one side's threshold to verify initiation by each role.
                if host_initiates {
                    host_config.limits.rekey_bytes = 64 * 1024;
                } else {
                    client_config.limits.rekey_bytes = 64 * 1024;
                }
                let host = tokio::spawn(serve_client_session_configured(
                    host_stream,
                    host_config,
                    ports_rx,
                ));
                let (session, events) =
                    client::connect(client_stream, client_config).await.unwrap();
                let handle = ClientRelayHandle::new(session, events);
                let mut stream = handle.connect_to_port(8080).await.unwrap().into_rw();
                assert_eq!(verifications.load(Ordering::SeqCst), 1);
                let echo = tokio::spawn(async move {
                    let mut connection = port_rx.recv().await.unwrap();
                    while let Some(data) = connection.recv().await.unwrap() {
                        connection.send(&data).await.unwrap();
                    }
                    connection.close().await;
                });
                let mut sent = vec![0u8; 16 * 1024];
                let mut received = vec![0u8; sent.len()];
                for chunk in 0..32 {
                    for (index, byte) in sent.iter_mut().enumerate() {
                        *byte = (index as u32 * 31 + chunk) as u8;
                    }
                    stream.write_all(&sent).await.unwrap();
                    stream.flush().await.unwrap();
                    stream.read_exact(&mut received).await.unwrap();
                    assert_eq!(received, sent);
                    if chunk == 15 {
                        assert!(
                            verifications.load(Ordering::SeqCst) > 1,
                            "no mid-transfer rekey (host initiates: {host_initiates})"
                        );
                    }
                }
                stream.shutdown().await.unwrap();
                assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
                echo.await.unwrap();
                handle.close().await.unwrap();
                host.await.unwrap().unwrap();
            }
        })
        .await
        .expect("SDK rekey deadline");
    }

    #[tokio::test]
    async fn failed_channel_resets_forwarded_tcp_connection() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let key = HostKeyPair::generate_rsa(2048).unwrap();
            let pin = key.public_key().to_base64();
            let (a, b) = tokio::io::duplex(64 * 1024);
            let ((client, _client_events), (_server, mut events)) = tokio::try_join!(
                client::connect(a, ClientConfig::new(move |key| key.to_base64() == pin)),
                server::accept(b, ServerConfig::new(key)),
            )
            .unwrap();
            let (mut channel, forwarded) =
                tokio::try_join!(client.open_channel("test", &[]), async {
                    match events.recv().await.unwrap() {
                        Incoming::ChannelOpen(open) => open.accept().await,
                        _ => panic!("expected channel offer"),
                    }
                },)
                .unwrap();
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let port = listener.local_addr().unwrap().port();
            let (tx, rx) = mpsc::unbounded_channel();
            let forwarder = tokio::spawn(forward_port_to_tcp(port, rx));
            assert!(tx
                .send(ForwardedPortConnection {
                    port: port as u32,
                    channel: forwarded,
                })
                .is_ok());
            drop(tx);
            let (mut local, _) = listener.accept().await.unwrap();
            channel.send(b"prefix").await.unwrap();
            local.read_exact(&mut [0; 6]).await.unwrap();
            client
                .disconnect(DisconnectReason::ByApplication, "test complete")
                .await
                .unwrap();
            let result = local.read_to_end(&mut Vec::new()).await;
            forwarder.await.unwrap();
            assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::ConnectionReset));
        })
        .await
        .expect("forwarder deadline");
    }

    #[test]
    fn host_key_is_ecdsa_in_canonical_ssh_wire_form() {
        let keypair = generate_host_keypair();
        assert_eq!(keypair.public_key().key_type(), "ecdsa-sha2-nistp384");
        assert_eq!(
            encode_host_public_keys(&keypair),
            vec![keypair.public_key().to_base64()]
        );
    }

    #[tokio::test]
    async fn inner_session_forwards_ports_and_connections() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let keypair = HostKeyPair::generate_rsa(2048).expect("generate rsa keypair");
            let host_key = keypair.public_key().to_base64();
            let (port_tx, mut port_rx) = mpsc::unbounded_channel();
            let mut ports = PortMap::new();
            ports.insert(8080, port_tx);
            let (ports_tx, ports_rx) = watch::channel(ports);
            let (host_stream, client_stream) = tokio::io::duplex(64 * 1024);
            let host = tokio::spawn(serve_client_session(host_stream, keypair, ports_rx));
            let config = ClientConfig::new(move |key| key.to_base64() == host_key);
            let (session, mut events) = client::connect(client_stream, config).await.unwrap();

            let Incoming::GlobalRequest(offer) = events.recv().await.unwrap() else {
                panic!("expected port advertisement");
            };
            assert_eq!(offer.name(), "tcpip-forward");
            assert!(offer.want_reply());
            assert_eq!(
                offer.tcpip_forward_info(),
                Some(("127.0.0.1".to_string(), 8080))
            );
            // Hold the acknowledgement while opening a connection to the port.
            let mut channel = session
                .open_direct_tcpip("127.0.0.1", 8080, "127.0.0.1", 0)
                .await
                .unwrap();
            let mut connection = port_rx.recv().await.unwrap();
            assert_eq!(connection.port, 8080);
            channel.send(b"to host").await.unwrap();
            assert_eq!(connection.recv().await.unwrap().unwrap(), b"to host");
            connection.send(b"to client").await.unwrap();
            assert_eq!(channel.recv().await.unwrap().unwrap(), b"to client");

            assert!(matches!(
                session
                    .open_direct_tcpip("127.0.0.1", 9999, "127.0.0.1", 0)
                    .await,
                Err(tunnels_ssh::Error::ChannelOpenFailed {
                    reason: ChannelOpenFailure::AdministrativelyProhibited,
                    ..
                })
            ));

            ports_tx.send_modify(|ports| {
                ports.remove(&8080);
            });
            let Incoming::GlobalRequest(cancel) = events.recv().await.unwrap() else {
                panic!("expected port withdrawal");
            };
            assert_eq!(cancel.name(), "cancel-tcpip-forward");
            assert_eq!(
                cancel.tcpip_forward_info(),
                Some(("127.0.0.1".to_string(), 8080))
            );
            assert!(!cancel.want_reply());
            offer.reply(true);

            let (mut writer, mut reader) = connection.into_split();
            writer.write_all(b"split").await.unwrap();
            assert_eq!(channel.recv().await.unwrap().unwrap(), b"split");
            channel.eof().await.unwrap();
            assert_eq!(reader.read(&mut [0u8; 8]).await.unwrap(), 0);
            writer.shutdown().await.unwrap();
            assert_eq!(channel.recv().await.unwrap(), None);
            channel.close().await;

            session
                .disconnect(DisconnectReason::ByApplication, "done")
                .await
                .unwrap();
            host.await.unwrap().unwrap();
        })
        .await
        .expect("inner session timed out");
    }

    #[tokio::test]
    async fn dropping_host_handle_disconnects_idle_peer() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let key = HostKeyPair::generate_rsa(2048).unwrap();
            let pin = key.public_key().to_base64();
            let (a, b) = tokio::io::duplex(64 * 1024);
            let ((session, mut events), (peer, _peer_events)) = tokio::try_join!(
                client::connect(a, ClientConfig::new(move |key| key.to_base64() == pin)),
                server::accept(b, ServerConfig::new(key)),
            )
            .unwrap();
            let outer = session.clone();
            let join = tokio::spawn(async move {
                while events.recv().await.is_some() {}
                outer.closed().await
            });
            let endpoint = serde_json::from_value(serde_json::json!({
                "connectionMode": "TunnelRelay",
                "hostId": "loopback"
            }))
            .unwrap();
            drop(RelayHandle {
                endpoint,
                session,
                join,
            });
            peer.closed().await.unwrap();
        })
        .await
        .expect("host session stayed open after handle drop");
    }
}
