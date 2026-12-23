# Copyright (c) Microsoft Corporation.
# Licensed under the MIT license.
#
# Offline loopback interoperability tests between tunnels-ssh (examples/interop_peer.rs)
# and the Dev Tunnels SSH libraries 3.12.42: Microsoft.DevTunnels.Ssh (interop/dotnet, C#) and
# @microsoft/dev-tunnels-ssh (interop/node, TypeScript). Build/install the peers first:
#   cargo build -p tunnels-ssh --example interop_peer
#   dotnet build interop/dotnet/SshInteropPeer.csproj
#   npm install --prefix interop/node
# Only processes started by this script are stopped.
# Terminating client peers must exit 0 as well as emit their protocol success markers.
# Offline harness regression (no peer builds/install): .\test-process-contract.ps1

param(
    [string]$RustPeer = (Join-Path $PSScriptRoot ('../../target/debug/examples/interop_peer' + $(if ($IsWindows) { '.exe' }))),
    [string]$DotnetPeer = (Join-Path $PSScriptRoot 'dotnet\bin\Debug\net10.0\SshInteropPeer.dll'),
    [string]$NodePeer = (Join-Path $PSScriptRoot 'node\peer.js'),
    [int]$Bytes = 4194304,
    [switch]$Trace,
    [switch]$AllowUnavailableDotnetAlgorithms
)

$ErrorActionPreference = 'Stop'
. "$PSScriptRoot\peer-process.ps1"
$env:DOTNET_CLI_TELEMETRY_OPTOUT = '1'
$logDir = Join-Path $PSScriptRoot 'logs'
New-Item -ItemType Directory -Force $logDir | Out-Null
$script:results = @()
$capabilities = & dotnet $DotnetPeer print-algorithms
if ($LASTEXITCODE -ne 0) { throw "C# algorithm capability probe failed (exit $LASTEXITCODE)" }
$unavailable = @($capabilities | Where-Object { $_ -like 'UNAVAILABLE *' } |
    ForEach-Object { $_.Substring('UNAVAILABLE '.Length) })

function Invoke-Case([string]$name, [scriptblock]$body) {
    try {
        & $body
        $script:results += [pscustomobject]@{ Case = $name; Result = 'PASS'; Detail = '' }
    } catch {
        $script:results += [pscustomobject]@{ Case = $name; Result = 'FAIL'; Detail = $_.Exception.Message }
    }
}

$traceArg = if ($Trace) { @('--trace') } else { @() }

function Skip-UnavailableDotnetCase([string]$name, [string[]]$algs) {
    $unsupported = @($algs | Where-Object { $_ -in $unavailable })
    if ($AllowUnavailableDotnetAlgorithms -and $unsupported.Count) {
        $script:results += [pscustomobject]@{
            Case = $name; Result = 'SKIP'; Detail = "C# peer does not provide: $($unsupported -join ', ')"
        }
        return $true
    }
    return $false
}

function Test-RustClientToDotnetServer([string]$name, [string[]]$algs) {
    if (Skip-UnavailableDotnetCase $name $algs) { return }
    Invoke-Case $name {
        $mode = if ($algs.Count) { @('server', '--port', '0') } else { @('host', '--port', '0', '--forward-port', '8080') }
        $server = Start-Peer "$name-cs" 'dotnet' (@($DotnetPeer) + $mode + @('--max-sessions', '1') + $algs + $traceArg)
        try {
            $key = (Wait-Line $server '^HOSTKEY (\S+)').Groups[1].Value
            $port = (Wait-Line $server '^READY (\d+)').Groups[1].Value
            $client = Start-Peer "$name-rs" $RustPeer @('client', $port, $key, $Bytes)
            Wait-PeerExit $client
            if ($algs.Count) {
                Wait-Line $client "^ECHO_OK $Bytes" 1 | Out-Null
            } else {
                # The C# host's PortForwardingService refuses direct-tcpip in this fixture; verify the
                # forward handshake and that the session survives the refusal.
                Wait-Line $server '^FORWARD_RESULT 8080 SUCCESS' 1 | Out-Null
                Wait-Line $client "^(ECHO_OK $Bytes|SESSION_ALIVE)" 1 | Out-Null
            }
        } finally { if ($client) { Stop-Peer $client }; Stop-Peer $server }
    }
}

# Returns the host keys that a Rust server peer printed before READY, in offer order.
function Get-HostKeys($peer) {
    # The leading comma keeps a single key as an array; otherwise indexing returns one character.
    , @(Select-String -Path $peer.Out -Pattern '^HOSTKEY (\S+)' | ForEach-Object { $_.Matches[0].Groups[1].Value })
}

