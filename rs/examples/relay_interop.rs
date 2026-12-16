// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

use std::{
    error::Error,
    io,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use serde::Deserialize;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};
use tunnels::{
    connections::{RelayTunnelClient, TunnelError},
    contracts::{TunnelEndpoint, TunnelServiceProperties},
    management::new_tunnel_management,
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    port: u16,
    wrong_host_key: String,
    endpoint: TunnelEndpoint,
}

#[tokio::main]
async fn main() -> TestResult {
    let relay_port: u16 = std::env::args()
        .nth(1)
        .ok_or("Usage: relay_interop <loopback-websocket-port>")?
        .parse()?;
    let result = timeout(Duration::from_secs(120), run(relay_port)).await;
    let _ = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()?
        .post(format!("http://127.0.0.1:{relay_port}/stop"))
        .body("offline-control")
        .send()
        .await;
    result?
}

async fn run(relay_port: u16) -> TestResult {
    let control = format!("http://127.0.0.1:{relay_port}");
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()?;
    let fixture: Fixture = http
        .get(format!("{control}/endpoint"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let relay_uri = url::Url::parse(
        fixture
            .endpoint
            .tunnel_relay_tunnel_endpoint
            .client_relay_uri
            .as_deref()
            .ok_or("Missing relay URI")?,
    )?;
    if relay_uri.scheme() != "ws"
        || relay_uri.host_str() != Some("127.0.0.1")
        || relay_uri.port() != Some(relay_port)
    {
        return Err("Fixture did not return the expected loopback endpoint".into());
    }

    // Any accidental management request stays on loopback and is counted.
    let guard = TcpListener::bind("127.0.0.1:0").await?;
    let requests = Arc::new(AtomicUsize::new(0));
    let request_count = requests.clone();
    let management_uri = format!("http://{}", guard.local_addr()?);
    let guard_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = guard.accept().await {
            request_count.fetch_add(1, Ordering::SeqCst);
            let _ = stream.write_all(
                b"HTTP/1.1 500 Unexpected management request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ).await;
        }
    });
    let mut builder = new_tunnel_management("offline-relay-interop");
    builder
        .client(http.clone())
        .environment(TunnelServiceProperties {
            service_uri: management_uri,
            service_app_id: String::new(),
            service_internal_app_id: String::new(),
            github_app_client_id: String::new(),
        });
    let mut client = RelayTunnelClient::new(builder.into());
    client.proxy = None;
    let baseline = http
        .post(format!("{control}/baseline"))
        .timeout(Duration::from_secs(30))
        .body("offline-control")
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    if baseline != "CSHARP_BASELINE_OK 4194304" {
        return Err(format!("C# SDK baseline failed: {baseline}").into());
    }
    println!("{baseline}");
    println!("CONNECT_START");
    let handle = client.connect(&fixture.endpoint, "dummy-token").await?;
    println!("CONNECTED");
    loop {
        let status = http
            .get(format!("{control}/status"))
            .send()
            .await?
            .text()
            .await?;
        if status == "FORWARDED" {
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    println!("PORT_REGISTERED {}", fixture.port);
    let mut failures = Vec::new();
    // The actual SDK host rejects direct-tcpip. Both public paths must use its
    // announced forwarded-tcpip port without changing the host's security flag.
    let echo: TestResult = async {
        let connection = handle.connect_to_port(fixture.port).await?;
        let mut stream = connection.into_rw();
        verify_echo(&mut stream, 4 * 1024 * 1024).await?;
        stream.shutdown().await?;
        Ok(())
    }
    .await;
    match echo {
        Ok(()) => println!("ECHO_OK 4194304"),
        Err(error) => {
            println!("ECHO_FAILED {error}");
            failures.push(format!("forwarded port: {error}"));
        }
    }

    // On one machine the real echo listener owns the same port requested by
    // forward_port_locally. Record that behavior, then move only the host target.
    match handle.forward_port_locally(fixture.port).await {
        Err(error) => println!("LOCAL_BIND_CONFLICT {error}"),
        Ok(_) => return Err("Expected the real echo listener to occupy this port".into()),
    }
    http.post(format!("{control}/prepare-forward"))
        .body("offline-control")
        .send()
        .await?
        .error_for_status()?;
    let local_address = handle.forward_port_locally(fixture.port).await?;
    if !local_address.ip().is_loopback() {
        return Err("Local forwarding did not bind loopback".into());
    }
    let forwarded: TestResult = async {
        let mut tcp = TcpStream::connect(local_address).await?;
        verify_echo(&mut tcp, 4 * 1024 * 1024).await?;
        tcp.shutdown().await?;
        Ok(())
    }
    .await;
    match forwarded {
        Ok(()) => println!("FORWARD_OK 4194304"),
        Err(error) => {
            println!("FORWARD_FAILED {error}");
            failures.push(format!("local forward: {error}"));
        }
    }

    let mut wrong_endpoint = fixture.endpoint.clone();
    wrong_endpoint.host_public_keys = vec![fixture.wrong_host_key];
    match client.connect(&wrong_endpoint, "dummy-token").await {
        Err(TunnelError::TunnelRelayDisconnected(error)) if error.is_host_key_rejected() => {
            println!("WRONG_KEY_REJECTED {error}");
        }
        Err(error) => {
            return Err(format!("Wrong-key connection failed for another reason: {error}").into())
        }
        Ok(unexpected) => {
            unexpected.close().await?;
            return Err("Wrong host public key was accepted".into());
        }
    }
    handle.close().await?;
    let count = requests.load(Ordering::SeqCst);
    guard_task.abort();
    if count != 0 {
        return Err(format!("Unexpected management requests: {count}").into());
    }
    println!("MANAGEMENT_REQUESTS 0");
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; ").into())
    }
}

async fn verify_echo<T: AsyncRead + AsyncWrite + Unpin>(stream: &mut T, size: usize) -> TestResult {
    let mut sent = vec![0u8; 32768];
    let mut received = vec![0u8; sent.len()];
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
        stream.write_all(&sent[..count]).await?;
        stream.flush().await?;
        stream.read_exact(&mut received[..count]).await?;
        if received[..count] != sent[..count] {
            return Err(io::Error::other(format!("Echo mismatch at offset {offset}")).into());
        }
        offset += count;
    }
    Ok(())
}
