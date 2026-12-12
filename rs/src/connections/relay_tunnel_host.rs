// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

use std::{
    collections::HashMap,
    env, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::Arc,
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
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::{
    future::{AbortHandle, AbortRegistration, Abortable},
    stream::FuturesUnordered,
    FutureExt, StreamExt,
};
use russh::{
    keys::{
        ssh_key::private::{KeypairData, RsaKeypair},
        Algorithm, EcdsaCurve, HashAlg, PrivateKey, PublicKeyOrCertificate,
    },
    server::Server as ServerTrait,
    ChannelMsg, ChannelOpenFailure,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, DuplexStream},
    net::TcpStream,
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

use super::{
    errors::TunnelError,
    io::forward_tcp_channel,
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
const ENCRYPTED_HOST_PROTOCOL: &str = "tunnel-relay-host-v1-ssh";
const CLIENT_STREAM_CHANNEL: &str = "client-ssh-session-stream";
const RELAY_CHANNEL_WINDOW: u32 = 5 * 1024 * 1024;
const RELAY_CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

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
    host_keypair: PrivateKey,
}

/// Hello friend. You're probably here because you want to change how tunnel
/// connections work! Here's how it works.
///
/// ## Overall Communication
///
/// Tunneling communicates via SSH over websockets. Data is sent fairly opaquely in
/// binary websocket messages. We use Tungstenite for the websocket, and then
/// wrap it into an AsyncRead/AsyncWrite type that we can give to the websocket
/// library, russh.
///
/// We then connect to the relay over encrypted SSH. The relay authorizes the
/// WebSocket using the host token, and SSH uses the "none" authentication method.
/// Once a client connects to the other end of the tunnel, the relay will
/// open a new Channel from the server (of type "client-ssh-session-stream").
///
/// The stream of data over this channel is actually an SSH client connection.
/// So, for each client, we create an SSH server instance, and do some more
/// work to make that channel AsyncRead/AsyncWrite as well. (Note that this
/// client actually does do a key exchange and it data is encrypted.) Once
/// established, the host (this program) requests the client to forward the
/// ports that it via `tcpip-forward` requests. Clients then open
/// `forwarded-tcpip` channels for each new connection.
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
/// When the relay opens a channel for a client, a bounded stream carries its
/// data to the inner SSH server, which runs in its own Tokio task.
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
            host_keypair: generate_host_key(),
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
        let cnx = AsyncRWWebSocket::new(super::ws::AsyncRWWebSocketOptions {
            websocket: cnx,
            ping_interval: Duration::from_secs(60),
            ping_timeout: Duration::from_secs(10),
        });

        let (mut client_session, mut channels) = RelayTunnelHost::make_ssh_client(cnx)
            .await
            .map_err(TunnelError::TunnelRelayDisconnected)?;

        log::debug!("established host relay primary session");

        let (close, mut close_requested) = oneshot::channel();
        let ports_rx = self.ports_rx.clone();
        let host_keypair = self.host_keypair.clone();
        let join = tokio::spawn(async move {
            let mut server = RelayTunnelHost::make_ssh_server(host_keypair);
            loop {
                tokio::select! {
                    result = &mut client_session => return result,
                    _ = &mut close_requested => {
                        client_session
                            .disconnect(russh::Disconnect::ByApplication, "disconnect", "en")
                            .await?;
                        return client_session.await;
                    }
                    channel = channels.recv() => match channel {
                        Some(stream) => {
                            server.run_stream(stream, ports_rx.clone());
                        }
                        None => return client_session.await,
                    },
                }
            }
        });

        Ok(RelayHandle {
            endpoint,
            join,
            close,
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

    fn make_ssh_server(keypair: PrivateKey) -> Server {
        let c = russh::server::Config {
            inactivity_timeout: None,
            auth_rejection_time: std::time::Duration::from_secs(5),
            keys: vec![keypair],
            window_size: 1024 * 1024,
            preferred: russh::Preferred {
                key: (&[
                    Algorithm::Rsa {
                        hash: Some(HashAlg::Sha256),
                    },
                    Algorithm::Rsa {
                        hash: Some(HashAlg::Sha512),
                    },
                ][..])
                    .into(),
                compression: (&[
                    russh::compression::ZLIB,
                    russh::compression::ZLIB_LEGACY,
                    russh::compression::NONE,
                ][..])
                    .into(),
                ..russh::Preferred::DEFAULT
            },
            limits: russh::Limits {
                rekey_read_limit: usize::MAX,
                rekey_time_limit: Duration::MAX,
                rekey_write_limit: usize::MAX,
            },
            ..Default::default()
        };

        let config = Arc::new(c);
        Server { config }
    }

    fn host_public_keys_for_endpoint(&self) -> Vec<String> {
        encode_host_public_keys(&self.host_keypair)
    }

    async fn make_ssh_client(
        rw: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    ) -> Result<
        (
            russh::client::Handle<Client>,
            mpsc::Receiver<RelayClientStream>,
        ),
        russh::Error,
    > {
        let config = russh::client::Config {
            window_size: RELAY_CHANNEL_WINDOW,
            preferred: russh::Preferred {
                kex: (&[russh::kex::ECDH_SHA2_NISTP256, russh::kex::DH_G16_SHA512][..]).into(),
                key: (&[Algorithm::Ecdsa {
                    curve: EcdsaCurve::NistP256,
                }][..])
                    .into(),
                cipher: (&[russh::cipher::AES_256_CTR][..]).into(),
                mac: (&[russh::mac::HMAC_SHA256_ETM][..]).into(),
                compression: (&[russh::compression::NONE][..]).into(),
                ..russh::Preferred::DEFAULT
            },
            limits: russh::Limits {
                // Microsoft SSH initiates rekey at 512 MiB and does not accept
                // unsolicited rekey. Keep russh's 1 GiB byte limits as a ceiling.
                rekey_time_limit: Duration::MAX,
                ..russh::Limits::default()
            },
            ..Default::default()
        };

        let config = Arc::new(config);
        let (client, rx) = Client::new();
        let mut session = russh::client::connect_stream(config, rw, client).await?;
        if !session.authenticate_none("tunnel").await?.success() {
            return Err(russh::Error::NotAuthenticated);
        }

        Ok((session, rx))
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

/// Encodes the host's public key(s) for advertisement in a TunnelEndpoint.
///
/// Advertise the canonical SSH wire encoding ("ssh-rsa"), not the RSA
/// signature algorithm name negotiated during key exchange.
fn encode_host_public_keys(keypair: &PrivateKey) -> Vec<String> {
    vec![STANDARD.encode(
        keypair
            .public_key()
            .to_bytes()
            .expect("expected to encode host public key"),
    )]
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
    // Tungstenite requires the server to select the one requested protocol.
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        tokio_tungstenite::tungstenite::http::HeaderValue::from_static(ENCRYPTED_HOST_PROTOCOL),
    );
    Ok(request)
}

fn generate_host_key() -> PrivateKey {
    let keypair =
        RsaKeypair::random(&mut rand_ssh::rng(), 2048).expect("expected to generate RSA keypair");
    PrivateKey::new(KeypairData::Rsa(keypair), "").expect("expected to construct RSA host key")
}

/// Type returned in a channel from `add_forwarded_port_raw`, implementing
/// `AsyncRead` and `AsyncWrite`.
pub struct ForwardedPortConnection {
    port: u32,
    channel: russh::Channel<russh::server::Msg>,
}

impl ForwardedPortConnection {
    /// Sends data on the connection.
    pub async fn send(&mut self, d: &[u8]) -> Result<(), ()> {
        self.channel.data(d).await.map_err(|_| ())
    }

    /// Receives data from the connection, returning None when the peer stops sending.
    pub async fn recv(&mut self) -> Option<Vec<u8>> {
        loop {
            match self.channel.wait().await? {
                ChannelMsg::Data { data } => return Some(data.to_vec()),
                ChannelMsg::Eof | ChannelMsg::Close => return None,
                _ => {}
            }
        }
    }

    /// Closes the forwarded connection.
    pub async fn close(self) {
        self.channel.close().await.ok();
    }

    /// Returns an AsyncRead/AsyncWrite implementation for the connection.
    pub fn into_rw(self) -> ForwardedPortRW {
        let (w, r) = self.into_split();
        ForwardedPortRW(r, w)
    }

    /// Returns a split AsyncRead/AsyncWrite half for the connection.
    pub fn into_split(self) -> (ForwardedPortWriter, ForwardedPortReader) {
        let (reader, writer) = tokio::io::split(self.channel.into_stream());
        (ForwardedPortWriter(writer), ForwardedPortReader(reader))
    }
}

type ForwardedPortStream = russh::ChannelStream<russh::server::Msg>;

/// AsyncWrite implementation that can be obtained from the ForwardedPortConnection.
pub struct ForwardedPortWriter(tokio::io::WriteHalf<ForwardedPortStream>);

impl AsyncWrite for ForwardedPortWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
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
pub struct ForwardedPortReader(tokio::io::ReadHalf<ForwardedPortStream>);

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

#[derive(Clone)]
struct Server {
    config: Arc<russh::server::Config>,
}

impl Server {
    pub fn run_stream(
        &mut self,
        connection: RelayClientStream,
        mut ports: watch::Receiver<PortMap>,
    ) -> JoinHandle<Result<(), russh::Error>> {
        let mut server_session = self.new_client(None);
        let mut server_connection_rx = server_session.take_rx().expect("expected to have tx");
        let authed_rx = server_session.take_authed().expect("expected to have rx");

        let config = self.config.clone();
        tokio::spawn(async move {
            let RelayClientStream {
                stream,
                abort,
                _stream_alive,
            } = connection;
            let serve = async move {
                log::debug!("starting to serve host relay client session");
                let (handle, session) = russh::server::start_stream(config, stream, server_session)
                    .await
                    .inspect_err(|e| log::error!("error handshaking session: {}", e))?;

                let forward_ports = async move {
                    if authed_rx.await.is_err() {
                        log::debug!("connection closed before auth");
                        return Ok(());
                    }

                    log::debug!("host relay client session successfully authed");
                    let mut known_ports: PortMap = HashMap::new();
                    let mut watch_ports = true;

                    loop {
                        tokio::select! {
                            cnx = server_connection_rx.recv() => match cnx {
                                Some(cnx) => {
                                    if let Some(p) = known_ports.get(&cnx.port) {
                                        p.send(cnx).ok(); // ignore error, could have dropped in the meantime
                                    } else {
                                        log::debug!("rejecting connection to unknown port {}", cnx.port);
                                        cnx.close().await;
                                    }
                                },
                                None => {
                                    log::debug!("no more connections on host relay client session, ending");
                                    return Ok(());
                                },
                            },
                            change = ports.changed(), if watch_ports => {
                                if change.is_err() {
                                    watch_ports = false;
                                    continue;
                                }
                                let new_ports = ports.borrow().clone();
                                for port in new_ports.keys() {
                                    if !known_ports.contains_key(port) {
                                        handle.forward_tcpip("127.0.0.1".to_string(), *port).await.ok();
                                    }
                                }
                                for port in known_ports.keys() {
                                    if !new_ports.contains_key(port) {
                                        handle.cancel_forward_tcpip("127.0.0.1".to_string(), *port).await.ok();
                                    }
                                }

                                known_ports = new_ports;
                            },
                        }
                    }
                };
                tokio::select! {
                    result = session => result,
                    result = forward_ports => result,
                }
            };
            // Cancel the inner session if it cannot finish draining or the pump fails.
            Abortable::new(serve, abort).await.unwrap_or(Ok(()))
        })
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
        let stream = match last_result.unwrap() {
            Ok(s) => s,
            Err(e) => {
                log::info!("Error connecting forwarding to port {}, {}", port, e);
                conn.close().await;
                continue;
            }
        };

        log::debug!("Forwarded connection to port {}", port);

        tokio::spawn(async move {
            if let Err(e) = forward_tcp_channel(stream, conn.channel).await {
                log::debug!(
                    "Error forwarding local TCP connection on port {}: {}",
                    port,
                    e
                );
            }
        });
    }
}

impl ServerTrait for Server {
    type Handler = ServerHandle;
    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> ServerHandle {
        ServerHandle::new()
    }
}

struct ServerHandle {
    authed_tx: Option<oneshot::Sender<()>>,
    authed_rx: Option<oneshot::Receiver<()>>,
    cnx_tx: mpsc::UnboundedSender<ForwardedPortConnection>,
    cnx_rx: Option<mpsc::UnboundedReceiver<ForwardedPortConnection>>,
}

impl ServerHandle {
    pub fn new() -> Self {
        let (authed_tx, authed_rx) = oneshot::channel();
        let (cnx_tx, cnx_rx) = mpsc::unbounded_channel();
        Self {
            authed_rx: Some(authed_rx),
            authed_tx: Some(authed_tx),
            cnx_rx: Some(cnx_rx),
            cnx_tx,
        }
    }

    /// Takes the receiver from a newly-created handle.
    pub fn take_rx(&mut self) -> Option<mpsc::UnboundedReceiver<ForwardedPortConnection>> {
        self.cnx_rx.take()
    }

    /// Takes the receiver from a newly-created handle.
    pub fn take_authed(&mut self) -> Option<oneshot::Receiver<()>> {
        self.authed_rx.take()
    }
    async fn forward_channel(
        &self,
        port: u32,
        channel: russh::Channel<russh::server::Msg>,
        reply: russh::server::ChannelOpenHandle,
    ) {
        if self.cnx_tx.is_closed() {
            return;
        }
        reply.accept().await;
        if let Err(error) = self.cnx_tx.send(ForwardedPortConnection { port, channel }) {
            // Drop the stream to queue a close without awaiting this session's own sender.
            drop(error.0.channel.into_stream());
        }
    }
}

impl russh::server::Handler for ServerHandle {
    type Error = russh::Error;

    async fn auth_succeeded(
        &mut self,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        if let Some(tx) = self.authed_tx.take() {
            tx.send(()).ok();
        }
        Ok(())
    }

    /// Connecting clients will use "none" auth on their channels.
    async fn auth_none(&mut self, _: &str) -> Result<russh::server::Auth, Self::Error> {
        Ok(russh::server::Auth::Accept)
    }

    async fn channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<russh::server::Msg>,
        _host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        self.forward_channel(port_to_connect, channel, reply).await;
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: russh::Channel<russh::server::Msg>,
        _host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut russh::server::Session,
    ) -> Result<(), Self::Error> {
        self.forward_channel(port_to_connect, channel, reply).await;
        Ok(())
    }
}

struct RelayClientStream {
    stream: DuplexStream,
    abort: AbortRegistration,
    // Dropping this sender stops the pump even if the channel's write window is full.
    _stream_alive: oneshot::Sender<()>,
}

enum RelayPumpExit {
    PeerClose,
    Stop,
}

impl RelayClientStream {
    fn new(channel: russh::Channel<russh::client::Msg>) -> Self {
        let (stream, transport) = tokio::io::duplex(RELAY_CHANNEL_WINDOW as usize);
        let (stream_alive, mut stream_dropped) = oneshot::channel();
        let (abort_session, abort) = AbortHandle::new_pair();
        tokio::spawn(async move {
            let id = channel.id();
            let (mut messages, channel) = channel.split();
            let (mut from_inner, mut to_inner) = tokio::io::split(transport);
            let result = {
                let mut writer = std::pin::pin!(channel.make_writer());
                let incoming = async {
                    let mut received_eof = false;
                    while let Some(message) = messages.wait().await {
                        match message {
                            ChannelMsg::Data { data } if !received_eof => {
                                // Never wait for the inner session here: russh's dispatcher
                                // must be able to deliver messages for the other channels.
                                // Pending thus means that the per-client byte buffer is full,
                                // not that Tokio's cooperative budget was exhausted.
                                match tokio::task::unconstrained(to_inner.write_all(&data))
                                    .now_or_never()
                                {
                                    Some(result) => result?,
                                    None => {
                                        return Err(io::Error::other("relay client buffer is full"))
                                    }
                                }
                            }
                            ChannelMsg::Eof => {
                                received_eof = true;
                                to_inner.shutdown().await?;
                            }
                            ChannelMsg::Close => return Ok(RelayPumpExit::PeerClose),
                            _ => {}
                        }
                    }
                    Ok(RelayPumpExit::Stop)
                };
                let outgoing = async {
                    tokio::io::copy(&mut from_inner, &mut writer).await?;
                    writer.shutdown().await?;
                    // An inner write EOF does not stop the incoming direction.
                    std::future::pending().await
                };
                tokio::select! {
                    result = incoming => result,
                    result = outgoing => result,
                    _ = &mut stream_dropped => Ok(RelayPumpExit::Stop),
                }
            };
            drop(messages);
            let stopped = match result {
                Ok(RelayPumpExit::PeerClose) => {
                    // Finish delivering buffered input. Discard output so inner SSH writes
                    // (including window updates) cannot stall the drain on a closed channel.
                    let drain = async {
                        to_inner.shutdown().await?;
                        tokio::io::copy(&mut from_inner, &mut tokio::io::sink()).await?;
                        let _ = stream_dropped.await;
                        Ok(())
                    };
                    tokio::time::timeout(RELAY_CLOSE_DRAIN_TIMEOUT, drain)
                        .await
                        .unwrap_or_else(|_| {
                            Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "relay client did not drain",
                            ))
                        })
                }
                Ok(RelayPumpExit::Stop) => Ok(()),
                Err(e) => Err(e),
            };
            if let Err(e) = stopped {
                log::debug!("Closing relay client channel {}: {}", id, e);
            }
            abort_session.abort();
            drop((from_inner, to_inner));
            channel.close().await.ok();
        });
        Self {
            stream,
            abort,
            _stream_alive: stream_alive,
        }
    }
}