# $serverKeys selects the Rust server's host keys (see interop_peer.rs); $expectKey is the index of
# the key that the client must select and validate.
function Test-DotnetClientToRustServer([string]$name, [string[]]$algs, [string]$serverKeys = 'rsa', [int]$expectKey = 0) {
    if (Skip-UnavailableDotnetCase $name $algs) { return }
    Invoke-Case $name {
        $server = Start-Peer "$name-rs" $RustPeer @('server', '0', $serverKeys)
        try {
            $port = (Wait-Line $server '^READY (\d+)').Groups[1].Value
            $key = (Get-HostKeys $server)[$expectKey]
            $client = Start-Peer "$name-cs" 'dotnet' (@($DotnetPeer, 'client', '--port', $port, '--expect-host-key', $key, '--bytes', $Bytes) + $algs + $traceArg)
            Wait-PeerExit $client
            Wait-Line $client '^HOSTKEY_VALIDATION MATCH' 1 | Out-Null
            Wait-Line $client "^ECHO_OK" 1 | Out-Null
        } finally { if ($client) { Stop-Peer $client }; Stop-Peer $server }
    }
}

# Host role: Rust tunnel host (ECDSA P-384 host key, like RelayTunnelHost) behind an emulated relay,
# reached by a C# tunnel client.
Invoke-Case 'rust-tunnel-host<-dotnet-relay+client' {
    $relay = Start-Peer 'relay-cs' 'dotnet' (@($DotnetPeer, 'relay-emulator', '--port', '0', '--echo-port', '8080', '--bytes', $Bytes, '--timeout', '90') + $traceArg)
    try {
        $port = (Wait-Line $relay '^READY (\d+)').Groups[1].Value
        $hostPeer = Start-Peer 'relay-rs' $RustPeer @('tunnel-host', $port, '8080')
        Wait-PeerExit $relay
        Wait-Line $relay "^ECHO_OK $Bytes" 1 | Out-Null
        Wait-Line $relay '^(DIRECT_OK|DIRECT_SKIPPED)' 1 | Out-Null
    } finally { Stop-Peer $relay; if ($hostPeer) { Stop-Peer $hostPeer } }
}

# Client role: Rust tunnel client against a C# tunnel host (default algorithms).
Test-RustClientToDotnetServer 'rust-client->dotnet-host' @()
Test-DotnetClientToRustServer 'dotnet-client->rust-server' @()

# Algorithm matrix, restricting the C# peer to one algorithm per category.
$matrix = @(
    @('--kex', 'ecdh-sha2-nistp384'), @('--kex', 'ecdh-sha2-nistp256'),
    @('--kex', 'diffie-hellman-group16-sha512'), @('--kex', 'diffie-hellman-group14-sha256'),
    @('--cipher', 'aes256-gcm@openssh.com'), @('--cipher', 'aes256-ctr', '--hmac', 'hmac-sha2-512-etm@openssh.com'),
    @('--cipher', 'aes256-ctr', '--hmac', 'hmac-sha2-256-etm@openssh.com'), @('--cipher', 'aes256-ctr', '--hmac', 'hmac-sha2-512'),
    @('--cipher', 'aes256-ctr', '--hmac', 'hmac-sha2-256'), @('--pk', 'rsa-sha2-256'), @('--pk', 'rsa-sha2-512')
)
foreach ($algs in $matrix) {
    $label = ($algs | Where-Object { $_ -notlike '--*' }) -join '+'
    Test-RustClientToDotnetServer "rust-client->dotnet-host[$label]" $algs
    Test-DotnetClientToRustServer "dotnet-client->rust-server[$label]" $algs
}
Test-DotnetClientToRustServer 'dotnet-client->rust-server[kex-guess]' @('--kex-guess', 'true')
Test-DotnetClientToRustServer 'dotnet-client->rust-server[kex-guess+diffie-hellman-group14-sha256]' @('--kex-guess', 'true', '--kex', 'diffie-hellman-group14-sha256')
Test-DotnetClientToRustServer 'dotnet-client->rust-server[kex-guess+rsa-sha2-256]' @('--kex-guess', 'true', '--pk', 'rsa-sha2-256')
foreach ($pk in @('ecdsa-sha2-nistp384', 'ecdsa-sha2-nistp256')) {
    Test-RustClientToDotnetServer "rust-client->dotnet-host[$pk]" @('--pk', $pk)
    Test-DotnetClientToRustServer "dotnet-client->rust-server[$pk]" @('--pk', $pk) $pk
}

