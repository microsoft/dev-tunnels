// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

using System.Diagnostics;
using System.Net;
using System.Net.Sockets;
using System.Text;
using System.Text.Json;
using Microsoft.DevTunnels.Connections;
using Microsoft.DevTunnels.Contracts;
using Microsoft.DevTunnels.Ssh;
using Microsoft.DevTunnels.Ssh.Tcp;
using Microsoft.DevTunnels.Test.Mocks;

try
{
	await RunAsync(args);
}
catch (Exception error)
{
	Console.Error.WriteLine($"FAIL {error}");
	Environment.ExitCode = 1;
}

static async Task RunAsync(string[] args)
{
	var timeout = args.Length > 0 ? int.Parse(args[0]) : 180;
	using var lifetime = new CancellationTokenSource(TimeSpan.FromSeconds(timeout));
	var cancellation = lifetime.Token;
	var trace = new TraceSource("SdkHost", SourceLevels.Information);
	using var traceListener = new ConsoleTraceListener(useErrorStream: true);
	trace.Listeners.Add(traceListener);

	using var echo = new TcpListener(IPAddress.Loopback, 0);
	echo.Start();
	var port = ((IPEndPoint)echo.LocalEndpoint).Port;
	var echoTask = EchoAsync(echo, cancellation);
	var wsPort = AvailablePort();
	using var listener = new HttpListener();
	listener.Prefixes.Add($"http://127.0.0.1:{wsPort}/");
	listener.Start();

	var management = new MockTunnelManagementClient
	{
		HostRelayUri = $"ws://127.0.0.1:{wsPort}/host",
		ClientRelayUri = $"ws://127.0.0.1:{wsPort}/client",
	};
	var tunnel = new Tunnel
	{
		TunnelId = "offline",
		ClusterId = "localhost",
		AccessTokens = new Dictionary<string, string>
		{
			[TunnelAccessScopes.Host] = "dummy-token",
			[TunnelAccessScopes.Connect] = "dummy-token",
		},
		Ports = new[] { new TunnelPort { PortNumber = (ushort)port } },
	};

	// A loopback stream pair transports the real host's insecure V1 outer SSH session.
	using var pairListener = new TcpListener(IPAddress.Loopback, 0);
	pairListener.Start();
	using var hostSocket = new TcpClient();
	var accepting = pairListener.AcceptTcpClientAsync(cancellation).AsTask();
	await hostSocket.ConnectAsync(IPAddress.Loopback, ((IPEndPoint)pairListener.LocalEndpoint).Port, cancellation);
	using var relaySocket = await accepting;
	pairListener.Stop();
	using var relay = new SshServerSession(new SshSessionConfiguration(useSecurity: false), trace);
	var relayConnect = relay.ConnectAsync(relaySocket.GetStream(), cancellation);
	await using var host = new RemappableHost(management, trace);
	host.StreamFactory = new V1StreamFactory(hostSocket.GetStream());
	await host.ConnectAsync(tunnel, new TunnelConnectionOptions { EnableRetry = false, EnableReconnect = false }, cancellation);
	await relayConnect;
	var endpoint = (TunnelRelayTunnelEndpoint)tunnel.Endpoints!.Single();
	using var wrongKey = SshAlgorithms.PublicKey.ECDsaSha2Nistp384.GenerateKeyPair();
	var wrongHostKey = wrongKey.GetPublicKeyBytes(wrongKey.KeyAlgorithmName).ToBase64();
	var endpointData = JsonSerializer.Serialize(new
	{
		port,
		wrongHostKey,
		endpoint = new
		{
			id = endpoint.Id,
			connectionMode = "TunnelRelay",
			hostId = endpoint.HostId,
			hostPublicKeys = endpoint.HostPublicKeys,
			clientRelayUri = endpoint.ClientRelayUri,
		},
	});

	Console.WriteLine($"PORT {port}");
	Console.WriteLine($"HOSTKEY {endpoint.HostPublicKeys![0]}");
	Console.WriteLine($"READY {wsPort}");
	Console.Out.Flush();
	var bridges = new List<Task>();
	TcpListener? remappedEcho = null;
	Task? remappedEchoTask = null;
	try
	{
		while (!cancellation.IsCancellationRequested)
		{
			var context = await listener.GetContextAsync().WaitAsync(cancellation);
			switch (context.Request.Url!.AbsolutePath)
			{
				case "/endpoint":
					await RespondAsync(context, endpointData, cancellation);
					break;
				case "/status":
					await RespondAsync(context, host.IsForwarding(port) ? "FORWARDED" : "WAIT", cancellation);
					break;
				case "/baseline" when context.Request.HttpMethod == "POST":
					await CSharpBaselineAsync(relay, tunnel, port, trace, cancellation);
					Console.WriteLine("CSHARP_BASELINE_OK 4194304");
					await RespondAsync(context, "CSHARP_BASELINE_OK 4194304", cancellation);
					break;
				case "/prepare-forward" when context.Request.HttpMethod == "POST":
					if (remappedEcho != null)
					{
						throw new InvalidOperationException("Forwarding target was already remapped.");
					}
					remappedEcho = new TcpListener(IPAddress.Loopback, 0);
					remappedEcho.Start();
					remappedEchoTask = EchoAsync(remappedEcho, cancellation);
					var targetPort = ((IPEndPoint)remappedEcho.LocalEndpoint).Port;
					await host.RemapAsync(port, targetPort, cancellation);
					echo.Stop();
					await echoTask;
					Console.WriteLine($"REMAPPED {port} 127.0.0.1:{targetPort}");
					await RespondAsync(context, "REMAPPED", cancellation);
					break;
				case "/stop" when context.Request.HttpMethod == "POST":
					await RespondAsync(context, "STOPPED", cancellation);
					return;
				case "/client" when context.Request.IsWebSocketRequest:
					if (context.Request.Headers["Authorization"] != "tunnel dummy-token")
					{
						throw new InvalidOperationException("Unexpected relay authorization.");
					}
					var socket = await context.AcceptWebSocketAsync("tunnel-relay-client");
					bridges.Add(BridgeAsync(relay, socket.WebSocket, trace, cancellation));
					break;
				default:
					context.Response.StatusCode = 404;
					context.Response.Close();
					break;
			}
		}
	}
	finally
	{
		lifetime.Cancel();
		listener.Stop();
		echo.Stop();
		remappedEcho?.Stop();
		await Task.WhenAll(bridges);
		await echoTask;
		if (remappedEchoTask != null)
		{
			await remappedEchoTask;
		}
		remappedEcho?.Dispose();
		Console.WriteLine("STOPPED");
	}
}

