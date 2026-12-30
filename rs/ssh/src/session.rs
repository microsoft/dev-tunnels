// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Session handles, authentication, and the SSH connection driver.

use crate::{
    channel::{lock, Channel, ChannelHandle, ChannelState},
    crypto::hostkey::HostKeyPair,
    error::{ChannelOpenFailure, DisconnectReason, Error, Result},
    kexinit::Security,
    packet::MAX_PAYLOAD_LEN,
    transport::{Transport, Verifier, HIGH_WATER},
    wire::{msg, Reader, Writer},
};
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    io,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot, watch, Notify},
    time,
};

/// Resource limits and soft rekey policy for an SSH session.
///
/// Raising or disabling rekey thresholds never disables the hard per-key
/// packet, wire-byte, and nonce limits on encrypted transports.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Initial receive window per channel (default: 1 MiB).
    pub window_size: u32,
    /// Largest accepted channel data packet (default: 32 KiB).
    pub max_packet_size: u32,
    /// Maximum concurrent channels in both directions (default: 1024).
    /// Also bounds pending flush barriers; further commands are backpressured.
    pub max_channels: usize,
    /// Identification, key exchange, and authentication deadline (default: 30 s).
    pub handshake_timeout: Option<Duration>,
    /// Rekey after this many wire bytes in either direction (default: 1 GiB).
    /// Must be nonzero; `u64::MAX` disables this soft threshold.
    pub rekey_bytes: u64,
    /// Rekey after this many packets in either direction (default: 2^30).
    /// Must be nonzero; `u64::MAX` disables this soft threshold.
    pub rekey_packets: u64,
    /// Nonzero rekey interval (default: one hour); `None` disables the interval.
    pub rekey_time: Option<Duration>,
    /// Capacity of the peer-request event queue (default: 64).
    pub incoming_queue: usize,
    /// Maximum bytes retained for an incoming global request or channel open.
    pub max_incoming_request_size: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            window_size: 1024 * 1024,
            max_packet_size: 32 * 1024,
            max_channels: 1024,
            handshake_timeout: Some(Duration::from_secs(30)),
            rekey_bytes: 1024 * 1024 * 1024,
            rekey_packets: 1 << 30,
            rekey_time: Some(Duration::from_secs(60 * 60)),
            incoming_queue: 64,
            max_incoming_request_size: MAX_PAYLOAD_LEN,
        }
    }
}

struct SessionHandle {
    commands: mpsc::Sender<Command>,
    disconnect: Arc<Mutex<Option<Disconnect>>>,
    ended: watch::Receiver<Option<Arc<End>>>,
    session_id: Option<Vec<u8>>,
    notify: Arc<Notify>,
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        self.notify.notify_one();
    }
}

/// A cheap, cloneable handle to an independently driven SSH connection.
#[derive(Clone)]
pub struct Session {
    handle: Arc<SessionHandle>,
}

impl Session {
    /// Opens a channel with application-defined type-specific fields.
    pub async fn open_channel(&self, channel_type: &str, extra_data: &[u8]) -> Result<Channel> {
        check_size(&[channel_type.len(), extra_data.len(), 32])?;
        let (reply, result) = oneshot::channel();
        self.command(Command::Open {
            channel_type: channel_type.into(),
            extra_data: extra_data.to_vec(),
            reply,
        })
        .await?;
        result.await.map_err(|_| Error::SessionClosed)?
    }

    /// Opens an RFC 4254 `direct-tcpip` forwarding channel.
    pub async fn open_direct_tcpip(
        &self,
        host: &str,
        port: u32,
        originator_address: &str,
        originator_port: u32,
    ) -> Result<Channel> {
        check_size(&[host.len(), originator_address.len(), 64])?;
        let mut data = Writer::new();
        data.string(host.as_bytes())
            .u32(port)
            .string(originator_address.as_bytes())
            .u32(originator_port);
        self.open_channel("direct-tcpip", &data.into_inner()).await
    }

    /// Sends a global request. Replies are matched in request order.
    pub async fn global_request(&self, name: &str, data: &[u8], want_reply: bool) -> Result<bool> {
        self.queue_global_request(name, data, want_reply)
            .await?
            .await
    }

    async fn queue_global_request(
        &self,
        name: &str,
        data: &[u8],
        want_reply: bool,
    ) -> Result<impl Future<Output = Result<bool>> + Send + 'static> {
        check_size(&[name.len(), data.len(), 16])?;
        let (reply, result) = oneshot::channel();
        self.command(Command::Global {
            name: name.into(),
            data: data.to_vec(),
            want_reply,
            reply,
        })
        .await?;
        Ok(async move { result.await.map_err(|_| Error::SessionClosed)? })
    }

    /// Requests TCP forwarding from the peer.
    pub async fn tcpip_forward(&self, address: &str, port: u32) -> Result<bool> {
        self.begin_tcpip_forward(address, port).await?.await
    }

    /// Queues a forwarding request and returns its independently awaitable reply.
    pub async fn begin_tcpip_forward(
        &self,
        address: &str,
        port: u32,
    ) -> Result<impl Future<Output = Result<bool>> + Send + 'static> {
        self.queue_forward("tcpip-forward", address, port, true)
            .await
    }

    /// Cancels TCP forwarding previously requested from the peer.
    pub async fn cancel_tcpip_forward(&self, address: &str, port: u32) -> Result<bool> {
        self.queue_forward("cancel-tcpip-forward", address, port, true)
            .await?
            .await
    }

    /// Sends a cancellation without waiting for a peer reply.
    pub async fn cancel_tcpip_forward_no_reply(&self, address: &str, port: u32) -> Result<()> {
        self.queue_forward("cancel-tcpip-forward", address, port, false)
            .await?
            .await
            .map(|_| ())
    }

    async fn queue_forward(
        &self,
        name: &str,
        address: &str,
        port: u32,
        want_reply: bool,
    ) -> Result<impl Future<Output = Result<bool>> + Send + 'static> {
        check_size(&[address.len(), 64])?;
        let mut data = Writer::new();
        data.string(address.as_bytes()).u32(port);
        self.queue_global_request(name, &data.into_inner(), want_reply)
            .await
    }

    /// Disconnects the session, attempting to notify the peer first.
    pub async fn disconnect(&self, reason: DisconnectReason, description: &str) -> Result<()> {
        self.request_disconnect(reason, description)?;
        let _ = self.closed().await;
        Ok(())
    }

    /// Requests best-effort disconnect without waiting for the session to end.
    pub fn request_disconnect(&self, reason: DisconnectReason, description: &str) -> Result<()> {
        if self.is_closed() {
            return Ok(());
        }
        check_size(&[description.len(), 32])?;
        lock(&self.handle.disconnect).get_or_insert_with(|| Disconnect {
            reason,
            description: description.into(),
        });
        self.handle.notify.notify_one();
        Ok(())
    }

    /// Returns whether the driver has ended.
    pub fn is_closed(&self) -> bool {
        self.handle.ended.borrow().is_some()
    }

    /// Waits for termination. Transport EOF succeeds only without unfinished
    /// channels; application disconnects succeed even if channel reads fail.
    pub async fn closed(&self) -> Result<()> {
        let mut ended = self.handle.ended.clone();
        loop {
            if let Some(end) = ended.borrow().as_ref() {
                return end.result();
            }
            if ended.changed().await.is_err() {
                return Err(Error::SessionClosed);
            }
        }
    }

    /// Returns the first exchange hash, or `None` for an insecure relay session.
    pub fn session_id(&self) -> Option<Vec<u8>> {
        self.handle.session_id.clone()
    }

    async fn command(&self, command: Command) -> Result<()> {
        if self.is_closed() {
            return Err(Error::SessionClosed);
        }
        self.handle
            .commands
            .send(command)
            .await
            .map_err(|_| Error::SessionClosed)
    }
}