/// Receives v1 client SSH streams from the relay.
struct Client {
    sender: mpsc::Sender<RelayClientStream>,
}

impl Client {
    fn new() -> (Self, mpsc::Receiver<RelayClientStream>) {
        let (sender, receiver) = mpsc::channel(32);
        (Self { sender }, receiver)
    }
}

impl russh::client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(&mut self, _: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        // The relay identity was already verified by the TLS WebSocket.
        Ok(true)
    }

    async fn should_accept_unknown_server_channel(
        &mut self,
        _: russh::ChannelId,
        channel_type: &str,
    ) -> bool {
        channel_type == CLIENT_STREAM_CHANNEL
    }

    async fn server_channel_open_unknown(
        &mut self,
        channel: russh::Channel<russh::client::Msg>,
        reply: russh::client::ChannelOpenHandle,
        _: &mut russh::client::Session,
    ) -> Result<(), Self::Error> {
        match self.sender.try_reserve() {
            Ok(permit) => {
                reply.accept().await;
                log::debug!("opened new client on channel {}", channel.id());
                permit.send(RelayClientStream::new(channel));
            }
            Err(_) => reply.reject(ChannelOpenFailure::ResourceShortage).await,
        }
        Ok(())
    }
}

pub struct RelayHandle {
    endpoint: TunnelEndpoint,
    close: oneshot::Sender<()>,
    join: JoinHandle<Result<(), russh::Error>>,
}

