// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

using System.Diagnostics;
using System.Net;
using System.Net.Sockets;
using System.Reflection;
using System.Security.Claims;
using Microsoft.DevTunnels.Ssh;
using Microsoft.DevTunnels.Ssh.Events;
using Microsoft.DevTunnels.Ssh.Messages;

using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(30));
var cancellation = timeout.Token;
using var listener = new TcpListener(IPAddress.Loopback, 0);
listener.Start();
Console.WriteLine($"PORT={((IPEndPoint)listener.LocalEndpoint).Port}");
using var peer = await listener.AcceptTcpClientAsync(cancellation);
listener.Stop();

// Match the encrypted v1 relay algorithms using an independent SSH stack.
var config = new SshSessionConfiguration();
config.KeyExchangeAlgorithms.Clear();
config.KeyExchangeAlgorithms.Add(SshAlgorithms.KeyExchange.EcdhNistp256);
config.KeyExchangeAlgorithms.Add(SshAlgorithms.KeyExchange.DHGroup16Sha512);
config.PublicKeyAlgorithms.Clear();
config.PublicKeyAlgorithms.Add(SshAlgorithms.PublicKey.ECDsaSha2Nistp256);
config.EncryptionAlgorithms.Clear();
config.EncryptionAlgorithms.Add(SshAlgorithms.Encryption.Aes256Ctr);
config.HmacAlgorithms.Clear();
config.HmacAlgorithms.Add(SshAlgorithms.Hmac.HmacSha256Etm);
config.AuthenticationMethods.Clear();
config.AuthenticationMethods.Add(AuthenticationMethods.None);
// Lower the relay's internal test threshold so the fixture can exercise rekey quickly.
typeof(SshSessionConfiguration)
    .GetProperty("KeyRotationThreshold", BindingFlags.Instance | BindingFlags.NonPublic)!
    .SetValue(config, 8 * 1024 * 1024);
using var key = SshAlgorithms.PublicKey.ECDsaSha2Nistp256.GenerateKeyPair();
using var relay = new SshServerSession(config, new TraceSource("loopback relay"));
relay.Credentials = new SshServerCredentials(key);
var authenticated = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
relay.ClientAuthenticated += (_, _) => authenticated.SetResult();
relay.Authenticating += (_, e) =>
{
    if (e.AuthenticationType == SshAuthenticationType.ClientNone && e.Username == "tunnel")
    {
        e.AuthenticationTask = Task.FromResult<ClaimsPrincipal?>(new ClaimsPrincipal());
    }
};
await relay.ConnectAsync(peer.GetStream(), cancellation);
await authenticated.Task.WaitAsync(cancellation);

// One client stops reading; the relay should still be able to open and use another channel.
using (var stalled = await relay.OpenChannelAsync(
    new ChannelOpenMessage { ChannelType = "client-ssh-session-stream" }, null, cancellation))
{
    var closed = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
    stalled.Closed += (_, _) => closed.TrySetResult();
    var chunk = new byte[32 * 1024];
    for (int i = 0; i < 192 && !stalled.IsClosed; ++i)
    {
        try
        {
            await stalled.SendAsync(Microsoft.DevTunnels.Ssh.Buffer.From(chunk), cancellation);
        }
        catch (ObjectDisposedException) when (stalled.IsClosed)
        {
            break;
        }
    }
    await closed.Task.WaitAsync(cancellation);
}

var channel = await relay.OpenChannelAsync(
    new ChannelOpenMessage { ChannelType = "client-ssh-session-stream" }, null, cancellation);
await using var stream = new SshStream(channel);
var buffer = new byte[32 * 1024];
int count;
while ((count = await stream.ReadAsync(buffer, cancellation)) != 0)
{
    await stream.WriteAsync(buffer.AsMemory(0, count), cancellation);
}