/// Bounded receiver of peer-initiated channel and global requests.
pub struct Events {
    receiver: mpsc::Receiver<Incoming>,
    notify: Arc<Notify>,
}

impl Events {
    /// Receives a peer request, or `None` after the session ends.
    pub async fn recv(&mut self) -> Option<Incoming> {
        self.receiver.recv().await
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        self.receiver.close();
        self.notify.notify_one();
    }
}

/// A peer-initiated SSH connection-protocol request.
pub enum Incoming {
    /// A channel awaiting acceptance or rejection.
    ChannelOpen(IncomingChannel),
    /// A global request awaiting an optional reply.
    GlobalRequest(IncomingGlobalRequest),
}

/// Address fields of `direct-tcpip` and `forwarded-tcpip` channel opens.
#[derive(Clone, Debug, PartialEq)]
pub struct TcpipChannelInfo {
    /// Destination or connected host.
    pub host: String,
    /// Destination or connected port.
    pub port: u32,
    /// Originating client's address.
    pub originator_address: String,
    /// Originating client's port.
    pub originator_port: u32,
}

enum OpenDecision {
    Accept(oneshot::Sender<Result<Channel>>),
    Reject(ChannelOpenFailure, String),
}

/// An incoming channel offer. Dropping it rejects the offer.
pub struct IncomingChannel {
    channel_type: String,
    extra_data: Vec<u8>,
    decision: Arc<Mutex<Option<OpenDecision>>>,
    notify: Arc<Notify>,
    answered: bool,
    commands: mpsc::Sender<Command>,
}

impl IncomingChannel {
    /// Returns the peer's channel type.
    pub fn channel_type(&self) -> &str {
        &self.channel_type
    }

    /// Returns the uninterpreted channel-type-specific fields.
    pub fn extra_data(&self) -> &[u8] {
        &self.extra_data
    }

    /// Strictly parses TCP channel address fields, when applicable.
    pub fn tcpip_info(&self) -> Option<TcpipChannelInfo> {
        if !matches!(
            self.channel_type.as_str(),
            "direct-tcpip" | "forwarded-tcpip"
        ) {
            return None;
        }
        let mut reader = Reader::new(&self.extra_data);
        let info = TcpipChannelInfo {
            host: reader.utf8().ok()?.into(),
            port: reader.u32().ok()?,
            originator_address: reader.utf8().ok()?.into(),
            originator_port: reader.u32().ok()?,
        };
        reader.finish().ok()?;
        Some(info)
    }

    /// Accepts the offer and returns a flow-controlled byte stream.
    pub async fn accept(mut self) -> Result<Channel> {
        self.answered = true;
        let (reply, result) = oneshot::channel();
        *lock(&self.decision) = Some(OpenDecision::Accept(reply));
        self.notify.notify_one();
        tokio::select! {
            result = result => result.map_err(|_| Error::SessionClosed)?,
            _ = self.commands.closed() => Err(Error::SessionClosed),
        }
    }

    /// Rejects the offer with an SSH channel-open failure.
    pub async fn reject(mut self, reason: ChannelOpenFailure, description: &str) {
        self.answered = true;
        let description = if description.len() <= 4096 {
            description
        } else {
            "channel rejected"
        };
        *lock(&self.decision) = Some(OpenDecision::Reject(reason, description.into()));
        self.notify.notify_one();
    }
}

impl Drop for IncomingChannel {
    fn drop(&mut self) {
        if self.answered {
            return;
        }
        let mut decision = lock(&self.decision);
        if decision.is_none() {
            *decision = Some(OpenDecision::Reject(
                ChannelOpenFailure::AdministrativelyProhibited,
                "channel not accepted".into(),
            ));
            self.notify.notify_one();
        }
    }
}

/// A global request. Dropping an unanswered request replies with failure.
pub struct IncomingGlobalRequest {
    name: String,
    data: Vec<u8>,
    want_reply: bool,
    decision: Arc<Mutex<Option<bool>>>,
    notify: Arc<Notify>,
    answered: bool,
}

impl IncomingGlobalRequest {
    /// Returns the request name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns request-specific fields.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Returns whether the peer asked for a reply.
    pub fn want_reply(&self) -> bool {
        self.want_reply
    }

    /// Strictly parses TCP forwarding request fields.
    pub fn tcpip_forward_info(&self) -> Option<(String, u32)> {
        if !matches!(self.name.as_str(), "tcpip-forward" | "cancel-tcpip-forward") {
            return None;
        }
        let mut reader = Reader::new(&self.data);
        let info = (reader.utf8().ok()?.into(), reader.u32().ok()?);
        reader.finish().ok()?;
        Some(info)
    }

    /// Records a reply without blocking the application.
    pub fn reply(mut self, success: bool) {
        self.answered = true;
        *lock(&self.decision) = Some(success);
        self.notify.notify_one();
    }
}

impl Drop for IncomingGlobalRequest {
    fn drop(&mut self) {
        let mut decision = lock(&self.decision);
        if !self.answered && self.want_reply && decision.is_none() {
            *decision = Some(false);
            self.notify.notify_one();
        }
    }
}

pub(crate) enum Command {
    Open {
        channel_type: String,
        extra_data: Vec<u8>,
        reply: oneshot::Sender<Result<Channel>>,
    },
    Global {
        name: String,
        data: Vec<u8>,
        want_reply: bool,
        reply: oneshot::Sender<Result<bool>>,
    },
    Data {
        id: u32,
        state: Arc<Mutex<ChannelState>>,
        data: Vec<u8>,
    },
    Eof {
        id: u32,
        reply: oneshot::Sender<Result<()>>,
    },
    Flush {
        state: Arc<Mutex<ChannelState>>,
        reply: oneshot::Sender<Result<()>>,
    },
}

struct Disconnect {
    reason: DisconnectReason,
    description: String,
}

struct End(Option<Error>);

impl End {
    fn result(&self) -> Result<()> {
        let error = match &self.0 {
            None => return Ok(()),
            Some(Error::Disconnected {
                reason: DisconnectReason::ByApplication,
                ..
            }) => return Ok(()),
            Some(error) => error,
        };
        Err(match error {
            Error::Io(error) => Error::Io(io::Error::new(error.kind(), "SSH transport I/O failed")),
            Error::Protocol(message) => Error::Protocol(message),
            Error::Crypto(message) => Error::Crypto(message),
            Error::NoCommonAlgorithm(category) => Error::NoCommonAlgorithm(category),
            Error::HostKeyRejected => Error::HostKeyRejected,
            Error::AuthenticationFailed => Error::AuthenticationFailed,
            Error::Disconnected {
                reason,
                description,
            } => Error::Disconnected {
                reason: *reason,
                description: description.clone(),
            },
            Error::ChannelOpenFailed {
                reason,
                description,
            } => Error::ChannelOpenFailed {
                reason: *reason,
                description: description.clone(),
            },
            Error::ChannelClosed => Error::ChannelClosed,
            Error::SessionClosed => Error::SessionClosed,
            Error::Timeout => Error::Timeout,
            Error::OpenSsl(_) => Error::Crypto("OpenSSL operation failed"),
        })
    }
}