impl RelayHandle {
    /// Gets the endpoint this relay is connected to.
    pub fn endpoint(&self) -> &TunnelEndpoint {
        &self.endpoint
    }

    /// Closes the tunnel and waits for all associated tasks to end.
    pub async fn close(self) -> Result<(), TunnelError> {
        self.close.send(()).ok();
        self.join
            .await
            .map_err(|error| russh::Error::IO(io::Error::other(error)))??;
        Ok(())
    }
}

impl std::future::Future for RelayHandle {
    type Output = Result<(), TunnelError>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        match std::future::Future::poll(Pin::new(&mut self.join), cx) {
            Poll::Ready(r) => Poll::Ready(match r {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(e)) => Err(TunnelError::TunnelRelayDisconnected(e)),
                Err(error) => Err(TunnelError::TunnelRelayDisconnected(russh::Error::IO(
                    io::Error::other(error),
                ))),
            }),
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::relay_tunnel_client::{
        relay_tcp_to_channel, PortConnection, RelayTunnelClient,
    };
    use tokio::{io::AsyncReadExt, net::TcpListener};

    #[tokio::test]
    async fn relay_channel_abort_closes_inner_session() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let host_key = generate_host_key();
            let advertised = encode_host_public_keys(&host_key);
            let mut host = RelayTunnelHost::make_ssh_server(host_key);
            let (stream, peer) = tokio::io::duplex(64 * 1024);
            let (abort, registration) = AbortHandle::new_pair();
            let (alive, dropped) = oneshot::channel();
            let (_ports, port_updates) = watch::channel(HashMap::new());
            let session = host.run_stream(
                RelayClientStream {
                    stream,
                    abort: registration,
                    _stream_alive: alive,
                },
                port_updates,
            );
            let mut client = RelayTunnelClient::make_ssh_session(peer, advertised)
                .await
                .unwrap();
            assert!(client.authenticate_none("tunnel").await.unwrap().success());
            abort.abort();
            session.await.unwrap().unwrap();
            let _ = client.await;
            assert!(dropped.await.is_err());
        })
        .await
        .expect("inner SSH session did not stop after abort");
    }

    // Run with: cargo test --features connections encrypted_outer_ssh -- --ignored
    #[tokio::test]
    #[ignore = "requires the .NET 10 SDK for the independent TLS relay fixture"]
    async fn encrypted_outer_ssh_opens_and_forwards_the_v1_channel() {
        tokio::time::timeout(Duration::from_secs(120), async {
            let project = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/test/relay-ssh/RelaySsh.csproj"
            );
            let mut fixture = Command::new("dotnet")
                .args(["run", "--project", project, "--verbosity", "quiet"])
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
            let transport = AsyncRWWebSocket::new(super::super::ws::AsyncRWWebSocketOptions {
                websocket,
                ping_interval: Duration::from_secs(60),
                ping_timeout: Duration::from_secs(10),
            });
            let (session, mut channels) =
                RelayTunnelHost::make_ssh_client(transport).await.unwrap();
            let stalled = channels
                .recv()
                .await
                .expect("relay did not open stalled channel");
            let closing = channels
                .recv()
                .await
                .expect("relay did not open the channel that closes after sending");
            let channel = channels
                .recv()
                .await
                .expect("relay did not open a v1 client channel");
            assert!(stalled.abort.handle().is_aborted());
            let RelayClientStream {
                stream: mut closing_stream,
                abort: closing_abort,
                _stream_alive: closing_alive,
            } = closing;
            let mut final_request = Vec::new();
            Abortable::new(
                closing_stream.read_to_end(&mut final_request),
                closing_abort,
            )
            .await
            .expect("relay cancelled the inner session before its input drained")
            .unwrap();
            assert_eq!(final_request, b"final request");
            drop((closing_stream, closing_alive));
            let RelayClientStream {
                stream,
                abort,
                _stream_alive,
            } = channel;
            let (mut reader, mut writer) = tokio::io::split(stream);
            // Cross the relay's configured rekey limit while sending and receiving.
            let payload = vec![0x5a; 9 * 1024 * 1024];
            let mut response = vec![0; payload.len()];
            let (written, read) =
                tokio::join!(writer.write_all(&payload), reader.read_exact(&mut response));
            written.unwrap();
            read.unwrap();
            assert_eq!(payload, response);
            writer.shutdown().await.unwrap();
            assert!(fixture.wait().await.unwrap().success());
            assert!(tokio::time::timeout(
                RELAY_CLOSE_DRAIN_TIMEOUT * 2,
                Abortable::new(std::future::pending::<()>(), abort),
            )
            .await
            .expect("relay shutdown did not cancel the inner session")
            .is_err());
            drop(stalled);
            drop(session);
        })
        .await
        .expect("encrypted outer SSH fixture did not complete");
    }

    #[test]
    fn prevents_sending_host_credentials_over_cleartext_websocket() {
        assert!(build_host_websocket_request("ws://relay.example.invalid/", &[]).is_err());
    }

    #[tokio::test]
    async fn requires_explicit_encrypted_websocket_negotiation() {
        use tokio_tungstenite::tungstenite::{
            handshake::server::{Request, Response},
            http::HeaderValue,
        };

        for selected in [
            None,
            Some("tunnel-relay-host"),
            Some(ENCRYPTED_HOST_PROTOCOL),
        ] {
            let request = build_host_websocket_request(
                "wss://relay.example.invalid/",
                &[("Sec-WebSocket-Protocol", "tunnel-relay-host")],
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
                            ENCRYPTED_HOST_PROTOCOL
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
            assert_eq!(result.is_ok(), selected == Some(ENCRYPTED_HOST_PROTOCOL));
        }
    }
    use russh::keys::PublicKey;
    use tokio::{io::AsyncBufReadExt, process::Command};

    #[tokio::test]
    async fn forwards_data_over_an_ssh_session() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let host_key = generate_host_key();
            let advertised = encode_host_public_keys(&host_key);
            let mut host = RelayTunnelHost::make_ssh_server(host_key);
            let mut handler = host.new_client(None);
            let mut forwarded = handler.take_rx().unwrap();
            let authenticated = handler.take_authed().unwrap();
            let (server_stream, client_stream) = tokio::io::duplex(64 * 1024);
            let (server, client) = tokio::join!(
                russh::server::run_stream(host.config, server_stream, handler),
                RelayTunnelClient::make_ssh_session(client_stream, advertised),
            );
            let server = server.unwrap();
            let mut client = client.unwrap();
            assert!(client.authenticate_none("tunnel").await.unwrap().success());
            authenticated.await.unwrap();
            let channel = client
                .channel_open_direct_tcpip("localhost", 3000, "127.0.0.1", 12345)
                .await
                .unwrap();
            let connection = forwarded.recv().await.unwrap();
            assert_eq!(connection.port, 3000);
            let mut host_stream = connection.into_rw();
            let mut client_stream = PortConnection::new(channel).into_rw();
            assert_eq!(client_stream.write(&[]).await.unwrap(), 0);
            let request = vec![b'a'; 1024 * 1024];
            let mut received = vec![0; request.len()];
            let (write, read) = tokio::join!(
                client_stream.write_all(&request),
                host_stream.read_exact(&mut received),
            );
            write.unwrap();
            read.unwrap();
            assert_eq!(received, request);
            assert_eq!(host_stream.write(&[]).await.unwrap(), 0);
            host_stream.write_all(b"response").await.unwrap();
            host_stream.shutdown().await.unwrap();
            let mut response = Vec::new();
            client_stream.read_to_end(&mut response).await.unwrap();
            assert_eq!(response, b"response");
            client
                .disconnect(russh::Disconnect::ByApplication, "", "")
                .await
                .unwrap();
            match server.await {
                Ok(()) => {}
                // The in-memory peer can close while russh awaits another packet during shutdown.
                Err(russh::Error::IO(error))
                    if error.kind() == std::io::ErrorKind::UnexpectedEof => {}
                Err(error) => panic!("SSH server shutdown failed: {error}"),
            }
        })
        .await
        .expect("SSH forwarding did not complete");
    }

    #[tokio::test]
    async fn tcp_forwarding_preserves_the_response_after_write_eof() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let host_key = generate_host_key();
            let advertised = encode_host_public_keys(&host_key);
            let mut host = RelayTunnelHost::make_ssh_server(host_key);
            let mut handler = host.new_client(None);
            let forwarded = handler.take_rx().unwrap();
            let (server_stream, client_stream) = tokio::io::duplex(64 * 1024);
            let (server, client) = tokio::join!(
                russh::server::run_stream(host.config, server_stream, handler),
                RelayTunnelClient::make_ssh_session(client_stream, advertised),
            );
            let _server = server.unwrap();
            let mut client = client.unwrap();
            assert!(client.authenticate_none("tunnel").await.unwrap().success());

            let service = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let port = service.local_addr().unwrap().port();
            let host_forwarder = tokio::spawn(forward_port_to_tcp(port, forwarded));
            let proxy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let (requester, accepted) = tokio::join!(
                TcpStream::connect(proxy.local_addr().unwrap()),
                proxy.accept()
            );
            let mut requester = requester.unwrap();
            let (socket, _) = accepted.unwrap();

            let request = async {
                requester.write_all(b"request").await.unwrap();
                requester.shutdown().await.unwrap();
                let mut response = Vec::new();
                requester.read_to_end(&mut response).await.unwrap();
                assert_eq!(response, b"response");
            };
            let respond = async {
                let (mut service_stream, _) = service.accept().await.unwrap();
                let mut request = Vec::new();
                service_stream.read_to_end(&mut request).await.unwrap();
                assert_eq!(request, b"request");
                service_stream.write_all(b"response").await.unwrap();
                service_stream.shutdown().await.unwrap();
            };
            let (_, _, result) = tokio::join!(
                request,
                respond,
                relay_tcp_to_channel(socket, &client, port)
            );
            result.unwrap();
            client
                .disconnect(russh::Disconnect::ByApplication, "", "")
                .await
                .unwrap();
            host_forwarder.await.unwrap();
        })
        .await
        .expect("half-closed TCP forwarding did not complete");
    }

    /// Regression test for an interop bug where the host advertised RSA
    /// public keys using `KeyPair::public_key_base64()` (which encodes the
    /// hash-variant name like "rsa-sha2-256") while the client compared
    /// against `PublicKey::public_key_base64()` (which always encodes the
    /// canonical SSH wire name "ssh-rsa"). The two never matched and all
    /// connections failed with "Unknown server key".
    #[test]
    fn encodes_rsa_public_key_in_canonical_ssh_wire_form() {
        let keypair = generate_host_key();

        let advertised = encode_host_public_keys(&keypair);
        assert_eq!(advertised.len(), 1, "expected exactly one host public key");

        let blob = STANDARD.decode(&advertised[0]).unwrap();
        assert!(blob.starts_with(b"\0\0\0\x07ssh-rsa"));
        assert_eq!(PublicKey::from_bytes(&blob).unwrap(), *keypair.public_key());
    }
}
