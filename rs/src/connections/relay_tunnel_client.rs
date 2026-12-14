// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

use std::{
    collections::{HashMap, HashSet},
    env, io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    pin::Pin,
    task::Poll,
    time::Duration,
};

use crate::{
    contracts::{TunnelEndpoint, TUNNEL_MAX_PORTS},
    management::TunnelManagementClient,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
    sync::watch,
    time::Instant,
};
use tunnels_ssh::{
    client::{self, ClientConfig},
    Channel, ChannelOpenFailure, DisconnectReason, Events, Incoming, PublicKey, Session,
};

use super::{
    errors::TunnelError,
    ws::{build_websocket_request, connect_directly, connect_via_proxy, AsyncRWWebSocket},
};

#[cfg(not(test))]
const PORT_FORWARD_WAIT: Duration = Duration::from_secs(5);
#[cfg(test)]
const PORT_FORWARD_WAIT: Duration = Duration::from_millis(100);
const MAX_FORWARD_BIND_ADDRESSES: usize = 8;
const MAX_FORWARD_ADDRESS_BYTES: usize = 255;

/// The RelayTunnelClient connects to a tunnel as a client via the tunneling
/// service's relay. After connecting, you can open connections to individual
/// forwarded ports via `connect_to_port`, or forward them to local TCP
/// listeners via `forward_port_locally`.
///
/// # Interoperability
///
/// Like the C# client, this client uses SSH `forwarded-tcpip` channels for
/// ports announced by the host, preserving the host's advertised bind address.
/// This is required by C# hosts, which reject `direct-tcpip`. If a port has not
/// been announced within five seconds, the client falls back to `direct-tcpip`
/// for compatibility with hosts that do not announce ports. That fallback
/// requires a host that accepts `direct-tcpip`, such as the Rust host.
/// Refused channel opens are never retried. A cancelled advertisement fails
/// immediately, without falling back, unless the host advertises it again.
///
/// # Example
///
/// ```ignore
/// let mgmt = TunnelManagementClient::new(/* ... */);
/// let client = RelayTunnelClient::new(mgmt);
///
/// // endpoint and token are obtained from the tunnel management API
/// let handle = client.connect(&endpoint, "access_token").await?;
///
/// // Connect to port 8080 on the tunnel host
/// let channel = handle.connect_to_port(8080).await?;
///
/// // Or forward a remote port to a local TCP listener
/// let local_addr = handle.forward_port_locally(8080).await?;
/// ```
pub struct RelayTunnelClient {
    pub proxy: Option<String>,
    mgmt: TunnelManagementClient,
}

impl RelayTunnelClient {
    pub fn new(mgmt: TunnelManagementClient) -> Self {
        RelayTunnelClient {
            proxy: env::var("HTTPS_PROXY").or(env::var("https_proxy")).ok(),
            mgmt,
        }
    }