fn check_size(parts: &[usize]) -> Result<()> {
    if parts
        .iter()
        .try_fold(0usize, |total, length| total.checked_add(*length))
        .map_or(true, |length| length > MAX_PAYLOAD_LEN)
    {
        Err(Error::Protocol("outgoing message too large"))
    } else {
        Ok(())
    }
}

enum Authentication {
    WaitingKex,
    ClientService,
    ClientAuth,
    ServerService,
    ServerAuth(u8),
    Done,
}

impl Authentication {
    fn advance(&mut self, transport: &mut Transport) -> Result<()> {
        if matches!(self, Self::WaitingKex) && !transport.in_kex() {
            *self = if transport.security == Security::None {
                Self::Done
            } else if transport.is_server {
                Self::ServerService
            } else {
                let mut request = Writer::message(msg::SERVICE_REQUEST);
                request.string(b"ssh-userauth");
                transport.send(request.into_inner())?;
                Self::ClientService
            };
        }
        Ok(())
    }

    fn handle(&mut self, transport: &mut Transport, payload: &[u8], username: &str) -> Result<()> {
        let mut reader = Reader::new(payload);
        let number = reader.u8()?;
        match (&mut *self, number) {
            (Self::ClientService, msg::SERVICE_ACCEPT) => {
                if reader.string()? != b"ssh-userauth" {
                    return Err(Error::Protocol("incorrect authentication service"));
                }
                reader.finish()?;
                let mut request = Writer::message(msg::USERAUTH_REQUEST);
                request
                    .string(username.as_bytes())
                    .string(b"ssh-connection")
                    .string(b"none");
                transport.send(request.into_inner())?;
                *self = Self::ClientAuth;
            }
            (Self::ClientAuth, msg::USERAUTH_SUCCESS) => {
                reader.finish()?;
                *self = Self::Done;
            }
            (Self::ClientAuth, msg::USERAUTH_FAILURE) => {
                reader.name_list()?;
                reader.bool()?;
                reader.finish()?;
                return Err(Error::AuthenticationFailed);
            }
            (Self::ClientService | Self::ClientAuth, msg::USERAUTH_BANNER) => {
                reader.string()?;
                reader.string()?;
                reader.finish()?;
            }
            (Self::ServerService, msg::SERVICE_REQUEST) => {
                if reader.string()? != b"ssh-userauth" {
                    return Err(Error::Disconnected {
                        reason: DisconnectReason::ServiceNotAvailable,
                        description: "unsupported service".into(),
                    });
                }
                reader.finish()?;
                let mut reply = Writer::message(msg::SERVICE_ACCEPT);
                reply.string(b"ssh-userauth");
                transport.send(reply.into_inner())?;
                *self = Self::ServerAuth(0);
            }
            (Self::ServerAuth(attempts), msg::USERAUTH_REQUEST) => {
                *attempts += 1;
                if *attempts > 20 {
                    return Err(Error::Protocol("too many authentication attempts"));
                }
                reader.string()?;
                if reader.string()? != b"ssh-connection" {
                    return Err(Error::Protocol("invalid authentication service"));
                }
                let none = reader.string()? == b"none";
                if none {
                    reader.finish()?;
                    transport.send(vec![msg::USERAUTH_SUCCESS])?;
                    *self = Self::Done;
                } else {
                    // Unsupported methods carry method-specific fields.
                    let mut failure = Writer::message(msg::USERAUTH_FAILURE);
                    failure.name_list(&["none"]).bool(false);
                    transport.send(failure.into_inner())?;
                }
            }
            (_, number) if !known_message(number) => {
                return Err(Error::Protocol("unknown message during authentication"));
            }
            _ => return Err(Error::Protocol("unexpected authentication message")),
        }
        Ok(())
    }
}

pub(crate) async fn establish<S>(
    stream: S,
    security: Security,
    is_server: bool,
    host_keys: Vec<HostKeyPair>,
    verifier: Option<Verifier>,
    username: String,
    limits: Limits,
) -> Result<(Session, Events)>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    if is_server && security == Security::Encrypted && host_keys.is_empty() {
        return Err(Error::Protocol("encrypted server requires a host key"));
    }
    let transport = Transport::new(security, is_server, host_keys, verifier);
    establish_transport(stream, transport, username, limits).await
}

async fn establish_transport<S>(
    mut stream: S,
    mut transport: Transport,
    username: String,
    limits: Limits,
) -> Result<(Session, Events)>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    if limits.window_size == 0
        || limits.max_packet_size == 0
        || limits.max_packet_size as usize > MAX_PAYLOAD_LEN - 16
        || limits.incoming_queue == 0
        || limits.incoming_queue > 65536
        || limits.max_incoming_request_size == 0
        || limits.max_incoming_request_size > MAX_PAYLOAD_LEN
        || limits.rekey_bytes == 0
        || limits.rekey_packets == 0
        || limits.rekey_time == Some(Duration::ZERO)
    {
        return Err(Error::Protocol("invalid session limits"));
    }
    check_size(&[username.len(), 64])?;
    let handshake = async {
        let result = async {
            transport.identify(&mut stream).await?;
            handshake(&mut stream, &mut transport, &username).await
        }
        .await;
        if let Err(error) = &result {
            let reason = error_reason(error);
            transport.disconnect(reason, "SSH handshake failed").ok();
            drain_output(&mut stream, &mut transport).await;
        }
        result
    };
    match limits.handshake_timeout {
        Some(timeout) => time::timeout(timeout, handshake)
            .await
            .map_err(|_| Error::Timeout)??,
        None => handshake.await?,
    }
    let (commands, receiver) = mpsc::channel(64);
    let (events, incoming) = mpsc::channel(limits.incoming_queue);
    let (ended, status) = watch::channel(None);
    let notify = Arc::new(Notify::new());
    let disconnect = Arc::new(Mutex::new(None));
    let handle = Arc::new(SessionHandle {
        commands: commands.clone(),
        disconnect: disconnect.clone(),
        ended: status,
        session_id: transport.session_id.clone(),
        notify: notify.clone(),
    });
    let driver = Driver {
        transport,
        limits,
        channels: HashMap::new(),
        next_channel: 0,
        commands,
        receiver,
        events,
        pending_global: VecDeque::new(),
        incoming_global: VecDeque::new(),
        flushes: VecDeque::new(),
        notify: notify.clone(),
        handle: Arc::downgrade(&handle),
        ended,
        disconnect,
    };
    tokio::spawn(driver.run(stream));
    Ok((
        Session { handle },
        Events {
            receiver: incoming,
            notify,
        },
    ))
}