static async Task CSharpBaselineAsync(SshServerSession relay, Tunnel tunnel, int port, TraceSource trace, CancellationToken cancellation)
{
	await using var client = new TunnelRelayTunnelClient(trace)
	{
		AcceptLocalConnectionsForForwardedPorts = false,
		StreamFactory = new BaselineStreamFactory(relay),
	};
	await client.ConnectAsync(tunnel, new TunnelConnectionOptions { EnableRetry = false, EnableReconnect = false }, cancellation);
	await client.WaitForForwardedPortAsync(port, cancellation);
	using var stream = await client.ConnectToForwardedPortAsync(port, cancellation)
		?? throw new IOException("C# SDK did not return a forwarded stream.");
	var sent = new byte[32768];
	var received = new byte[sent.Length];
	new Random(12345).NextBytes(sent);
	for (var offset = 0; offset < 4 * 1024 * 1024; offset += sent.Length)
	{
		await stream.WriteAsync(sent, cancellation);
		await stream.FlushAsync(cancellation);
		await stream.ReadExactlyAsync(received, cancellation);
		if (!sent.AsSpan().SequenceEqual(received))
		{
			throw new IOException($"C# baseline echo mismatch at {offset}.");
		}
	}
}

static int AvailablePort()
{
	using var listener = new TcpListener(IPAddress.Loopback, 0);
	listener.Start();
	return ((IPEndPoint)listener.LocalEndpoint).Port;
}

static async Task RespondAsync(HttpListenerContext context, string text, CancellationToken cancellation)
{
	var bytes = Encoding.UTF8.GetBytes(text);
	context.Response.ContentLength64 = bytes.Length;
	await context.Response.OutputStream.WriteAsync(bytes, cancellation);
	context.Response.Close();
}

static async Task EchoAsync(TcpListener listener, CancellationToken cancellation)
{
	var connections = new List<Task>();
	try
	{
		while (!cancellation.IsCancellationRequested)
		{
			var client = await listener.AcceptTcpClientAsync(cancellation);
			connections.Add(EchoConnectionAsync(client, cancellation));
		}
	}
	catch (Exception error) when (error is OperationCanceledException or SocketException or ObjectDisposedException)
	{
	}
	await Task.WhenAll(connections);
}

static async Task EchoConnectionAsync(TcpClient client, CancellationToken cancellation)
{
	using (client)
	{
		try
		{
			var stream = client.GetStream();
			var buffer = new byte[32768];
			int count;
			while ((count = await stream.ReadAsync(buffer, cancellation)) != 0)
			{
				await stream.WriteAsync(buffer.AsMemory(0, count), cancellation);
			}
		}
		catch (Exception error) when (error is OperationCanceledException or IOException)
		{
		}
	}
}