# A Rust server with ECDSA and RSA host keys signs with the key that matches the client's choice.
Test-DotnetClientToRustServer 'dotnet-client->rust-server[ecdsa+rsa:ecdsa-sha2-nistp384]' @('--pk', 'ecdsa-sha2-nistp384') 'ecdsa+rsa' 0
Test-DotnetClientToRustServer 'dotnet-client->rust-server[ecdsa+rsa:rsa-sha2-512]' @('--pk', 'rsa-sha2-512') 'ecdsa+rsa' 1
Test-DotnetClientToRustServer 'dotnet-client->rust-server[ecdsa+rsa:kex-guess+ecdsa-sha2-nistp384]' @('--kex-guess', 'true', '--pk', 'ecdsa-sha2-nistp384') 'ecdsa+rsa' 0
Invoke-Case 'rust-tunnel-host[ecdsa+rsa]<-dotnet-relay+client' {
    $relay = Start-Peer 'relay-dual-cs' 'dotnet' (@($DotnetPeer, 'relay-emulator', '--port', '0', '--echo-port', '8080', '--bytes', $Bytes, '--timeout', '90') + $traceArg)
    try {
        $port = (Wait-Line $relay '^READY (\d+)').Groups[1].Value
        $hostPeer = Start-Peer 'relay-dual-rs' $RustPeer @('tunnel-host', $port, '8080', 'ecdsa+rsa')
        Wait-PeerExit $relay
        Wait-Line $relay "^ECHO_OK $Bytes" 1 | Out-Null
    } finally { Stop-Peer $relay; if ($hostPeer) { Stop-Peer $hostPeer } }
}

function Test-NodeClientToRustServer([string]$name, [string]$serverKeys = 'rsa') {
    Invoke-Case $name {
        $server = Start-Peer "$name-rs" $RustPeer @('server', '0', $serverKeys)
        try {
            $port = (Wait-Line $server '^READY (\d+)').Groups[1].Value
            $key = (Get-HostKeys $server)[0]
            $client = Start-Peer "$name-ts" 'node' (@($NodePeer, 'client', '--port', $port, '--expect-host-key', $key, '--bytes', $Bytes, '--hold', '3') + $traceArg)
            Wait-PeerExit $client
            Wait-Line $client '^HOSTKEY_VALIDATION MATCH' 1 | Out-Null
            Wait-Line $client '^HOLD_OK' 1 | Out-Null
        } finally { if ($client) { Stop-Peer $client }; Stop-Peer $server }
    }
}

function Test-RustClientToNodeServer([string]$name) {
    Invoke-Case $name {
        $server = Start-Peer "$name-ts" 'node' (@($NodePeer, 'server', '--port', '0', '--max-sessions', '1') + $traceArg)
        try {
            $key = (Wait-Line $server '^HOSTKEY (\S+)').Groups[1].Value
            $port = (Wait-Line $server '^READY (\d+)').Groups[1].Value
            $client = Start-Peer "$name-rs" $RustPeer @('client', $port, $key, $Bytes)
            Wait-PeerExit $client
            Wait-Line $client "^ECHO_OK $Bytes" 1 | Out-Null
        } finally { if ($client) { Stop-Peer $client }; Stop-Peer $server }
    }
}

Test-NodeClientToRustServer 'node-client->rust-server'
foreach ($pk in @('ecdsa-sha2-nistp384', 'ecdsa-sha2-nistp256')) {
    Test-NodeClientToRustServer "node-client->rust-server[$pk]" $pk
}
Test-RustClientToNodeServer 'rust-client->node-server'

# A low rekey threshold on the Rust peer: Microsoft.DevTunnels.Ssh disconnects when its peer starts a
# key re-exchange (as does @microsoft/dev-tunnels-ssh), so tunnels-ssh must not initiate one with them.
$env:TUNNELS_SSH_REKEY_BYTES = '65536'
try {
    foreach ($algs in @(@('--cipher', 'aes256-gcm@openssh.com'), @('--cipher', 'aes256-ctr', '--hmac', 'hmac-sha2-256-etm@openssh.com'))) {
        $label = 'low-rekey-threshold+' + (($algs | Where-Object { $_ -notlike '--*' }) -join '+')
        Test-RustClientToDotnetServer "rust-client->dotnet-host[$label]" $algs
        Test-DotnetClientToRustServer "dotnet-client->rust-server[$label]" $algs
    }
    Test-NodeClientToRustServer 'node-client->rust-server[low-rekey-threshold]'
    Test-RustClientToNodeServer 'rust-client->node-server[low-rekey-threshold]'
} finally { Remove-Item Env:TUNNELS_SSH_REKEY_BYTES }

$script:results | Format-Table -AutoSize | Out-String -Width 200
if ($script:results.Result -contains 'FAIL') { exit 1 }