async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    transport: &mut Transport,
    username: &str,
) -> Result<()> {
    let mut authentication = Authentication::WaitingKex;
    let (mut read, mut write) = tokio::io::split(stream);
    let mut buffer = vec![0; 32 * 1024];
    let mut dirty = false;
    loop {
        authentication.advance(transport)?;
        // Once authentication succeeds, leave coalesced connection messages
        // buffered for the driver rather than treating them as authentication.
        if !matches!(authentication, Authentication::Done) {
            while let Some((sequence, payload)) = transport.decoder.next_packet()? {
                if !transport.handle(sequence, &payload)? {
                    if known_message(payload[0]) {
                        authentication.handle(transport, &payload, username)?;
                    } else {
                        unimplemented(transport, sequence)?;
                    }
                }
                authentication.advance(transport)?;
                if matches!(authentication, Authentication::Done) {
                    break;
                }
            }
        }
        if matches!(authentication, Authentication::Done) && transport.output.is_empty() && !dirty {
            return Ok(());
        }
        let has_output = !transport.output.is_empty();
        tokio::select! {
            result = read.read(&mut buffer), if !matches!(authentication, Authentication::Done) => {
                let count = result?;
                if count == 0 {
                    return Err(Error::Io(io::Error::new(io::ErrorKind::UnexpectedEof, "SSH handshake EOF")));
                }
                transport.decoder.feed(&buffer[..count]);
            }
            result = async {
                if let Some(packet) = transport.output.front() {
                    write.write(&packet.bytes[transport.output_offset..]).await
                } else {
                    write.flush().await.map(|()| 0)
                }
            }, if has_output || dirty => {
                let count = result?;
                if has_output {
                    advance_output(transport, count)?;
                    dirty = true;
                } else {
                    dirty = false;
                    transport.flushed_ticket = transport.written_ticket;
                }
            }
        }
    }
}

fn advance_output(transport: &mut Transport, count: usize) -> Result<()> {
    if count == 0 {
        return Err(Error::Io(io::Error::new(
            io::ErrorKind::WriteZero,
            "SSH transport write zero",
        )));
    }
    transport.output_offset += count;
    transport.output_bytes -= count;
    if transport.output.front().map_or(false, |packet| {
        transport.output_offset == packet.bytes.len()
    }) {
        if let Some(ticket) = transport
            .output
            .pop_front()
            .and_then(|packet| packet.ticket)
        {
            transport.written_ticket = ticket;
        }
        transport.output_offset = 0;
    }
    Ok(())
}

async fn drain_output<S: AsyncWrite + Unpin>(stream: &mut S, transport: &mut Transport) {
    let _ = time::timeout(Duration::from_millis(250), async {
        while let Some(packet) = transport.output.pop_front() {
            stream
                .write_all(&packet.bytes[transport.output_offset..])
                .await?;
            transport.output_offset = 0;
        }
        stream.flush().await
    })
    .await;
}

fn error_reason(error: &Error) -> DisconnectReason {
    match error {
        Error::HostKeyRejected => DisconnectReason::HostKeyNotVerifiable,
        Error::Crypto(_) | Error::OpenSsl(_) => DisconnectReason::MacError,
        Error::NoCommonAlgorithm(_) => DisconnectReason::KeyExchangeFailed,
        Error::Disconnected { reason, .. } => *reason,
        _ => DisconnectReason::ProtocolError,
    }
}

fn known_message(number: u8) -> bool {
    matches!(number, 1..=7 | 20..=21 | 30..=49 | 50..=79 | 80..=82 | 90..=100)
}

fn unimplemented(transport: &mut Transport, sequence: u32) -> Result<()> {
    let mut reply = Writer::message(msg::UNIMPLEMENTED);
    reply.u32(sequence);
    transport.send(reply.into_inner())
}

struct ChannelEntry {
    state: Arc<Mutex<ChannelState>>,
    handle: Weak<ChannelHandle>,
    remote: Option<u32>,
    local_window: u32,
    sent_close: bool,
    received_close: bool,
    opened: bool,
    outgoing: Option<oneshot::Sender<Result<Channel>>>,
    incoming: Option<Arc<Mutex<Option<OpenDecision>>>>,
}

struct Driver {
    transport: Transport,
    limits: Limits,
    channels: HashMap<u32, ChannelEntry>,
    next_channel: u32,
    commands: mpsc::Sender<Command>,
    receiver: mpsc::Receiver<Command>,
    events: mpsc::Sender<Incoming>,
    pending_global: VecDeque<oneshot::Sender<Result<bool>>>,
    incoming_global: VecDeque<GlobalResponse>,
    flushes: VecDeque<PendingFlush>,
    notify: Arc<Notify>,
    handle: Weak<SessionHandle>,
    ended: watch::Sender<Option<Arc<End>>>,
    disconnect: Arc<Mutex<Option<Disconnect>>>,
}

struct PendingFlush {
    ticket: u64,
    reply: oneshot::Sender<Result<()>>,
}

enum GlobalResponse {
    Pending(Arc<Mutex<Option<bool>>>),
    Failures(u64),
}

impl Drop for Driver {
    fn drop(&mut self) {
        for entry in self.channels.values() {
            lock(&entry.state).end(io::ErrorKind::ConnectionAborted);
        }
        if self.ended.borrow().is_none() {
            self.ended
                .send(Some(Arc::new(End(Some(Error::SessionClosed)))))
                .ok();
        }
    }
}

