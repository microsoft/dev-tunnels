# .NET SSH interoperability peer

Loopback-only black-box fixture using **only the public API** of `Microsoft.DevTunnels.Ssh` and `Microsoft.DevTunnels.Ssh.Tcp`, exactly **3.12.42** (MIT). API discovery used shipped XML documentation, reflection of public signatures/catalog values, and the two permitted Dev Tunnels integration files. No decompilation, implementation bodies, or other SSH implementations were consulted.

## Build

Run in `Q:\dev-tunnels\rs\ssh\interop\dotnet` with .NET SDK 10:

```powershell
$env:DOTNET_CLI_HOME = "$PWD\obj\dotnet-home"
$env:DOTNET_CLI_TELEMETRY_OPTOUT = '1'
$env:DOTNET_GENERATE_ASPNET_CERTIFICATE = 'false'
$env:NUGET_HTTP_CACHE_PATH = "$PWD\obj\nuget-http-cache"
$env:NUGET_SCRATCH = "$PWD\obj\nuget-scratch"
$env:NUGET_PLUGINS_CACHE_PATH = "$PWD\obj\nuget-plugins"
dotnet restore .\SshInteropPeer.csproj --source https://www.nuget.org/api/v2/ --nologo --verbosity minimal
dotnet build .\SshInteropPeer.csproj --no-restore --nologo --verbosity minimal
$peer = '.\bin\Debug\net10.0\SshInteropPeer.dll'
```

The public nuget.org v2 endpoint worked; v3 returned a TLS handshake failure on this machine. Packages and SDK/NuGet state are kept under ignored `obj\`; compiled output is under ignored `bin\`. Only restore requires internet access.

## Usage

```powershell
dotnet $peer print-algorithms
dotnet $peer relay-emulator --port 8022 --echo-port 8080 --bytes 1048576 --timeout 60 --trace
dotnet $peer host --port 8022 --forward-port 8080 --key-out .\obj\host-key.txt --max-sessions 1 --trace