    /// Connects to the tunnel relay as a client. The endpoint must have a
    /// `client_relay_uri`, and the `access_token` should be a tunnel access
    /// token with the "connect" scope.
    ///
    /// Returns a `ClientRelayHandle` that can be used to open port connections.
    pub async fn connect(
        &self,
        endpoint: &TunnelEndpoint,
        access_token: &str,
    ) -> Result<ClientRelayHandle, TunnelError> {
        let client_relay_uri = endpoint
            .tunnel_relay_tunnel_endpoint
            .client_relay_uri
            .as_deref()
            .ok_or(TunnelError::MissingClientEndpoint)?;

        let mut headers = vec![
            (
                "Sec-WebSocket-Protocol".to_string(),
                "tunnel-relay-client".to_string(),
            ),
            (
                "Authorization".to_string(),
                format!("tunnel {}", access_token),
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
        let header_refs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        let req = build_websocket_request(client_relay_uri, &header_refs)?;

        let cnx = if let Some(proxy) = &self.proxy {
            log::debug!("connecting via http_proxy on {}", proxy);
            connect_via_proxy(req, proxy).await?
        } else {
            connect_directly(req).await?
        };

        let cnx = AsyncRWWebSocket::new(super::ws::AsyncRWWebSocketOptions {
            websocket: cnx,
            ping_interval: Duration::from_secs(60),
            ping_timeout: Duration::from_secs(10),
        });

        let host_public_keys = endpoint.host_public_keys.clone();
        let mut config = ClientConfig::new(move |key| {
            let verified = is_server_key_allowed(&host_public_keys, key);
            if verified {
                log::debug!("verified relay tunnel host public key");
            } else if host_public_keys.is_empty() {
                log::warn!("relay tunnel host public key could not be verified because no endpoint host keys were provided");
            } else {
                log::warn!("relay tunnel host public key verification failed");
            }
            verified
        });
        config.limits = relay_client_limits();
        let (session, events) = client::connect(cnx, config)
            .await
            .map_err(TunnelError::relay_disconnected)?;

        log::debug!("established client relay session");
        log::debug!("client relay session authenticated");

        Ok(ClientRelayHandle::new(session, events))
    }
}

/// Handle to an active client relay connection. Use this to open connections
/// to forwarded ports on the tunnel host.
pub struct ClientRelayHandle {
    session: Session,
    forwarded_ports: watch::Receiver<PortAdvertisements>,
    close_tx: watch::Sender<bool>,
    close_rx: watch::Receiver<bool>,
}

fn relay_client_limits() -> tunnels_ssh::Limits {
    let mut limits = super::ssh_limits(1024 * 1024);
    // A C# host can send all initial advertisements together. Bound each
    // queued event so the larger queue does not retain large requests.
    limits.incoming_queue = TUNNEL_MAX_PORTS as usize + limits.incoming_queue;
    limits.max_incoming_request_size = 512;
    limits
}

struct PortAdvertisements {
    addresses: HashMap<u16, Vec<String>>,
    withdrawn: HashSet<u16>,
    legacy_after: Instant,
}

impl PortAdvertisements {
    fn new() -> Self {
        Self {
            addresses: HashMap::new(),
            withdrawn: HashSet::new(),
            legacy_after: Instant::now() + PORT_FORWARD_WAIT,
        }
    }

    fn update(&mut self, port: u32, address: String, add: bool) -> bool {
        let Ok(port) = u16::try_from(port) else {
            return false;
        };
        if port == 0 || address.len() > MAX_FORWARD_ADDRESS_BYTES {
            return false;
        }
        if add {
            if self.addresses.len() >= TUNNEL_MAX_PORTS as usize
                && !self.addresses.contains_key(&port)
            {
                return false;
            }
            let addresses = self.addresses.entry(port).or_default();
            if let Some(index) = addresses.iter().position(|existing| existing == &address) {
                addresses.remove(index);
            } else if addresses.len() >= MAX_FORWARD_BIND_ADDRESSES {
                return false;
            }
            addresses.push(address);
            self.withdrawn.remove(&port);
        } else {
            let Some(addresses) = self.addresses.get_mut(&port) else {
                return false;
            };
            let Some(index) = addresses.iter().position(|existing| existing == &address) else {
                return false;
            };
            addresses.remove(index);
            if addresses.is_empty() {
                self.addresses.remove(&port);
                // A tombstone stores only a validated u16, never a peer-provided address.
                self.withdrawn.insert(port);
            }
        }
        true
    }
}

impl ClientRelayHandle {
    pub(super) fn new(session: Session, mut events: Events) -> Self {
        let (ports_tx, forwarded_ports) = watch::channel(PortAdvertisements::new());
        let (close_tx, close_rx) = watch::channel(false);
        let mut event_close = close_rx.clone();
        tokio::spawn(async move {
            let process_events = async {
                while let Some(incoming) = events.recv().await {
                    match incoming {
                        Incoming::GlobalRequest(request) => {
                            // Acknowledge host port forwards without listening locally,
                            // matching the C# SDK client.
                            let accepted =
                                request.tcpip_forward_info().is_some_and(|(address, port)| {
                                    ports_tx.send_if_modified(|ports| {
                                        ports.update(
                                            port,
                                            address,
                                            request.name() == "tcpip-forward",
                                        )
                                    })
                                });
                            request.reply(accepted);
                        }
                        Incoming::ChannelOpen(open) => {
                            open.reject(
                                ChannelOpenFailure::AdministrativelyProhibited,
                                "client does not accept channels",
                            )
                            .await;
                        }
                    }
                }
            };
            tokio::select! {
                _ = event_close.changed() => {},
                _ = process_events => {},
            }
        });

        Self {
            session,
            forwarded_ports,
            close_tx,
            close_rx,
        }
    }

    /// Opens a connection to the specified port on the tunnel host, returning
    /// a `PortConnection` that can be used to send and receive data.
    ///
    /// Uses `forwarded-tcpip` with the host's advertised bind address.
    /// During the first five seconds of the session, waits for an announcement
    /// before falling back to `direct-tcpip` for never-advertised ports.
    /// A cancelled port fails immediately; a refused open is never retried.
    pub async fn connect_to_port(&self, port: u16) -> Result<PortConnection, TunnelError> {
        let channel = open_port_channel(&self.session, self.forwarded_ports.clone(), port)
            .await
            .map_err(TunnelError::relay_disconnected)?;
        Ok(PortConnection { channel })
    }

    /// Opens a local TCP listener that forwards connections to the specified
    /// port on the tunnel host. Returns the local address the listener is
    /// bound to. The requested port must be available locally.
    ///
    /// Each connection uses `forwarded-tcpip` with the host's advertised bind
    /// address. A session-wide five-second discovery window precedes fallback to
    /// `direct-tcpip` for never-advertised ports. Cancelled ports
    /// fail immediately, and refused opens are never retried.
    ///
    /// TCP half-closes are forwarded without interrupting the opposite direction.
    ///
    /// Dropping or closing this handle stops the listener.
    pub async fn forward_port_locally(&self, port: u16) -> Result<SocketAddr, TunnelError> {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        let listener = TcpListener::bind(addr)
            .await
            .map_err(TunnelError::ErrorListeningOnAddress)?;
        let local_addr = listener
            .local_addr()
            .map_err(TunnelError::ErrorListeningOnAddress)?;

        let session = self.session.clone();
        let forwarded_ports = self.forwarded_ports.clone();
        let mut close_rx = self.close_rx.clone();
        tokio::spawn(async move {
            log::info!("Listening on {} for forwarded port {}", local_addr, port);
            loop {
                tokio::select! {
                    result = listener.accept() => match result {
                        Ok((stream, peer)) => {
                            log::debug!("Accepted connection from {} for port {}", peer, port);
                            let session = session.clone();
                            let forwarded_ports = forwarded_ports.clone();
                            tokio::spawn(async move {
                                if let Err(e) = relay_tcp_to_channel(stream, &session, forwarded_ports, port).await {
                                    log::debug!("Error relaying connection on port {}: {}", port, e);
                                }
                            });
                        }
                        Err(e) => {
                            log::info!("Error accepting connection on port {}: {}", port, e);
                            break;
                        }
                    },
                    _ = close_rx.changed() => {
                        log::debug!("Shutting down listener for port {}", port);
                        break;
                    }
                }
            }
        });

        Ok(local_addr)
    }

    /// Closes the tunnel client connection and stops all local port listeners.
    pub async fn close(self) -> Result<(), TunnelError> {
        self.close_tx.send(true).ok();
        self.session
            .disconnect(DisconnectReason::ByApplication, "disconnect")
            .await
            .map_err(TunnelError::relay_disconnected)
    }

    /// Returns true if the underlying SSH session has been closed.
    pub fn is_closed(&self) -> bool {
        self.session.is_closed()
    }
}

/// Opens a host-announced port, or uses the legacy direct path after a bounded wait.
async fn open_port_channel(
    session: &Session,
    mut forwarded_ports: watch::Receiver<PortAdvertisements>,
    port: u16,
) -> tunnels_ssh::Result<Channel> {
    let address = loop {
        let legacy_after = {
            let ports = forwarded_ports.borrow_and_update();
            if let Some(address) = ports.addresses.get(&port).and_then(|list| list.last()) {
                break Some(address.clone());
            }
            if ports.withdrawn.contains(&port) {
                return Err(tunnels_ssh::Error::ChannelOpenFailed {
                    reason: ChannelOpenFailure::AdministrativelyProhibited,
                    description: "host withdrew port".into(),
                });
            }
            ports.legacy_after
        };
        if Instant::now() >= legacy_after {
            break None;
        }
        if let Ok(result) = tokio::time::timeout_at(legacy_after, forwarded_ports.changed()).await {
            result.map_err(|_| tunnels_ssh::Error::SessionClosed)?;
        }
    };

    if let Some(address) = address {
        // RFC 4254 §7.2: connected address/port, then originator address/port.
        let mut extra = Vec::new();
        for (address, port) in [(address.as_str(), port as u32), ("127.0.0.1", 0)] {
            extra.extend_from_slice(&(address.len() as u32).to_be_bytes());
            extra.extend_from_slice(address.as_bytes());
            extra.extend_from_slice(&port.to_be_bytes());
        }
        session.open_channel("forwarded-tcpip", &extra).await
    } else {
        session
            .open_direct_tcpip("127.0.0.1", port as u32, "127.0.0.1", 0)
            .await
    }
}

/// Relays data between a local TCP stream and a tunnel channel.
async fn relay_tcp_to_channel(
    mut stream: tokio::net::TcpStream,
    session: &Session,
    forwarded_ports: watch::Receiver<PortAdvertisements>,
    port: u16,
) -> Result<(), io::Error> {
    let channel = match open_port_channel(session, forwarded_ports, port).await {
        Ok(channel) => channel,
        Err(error) => {
            // Opening failed without an authenticated channel EOF.
            #[allow(deprecated)]
            let _ = stream.set_linger(Some(Duration::ZERO));
            return Err(io::Error::other(format!(
                "failed to open channel: {}",
                error
            )));
        }
    };
    let mut conn = PortConnection { channel }.into_rw();
    if let Err(error) = tokio::io::copy_bidirectional(&mut stream, &mut conn).await {
        log::debug!("error relaying connection on port {}: {}", port, error);
        // A zero linger time resets the connection without blocking on drop.
        #[allow(deprecated)]
        let _ = stream.set_linger(Some(Duration::ZERO));
    }

    Ok(())
}

/// A connection to a forwarded port on the tunnel host. This is the
/// client-side equivalent of `ForwardedPortConnection`.
///
/// All readers drain authenticated buffered data, then report clean EOF only
/// after the peer's authenticated EOF/CLOSE. Relay or transport failure is an
/// error, including when the session ends without authenticating channel EOF.
pub struct PortConnection {
    channel: Channel,
}

impl PortConnection {
    /// Sends data on the connection.
    pub async fn send(&mut self, d: &[u8]) -> Result<(), TunnelError> {
        self.channel
            .send(d)
            .await
            .map_err(TunnelError::relay_disconnected)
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

    /// Closes the connection.
    pub async fn close(mut self) {
        self.channel.eof().await.ok();
        self.channel.close().await;
    }

    /// Returns an AsyncRead/AsyncWrite implementation for the connection.
    pub fn into_rw(self) -> PortConnectionRW {
        PortConnectionRW(self.channel)
    }
}

/// AsyncRead + AsyncWrite wrapper for a client port connection.
/// This is the client-side equivalent of `ForwardedPortRW`.
/// Reads propagate channel failures instead of reporting a clean EOF.
pub struct PortConnectionRW(Channel);

impl AsyncRead for PortConnectionRW {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for PortConnectionRW {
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

fn is_server_key_allowed(host_public_keys: &[String], server_public_key: &PublicKey) -> bool {
    let server_public_key = server_public_key.to_base64();
    host_public_keys
        .iter()
        .any(|host_public_key| host_public_key == &server_public_key)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
        task::JoinHandle,
    };
    use tunnels_ssh::Security;

    pub(crate) async fn loopback_forwarder(
        handle: &ClientRelayHandle,
        port: u16,
    ) -> (tokio::net::TcpStream, JoinHandle<io::Result<()>>) {
        let mut ports = handle.forwarded_ports.clone();
        while !ports.borrow_and_update().addresses.contains_key(&port) {
            ports.changed().await.unwrap();
        }
        // Use a separate ephemeral listener: the host service owns the remote port.
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let (local, accepted) = tokio::try_join!(
            tokio::net::TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept(),
        )
        .unwrap();
        let (stream, _) = accepted;
        let session = handle.session.clone();
        let forwarder =
            tokio::spawn(async move { relay_tcp_to_channel(stream, &session, ports, port).await });
        (local, forwarder)
    }

    #[derive(Clone, Copy, Debug)]
    pub(crate) enum ReceiveEnd {
        Truncated,
        BadTag,
        Eof,
        Close,
    }

    pub(crate) fn receive_prefix() -> Vec<Vec<u8>> {
        [257, 1021, 4099]
            .into_iter()
            .enumerate()
            .map(|(chunk, size)| {
                (0..size)
                    .map(|index| (index * 31 + chunk * 17) as u8)
                    .collect()
            })
            .collect()
    }

    pub(crate) struct ReceiveProxy {
        task: JoinHandle<io::Result<()>>,
        corrupt_next: Arc<AtomicBool>,
        corrupted: Arc<AtomicBool>,
    }

    impl ReceiveProxy {
        pub(crate) fn new() -> (DuplexStream, DuplexStream, Self) {
            let (receiver, receiver_proxy) = tokio::io::duplex(64 * 1024);
            let (peer, peer_proxy) = tokio::io::duplex(64 * 1024);
            let (mut receiver_read, mut receiver_write) = tokio::io::split(receiver_proxy);
            let (mut peer_read, mut peer_write) = tokio::io::split(peer_proxy);
            let corrupt_next = Arc::new(AtomicBool::new(false));
            let corrupted = Arc::new(AtomicBool::new(false));
            let arm = corrupt_next.clone();
            let observed = corrupted.clone();
            let task = tokio::spawn(async move {
                tokio::try_join!(
                    tokio::io::copy(&mut receiver_read, &mut peer_write),
                    async {
                        let mut buffer = [0; 8192];
                        let mut skip = None;
                        loop {
                            let count = peer_read.read(&mut buffer).await?;
                            if count == 0 {
                                return Ok::<_, io::Error>(());
                            }
                            if arm.swap(false, Ordering::SeqCst) {
                                // Leave the packet length intact, even across short reads.
                                skip = Some(4);
                            }
                            if let Some(offset) = skip {
                                if offset < count {
                                    buffer[offset] ^= 1;
                                    observed.store(true, Ordering::SeqCst);
                                    skip = None;
                                } else {
                                    skip = Some(offset - count);
                                }
                            }
                            receiver_write.write_all(&buffer[..count]).await?;
                        }
                    }
                )?;
                Ok(())
            });
            (
                receiver,
                peer,
                Self {
                    task,
                    corrupt_next,
                    corrupted,
                },
            )
        }

        pub(crate) fn corrupt_next_packet(&self) {
            self.corrupt_next.store(true, Ordering::SeqCst);
        }

        pub(crate) fn assert_corrupted(&self) {
            assert!(self.corrupted.load(Ordering::SeqCst));
        }

        pub(crate) async fn cut(&mut self) {
            self.task.abort();
            assert!((&mut self.task).await.unwrap_err().is_cancelled());
        }
    }

    impl Drop for ReceiveProxy {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn session_pair() -> (ClientRelayHandle, Session, Events) {
        let (a, b) = tokio::io::duplex(64 * 1024);
        session_pair_over(a, b).await
    }

    async fn session_pair_over(
        a: DuplexStream,
        b: DuplexStream,
    ) -> (ClientRelayHandle, Session, Events) {
        let ((session, events), (peer, peer_events)) = raw_session_pair(a, b).await;
        (ClientRelayHandle::new(session, events), peer, peer_events)
    }

    async fn raw_session_pair(
        a: DuplexStream,
        b: DuplexStream,
    ) -> ((Session, Events), (Session, Events)) {
        let key = tunnels_ssh::HostKeyPair::generate_rsa(2048).unwrap();
        let pin = key.public_key().to_base64();
        let mut client_config = ClientConfig::new(move |key| key.to_base64() == pin);
        client_config.security = Security::Encrypted;
        client_config.limits = relay_client_limits();
        let mut server_config = tunnels_ssh::server::ServerConfig::new(key);
        server_config.security = Security::Encrypted;
        tokio::try_join!(
            client::connect(a, client_config),
            tunnels_ssh::server::accept(b, server_config),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn dropping_client_handle_disconnects_idle_peer() {
        let (handle, server, _events) = session_pair().await;
        drop(handle);
        tokio::time::timeout(Duration::from_secs(2), server.closed())
            .await
            .expect("client did not disconnect")
            .unwrap();
    }

    #[tokio::test]
    async fn initial_announcement_burst_fits_before_events_are_polled() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let (a, b) = tokio::io::duplex(64 * 1024);
            let ((session, events), (peer, mut peer_events)) = raw_session_pair(a, b).await;
            let (client_channel, mut peer_channel) = tokio::join!(
                session.open_direct_tcpip("127.0.0.1", 8080, "127.0.0.1", 0),
                accept_port(&mut peer_events, "direct-tcpip", "127.0.0.1", 8080),
            );
            let mut client_channel = client_channel.unwrap();
            let mut fields = [0; 17];
            fields[..4].copy_from_slice(&9u32.to_be_bytes());
            fields[4..13].copy_from_slice(b"127.0.0.1");
            for port in 1..TUNNEL_MAX_PORTS as u32 {
                fields[13..].copy_from_slice(&port.to_be_bytes());
                peer.global_request("tcpip-forward", &fields, false)
                    .await
                    .unwrap();
            }
            peer_channel.send(b"queued").await.unwrap();
            assert_eq!(client_channel.recv().await.unwrap().unwrap(), b"queued");

            let handle = ClientRelayHandle::new(session, events);
            assert!(peer
                .tcpip_forward("127.0.0.1", TUNNEL_MAX_PORTS as u32)
                .await
                .unwrap());
            assert_eq!(
                handle.forwarded_ports.borrow().addresses.len(),
                TUNNEL_MAX_PORTS as usize
            );
            handle.close().await.unwrap();
        })
        .await
        .expect("announcement burst deadline");
    }

    async fn check_port_recv(end: ReceiveEnd) {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (receiver, peer, mut proxy) = ReceiveProxy::new();
            let (handle, server, mut events) = session_pair_over(receiver, peer).await;
            assert!(server.tcpip_forward("localhost", 8080).await.unwrap());
            let (connection, mut channel) = tokio::join!(
                handle.connect_to_port(8080),
                accept_port(&mut events, "forwarded-tcpip", "localhost", 8080),
            );
            let mut connection = connection.unwrap();
            let chunks = receive_prefix();
            for chunk in &chunks {
                channel.send(chunk).await.unwrap();
            }
            // The reply authenticates a packet boundary after all prefix data was
            // dispatched to the receiver, without consuming its buffered channel data.
            assert!(!server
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
            if failed {
                assert!(handle.session.closed().await.is_err());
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
            if !failed {
                handle.close().await.unwrap();
            }
        })
        .await
        .expect("PortConnection::recv regression deadline");
    }

    #[tokio::test]
    async fn port_recv_drains_prefix_before_sticky_transport_truncation() {
        check_port_recv(ReceiveEnd::Truncated).await;
    }

    #[tokio::test]
    async fn port_recv_drains_prefix_before_sticky_bad_tag() {
        check_port_recv(ReceiveEnd::BadTag).await;
    }

    #[tokio::test]
    async fn port_recv_drains_prefix_before_authenticated_eof() {
        check_port_recv(ReceiveEnd::Eof).await;
    }

    #[tokio::test]
    async fn port_recv_drains_prefix_before_authenticated_close() {
        check_port_recv(ReceiveEnd::Close).await;
    }

    async fn accept_port(
        events: &mut Events,
        channel_type: &str,
        address: &str,
        port: u32,
    ) -> Channel {
        match events.recv().await.unwrap() {
            Incoming::ChannelOpen(open) => {
                assert_eq!(
                    (open.channel_type(), open.tcpip_info()),
                    (
                        channel_type,
                        Some(tunnels_ssh::TcpipChannelInfo {
                            host: address.to_string(),
                            port,
                            originator_address: "127.0.0.1".to_string(),
                            originator_port: 0,
                        }),
                    )
                );
                open.accept().await.unwrap()
            }
            _ => panic!("expected channel offer"),
        }
    }

    #[tokio::test]
    async fn follows_host_forward_announcements_and_replacements() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (handle, server, mut events) = session_pair().await;
            let connecting = handle.connect_to_port(8080);
            tokio::pin!(connecting);
            tokio::select! {
                biased;
                _ = &mut connecting => panic!("must wait for the port announcement"),
                _ = async {} => {}
            }
            assert!(server.tcpip_forward("localhost", 8080).await.unwrap());
            let (connection, channel) = tokio::join!(
                &mut connecting,
                accept_port(&mut events, "forwarded-tcpip", "localhost", 8080),
            );
            connection.unwrap().close().await;
            channel.close().await;

            assert!(server.tcpip_forward("127.0.0.1", 8080).await.unwrap());
            let (connection, channel) = tokio::join!(
                handle.connect_to_port(8080),
                accept_port(&mut events, "forwarded-tcpip", "127.0.0.1", 8080),
            );
            connection.unwrap().close().await;
            channel.close().await;

            assert!(!server
                .global_request("tcpip-forward", &[0], true)
                .await
                .unwrap());
            assert!(!server.global_request("unknown", &[], true).await.unwrap());
            server
                .disconnect(DisconnectReason::ByApplication, "done")
                .await
                .unwrap();
        })
        .await
        .expect("forward announcement deadline");
    }

    #[tokio::test]
    async fn refused_forwarded_port_never_attempts_direct_fallback() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (handle, server, mut events) = session_pair().await;
            assert!(server.tcpip_forward("localhost", 8080).await.unwrap());
            let reasons = [
                ChannelOpenFailure::AdministrativelyProhibited,
                ChannelOpenFailure::ConnectFailed,
                ChannelOpenFailure::UnknownChannelType,
                ChannelOpenFailure::ResourceShortage,
                ChannelOpenFailure::Other(123),
            ];
            let observer = tokio::spawn(async move {
                let mut attempts = Vec::new();
                while let Some(incoming) = events.recv().await {
                    match incoming {
                        Incoming::ChannelOpen(open) => {
                            let reason = reasons[attempts.len().min(reasons.len() - 1)];
                            attempts.push(open.channel_type().to_owned());
                            open.reject(reason, "refused").await;
                        }
                        Incoming::GlobalRequest(request) => request.reply(false),
                    }
                }
                attempts
            });
            for _ in reasons {
                assert!(matches!(
                    handle.connect_to_port(8080).await,
                    Err(TunnelError::TunnelRelayDisconnected(_))
                ));
            }
            handle.close().await.unwrap();
            assert_eq!(
                observer.await.unwrap(),
                vec!["forwarded-tcpip"; reasons.len()]
            );
        })
        .await
        .expect("channel refusal deadline");
    }

    #[tokio::test]
    async fn cancelled_port_fails_immediately_without_channel_attempts() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (handle, server, mut events) = session_pair().await;
            assert!(server.tcpip_forward("localhost", 8080).await.unwrap());
            assert!(server
                .cancel_tcpip_forward("localhost", 8080)
                .await
                .unwrap());
            tokio::select! {
                biased;
                result = handle.connect_to_port(8080) => {
                    assert!(matches!(result, Err(TunnelError::TunnelRelayDisconnected(_))));
                }
                _ = async {} => panic!("a withdrawn port must not wait or open a channel"),
            }
            handle.close().await.unwrap();
            assert!(
                events.recv().await.is_none(),
                "cancelled port attempted a channel"
            );
        })
        .await
        .expect("port cancellation deadline");
    }

    #[tokio::test]
    async fn cancelled_port_can_be_readvertised() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (handle, server, mut events) = session_pair().await;
            assert!(server.tcpip_forward("localhost", 8080).await.unwrap());
            assert!(server
                .cancel_tcpip_forward("localhost", 8080)
                .await
                .unwrap());
            assert!(server.tcpip_forward("::1", 8080).await.unwrap());
            let (connection, channel) = tokio::join!(
                handle.connect_to_port(8080),
                accept_port(&mut events, "forwarded-tcpip", "::1", 8080),
            );
            connection.unwrap().close().await;
            channel.close().await;
            handle.close().await.unwrap();
        })
        .await
        .expect("port readvertisement deadline");
    }

    #[tokio::test]
    async fn never_advertised_port_waits_then_attempts_direct_once_and_recv_reports_failure() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (handle, server, mut events) = session_pair().await;
            let legacy_after = handle.forwarded_ports.borrow().legacy_after;
            let (connection, mut channel) = tokio::join!(
                handle.connect_to_port(8080),
                accept_port(&mut events, "direct-tcpip", "127.0.0.1", 8080),
            );
            assert!(Instant::now() >= legacy_after);
            assert!(server.tcpip_forward("::1", 8081).await.unwrap());
            let (late, peer) = tokio::join!(
                handle.connect_to_port(8081),
                accept_port(&mut events, "forwarded-tcpip", "::1", 8081),
            );
            late.unwrap().close().await;
            peer.close().await;
            let mut connection = connection.unwrap();
            channel.send(b"prefix").await.unwrap();
            assert_eq!(connection.recv().await.unwrap(), Some(b"prefix".to_vec()));
            server
                .disconnect(DisconnectReason::ByApplication, "truncated")
                .await
                .unwrap();
            assert!(matches!(
                connection.recv().await,
                Err(TunnelError::TunnelRelayDisconnected(_))
            ));
            assert!(
                events.recv().await.is_none(),
                "unexpected second channel attempt"
            );
        })
        .await
        .expect("receive failure deadline");
    }

    #[tokio::test]
    async fn cancelling_one_bind_keeps_other_addresses_available() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (handle, server, mut events) = session_pair().await;
            assert!(server.tcpip_forward("127.0.0.1", 8080).await.unwrap());
            assert!(server.tcpip_forward("::1", 8080).await.unwrap());
            assert!(server.cancel_tcpip_forward("::1", 8080).await.unwrap());
            let (connection, channel) = tokio::join!(
                handle.connect_to_port(8080),
                accept_port(&mut events, "forwarded-tcpip", "127.0.0.1", 8080),
            );
            connection.unwrap().close().await;
            channel.close().await;
            assert!(server
                .cancel_tcpip_forward("127.0.0.1", 8080)
                .await
                .unwrap());
            assert!(handle.connect_to_port(8080).await.is_err());
            handle.close().await.unwrap();
        })
        .await
        .unwrap();
    }

    #[test]
    fn advertisements_validate_before_retaining_state() {
        let mut ports = PortAdvertisements::new();
        assert!(!ports.update(0, "localhost".into(), true));
        assert!(!ports.update(u32::from(u16::MAX) + 1, "localhost".into(), true));
        assert!(!ports.update(8080, "x".repeat(MAX_FORWARD_ADDRESS_BYTES + 1), true));
        assert!(!ports.update(8080, "localhost".into(), false));
        assert!(ports.addresses.is_empty() && ports.withdrawn.is_empty());

        for port in 1..=TUNNEL_MAX_PORTS as u32 {
            assert!(ports.update(port, "localhost".into(), true));
        }
        assert!(!ports.update(8080, "localhost".into(), true));
        for i in 1..MAX_FORWARD_BIND_ADDRESSES {
            assert!(ports.update(1, format!("bind-{i}"), true));
        }
        assert!(!ports.update(1, "one-too-many".into(), true));
        assert!(ports.update(2, "localhost".into(), false));
        assert!(ports.update(8080, "localhost".into(), true));
        assert!(ports.withdrawn.contains(&2));
    }

    #[tokio::test]
    async fn recv_reports_authenticated_eof() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (handle, server, mut events) = session_pair().await;
            assert!(server.tcpip_forward("localhost", 8080).await.unwrap());
            let (connection, mut channel) = tokio::join!(
                handle.connect_to_port(8080),
                accept_port(&mut events, "forwarded-tcpip", "localhost", 8080),
            );
            let mut connection = connection.unwrap();
            channel.send(b"prefix").await.unwrap();
            channel.eof().await.unwrap();
            assert_eq!(connection.recv().await.unwrap(), Some(b"prefix".to_vec()));
            assert_eq!(connection.recv().await.unwrap(), None);
            handle.close().await.unwrap();
        })
        .await
        .expect("authenticated EOF deadline");
    }

    #[tokio::test]
    async fn refused_channel_resets_local_tcp_forwarder() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (handle, server, mut events) = session_pair().await;
            assert!(server.tcpip_forward("localhost", 8080).await.unwrap());
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let (local, accepted) = tokio::join!(
                tokio::net::TcpStream::connect(listener.local_addr().unwrap()),
                listener.accept(),
            );
            let mut local = local.unwrap();
            let (stream, _) = accepted.unwrap();
            let session = handle.session.clone();
            let ports = handle.forwarded_ports.clone();
            let forwarder =
                tokio::spawn(
                    async move { relay_tcp_to_channel(stream, &session, ports, 8080).await },
                );
            match events.recv().await.unwrap() {
                Incoming::ChannelOpen(open) => {
                    assert_eq!(open.channel_type(), "forwarded-tcpip");
                    open.reject(ChannelOpenFailure::AdministrativelyProhibited, "refused")
                        .await;
                }
                _ => panic!("expected channel offer"),
            }
            let result = local.read_to_end(&mut Vec::new()).await;
            assert!(forwarder.await.unwrap().is_err());
            assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::ConnectionReset));
            handle.close().await.unwrap();
            assert!(events.recv().await.is_none(), "unexpected fallback attempt");
        })
        .await
        .expect("refused forwarder deadline");
    }

    #[tokio::test]
    async fn failed_channel_resets_local_tcp_forwarder() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (handle, server, mut events) = session_pair().await;
            assert!(server.tcpip_forward("localhost", 8080).await.unwrap());
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let (local, accepted) = tokio::join!(
                tokio::net::TcpStream::connect(listener.local_addr().unwrap()),
                listener.accept(),
            );
            let mut local = local.unwrap();
            let (stream, _) = accepted.unwrap();
            let forwarder = tokio::spawn(async move {
                relay_tcp_to_channel(stream, &handle.session, handle.forwarded_ports, 8080).await
            });
            let mut channel = accept_port(&mut events, "forwarded-tcpip", "localhost", 8080).await;
            channel.send(b"prefix").await.unwrap();
            local.read_exact(&mut [0; 6]).await.unwrap();
            server
                .disconnect(DisconnectReason::ByApplication, "test complete")
                .await
                .unwrap();
            let result = local.read_to_end(&mut Vec::new()).await;
            forwarder.await.unwrap().unwrap();
            assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::ConnectionReset));
        })
        .await
        .expect("forwarder deadline");
    }

    fn public_key() -> PublicKey {
        tunnels_ssh::HostKeyPair::generate_rsa(2048)
            .unwrap()
            .public_key()
    }

    #[test]
    fn allows_expected_server_key() {
        let key = public_key();
        let host_public_keys = vec![key.to_base64()];
        assert!(is_server_key_allowed(&host_public_keys, &key));
    }

    #[test]
    fn rejects_missing_server_keys() {
        let key = public_key();
        assert!(!is_server_key_allowed(&[], &key));
    }

    #[test]
    fn rejects_unexpected_server_key() {
        let expected_key = public_key();
        let actual_key = public_key();
        let host_public_keys = vec![expected_key.to_base64()];
        assert!(!is_server_key_allowed(&host_public_keys, &actual_key));
    }
}
