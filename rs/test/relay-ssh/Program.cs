// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

using System.Diagnostics;
using System.Net;
using System.Reflection;
using System.Security.Claims;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using Microsoft.DevTunnels.Connections;
using Microsoft.DevTunnels.Ssh;
using Microsoft.DevTunnels.Ssh.Events;
using Microsoft.DevTunnels.Ssh.Messages;

const string hostProtocol = "tunnel-relay-host-v1-ssh";
using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(30));
var cancellation = timeout.Token;
var now = DateTimeOffset.UtcNow;
using var caKey = RSA.Create(2048);
var caRequest = new CertificateRequest(
    "CN=Loopback Relay Test CA", caKey, HashAlgorithmName.SHA256, RSASignaturePadding.Pkcs1);
caRequest.CertificateExtensions.Add(new X509BasicConstraintsExtension(true, false, 0, true));
caRequest.CertificateExtensions.Add(new X509KeyUsageExtension(X509KeyUsageFlags.KeyCertSign, true));
using var ca = caRequest.CreateSelfSigned(now.AddMinutes(-5), now.AddHours(2));

using var tlsKey = RSA.Create(2048);
var certificateRequest = new CertificateRequest(
    "CN=localhost", tlsKey, HashAlgorithmName.SHA256, RSASignaturePadding.Pkcs1);
var names = new SubjectAlternativeNameBuilder();
names.AddDnsName("localhost");
certificateRequest.CertificateExtensions.Add(names.Build());
certificateRequest.CertificateExtensions.Add(new X509KeyUsageExtension(X509KeyUsageFlags.DigitalSignature, true));
certificateRequest.CertificateExtensions.Add(new X509EnhancedKeyUsageExtension(new OidCollection
{
    new Oid("1.3.6.1.5.5.7.3.1"), // TLS server authentication
}, false));
using var leaf = certificateRequest.Create(ca, now.AddMinutes(-1), now.AddHours(1), RandomNumberGenerator.GetBytes(16));
using var certificate = leaf.CopyWithPrivateKey(tlsKey);

var builder = WebApplication.CreateSlimBuilder();
builder.Logging.ClearProviders();
builder.WebHost.ConfigureKestrel(options =>
    options.Listen(IPAddress.Loopback, 0, listen => listen.UseHttps(certificate)));
await using var app = builder.Build();
app.UseWebSockets();
var completed = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
app.MapGet("/relay", async (HttpContext context) =>
{
    if (context.Request.Headers.Authorization != "tunnel loopback-test")
    {
        context.Response.StatusCode = StatusCodes.Status401Unauthorized;
        return;
    }
    if (!context.WebSockets.IsWebSocketRequest ||
        !context.WebSockets.WebSocketRequestedProtocols.Contains(hostProtocol))
    {
        context.Response.StatusCode = StatusCodes.Status400BadRequest;
        return;
    }

    try
    {
        var socket = await context.WebSockets.AcceptWebSocketAsync(hostProtocol);
        var trace = new TraceSource("loopback relay");
        await using (var transport = new WebSocketStream(socket, trace))
        {
            await RunRelayAsync(transport, trace, cancellation);
        }
        completed.TrySetResult();
    }
    catch (Exception error)
    {
        completed.TrySetException(error);
    }
});
await app.StartAsync(cancellation);
Console.WriteLine($"CA={Convert.ToBase64String(ca.RawData)}");
Console.WriteLine($"PORT={new Uri(app.Urls.Single()).Port}");
await completed.Task.WaitAsync(cancellation);

static async Task RunRelayAsync(Stream transport, TraceSource trace, CancellationToken cancellation)
{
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
    using var relay = new SshServerSession(config, trace);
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
    await relay.ConnectAsync(transport, cancellation);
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

    using (var closing = await relay.OpenChannelAsync(
        new ChannelOpenMessage { ChannelType = "client-ssh-session-stream" }, null, cancellation))
    {
        await closing.SendAsync(Microsoft.DevTunnels.Ssh.Buffer.From("final request"u8.ToArray()), cancellation);
        await closing.CloseAsync(cancellation);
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
}
