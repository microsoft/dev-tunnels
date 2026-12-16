# Actual SDK-host interoperability probe

Loopback-only probe of Rust `tunnels::connections::RelayTunnelClient` against the **actual C# `Microsoft.DevTunnels.Connections.TunnelRelayTunnelHost` implementation**, compiled from the sibling `cs\src\Connections` project. This is not the previous raw-SSH host fixture. No SSH-library implementation source was inspected: only SDK integration source/tests and the public API/documentation of `Microsoft.DevTunnels.Ssh` / `.Tcp` **3.12.42** were used.

## Current result (parent validation, 2026-11-15)

The Rust client connects to the real C# host, verifies its pinned ECDSA host key, and reaches the host-advertised port through `forwarded-tcpip` (the normative C# flow), both directly and through its local forwarder. Current `Run.ps1` output:

```text
CSHARP_BASELINE_OK 4194304
ECHO_OK 4194304
FORWARD_OK 4194304
WRONG_KEY_REJECTED SSH server host key was not accepted
MANAGEMENT_REQUESTS 0
ACTUAL_HOST_CHANNEL forwarded-tcpip None
ACTUAL_HOST_CHANNEL forwarded-tcpip None
STOPPED
INTEROP_OK
```

The wrong-key negative test passes, the Rust management-request trap records zero connections, and plain loopback `ws://` is used (no certificates). Parent rebuilt the C# fixture from the current `Program.cs`, then passed **30/30** offline `Run.ps1` repetitions on Windows with native Rust 1.100.0 on 2026-11-15. Every run exited 0, printed `STOPPED` and `INTEROP_OK`, and had no `ObjectDisposedException` in captured output or host stderr. This bounded result applies to that freshly built fixture and does not establish unattended-use assurance.

Historical fixture failure: bridge teardown intermittently exited 1 with `ObjectDisposedException: WebSocketStream` at `Task.WhenAll(toHost, toClient)` after the transfer-success lines; an unchanged rerun happened to succeed. The current bridge filter additionally permits `ObjectDisposedException` only when its own `stop` token is canceled, after either copy completes and `stop.Cancel()` is called. The existing `OperationCanceledException`, `IOException` and `WebSocketException` handling remains; unrelated disposal errors are not added to that filter. The 30-run result above used the rebuilt binary matching this source, not the older successful rerun.
## Build and run

Requirements: Windows, PowerShell, .NET SDK 10.0.403, Rust, and the prepared OpenSSL environment at `rs\target\tools\env.ps1`.

```powershell
Set-Location Q:\dev-tunnels\rs\ssh\interop\sdk-host
.\Build.ps1

Set-Location Q:\dev-tunnels\rs
. .\target\tools\env.ps1
cargo build --offline --features connections --example relay_interop
.\ssh\interop\sdk-host\Run.ps1
```

`Build.ps1` restores only from `https://www.nuget.org/api/v2/`, then builds. This is the only step allowed to contact the internet. A subsequent fully offline C# build uses:

```powershell
Set-Location Q:\dev-tunnels\rs\ssh\interop\sdk-host
.\Build.ps1 -NoRestore
```

If crates are not cached, the same `cargo build` without `--offline` may be used for the permitted crates restore. No dependency changes are required.

`Environment.ps1` sets **before any dotnet invocation**:

```powershell
$env:DOTNET_CLI_HOME = "$PSScriptRoot\obj\dotnet-home"
$env:DOTNET_CLI_TELEMETRY_OPTOUT = '1'
$env:DOTNET_GENERATE_ASPNET_CERTIFICATE = 'false'
$env:DOTNET_SKIP_FIRST_TIME_EXPERIENCE = '1'
$env:NUGET_PACKAGES = "$PSScriptRoot\obj\packages"
$env:NUGET_HTTP_CACHE_PATH = "$PSScriptRoot\obj\nuget-http-cache"
$env:NUGET_SCRATCH = "$PSScriptRoot\obj\nuget-scratch"
$env:NUGET_PLUGINS_CACHE_PATH = "$PSScriptRoot\obj\nuget-plugins"
```

The build commands expand to:

```powershell
. .\Environment.ps1
$properties = @("-p:DirectoryBuildPropsPath=$PWD\Directory.Build.props", '-p:TargetFrameworks=net10.0')
dotnet restore .\SdkHost.csproj @properties --source https://www.nuget.org/api/v2/ --nologo --verbosity quiet
dotnet build .\SdkHost.csproj @properties --no-restore --nologo --verbosity quiet
```