impl Driver {
    async fn run<S>(mut self, mut stream: S)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let result = self.drive(&mut stream).await;
        if let Err(error) = &result {
            if !matches!(error, Error::Disconnected { .. } | Error::Io(_)) {
                self.transport
                    .disconnect(error_reason(error), "SSH protocol failure")
                    .ok();
            }
        }
        let channel_failure = match &result {
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof => {
                io::ErrorKind::UnexpectedEof
            }
            _ => io::ErrorKind::ConnectionAborted,
        };
        for entry in self.channels.values() {
            let mut state = lock(&entry.state);
            let write_failure = match &result {
                Err(Error::Io(error)) => error.kind(),
                _ => io::ErrorKind::ConnectionAborted,
            };
            state.write_failure.get_or_insert(write_failure);
            state.end(channel_failure);
        }
        // Close command reception before draining: blocked producers must wake.
        self.receiver.close();
        let flush_error = || match &result {
            Err(Error::Io(error)) => {
                Error::Io(io::Error::new(error.kind(), "SSH transport I/O failed"))
            }
            _ => Error::SessionClosed,
        };
        while let Ok(command) = self.receiver.try_recv() {
            match command {
                Command::Flush { reply, .. } | Command::Eof { reply, .. } => {
                    reply.send(Err(flush_error())).ok();
                }
                Command::Data { state, .. } => {
                    let mut state = lock(&state);
                    state.pending_writes = state.pending_writes.saturating_sub(1);
                    state.write_failure.get_or_insert(io::ErrorKind::BrokenPipe);
                }
                _ => {}
            }
        }
        for reply in self.pending_global.drain(..) {
            reply.send(Err(Error::SessionClosed)).ok();
        }
        for flush in self.flushes.drain(..) {
            flush.reply.send(Err(flush_error())).ok();
        }
        self.channels.clear();
        self.incoming_global.clear();
        drain_output(&mut stream, &mut self.transport).await;
        self.ended.send(Some(Arc::new(End(result.err())))).ok();
        log::debug!("SSH session driver ended");
    }

    async fn drive<S: AsyncRead + AsyncWrite + Unpin>(&mut self, stream: &mut S) -> Result<()> {
        let (mut read, mut write) = tokio::io::split(stream);
        let mut buffer = vec![0; 32 * 1024];
        let mut dirty = false;
        loop {
            // Shutdown must not wait behind backpressured data or flush commands.
            let disconnect = lock(&self.disconnect).take();
            if let Some(disconnect) = disconnect {
                // Preserve already queued writes and CLOSEs where there is room.
                // Do not wait for command producers, peer reads, or flushes.
                self.receiver.close();
                while self.transport.queued_bytes() < HIGH_WATER {
                    let Ok(command) = self.receiver.try_recv() else {
                        break;
                    };
                    self.controls()?;
                    self.command(command)?;
                }
                self.controls()?;
                self.transport
                    .disconnect(disconnect.reason, &disconnect.description)
                    .ok();
                return Ok(());
            }
            while let Some((sequence, payload)) = self.transport.decoder.next_packet()? {
                if !self.transport.handle(sequence, &payload)? {
                    self.packet(sequence, &payload)?;
                }
            }
            if self.transport.rekey_due(
                self.limits.rekey_bytes,
                self.limits.rekey_packets,
                self.limits.rekey_time,
            ) {
                // Back-to-back rekeys must let application tasks make progress.
                tokio::task::yield_now().await;
                self.transport.start_kex(false)?;
            }
            let rekey_started = self.transport.kex_started();
            if self.transport.queued_bytes() < HIGH_WATER {
                self.controls()?;
            }
            self.flushes.retain(|flush| !flush.reply.is_closed());
            while self
                .flushes
                .front()
                .map_or(false, |flush| flush.ticket <= self.transport.flushed_ticket)
            {
                if let Some(flush) = self.flushes.pop_front() {
                    flush.reply.send(Ok(())).ok();
                }
            }
            if self.handle.strong_count() == 0
                && self.events.is_closed()
                && self
                    .channels
                    .values()
                    .all(|entry| entry.handle.strong_count() == 0 && entry.incoming.is_none())
            {
                self.transport
                    .disconnect(DisconnectReason::ByApplication, "session handles dropped")?;
                return Ok(());
            }
            let timer = if let Some(started) = rekey_started {
                self.limits
                    .handshake_timeout
                    .and_then(|timeout| started.checked_add(timeout))
            } else if self.transport.can_initiate_rekey() {
                self.limits
                    .rekey_time
                    .and_then(|timeout| self.transport.last_rekey.checked_add(timeout))
            } else {
                None
            };
            let has_output = !self.transport.output.is_empty();
            let flushing = self
                .flushes
                .front()
                .map_or(false, |flush| flush.ticket <= self.transport.written_ticket)
                || (!has_output && dirty);
            // Bound waiters even when multiple writers share a channel.
            let receive_commands = self.transport.queued_bytes() < HIGH_WATER
                && self.flushes.len() < self.limits.max_channels.max(1);
            enum Action {
                Read(io::Result<usize>),
                Write(io::Result<usize>),
                Command(Option<Command>),
                Wake,
                Timer,
            }
            let action = tokio::select! {
                result = read.read(&mut buffer) => Action::Read(result),
                result = async {
                    if flushing {
                        write.flush().await.map(|()| 0)
                    } else if let Some(packet) = self.transport.output.front() {
                        write.write(&packet.bytes[self.transport.output_offset..]).await
                    } else {
                        unreachable!("output or flush required")
                    }
                }, if has_output || flushing => Action::Write(result),
                command = self.receiver.recv(), if receive_commands => Action::Command(command),
                _ = self.notify.notified() => Action::Wake,
                _ = async {
                    match timer {
                        Some(deadline) => time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => Action::Timer,
            };
            match action {
                Action::Read(result) => {
                    let count = result?;
                    if count == 0 {
                        self.receiver.close();
                        let mut unfinished = self.channels.values().any(|entry| {
                            !entry.opened || !entry.sent_close || !entry.received_close
                        });
                        while let Ok(command) = self.receiver.try_recv() {
                            unfinished |= matches!(&command, Command::Open { .. });
                            match command {
                                Command::Flush { reply, .. } | Command::Eof { reply, .. } => {
                                    reply
                                        .send(Err(Error::Io(io::Error::new(
                                            io::ErrorKind::UnexpectedEof,
                                            "SSH transport ended before flush",
                                        ))))
                                        .ok();
                                }
                                Command::Data { state, .. } => {
                                    let mut state = lock(&state);
                                    state.pending_writes = state.pending_writes.saturating_sub(1);
                                    state
                                        .write_failure
                                        .get_or_insert(io::ErrorKind::UnexpectedEof);
                                }
                                _ => {}
                            }
                        }
                        return if self.transport.decoder.buffered_len() == 0 && !unfinished {
                            Ok(())
                        } else {
                            Err(Error::Io(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "SSH transport ended before packet or channel completion",
                            )))
                        };
                    }
                    self.transport.decoder.feed(&buffer[..count]);
                }
                Action::Write(result) => {
                    let count = result?;
                    if flushing {
                        dirty = false;
                        self.transport.flushed_ticket = self.transport.written_ticket;
                    } else {
                        advance_output(&mut self.transport, count)?;
                        dirty = true;
                    }
                }
                Action::Command(Some(command)) => {
                    // Send replies the application made before this command.
                    self.controls()?;
                    self.command(command)?;
                }
                Action::Command(None) => return Ok(()),
                Action::Wake => {}
                Action::Timer if rekey_started.is_some() => return Err(Error::Timeout),
                Action::Timer => {
                    tokio::task::yield_now().await;
                    self.transport.start_kex(false)?;
                }
            }
        }
    }

    fn allocate_channel(&mut self) -> Result<u32> {
        if self.channels.len() >= self.limits.max_channels {
            return Err(Error::ChannelOpenFailed {
                reason: ChannelOpenFailure::ResourceShortage,
                description: "channel limit reached".into(),
            });
        }
        for _ in 0..=self.channels.len() {
            let id = self.next_channel;
            self.next_channel = self.next_channel.wrapping_add(1);
            if !self.channels.contains_key(&id) {
                return Ok(id);
            }
        }
        Err(Error::Protocol("no channel identifiers available"))
    }

    fn command(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Open {
                channel_type,
                extra_data,
                reply,
            } => {
                let id = match self.allocate_channel() {
                    Ok(id) => id,
                    Err(error) => {
                        reply.send(Err(error)).ok();
                        return Ok(());
                    }
                };
                let mut open = Writer::message(msg::CHANNEL_OPEN);
                open.string(channel_type.as_bytes())
                    .u32(id)
                    .u32(self.limits.window_size)
                    .u32(self.limits.max_packet_size)
                    .raw(&extra_data);
                self.transport.send(open.into_inner())?;
                self.channels.insert(
                    id,
                    ChannelEntry {
                        state: Arc::new(Mutex::new(ChannelState::new(0, 0))),
                        handle: Weak::new(),
                        remote: None,
                        local_window: self.limits.window_size,
                        sent_close: false,
                        received_close: false,
                        opened: false,
                        outgoing: Some(reply),
                        incoming: None,
                    },
                );
            }
            Command::Global {
                name,
                data,
                want_reply,
                reply,
            } => {
                if want_reply && self.pending_global.len() >= 64 {
                    reply
                        .send(Err(Error::Protocol("too many pending global requests")))
                        .ok();
                    return Ok(());
                }
                let mut request = Writer::message(msg::GLOBAL_REQUEST);
                request.string(name.as_bytes()).bool(want_reply).raw(&data);
                self.transport.send(request.into_inner())?;
                if want_reply {
                    self.pending_global.push_back(reply);
                } else {
                    reply.send(Ok(true)).ok();
                }
            }
            Command::Data { id, state, data } => {
                let mut state = lock(&state);
                state.pending_writes = state.pending_writes.saturating_sub(1);
                if let Some(entry) = self.channels.get(&id) {
                    if !entry.sent_close && !entry.received_close && !state.write_eof {
                        let remote = entry
                            .remote
                            .ok_or(Error::Protocol("data before channel open"))?;
                        let mut packet = Writer::message(msg::CHANNEL_DATA);
                        packet.u32(remote).string(&data);
                        self.transport.send(packet.into_inner())?;
                        state.write_ticket = self.transport.enqueued_ticket;
                    } else {
                        state.write_failure.get_or_insert(io::ErrorKind::BrokenPipe);
                    }
                } else {
                    state.write_failure.get_or_insert(io::ErrorKind::BrokenPipe);
                }
            }
            Command::Eof { id, reply } => {
                let result = if let Some(entry) = self.channels.get(&id) {
                    let mut state = lock(&entry.state);
                    if entry.sent_close || entry.received_close || state.session_closed {
                        Err(Error::ChannelClosed)
                    } else if state.write_eof {
                        Ok(())
                    } else {
                        let mut eof = Writer::message(msg::CHANNEL_EOF);
                        eof.u32(entry.remote.ok_or(Error::Protocol("EOF before open"))?);
                        self.transport.send(eof.into_inner())?;
                        state.write_eof = true;
                        Ok(())
                    }
                } else {
                    Err(Error::ChannelClosed)
                };
                reply.send(result).ok();
            }
            Command::Flush { state, reply } => {
                let state = lock(&state);
                if state.write_failure.is_some() {
                    reply.send(Err(state.write_error())).ok();
                } else if state.write_ticket <= self.transport.flushed_ticket {
                    reply.send(Ok(())).ok();
                } else if !reply.is_closed() {
                    let position = self
                        .flushes
                        .iter()
                        .position(|flush| flush.ticket > state.write_ticket)
                        .unwrap_or(self.flushes.len());
                    self.flushes.insert(
                        position,
                        PendingFlush {
                            ticket: state.write_ticket,
                            reply,
                        },
                    );
                }
            }
        }
        Ok(())
    }

    fn controls(&mut self) -> Result<()> {
        let mut remove = Vec::new();
        for (&id, entry) in &mut self.channels {
            if self.transport.queued_bytes() >= HIGH_WATER {
                break;
            }
            if let Some(decision) = &entry.incoming {
                let decision = lock(decision).take();
                if let Some(decision) = decision {
                    entry.incoming = None;
                    let remote = entry
                        .remote
                        .ok_or(Error::Protocol("missing channel sender"))?;
                    match decision {
                        OpenDecision::Accept(reply) if !reply.is_closed() => {
                            let mut confirmation = Writer::message(msg::CHANNEL_OPEN_CONFIRMATION);
                            confirmation
                                .u32(remote)
                                .u32(id)
                                .u32(self.limits.window_size)
                                .u32(self.limits.max_packet_size);
                            self.transport.send(confirmation.into_inner())?;
                            entry.opened = true;
                            let channel = Channel::new(
                                id,
                                entry.state.clone(),
                                self.commands.clone(),
                                self.notify.clone(),
                            );
                            entry.handle = Arc::downgrade(channel.handle());
                            // If acceptance was cancelled, dropping the channel
                            // schedules CLOSE through its shared control state.
                            reply.send(Ok(channel)).ok();
                        }
                        OpenDecision::Accept(_) => {
                            open_failure(
                                &mut self.transport,
                                remote,
                                ChannelOpenFailure::AdministrativelyProhibited,
                                "channel acceptance cancelled",
                            )?;
                            remove.push(id);
                        }
                        OpenDecision::Reject(reason, description) => {
                            open_failure(&mut self.transport, remote, reason, &description)?;
                            remove.push(id);
                        }
                    }
                }
            }
            if !entry.opened || entry.sent_close {
                continue;
            }
            let mut state = lock(&entry.state);
            let remote = entry
                .remote
                .ok_or(Error::Protocol("missing channel sender"))?;
            if state.consumed >= (self.limits.window_size / 2).max(1) {
                let consumed = std::mem::take(&mut state.consumed);
                entry.local_window = entry
                    .local_window
                    .checked_add(consumed)
                    .ok_or(Error::Protocol("local channel window overflow"))?;
                let mut adjust = Writer::message(msg::CHANNEL_WINDOW_ADJUST);
                adjust.u32(remote).u32(consumed);
                self.transport.send(adjust.into_inner())?;
            }
            if state.close_requested && state.pending_writes == 0 {
                let mut close = Writer::message(msg::CHANNEL_CLOSE);
                close.u32(remote);
                self.transport.send(close.into_inner())?;
                entry.sent_close = true;
                state.wake_reader();
                state.wake_writer();
                if entry.received_close {
                    remove.push(id);
                }
            }
        }
        for id in remove {
            self.channels.remove(&id);
        }
        while self.transport.queued_bytes() < HIGH_WATER {
            let response = match self.incoming_global.front_mut() {
                Some(GlobalResponse::Pending(decision)) => match lock(decision).take() {
                    Some(success) => success,
                    None => break,
                },
                Some(GlobalResponse::Failures(count)) => {
                    *count -= 1;
                    let last = *count == 0;
                    if last {
                        self.incoming_global.pop_front();
                    }
                    self.transport.send(vec![msg::REQUEST_FAILURE])?;
                    continue;
                }
                None => break,
            };
            self.incoming_global.pop_front();
            self.transport.send(vec![if response {
                msg::REQUEST_SUCCESS
            } else {
                msg::REQUEST_FAILURE
            }])?;
        }
        Ok(())
    }

    fn packet(&mut self, sequence: u32, payload: &[u8]) -> Result<()> {
        let mut reader = Reader::new(payload);
        let number = reader.u8()?;
        match number {
            msg::CHANNEL_OPEN => self.incoming_open(&mut reader),
            msg::CHANNEL_OPEN_CONFIRMATION => {
                let id = reader.u32()?;
                let remote = reader.u32()?;
                let window = reader.u32()?;
                let packet = remote_packet(reader.u32()?)?;
                // Confirmation may carry channel-type-specific fields.
                if self
                    .channels
                    .values()
                    .any(|entry| entry.remote == Some(remote))
                {
                    return Err(Error::Protocol("duplicate remote channel identifier"));
                }
                let entry = self
                    .channels
                    .get_mut(&id)
                    .ok_or(Error::Protocol("confirmation for unknown channel"))?;
                let reply = entry
                    .outgoing
                    .take()
                    .ok_or(Error::Protocol("unexpected channel confirmation"))?;
                entry.remote = Some(remote);
                entry.opened = true;
                {
                    let mut state = lock(&entry.state);
                    state.remote_window = window;
                    state.remote_packet = packet;
                }
                let channel = Channel::new(
                    id,
                    entry.state.clone(),
                    self.commands.clone(),
                    self.notify.clone(),
                );
                entry.handle = Arc::downgrade(channel.handle());
                reply.send(Ok(channel)).ok();
                Ok(())
            }
            msg::CHANNEL_OPEN_FAILURE => {
                let id = reader.u32()?;
                let reason = ChannelOpenFailure::from_code(reader.u32()?);
                reader.string()?;
                reader.string()?;
                reader.finish()?;
                let entry = self
                    .channels
                    .get_mut(&id)
                    .ok_or(Error::Protocol("failure for unknown channel"))?;
                let reply = entry
                    .outgoing
                    .take()
                    .ok_or(Error::Protocol("unexpected channel failure"))?;
                reply
                    .send(Err(Error::ChannelOpenFailed {
                        reason,
                        description: "peer refused channel".into(),
                    }))
                    .ok();
                self.channels.remove(&id);
                Ok(())
            }
            msg::CHANNEL_WINDOW_ADJUST
            | msg::CHANNEL_DATA
            | msg::CHANNEL_EXTENDED_DATA
            | msg::CHANNEL_EOF
            | msg::CHANNEL_CLOSE
            | msg::CHANNEL_REQUEST
            | msg::CHANNEL_SUCCESS
            | msg::CHANNEL_FAILURE => self.channel_packet(number, &mut reader),
            msg::GLOBAL_REQUEST => self.incoming_request(&mut reader),
            msg::REQUEST_SUCCESS | msg::REQUEST_FAILURE => {
                if number == msg::REQUEST_FAILURE {
                    reader.finish()?;
                }
                let reply = self
                    .pending_global
                    .pop_front()
                    .ok_or(Error::Protocol("unsolicited global response"))?;
                reply.send(Ok(number == msg::REQUEST_SUCCESS)).ok();
                Ok(())
            }
            number if known_message(number) => {
                Err(Error::Protocol("unexpected message after authentication"))
            }
            _ => unimplemented(&mut self.transport, sequence),
        }
    }

    fn incoming_open(&mut self, reader: &mut Reader<'_>) -> Result<()> {
        let channel_type = reader.utf8()?;
        let remote = reader.u32()?;
        let window = reader.u32()?;
        let packet = reader.u32()?;
        let extra_data = reader.rest();
        if self
            .channels
            .values()
            .any(|entry| entry.remote == Some(remote))
        {
            return Err(Error::Protocol("duplicate remote channel identifier"));
        }
        if channel_type.len() + extra_data.len() > self.limits.max_incoming_request_size {
            return open_failure(
                &mut self.transport,
                remote,
                ChannelOpenFailure::ResourceShortage,
                "channel request too large",
            );
        }
        let packet = match remote_packet(packet) {
            Ok(packet) => packet,
            Err(_) => {
                return open_failure(
                    &mut self.transport,
                    remote,
                    ChannelOpenFailure::AdministrativelyProhibited,
                    "invalid channel maximum packet size",
                )
            }
        };
        let id = match self.allocate_channel() {
            Ok(id) => id,
            Err(_) => {
                return open_failure(
                    &mut self.transport,
                    remote,
                    ChannelOpenFailure::ResourceShortage,
                    "channel limit reached",
                )
            }
        };
        let decision = Arc::new(Mutex::new(None));
        let incoming = Incoming::ChannelOpen(IncomingChannel {
            channel_type: channel_type.to_owned(),
            extra_data: extra_data.to_vec(),
            decision: decision.clone(),
            notify: self.notify.clone(),
            answered: false,
            commands: self.commands.clone(),
        });
        if let Err(error) = self.events.try_send(incoming) {
            let reason = match error {
                mpsc::error::TrySendError::Full(_) => ChannelOpenFailure::ResourceShortage,
                mpsc::error::TrySendError::Closed(_) => {
                    ChannelOpenFailure::AdministrativelyProhibited
                }
            };
            return open_failure(
                &mut self.transport,
                remote,
                reason,
                "channel events unavailable",
            );
        }
        self.channels.insert(
            id,
            ChannelEntry {
                state: Arc::new(Mutex::new(ChannelState::new(window, packet))),
                handle: Weak::new(),
                remote: Some(remote),
                local_window: self.limits.window_size,
                sent_close: false,
                received_close: false,
                opened: false,
                outgoing: None,
                incoming: Some(decision),
            },
        );
        Ok(())
    }

    fn channel_packet(&mut self, number: u8, reader: &mut Reader<'_>) -> Result<()> {
        let id = reader.u32()?;
        // Microsoft.DevTunnels.Ssh follows CHANNEL_OPEN_FAILURE with a CLOSE
        // for the refused channel. Identifiers are allocated sequentially, so
        // a recently freed one cannot belong to a newer channel.
        if number == msg::CHANNEL_CLOSE && !self.channels.contains_key(&id) {
            log::debug!("ignoring SSH channel close for unknown channel");
            return Ok(());
        }
        let entry = self
            .channels
            .get_mut(&id)
            .ok_or(Error::Protocol("message for unknown channel"))?;
        if entry.sent_close && number != msg::CHANNEL_CLOSE {
            return Ok(());
        }
        if !entry.opened {
            return Err(Error::Protocol("channel message before open confirmation"));
        }
        let remote = entry
            .remote
            .ok_or(Error::Protocol("missing channel sender"))?;
        let mut state = lock(&entry.state);
        match number {
            msg::CHANNEL_WINDOW_ADJUST => {
                let amount = reader.u32()?;
                reader.finish()?;
                state.remote_window = state
                    .remote_window
                    .checked_add(amount)
                    .ok_or(Error::Protocol("channel window overflow"))?;
                state.wake_writer();
            }
            msg::CHANNEL_DATA | msg::CHANNEL_EXTENDED_DATA => {
                if state.read_eof {
                    return Err(Error::Protocol("channel data after EOF"));
                }
                if number == msg::CHANNEL_EXTENDED_DATA {
                    reader.u32()?;
                }
                let data = reader.string()?;
                reader.finish()?;
                if data.len() > self.limits.max_packet_size as usize
                    || data.len() > entry.local_window as usize
                {
                    return Err(Error::Protocol(
                        "channel receive window or packet limit exceeded",
                    ));
                }
                if number == msg::CHANNEL_EXTENDED_DATA {
                    if !data.is_empty() {
                        let mut adjust = Writer::message(msg::CHANNEL_WINDOW_ADJUST);
                        adjust.u32(remote).u32(data.len() as u32);
                        self.transport.send(adjust.into_inner())?;
                    }
                } else if !data.is_empty() {
                    entry.local_window -= data.len() as u32;
                    state.received.push_back(data.to_vec());
                    state.wake_reader();
                }
            }
            msg::CHANNEL_EOF => {
                reader.finish()?;
                state.read_eof = true;
                state.wake_reader();
            }
            msg::CHANNEL_CLOSE => {
                reader.finish()?;
                entry.received_close = true;
                state.peer_closed = true;
                state.read_eof = true;
                state.wake_reader();
                state.wake_writer();
                if !entry.sent_close {
                    let mut close = Writer::message(msg::CHANNEL_CLOSE);
                    close.u32(remote);
                    self.transport.send(close.into_inner())?;
                    entry.sent_close = true;
                }
                drop(state);
                self.channels.remove(&id);
            }
            msg::CHANNEL_REQUEST => {
                reader.string()?;
                if reader.bool()? {
                    let mut failure = Writer::message(msg::CHANNEL_FAILURE);
                    failure.u32(remote);
                    self.transport.send(failure.into_inner())?;
                }
            }
            _ => return Err(Error::Protocol("unsolicited channel response")),
        }
        Ok(())
    }

    fn incoming_request(&mut self, reader: &mut Reader<'_>) -> Result<()> {
        let name = reader.utf8()?;
        let want_reply = reader.bool()?;
        let data = reader.rest();
        if name.len() + data.len() > self.limits.max_incoming_request_size {
            return if want_reply {
                self.queue_global_failure()
            } else {
                Ok(())
            };
        }
        // Bound application-held unanswered requests as well as queued events.
        // Consecutive automatic failures are compressed while an earlier reply
        // is outstanding, preserving RFC 4254 response order without allocation.
        let pending = self
            .incoming_global
            .iter()
            .filter(|reply| matches!(reply, GlobalResponse::Pending(_)))
            .count();
        if want_reply && (pending >= self.limits.incoming_queue || name == "keepalive@openssh.com")
        {
            return self.queue_global_failure();
        }
        let decision = Arc::new(Mutex::new(None));
        let incoming = Incoming::GlobalRequest(IncomingGlobalRequest {
            name: name.to_owned(),
            data: data.to_vec(),
            want_reply,
            decision: decision.clone(),
            notify: self.notify.clone(),
            answered: false,
        });
        if self.events.try_send(incoming).is_err() {
            if want_reply {
                self.queue_global_failure()?;
            }
        } else if want_reply {
            self.incoming_global
                .push_back(GlobalResponse::Pending(decision));
        }
        Ok(())
    }

    fn queue_global_failure(&mut self) -> Result<()> {
        if let Some(GlobalResponse::Failures(count)) = self.incoming_global.back_mut() {
            *count = count
                .checked_add(1)
                .ok_or(Error::Protocol("excessive unanswered global requests"))?;
        } else {
            self.incoming_global.push_back(GlobalResponse::Failures(1));
        }
        Ok(())
    }
}

