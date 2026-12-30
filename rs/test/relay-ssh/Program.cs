// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

using System.Diagnostics;
using System.Net;
using System.Security.Claims;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using Microsoft.DevTunnels.Connections;
using Microsoft.DevTunnels.Ssh;
using Microsoft.DevTunnels.Ssh.Events;
using Microsoft.DevTunnels.Ssh.Messages;
using Microsoft.DevTunnels.Ssh.Tcp;

const string hostProtocol = "tunnel-relay-host";
var expectedHostKey = args.Single();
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
            await RunRelayAsync(transport, trace, expectedHostKey, cancellation);
        }
        completed.TrySetResult();
    }
    catch (Exception error)
    {
        Console.Error.WriteLine(error);
        completed.TrySetException(error);
    }
});
await app.StartAsync(cancellation);
Console.WriteLine($"CA={Convert.ToBase64String(ca.RawData)}");
Console.WriteLine($"PORT={new Uri(app.Urls.Single()).Port}");
await completed.Task.WaitAsync(cancellation);
await app.StopAsync(cancellation);

static async Task RunRelayAsync(
    Stream transport, TraceSource trace, string expectedHostKey, CancellationToken cancellation)
{
    const int port = 8080;
    using var relay = new SshServerSession(new SshSessionConfiguration(useSecurity: false), trace);
    await relay.ConnectAsync(transport, cancellation);

    // Keep an unrelated client idle through the entire exchange.
    using var idle = await relay.OpenChannelAsync("client-ssh-session-stream", cancellation);
    await using var idleTransport = new SshStream(idle);
    using var channel = await relay.OpenChannelAsync("client-ssh-session-stream", cancellation);
    await using var innerTransport = new SshStream(channel);
    var config = new SshSessionConfiguration();
    config.AddService(typeof(PortForwardingService));
    using var client = new SshClientSession(config, trace);
    client.Authenticating += (_, e) =>
    {
        if (e.AuthenticationType == SshAuthenticationType.ServerPublicKey && e.PublicKey is not null)
        {
            var key = e.PublicKey.GetPublicKeyBytes(e.PublicKey.KeyAlgorithmName).ToBase64();
            e.AuthenticationTask =
                Task.FromResult<ClaimsPrincipal?>(key == expectedHostKey ? new ClaimsPrincipal() : null);
        }
    };
    var forwarding = client.ActivateService<PortForwardingService>();
    forwarding.AcceptLocalConnectionsForForwardedPorts = false;
    client.Request += (_, e) =>
    {
        if (e.Request is PortForwardRequestMessage request &&
            request.RequestType is "tcpip-forward" or "cancel-tcpip-forward")
        {
            e.IsAuthorized = request.Port == port;
        }
    };
    await client.ConnectAsync(innerTransport, cancellation);
    if (!await client.AuthenticateAsync(new SshClientCredentials("tunnel", password: null), cancellation))
    {
        throw new InvalidOperationException("The encrypted inner session failed to authenticate.");
    }

    await forwarding.WaitForForwardedPortAsync(port, cancellation);
    using (var forwarded = await forwarding.ConnectToForwardedPortAsync(port, cancellation) as SshStream
        ?? throw new IOException("The fixture expected an SSH forwarding stream."))
    {
        var sent = new byte[32 * 1024];
        var received = new byte[sent.Length];
        new Random(12345).NextBytes(sent);
        for (int i = 0; i < 128; i++)
        {
            await forwarded.WriteAsync(sent, cancellation);
            await forwarded.FlushAsync(cancellation);
            await forwarded.ReadExactlyAsync(received, cancellation);
            if (!sent.AsSpan().SequenceEqual(received))
            {
                throw new IOException("Forwarded data did not match.");
            }
        }

        // SshStream.Dispose starts CLOSE without waiting for it to be sent.
        await forwarded.Channel.CloseAsync(cancellation);
    }

    await client.CloseAsync(SshDisconnectReason.ByApplication, "Forwarding verified");
    await channel.CloseAsync(cancellation);
    await idle.CloseAsync(cancellation);

    // Let the host process both channel closes before tearing down the WebSocket.
    // Even a negative reply to the keepalive completes the SSH round trip.
    await relay.RequestAsync(
        new SessionRequestMessage { RequestType = "keepalive@openssh.com", WantReply = true },
        cancellation);
    await relay.CloseAsync(SshDisconnectReason.ByApplication, "Interop verified");
}