`Directory.Build.props` isolates **all referenced projects'** intermediate/output paths under this fixture's `obj\` / `bin\`, supplies the SDK package-version properties, disables NuGet auditing, and avoids the repository's unrelated signing/version/analyzer build machinery. No `cs\` files or global settings are changed. The existing SDK test `MockTunnelManagementClient.cs` is linked, not copied. Its existing nullable warnings are expected; the build succeeds.

`Run.ps1` starts the host, records its PID, waits for `READY`, runs the Rust example, and waits for orderly shutdown. It terminates only its own host PID if cleanup is necessary. A failed transfer remains a **nonzero exit**, even though the fixture still completes the independent negative-key and management checks. Both peers have overall timeouts (180 seconds C#, 120 seconds Rust).

### Recorded parent validation of bridge teardown (2026-11-15)

Parent refreshed the C# fixture binary using the existing build procedure above and passed all 30 repetitions of the existing offline probe. Each run exited 0, printed `INTEROP_OK` and `STOPPED`, and contained no `ObjectDisposedException` in captured output or host stderr. `Run.ps1` retained the transfer, wrong-key, authorization, and management checks. The recorded repeat procedure is retained below for reproduction; no validation was executed for this documentation-only follow-up.

```powershell
Set-Location Q:\dev-tunnels\rs
. .\target\tools\env.ps1
for ($iteration = 1; $iteration -le 30; $iteration++) {
	$output = & pwsh -NoProfile -File .\ssh\interop\sdk-host\Run.ps1 2>&1
	$exitCode = $LASTEXITCODE
	$output
	$text = $output -join "`n"
	$hostErrors = Get-Content .\ssh\interop\sdk-host\obj\host.stderr.log -Raw
	if ($exitCode -ne 0 -or
		$text -notmatch '(?m)^INTEROP_OK\r?$' -or
		$text -notmatch '(?m)^STOPPED\r?$' -or
		$text -match 'ObjectDisposedException' -or
		$hostErrors -match 'ObjectDisposedException') {
		throw "Bridge teardown validation failed on iteration $iteration (exit $exitCode)."
	}
}
```

Result: **30/30 passed** against the freshly rebuilt cancellation-scoped disposal-filter source. Existing pre-fix failure logs remain historical evidence; neither the source-level explanation nor the older unchanged rerun is substituted for the repeated passing result.

For manual use, start the C# host in one shell after setting its isolated environment:

```powershell
Set-Location Q:\dev-tunnels\rs\ssh\interop\sdk-host
. .\Environment.ps1
dotnet .\bin\Debug\net10.0\SdkHost.dll 180
```

It prints `PORT <forwarded-port>`, `HOSTKEY <base64>`, and `READY <websocket-port>`. In another shell:

```powershell
Set-Location Q:\dev-tunnels\rs
.\target\debug\examples\relay_interop.exe <websocket-port>
```

## Topology and checks

1. A real SDK host publishes its generated ECDSA host key through the SDK test mock management client. All tokens are the literal `dummy-token`; management is in-memory.
2. Its injected `ITunnelRelayStreamFactory` selects V1 `tunnel-relay-host`, returning one half of a loopback TCP stream pair. The other half runs a public `SshServerSession(new SshSessionConfiguration(useSecurity: false))`, emulating the relay's V1 outer session.
3. An `HttpListener` bound only to `http://127.0.0.1:<ephemeral>/` accepts `tunnel-relay-client` WebSockets. Each is bridged to a `client-ssh-session-stream` channel on that outer session. The **actual SDK host** creates and handles the inner SSH server.
4. A baseline real `TunnelRelayTunnelClient`, using an in-process stream factory rather than a WebSocket, opens its own client-stream channel on the same relay. With automatic local listening disabled, it opens a forwarded-port stream and checks a 4 MiB TCP echo. This confirms the default, unmodified host's forwarding before testing Rust. The Rust connection independently verifies the WebSocket bridge.
5. Rust obtains the endpoint/key from `/endpoint`, disables proxy use, pins the published key, calls the SDK's `connect`, and waits for `/status` to confirm that its active host-side session has registered the forwarded port. It then calls `connect_to_port` and attempts a 4 MiB echo using `PortConnection::into_rw()` and Tokio `AsyncRead` / `AsyncWrite`.
6. On one machine the real echo listener occupies the port that `forward_port_locally(port)` also wants to bind. The initial call records Windows error 10048. For the independent local-forward transfer attempt, `/prepare-forward` uses **public PFS APIs** to move only the host's forwarding target to a different ephemeral `127.0.0.1` echo port, then releases the original listener. The original tunnel port remains advertised and is now available for Rust's local listener. The local listener binds and completes its transfer through `forwarded-tcpip`.
7. A second `connect` pins a distinct, valid ECDSA key and must return an explicit host-key error. Rust checks its loopback management trap, closes its successful connection, and requests `/stop`.