fn remote_packet(packet: u32) -> Result<u32> {
    if packet == 0 {
        Err(Error::Protocol("zero channel maximum packet size"))
    } else {
        Ok(packet.min((MAX_PAYLOAD_LEN - 16) as u32))
    }
}

fn open_failure(
    transport: &mut Transport,
    remote: u32,
    reason: ChannelOpenFailure,
    description: &str,
) -> Result<()> {
    let mut failure = Writer::message(msg::CHANNEL_OPEN_FAILURE);
    failure
        .u32(remote)
        .u32(reason.code())
        .string(description.as_bytes())
        .string(b"");
    transport.send(failure.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        client::{self, ClientConfig},
        crypto::hostkey::HostKeyAlg,
        kexinit::KexInit,
    };

    #[test]
    fn flush_tickets_survive_deferred_data_and_transport_controls() -> Result<()> {
        let mut transport = Transport::new(Security::None, true, Vec::new(), None);
        let mut data = Writer::message(msg::CHANNEL_DATA);
        data.u32(0).string(b"first");
        transport.send(data.into_inner())?;
        transport.start_kex(false)?;
        let mut data = Writer::message(msg::CHANNEL_DATA);
        data.u32(0).string(b"deferred");
        transport.send(data.into_inner())?;
        let mut ignore = Writer::message(msg::IGNORE);
        ignore.string(b"");
        transport.send(ignore.into_inner())?;

        let mut written = Vec::new();
        while let Some(packet) = transport.output.front() {
            let length = packet.bytes.len() - transport.output_offset;
            advance_output(&mut transport, length)?;
            written.push(transport.written_ticket);
        }
        let deferred = (transport.enqueued_ticket, transport.written_ticket);
        let init = KexInit::local(false, Security::None, HostKeyAlg::ALL)?.encode();
        transport.handle(0, &init)?;
        while let Some(packet) = transport.output.front() {
            let length = packet.bytes.len() - transport.output_offset;
            advance_output(&mut transport, length)?;
        }
        let released = (transport.enqueued_ticket, transport.written_ticket);

        transport.start_kex(false)?;
        let mut data = Writer::message(msg::CHANNEL_DATA);
        data.u32(0).string(b"next exchange");
        transport.send(data.into_inner())?;
        transport.handle(0, &init)?;
        while let Some(packet) = transport.output.front() {
            let length = packet.bytes.len() - transport.output_offset;
            advance_output(&mut transport, length)?;
        }
        assert_eq!(
            (
                written,
                deferred,
                released,
                (transport.enqueued_ticket, transport.written_ticket),
            ),
            (vec![1, 1, 1], (2, 1), (2, 2), (3, 3)),
        );
        Ok(())
    }

    #[tokio::test]
    async fn suppressed_rekey_still_ends_at_hard_key_lifetime() -> Result<()> {
        time::timeout(Duration::from_secs(30), async {
            let key = HostKeyPair::generate_rsa(2048)?;
            let pin = key.public_key().to_base64();
            let limits = Limits {
                rekey_packets: u64::MAX,
                rekey_bytes: u64::MAX,
                rekey_time: None,
                ..Limits::default()
            };
            let mut config = ClientConfig::new(move |key| key.to_base64() == pin);
            config.limits = limits.clone();
            let mut transport = Transport::new(Security::Encrypted, true, vec![key], None);
            transport.encoder.set_key_lifetime(8, u64::MAX);
            let (a, b) = tokio::io::duplex(64 * 1024);
            let ((client, _client_events), (server, mut events)) = tokio::try_join!(
                client::connect(a, config),
                establish_transport(b, transport, String::new(), limits),
            )?;
            let (mut receiving, mut sending) =
                tokio::try_join!(client.open_channel("test", &[]), async {
                    match events.recv().await.expect("channel offer") {
                        Incoming::ChannelOpen(open) => open.accept().await,
                        _ => panic!("expected channel offer"),
                    }
                })?;
            for _ in 0..16 {
                if sending.send(b"prefix").await.is_err() || sending.flush().await.is_err() {
                    break;
                }
            }
            let mut prefix = Vec::new();
            let read = receiving.read_to_end(&mut prefix).await;
            let server_end = server.closed().await;
            let client_end = client.closed().await;
            assert!(matches!(
                (server_end, client_end, read),
                (
                    Err(Error::Crypto("key lifetime exhausted")),
                    Err(Error::Io(session_error)),
                    Err(channel_error),
                ) if session_error.kind() == io::ErrorKind::UnexpectedEof
                    && channel_error.kind() == io::ErrorKind::UnexpectedEof
            ));
            assert!(!prefix.is_empty());
            assert_eq!(prefix, b"prefix".repeat(prefix.len() / 6));
            assert!(matches!(
                sending.recv().await,
                Err(Error::Io(error)) if error.kind() == io::ErrorKind::ConnectionAborted
            ));
            Ok(())
        })
        .await
        .expect("test deadline")
    }
}