# Plain peers, in separate PowerShell windows:
dotnet $peer server --port 8022 --timeout 60 --trace
dotnet $peer client --port 8022 --bytes 1048576 --timeout 60 --trace
```

Status goes to stdout; `FAIL <reason>` and optional Verbose/message/data tracing go to stderr. Success exits 0; failures exit 1. Drain/capture stderr: `TraceChannelData` can produce large dumps containing channel data. Trace output is queued off SSH callbacks and drained before exit.

- **relay-emulator:** accepts one insecure, unauthenticated outer SSH connection; opens `client-ssh-session-stream`; runs a reconnect-enabled inner client as `tunnel`/none. Accepts forwarding requests only for `--echo-port` (default 8080), without binding that port locally. Verifies `--bytes` over `forwarded-tcpip`, printing `ECHO_OK <n>`, then tries raw `direct-tcpip`, printing `DIRECT_OK`. An explicit rejection of the optional direct channel prints `DIRECT_SKIPPED`; accepted-but-broken data still fails.
- **host:** reconnect-enabled inner server, RSA 2048, `ClientNone` auth. Starts an ephemeral local TCP echo listener and advertises `--forward-port` (default 8080), mapping both direct/forwarded channels for that registered port to the echo endpoint. Prints `FORWARD_RESULT <port> SUCCESS|FAILURE`. Other destination ports are rejected. A rejected forwarding request is reported, not retried.
- **server/client:** default configurations. Server accepts none auth and echoes `session`/`direct-tcpip` channels without connecting to their TCP destinations. Client opens raw direct-tcpip to `127.0.0.1:1`; no port 1 listener is required. Add identical `--kex`, `--cipher`, `--hmac`, `--pk` restrictions to both peers, e.g. `--kex ecdh-sha2-nistp384 --cipher aes256-gcm@openssh.com --hmac hmac-sha2-512-etm@openssh.com --pk rsa-sha2-256`. Values come from the public `SshAlgorithms` catalog; unknown/unavailable values fail. RSA/ECDSA server keys match `--pk`. GCM authenticates its own packets regardless of the selected HMAC.
- All listeners bind `127.0.0.1`; `--port 0` selects an ephemeral port and prints `READY <port>`. Read stdout for readiness: a TCP probe would consume a session.
- Client/relay default to an overall 60-second timeout; all network modes accept `--timeout <seconds>`. Host/server otherwise serve sequential sessions until `--max-sessions` (default 1) have ended. Reconnect-enabled disconnections count as ended sessions; resumption is not tested.
- Payloads are reproducible pseudo-random bytes, verified in bounded 32 KiB write/read exchanges. Default `--bytes` is 1048576. This is a correctness probe, not a bulk-throughput benchmark.
- Servers print `HOSTKEY <base64>`. Host and plain server accept `--key-out <file>` inside this fixture directory. Client/relay accept `--expect-host-key <base64>` without the `HOSTKEY ` prefix and print `HOSTKEY_VALIDATION UNPINNED|MATCH|MISMATCH`. Comparison uses the exact SDK serialization below. **Unpinned operation and none auth are for local testing only.**
- `HOSTKEY_SSHRSA <base64>` is printed only if the `"ssh-rsa"` form differs. The two RSA serializations were identical in these tests.

## Exact public API

| Purpose | Members used |
| --- | --- |
| Configuration | `new SshSessionConfiguration()`, `(useSecurity: false)`, `(enableReconnect: true)`, `AddService(typeof(PortForwardingService))`, `TraceChannelData`, algorithm collections, `ProtocolExtensions` |
| Host key | `PublicKeyAlgorithm.GenerateKeyPair(2048)` for RSA (default catalog value `SshAlgorithms.PublicKey.RsaWithSha512`), `new SshServerCredentials(key)`, `SshServerSession.Credentials`, **`key.GetPublicKeyBytes(key.KeyAlgorithmName).ToBase64()`**, `GetPublicKeyBytes("ssh-rsa").ToBase64()` |
| Authentication | `SshSession.Authenticating`; `SshAuthenticatingEventArgs.AuthenticationType`, `.PublicKey`, `.AuthenticationTask = Task.FromResult<ClaimsPrincipal?>(new ClaimsPrincipal())`; `SshAuthenticationType.ClientNone` / `ServerPublicKey`; `SshServerSession.ClientAuthenticated`; **`SshClientSession.AuthenticateAsync(new SshClientCredentials("tunnel", password: null), cancellation)`** |
| Forwarding | `SshSession.ActivateService<PortForwardingService>()`; **`ForwardFromRemotePortAsync(IPAddress.Loopback, advertisedPort, "127.0.0.1", echoPort, cancellation)`** returns nullable `RemotePortForwarder` (null = rejection); **`WaitForForwardedPortAsync(port, cancellation)`**, **`ConnectToForwardedPortAsync(port, cancellation)`**; `RemoteForwardedPorts.PortAdded`, `e.Port.RemotePort` |
| Forwarding controls | `AcceptLocalConnectionsForForwardedPorts = false`, `AcceptRemoteConnectionsForNonForwardedPorts = false`; `SshSession.Request` and `SshRequestEventArgs<SessionRequestMessage>.IsAuthorized` for received `PortForwardRequestMessage` requests |
| Raw channels | **`SshSession.OpenChannelAsync(new PortForwardChannelOpenMessage { ChannelType = "direct-tcpip", Host = "127.0.0.1", Port = ..., OriginatorIPAddress = "127.0.0.1", OriginatorPort = 0 }, initialRequest: null, cancellation)`**; `OpenChannelAsync("client-ssh-session-stream", cancellation)`; `new SshStream(channel)`; `SshChannel.CloseAsync` |
| Lifecycle | `SshServerSession`, `SshClientSession`, `ConnectAsync`, `CloseAsync`, `Closed`, `Disconnected`, `ChannelOpening` |

## Validation and limits

`dotnet build .\SshInteropPeer.csproj --no-restore --nologo --verbosity minimal`: **passed, zero warnings/errors**, SDK 10.0.403. Bounded loopback `server` + `client` tests used pinned keys, `--trace`, ephemeral ports, recorded PIDs, and per-process cleanup:

| KEX / cipher / HMAC / public key | Bytes | Result |
| --- | ---: | --- |
| Defaults | 1048576 | `ECHO_OK 1048576`; both exit 0 |
| nistp384 / GCM / SHA512-ETM / RSA-SHA256 | 1048593 | Echo verified; both exit 0 |
| DH-group14-SHA256 / CTR / SHA256 / RSA-SHA256 | 2097169 | Echo verified; both exit 0 |
| nistp256 / CBC / SHA256-ETM / ECDSA-nistp256 | 65537 | Echo verified; both exit 0 |
| nistp521 / GCM / SHA512 / ECDSA-nistp521 | 1 | Echo verified; both exit 0 |
| Deliberately wrong host-key pin | 1024 requested | `MISMATCH`, `FAIL`, exit 1; server reports `HostKeyNotVerifiable`, exit 1 |

Traces showed negotiation, auth, channel opens/data, and disconnects. Early large traced transfers with unbounded send-ahead timed out; the final bounded-chunk probe avoids that backpressure pattern. Host/relay were compiled and checked against public API documentation/permitted integration patterns, but **not run** against Rust or additional live-host tests. Raw direct channels are supported; no private access/custom SSH serialization was necessary.

The initial SDK restore emitted its first-run “Installed an ASP.NET Core HTTPS development certificate” message despite the isolated CLI home. Subsequent commands disabled certificate generation; no certificate-store cleanup or global configuration edits were attempted.

## `print-algorithms` output

Command: `dotnet .\bin\Debug\net10.0\SshInteropPeer.dll print-algorithms` (metadata only).

```text
[default]
kex: ecdh-sha2-nistp384, ecdh-sha2-nistp256, diffie-hellman-group16-sha512, diffie-hellman-group14-sha256
pk: rsa-sha2-512, rsa-sha2-256, ecdsa-sha2-nistp384, ecdsa-sha2-nistp256
cipher: aes256-gcm@openssh.com, aes256-cbc, aes256-ctr
hmac: hmac-sha2-512-etm@openssh.com, hmac-sha2-256-etm@openssh.com, hmac-sha2-512, hmac-sha2-256
compression: none
extensions: open-channel-request@microsoft.com, server-sig-algs
[useSecurity:false]
kex: none
pk: none
cipher: none
hmac: none
compression: none
extensions: open-channel-request@microsoft.com, server-sig-algs
[enableReconnect:true]
kex: ecdh-sha2-nistp384, ecdh-sha2-nistp256, diffie-hellman-group16-sha512, diffie-hellman-group14-sha256
pk: rsa-sha2-512, rsa-sha2-256, ecdsa-sha2-nistp384, ecdsa-sha2-nistp256
cipher: aes256-gcm@openssh.com, aes256-cbc, aes256-ctr
hmac: hmac-sha2-512-etm@openssh.com, hmac-sha2-256-etm@openssh.com, hmac-sha2-512, hmac-sha2-256
compression: none
extensions: open-channel-request@microsoft.com, server-sig-algs, session-latency@microsoft.com, session-reconnect@microsoft.com
```

These are configured preference lists, before filtering against a server's particular key. Role-specific `ext-info-c` / `ext-info-s` markers also appeared in KEX traces; they are not entries in `ProtocolExtensions`.