`RemappableHost` inherits the actual `TunnelRelayTunnelHost` and **overrides no behavior**. It only exposes protected sessions for forwarding-state observation and the public-API target remap in step 6. The raw-port transfer runs **before** that remap; both current Rust paths use `forwarded-tcpip`. The host's PFS security flag is never changed; no channel handling, authentication, SSH implementation, or C# SDK source is patched.

The Rust payload is reproducible pseudo-random data, verified in bounded 32 KiB write/read exchanges; each transfer attempts 4 MiB. This is a correctness probe, not a throughput benchmark.

## History: original diagnosis (before the forwarded-tcpip client change, checkpoint delta-2)

At delta-2 the Rust client used only `direct-tcpip`; `Run.ps1` then ended with Rust exit 1 / host exit 0. Historical output:

```text
CSHARP_BASELINE_OK 4194304
CONNECT_START
CONNECTED
PORT_REGISTERED 59727
DIRECT_FAILED the tunnel relay was disconnected: SSH channel open failed (AdministrativelyProhibited): peer refused channel
LOCAL_BIND_CONFLICT error listening on address: Only one usage of each socket address (protocol/network address/port) is normally permitted. (os error 10048)
FORWARD_FAILED An existing connection was forcibly closed by the remote host. (os error 10054)
WRONG_KEY_REJECTED the tunnel relay was disconnected: SSH server host key was not accepted
MANAGEMENT_REQUESTS 0
HOST_FORWARD_READY 59727 AcceptRemoteConnectionsForNonForwardedPorts=False
REMAPPED 59727 127.0.0.1:59737
STOPPED
```

Ports and host keys change on every run. The final host also prints `HOST_FORWARD_READY <port> AcceptRemoteConnectionsForNonForwardedPorts=False` to record the live PFS setting when the advertised port is confirmed ready.

`obj\host.stderr.log` provides the distinguishing evidence:

```text
SSH Information: 9154 : PortForwardingService opened forwarded-tcpip channel #0 for 127.0.0.1:59727.
ClientSSH Warning: 9054 : The session has disabled connections to non-forwarded ports.
ClientSSH Warning: 9054 : The session has disabled connections to non-forwarded ports.
ClientSSH Error: 0 : Session closed unexpectedly due to HostKeyNotVerifiable, "SSH handshake failed"
```

The two warnings correspond to Rust's direct connection and the connection opened by its local forwarder. The host-key failure is the expected negative test. WebSocket-abort/connection-lost messages during teardown are not interpreted as successful transfers.

Relevant integration source, at the time tested:

- `cs\src\Connections\TunnelRelayTunnelHost.cs:409` sets `AcceptRemoteConnectionsForNonForwardedPorts = false`.
- Its `OnSshChannelOpening` handler (`:618`, direct-port guard at `:636`) contains a registered-port check, but that does not make the direct request succeed. A diagnostic subscriber added to the same public event did not observe the rejected direct requests, consistent with PFS rejecting them before that event reaches application handlers.
- Public PFS documentation says this flag disables `direct-tcpip`, while explicitly forwarded ports remain reachable through `forwarded-tcpip`. The baseline confirms that distinction without inspecting SSH implementation source.
- Rust `rs\src\connections\relay_tunnel_client.rs:192` and `:267` use `open_direct_tcpip` for both public client paths. This was fixed in delta-3: the client now uses `forwarded-tcpip` for announced ports (see "Current result").
- The Rust `forward_port_locally` documentation promises a fallback local port when occupied, but the implementation binds the requested port once. This pre-existing API/documentation discrepancy is unchanged; the fixture avoids it by moving the host's echo target.

No separate `tunnels-ssh` defect was established by these historical results.

## Scope and artifacts

Created: this fixture's `.gitignore`, `Directory.Build.props`, `SdkHost.csproj`, `Program.cs`, `Environment.ps1`, `Build.ps1`, `Run.ps1`, `README.md`; and `rs\examples\relay_interop.rs`. The only manifest edit for this fixture is its feature-gated `[[example]]` entry in `rs\Cargo.toml`. Existing concurrent changes are left untouched.

Generated logs are under ignored `obj\`: `host.stdout.log`, `host.stderr.log`, `rust.stdout.log` (plus build logs when captured). Build products and isolated NuGet/.NET state are ignored. No commit was made and no fixture process is left running.

Not verified by this fixture: cloud/real-service connectivity, V2, reconnect/resume, the reverse Rust-host ← C#-client direction, live TLS behavior, or long-running unattended use. The current Rust-to-C# raw-port and local-forward 4 MiB transfers and bounded teardown repeats are passing; the generic interop matrix and historical live-service runs have separate scope and status in `..\..\DESIGN.md`.