static async Task BridgeAsync(SshServerSession relay, System.Net.WebSockets.WebSocket socket, TraceSource trace, CancellationToken cancellation)
{
	using (socket)
	using (var stop = CancellationTokenSource.CreateLinkedTokenSource(cancellation))
	{
		try
		{
			using var channel = await relay.OpenChannelAsync(TunnelRelayTunnelHost.ClientStreamChannelType, stop.Token);
			using var stream = new SshStream(channel);
			using var websocket = new WebSocketStream(socket, trace);
			var toHost = websocket.CopyToAsync(stream, stop.Token);
			var toClient = stream.CopyToAsync(websocket, stop.Token);
			await Task.WhenAny(toHost, toClient);
			stop.Cancel();
			try
			{
				await Task.WhenAll(toHost, toClient);
			}
			catch (Exception error) when (error is OperationCanceledException or IOException or System.Net.WebSockets.WebSocketException || (stop.IsCancellationRequested && error is ObjectDisposedException))
			{
			}
		}
		catch (Exception error) when (cancellation.IsCancellationRequested)
		{
			Console.Error.WriteLine($"BRIDGE_STOP {error.Message}");
		}
	}
}

sealed class V1StreamFactory(Stream stream) : ITunnelRelayStreamFactory
{
	public Task<(Stream Stream, string SubProtocol)> CreateRelayStreamAsync(
		Uri relayUri, string? accessToken, string[] subprotocols, TraceSource trace, CancellationToken cancellation)
	{
		if (relayUri.Host != "127.0.0.1" || accessToken != "dummy-token" || !subprotocols.Contains("tunnel-relay-host"))
		{
			throw new InvalidOperationException("Unexpected host relay request.");
		}
		return Task.FromResult((stream, "tunnel-relay-host"));
	}
}

sealed class BaselineStreamFactory(SshServerSession relay) : ITunnelRelayStreamFactory
{
	public async Task<(Stream Stream, string SubProtocol)> CreateRelayStreamAsync(
		Uri relayUri, string? accessToken, string[] subprotocols, TraceSource trace, CancellationToken cancellation)
	{
		if (!subprotocols.Contains("tunnel-relay-client"))
		{
			throw new InvalidOperationException("V1 client protocol was not offered.");
		}
		var channel = await relay.OpenChannelAsync(TunnelRelayTunnelHost.ClientStreamChannelType, cancellation);
		return (new SshStream(channel), "tunnel-relay-client");
	}
}

// No host behavior is overridden. This only exposes protected sessions to change
// a public PFS target after the normal SDK-host forwarding path has been tested.
sealed class RemappableHost(MockTunnelManagementClient management, TraceSource trace)
	: TunnelRelayTunnelHost(management, trace)
{
	private readonly HashSet<SshSession> observedSessions = new();
	private readonly HashSet<SshSession> reportedForwards = new();

	public bool IsForwarding(int port)
	{
		var sessions = SshSessions.Where(session => !session.IsClosed).ToArray();
		foreach (var session in sessions)
		{
			if (observedSessions.Add(session))
			{
				session.ChannelOpening += (_, e) =>
				{
					if (e.IsRemoteRequest)
					{
						Console.WriteLine($"ACTUAL_HOST_CHANNEL {e.Channel.ChannelType} {e.FailureReason}");
					}
				};
			}
		}
		var ready = false;
		foreach (var session in sessions)
		{
			var service = session.ActivateService<PortForwardingService>();
			if (service.LocalForwardedPorts.Any(forwarded => forwarded.RemotePort == port))
			{
				ready = true;
				if (reportedForwards.Add(session))
				{
					Console.WriteLine($"HOST_FORWARD_READY {port} AcceptRemoteConnectionsForNonForwardedPorts={service.AcceptRemoteConnectionsForNonForwardedPorts}");
				}
			}
		}
		return ready;
	}

	public async Task RemapAsync(int port, int targetPort, CancellationToken cancellation)
	{
		var session = SshSessions.Single();
		foreach (var pair in RemoteForwarders.ToArray())
		{
			if (RemoteForwarders.TryRemove(pair.Key, out var forwarder))
			{
				forwarder.Dispose();
			}
		}
		var service = session.ActivateService<PortForwardingService>();
		var replacement = await service.ForwardFromRemotePortAsync(
			IPAddress.Loopback, port, "127.0.0.1", targetPort, cancellation)
			?? throw new InvalidOperationException("Client rejected remapped port.");
		RemoteForwarders.TryAdd(new SessionPortKey(session.SessionId, (ushort)port), replacement);
	}
}
