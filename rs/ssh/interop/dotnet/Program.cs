// This interoperability fixture uses only the SSH packages' public API; no implementation bodies were inspected.
// Copyright (c) Microsoft Corporation. Licensed under the MIT license.

using System.Collections.Concurrent;
using System.Diagnostics;
using System.Globalization;
using System.Net;
using System.Net.Sockets;
using System.Reflection;
using System.Security.Claims;
using System.Text;
using Microsoft.DevTunnels.Ssh;
using Microsoft.DevTunnels.Ssh.Algorithms;
using Microsoft.DevTunnels.Ssh.Events;
using Microsoft.DevTunnels.Ssh.Messages;
using Microsoft.DevTunnels.Ssh.Tcp;

return await Peer.RunAsync(args);

internal static class Peer
{
	private const int ChunkSize = 32 * 1024;
	private const int PayloadSeed = 0x51_53_48;

	public static async Task<int> RunAsync(string[] args)
	{
		Options? options = null;
		using var timeout = new CancellationTokenSource();
		try
		{
			options = Options.Parse(args);
			if (options.Mode == "help")
			{
				Console.WriteLine(Options.Usage);
				return 0;
			}

			if (options.Mode == "print-algorithms")
			{
				PrintAlgorithms();
				return 0;
			}

			if (options.Timeout > 0)
			{
				timeout.CancelAfter(TimeSpan.FromSeconds(options.Timeout));
			}
			switch (options.Mode)
			{
				case "server":
				case "host":
					await RunListenerAsync(options, timeout.Token);
					break;
				case "client":
					await RunClientAsync(options, timeout.Token);
					break;
				case "relay-emulator":
					await RunRelayAsync(options, timeout.Token);
					break;
			}

			return 0;
		}
		catch (OperationCanceledException) when (timeout.IsCancellationRequested)
		{
			Console.Error.WriteLine($"FAIL timeout after {options?.Timeout ?? 60}s");
			return 1;
		}
		catch (Exception ex)
		{
			Console.Error.WriteLine($"FAIL {ex.GetType().Name}: {OneLine(ex.Message)}");
			if (options?.Trace == true)
			{
				Console.Error.WriteLine(ex);
			}

			return 1;
		}
	}

	private static async Task RunListenerAsync(Options options, CancellationToken cancellation)
	{
		var isHost = options.Mode == "host";
		var config = CreateConfiguration(options, reconnect: isHost);
		var keyAlgorithm = config.PublicKeyAlgorithms.FirstOrDefault()
			?? throw new ArgumentException("A secure server requires a public-key algorithm.");
		using var key = keyAlgorithm.GenerateKeyPair(
			keyAlgorithm.KeyAlgorithmName.Contains("rsa", StringComparison.Ordinal) ? 2048 : null);
		var hostKey = key.GetPublicKeyBytes(key.KeyAlgorithmName).ToBase64();
		Console.WriteLine($"HOSTKEY {hostKey}");
		if (key.KeyAlgorithmName.Contains("rsa", StringComparison.Ordinal))
		{
			var sshRsa = key.GetPublicKeyBytes("ssh-rsa").ToBase64();
			if (sshRsa != hostKey)
			{
				Console.WriteLine($"HOSTKEY_SSHRSA {sshRsa}");
			}
		}

		if (options.KeyOut is not null)
		{
			await File.WriteAllTextAsync(options.KeyOut, $"HOSTKEY {hostKey}{Environment.NewLine}", cancellation);
		}

		await using var echo = isHost ? new LocalEchoServer(cancellation) : null;
		if (echo is not null)
		{
			Console.WriteLine($"ECHO_LISTENING {echo.Port}");
		}

		using var listener = new TcpListener(IPAddress.Loopback, options.Port);
		listener.Start();
		Console.WriteLine($"READY {((IPEndPoint)listener.LocalEndpoint).Port}");
		for (var i = 0; i < options.MaxSessions; i++)
		{
			using var socket = await listener.AcceptTcpClientAsync(cancellation);
			socket.NoDelay = true;
			await ServeSessionAsync(options, key, socket.GetStream(), echo, i + 1, cancellation);
		}

	}

	private static async Task ServeSessionAsync(
		Options options,
		IKeyPair key,
		Stream transport,
		LocalEchoServer? echo,
		int number,
		CancellationToken cancellation)
	{
		var isHost = echo is not null;
		using var trace = new PeerTrace($"ssh-{options.Mode}-{number}", options.Trace);
		using var session = isHost
			? new SshServerSession(CreateConfiguration(options, reconnect: true), new List<SshServerSession>(), trace.Source)
			: new SshServerSession(CreateConfiguration(options), trace.Source);
		session.Credentials = new SshServerCredentials(key);
		var authenticated = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
		var ended = SessionEnd(session);
		var echoTasks = new List<Task>();
		var echoLock = new object();
		using var sessionCancellation = CancellationTokenSource.CreateLinkedTokenSource(cancellation);

		session.Authenticating += (_, e) =>
		{
			var accepted = e.AuthenticationType == SshAuthenticationType.ClientNone;
			Console.WriteLine($"AUTH {e.AuthenticationType} {(accepted ? "ACCEPT" : "REJECT")}");
			e.AuthenticationTask = Task.FromResult<ClaimsPrincipal?>(accepted ? new ClaimsPrincipal() : null);
		};
		session.ClientAuthenticated += (_, _) => authenticated.TrySetResult();

		PortForwardingService? forwarding = null;
		if (isHost)
		{
			forwarding = session.ActivateService<PortForwardingService>();
			forwarding.AcceptLocalConnectionsForForwardedPorts = false;
			forwarding.AcceptRemoteConnectionsForNonForwardedPorts = false;
			forwarding.RemoteForwardedPorts.PortAdded += (_, e) =>
				Console.WriteLine($"REMOTE_FORWARD_ADDED {e.Port.RemotePort}");
		}

		session.ChannelOpening += (_, e) =>
		{
			if (!e.IsRemoteRequest)
			{
				return;
			}

			Console.WriteLine($"CHANNEL {e.Request.ChannelType}");
			if (isHost)
			{
				if (e.Request is not PortForwardChannelOpenMessage portRequest ||
					(portRequest.ChannelType != "direct-tcpip" && portRequest.ChannelType != "forwarded-tcpip") ||
					portRequest.Port != (uint)options.ForwardPort)
				{
					e.FailureReason = SshChannelOpenFailureReason.AdministrativelyProhibited;
					e.FailureDescription = "Only the advertised echo port is available.";
				}
				return;
			}

			if (e.Request.ChannelType != "session" && e.Request.ChannelType != "direct-tcpip")
			{
				e.FailureReason = SshChannelOpenFailureReason.UnknownChannelType;
				return;
			}

			// Construct the stream before confirming the channel so early data is not lost.
			var stream = new SshStream(e.Channel);
			lock (echoLock)
			{
				echoTasks.Add(EchoChannelAsync(stream, sessionCancellation.Token));
			}
		};

		RemotePortForwarder? forwarder = null;
		try
		{
			await session.ConnectAsync(transport, cancellation);
			await BeforeSessionEndAsync(authenticated.Task, ended, cancellation);
			Console.WriteLine($"AUTHENTICATED {number}");
			if (forwarding is not null)
			{
				forwarder = await BeforeSessionEndAsync(
					forwarding.ForwardFromRemotePortAsync(
						IPAddress.Loopback, options.ForwardPort, "127.0.0.1", echo!.Port, cancellation),
					ended,
					cancellation);
				Console.WriteLine($"FORWARD_RESULT {options.ForwardPort} {(forwarder is null ? "FAILURE" : "SUCCESS")}");
			}

			var reason = await ended.WaitAsync(cancellation);
			Console.WriteLine($"SESSION_CLOSED {number} {OneLine(reason)}");
		}
		finally
		{
			sessionCancellation.Cancel();
			// Tear down the session before its forwarder so cleanup cannot wait for a remote reply.
			session.Dispose();
			forwarder?.Dispose();
			Task[] pending;
			lock (echoLock)
			{
				pending = echoTasks.ToArray();
			}
			await Task.WhenAll(pending);
		}
	}

	private static async Task RunClientAsync(Options options, CancellationToken cancellation)
	{
		using var trace = new PeerTrace("ssh-client", options.Trace);
		using var socket = new TcpClient { NoDelay = true };
		await socket.ConnectAsync(IPAddress.Loopback, options.Port, cancellation);
		using var session = new SshClientSession(CreateConfiguration(options), trace.Source);
		VerifyHostKey(session, options.ExpectedHostKey);
		await ConnectClientAsync(session, socket.GetStream(), cancellation);
		await CheckDirectAsync(session, 1, options.Bytes, cancellation);
		Console.WriteLine($"ECHO_OK {options.Bytes}");
		await session.CloseAsync(SshDisconnectReason.ByApplication, "Interop probe complete.").WaitAsync(cancellation);
	}

	private static async Task RunRelayAsync(Options options, CancellationToken cancellation)
	{
		using var listener = new TcpListener(IPAddress.Loopback, options.Port);
		listener.Start();
		Console.WriteLine($"READY {((IPEndPoint)listener.LocalEndpoint).Port}");
		using var socket = await listener.AcceptTcpClientAsync(cancellation);
		socket.NoDelay = true;
		listener.Stop();
		using var outerTrace = new PeerTrace("ssh-relay-outer", options.Trace);
		var outerConfig = new SshSessionConfiguration(useSecurity: false) { TraceChannelData = options.Trace };
		using var outer = new SshServerSession(outerConfig, outerTrace.Source);
		outer.Authenticating += (_, e) =>
			e.AuthenticationTask = Task.FromResult<ClaimsPrincipal?>(new ClaimsPrincipal());
		await outer.ConnectAsync(socket.GetStream(), cancellation);
		Console.WriteLine("OUTER_CONNECTED");

		using var channel = await outer.OpenChannelAsync("client-ssh-session-stream", cancellation);
		using var channelStream = new SshStream(channel);
		using var innerTrace = new PeerTrace("ssh-relay-inner", options.Trace);
		using var inner = new SshClientSession(CreateConfiguration(options, reconnect: true), innerTrace.Source);
		VerifyHostKey(inner, options.ExpectedHostKey);
		var forwarding = inner.ActivateService<PortForwardingService>();
		// In-memory probing must not bind the host's advertised port on this shared machine.
		forwarding.AcceptLocalConnectionsForForwardedPorts = false;
		forwarding.AcceptRemoteConnectionsForNonForwardedPorts = false;
		inner.Request += (_, e) =>
		{
			if (e.Request is PortForwardRequestMessage request &&
				(request.RequestType == "tcpip-forward" || request.RequestType == "cancel-tcpip-forward"))
			{
				e.IsAuthorized = request.Port == (uint)options.EchoPort;
				Console.WriteLine($"GLOBAL_REQUEST {request.RequestType} {request.Port} {(e.IsAuthorized ? "ACCEPT" : "REJECT")}");
			}
		};
		forwarding.RemoteForwardedPorts.PortAdded += (_, e) =>
			Console.WriteLine($"REMOTE_FORWARD_ADDED {e.Port.RemotePort}");
		var ended = SessionEnd(inner);
		await ConnectClientAsync(inner, channelStream, cancellation);
		await BeforeSessionEndAsync(forwarding.WaitForForwardedPortAsync(options.EchoPort, cancellation), ended, cancellation);
		using (var forwarded = await forwarding.ConnectToForwardedPortAsync(options.EchoPort, cancellation))
		{
			await CheckEchoAsync(forwarded, options.Bytes, cancellation);
		}
		Console.WriteLine($"ECHO_OK {options.Bytes}");

		if (await CheckDirectAsync(inner, options.EchoPort, options.Bytes, cancellation, optional: true))
		{
			Console.WriteLine("DIRECT_OK");
		}

		await inner.CloseAsync(SshDisconnectReason.ByApplication, "Interop probe complete.").WaitAsync(cancellation);
		await outer.CloseAsync(SshDisconnectReason.ByApplication, "Interop probe complete.").WaitAsync(cancellation);
	}

	private static async Task ConnectClientAsync(SshClientSession session, Stream transport, CancellationToken cancellation)
	{
		await session.ConnectAsync(transport, cancellation);
		if (!await session.AuthenticateAsync(new SshClientCredentials("tunnel", password: null), cancellation))
		{
			throw new InvalidOperationException("Host-key validation or tunnel/none authentication was rejected.");
		}
		Console.WriteLine("AUTHENTICATED");
	}

	private static void VerifyHostKey(SshClientSession session, string? expected)
	{
		session.Authenticating += (_, e) =>
		{
			if (e.AuthenticationType != SshAuthenticationType.ServerPublicKey || e.PublicKey is null)
			{
				return;
			}

			var actual = e.PublicKey.GetPublicKeyBytes(e.PublicKey.KeyAlgorithmName).ToBase64();
			Console.WriteLine($"HOSTKEY {actual}");
			var accepted = expected is null || string.Equals(expected, actual, StringComparison.Ordinal);
			Console.WriteLine($"HOSTKEY_VALIDATION {(accepted ? expected is null ? "UNPINNED" : "MATCH" : "MISMATCH")}");
			e.AuthenticationTask = Task.FromResult<ClaimsPrincipal?>(accepted ? new ClaimsPrincipal() : null);
		};
	}

	private static async Task<bool> CheckDirectAsync(
		SshSession session, int port, int bytes, CancellationToken cancellation, bool optional = false)
	{
		SshChannel channel;
		try
		{
			channel = await session.OpenChannelAsync(
				new PortForwardChannelOpenMessage
				{
					ChannelType = "direct-tcpip",
					Host = "127.0.0.1",
					Port = (uint)port,
					OriginatorIPAddress = "127.0.0.1",
					OriginatorPort = 0,
				},
				initialRequest: null,
				cancellation: cancellation);
		}
		catch (SshChannelException ex) when (optional)
		{
			Console.WriteLine($"DIRECT_SKIPPED {OneLine(ex.Message)}");
			return false;
		}

		using (channel)
		using (var stream = new SshStream(channel))
		{
			await CheckEchoAsync(stream, bytes, cancellation);
			await channel.CloseAsync(cancellation);
		}
		return true;
	}

	private static async Task CheckEchoAsync(Stream stream, int count, CancellationToken cancellation)
	{
		var random = new Random(PayloadSeed);
		var expected = new byte[ChunkSize];
		var actual = new byte[ChunkSize];
		for (var offset = 0; offset < count;)
		{
			var size = Math.Min(actual.Length, count - offset);
			random.NextBytes(expected.AsSpan(0, size));
			// Bound in-flight data independently of the peer's SSH and TCP buffer/window sizes.
			await stream.WriteAsync(expected.AsMemory(0, size), cancellation);
			await stream.FlushAsync(cancellation);
			await stream.ReadExactlyAsync(actual.AsMemory(0, size), cancellation);
			if (!actual.AsSpan(0, size).SequenceEqual(expected.AsSpan(0, size)))
			{
				throw new IOException($"Echo data differs in block starting at byte {offset}.");
			}
			offset += size;
		}
	}

	private static async Task EchoChannelAsync(SshStream stream, CancellationToken cancellation)
	{
		using (stream)
		{
			var buffer = new byte[ChunkSize];
			try
			{
				int size;
				while ((size = await stream.ReadAsync(buffer, cancellation)) != 0)
				{
					// Do not run a potentially backpressured write inline on the SSH receive callback.
					await Task.Yield();
					await stream.WriteAsync(buffer.AsMemory(0, size), cancellation);
				}
			}
			catch (OperationCanceledException) when (cancellation.IsCancellationRequested)
			{
			}
			catch (ObjectDisposedException) when (stream.Channel.IsClosed || cancellation.IsCancellationRequested)
			{
			}
		}
	}

	private static Task<string> SessionEnd(SshSession session)
	{
		var ended = new TaskCompletionSource<string>(TaskCreationOptions.RunContinuationsAsynchronously);
		session.Closed += (_, e) =>
		{
			if (e.Reason == SshDisconnectReason.ByApplication || e.Reason == SshDisconnectReason.ConnectionLost)
			{
				ended.TrySetResult($"{e.Reason}: {e.Message}");
			}
			else
			{
				ended.TrySetException(e.Exception ?? new IOException($"SSH disconnected: {e.Reason}: {e.Message}"));
			}
		};
		session.Disconnected += (_, _) => ended.TrySetResult("Disconnected (reconnect is not exercised by this fixture)");
		return ended.Task;
	}

	private static async Task BeforeSessionEndAsync(Task operation, Task<string> ended, CancellationToken cancellation)
	{
		if (await Task.WhenAny(operation, ended).WaitAsync(cancellation) == ended)
		{
			throw new IOException($"Session ended before the operation completed: {await ended}");
		}
		await operation;
	}

	private static async Task<T> BeforeSessionEndAsync<T>(Task<T> operation, Task<string> ended, CancellationToken cancellation)
	{
		await BeforeSessionEndAsync((Task)operation, ended, cancellation);
		return await operation;
	}

	private static SshSessionConfiguration CreateConfiguration(Options options, bool reconnect = false)
	{
		var config = reconnect ? new SshSessionConfiguration(enableReconnect: true) : new SshSessionConfiguration();
		config.TraceChannelData = options.Trace;
		if (reconnect)
		{
			config.AddService(typeof(PortForwardingService));
		}
		Restrict(config.KeyExchangeAlgorithms, options.Kex, typeof(SshAlgorithms.KeyExchange));
		Restrict(config.PublicKeyAlgorithms, options.PublicKey, typeof(SshAlgorithms.PublicKey));
		Restrict(config.EncryptionAlgorithms, options.Cipher, typeof(SshAlgorithms.Encryption));
		Restrict(config.HmacAlgorithms, options.Hmac, typeof(SshAlgorithms.Hmac));
		config.EnableKeyExchangeGuess = options.KexGuess;
		return config;
	}

	private static void Restrict<T>(ICollection<T?> algorithms, string? name, Type catalog) where T : SshAlgorithm
	{
		if (name is null)
		{
			return;
		}

		// Catalog discovery reads public static values only, never implementation or private metadata.
		var candidates = catalog.GetFields(BindingFlags.Public | BindingFlags.Static)
			.Where(f => typeof(T).IsAssignableFrom(f.FieldType)).Select(f => (T?)f.GetValue(null))
			.Concat(catalog.GetProperties(BindingFlags.Public | BindingFlags.Static)
				.Where(p => typeof(T).IsAssignableFrom(p.PropertyType)).Select(p => (T?)p.GetValue(null)));
		var match = candidates.Where(a => string.Equals(a?.Name ?? "none", name, StringComparison.Ordinal)).ToArray();
		if (match.Length == 0)
		{
			throw new ArgumentException($"Unknown {catalog.Name} algorithm '{name}' in the public SshAlgorithms catalog.");
		}
		if (match[0] is { IsAvailable: false })
		{
			throw new ArgumentException($"Algorithm '{name}' is not available on this platform.");
		}
		algorithms.Clear();
		algorithms.Add(match[0]);
	}

	private static void PrintAlgorithms()
	{
		foreach (var (name, config) in new[]
		{
			("default", new SshSessionConfiguration()),
			("useSecurity:false", new SshSessionConfiguration(useSecurity: false)),
			("enableReconnect:true", new SshSessionConfiguration(enableReconnect: true)),
		})
		{
			Console.WriteLine($"[{name}]");
			Console.WriteLine($"kex: {Names(config.KeyExchangeAlgorithms)}");
			Console.WriteLine($"pk: {Names(config.PublicKeyAlgorithms)}");
			Console.WriteLine($"cipher: {Names(config.EncryptionAlgorithms)}");
			Console.WriteLine($"hmac: {Names(config.HmacAlgorithms)}");
			Console.WriteLine($"compression: {Names(config.CompressionAlgorithms)}");
			Console.WriteLine($"extensions: {string.Join(", ", config.ProtocolExtensions)}");
			if (name == "default")
			{
				foreach (var algorithm in config.KeyExchangeAlgorithms.Cast<SshAlgorithm?>()
					.Concat(config.PublicKeyAlgorithms)
					.Concat(config.EncryptionAlgorithms)
					.Concat(config.HmacAlgorithms)
					.Where(algorithm => algorithm is { IsAvailable: false }))
				{
					Console.WriteLine($"UNAVAILABLE {algorithm!.Name}");
				}
			}
		}
	}

	private static string Names<T>(IEnumerable<T?> algorithms) where T : SshAlgorithm =>
		string.Join(", ", algorithms.Select(a => a?.Name ?? "none"));

	private static string OneLine(string text) => text.Replace('\r', ' ').Replace('\n', ' ');
}

internal sealed class PeerTrace : IDisposable
{
	public TraceSource Source { get; }

	public PeerTrace(string name, bool enabled)
	{
		Source = new TraceSource(name, enabled ? SourceLevels.Verbose : SourceLevels.Off);
		Source.Listeners.Clear();
		if (enabled)
		{
			Source.Listeners.Add(new StderrTraceListener());
		}
	}

	public void Dispose()
	{
		Source.Switch.Level = SourceLevels.Off;
		Source.Flush();
		Source.Close();
	}

	private sealed class StderrTraceListener : TraceListener
	{
		private readonly BlockingCollection<string> messages = new();
		private readonly StringBuilder line = new();
		private readonly Task writer;
		private bool closed;

		public StderrTraceListener()
		{
			// A slow trace consumer must not block SSH's send/receive callbacks.
			writer = Task.Factory.StartNew(() =>
			{
				foreach (var message in messages.GetConsumingEnumerable())
				{
					Console.Error.WriteLine(message);
				}
			}, CancellationToken.None, TaskCreationOptions.LongRunning, TaskScheduler.Default);
		}

		public override void Write(string? message)
		{
			if (!closed)
			{
				line.Append(message);
			}
		}

		public override void WriteLine(string? message)
		{
			if (closed)
			{
				return;
			}
			line.Append(message);
			messages.Add(line.ToString());
			line.Clear();
		}

		public override void Close()
		{
			if (!closed)
			{
				closed = true;
				messages.CompleteAdding();
				try
				{
					writer.GetAwaiter().GetResult();
				}
				finally
				{
					messages.Dispose();
				}
			}
		}
	}
}

internal sealed class LocalEchoServer : IAsyncDisposable
{
	private readonly TcpListener listener = new(IPAddress.Loopback, 0);
	private readonly CancellationTokenSource stopping;
	private readonly List<Task> connections = new();
	private readonly Task accepting;

	public int Port => ((IPEndPoint)listener.LocalEndpoint).Port;

	public LocalEchoServer(CancellationToken cancellation)
	{
		stopping = CancellationTokenSource.CreateLinkedTokenSource(cancellation);
		listener.Start();
		accepting = AcceptAsync();
	}

	private async Task AcceptAsync()
	{
		try
		{
			while (!stopping.IsCancellationRequested)
			{
				var socket = await listener.AcceptTcpClientAsync(stopping.Token);
				connections.Add(EchoAsync(socket));
			}
		}
		catch (OperationCanceledException) when (stopping.IsCancellationRequested)
		{
		}
	}

	private async Task EchoAsync(TcpClient socket)
	{
		using (socket)
		{
			socket.NoDelay = true;
			var stream = socket.GetStream();
			var buffer = new byte[32 * 1024];
			try
			{
				int size;
				while ((size = await stream.ReadAsync(buffer, stopping.Token)) != 0)
				{
					await stream.WriteAsync(buffer.AsMemory(0, size), stopping.Token);
				}
			}
			catch (OperationCanceledException) when (stopping.IsCancellationRequested)
			{
			}
			catch (IOException) when (stopping.IsCancellationRequested)
			{
			}
		}
	}

	public async ValueTask DisposeAsync()
	{
		stopping.Cancel();
		try
		{
			await accepting;
			await Task.WhenAll(connections);
		}
		finally
		{
			listener.Stop();
			stopping.Dispose();
		}
	}
}

internal sealed class Options
{
	public const string Usage = """
		SSH interoperability peer (loopback only)
		  relay-emulator --port <p> [--echo-port <ep>] [--expect-host-key <base64>] [--bytes <n>]
		  host --port <p> [--forward-port <fp>] [--key-out <file>] [--max-sessions <n>]
		  server --port <p> [--key-out <file>] [--max-sessions <n>]
		  client --port <p> [--expect-host-key <base64>] [--bytes <n>]
		  print-algorithms
		All network modes accept --trace and --timeout <seconds>.
		Relay/client default to 60 seconds; host/server run until their session limit unless --timeout is supplied.
		server/client accept --kex <name> --cipher <name> --hmac <name> --pk <name>.
		Defaults: --bytes 1048576, --echo-port/--forward-port 8080, --max-sessions 1.
		Listeners accept --port 0 and print their selected port as READY <port>.
		""";

	public string Mode { get; private init; } = "";
	public int Port { get; private init; }
	public bool Trace { get; private init; }
	public int Timeout { get; private init; }
	public int Bytes { get; private init; }
	public int EchoPort { get; private init; }
	public int ForwardPort { get; private init; }
	public int MaxSessions { get; private init; }
	public string? KeyOut { get; private init; }
	public string? ExpectedHostKey { get; private init; }
	public string? Kex { get; private init; }
	public string? Cipher { get; private init; }
	public string? Hmac { get; private init; }
	public string? PublicKey { get; private init; }
	public bool KexGuess { get; private init; }

	public static Options Parse(string[] args)
	{
		if (args.Length == 0 || args[0] is "--help" or "-h" or "help")
		{
			return new Options { Mode = "help" };
		}
		var mode = args[0];
		var allowed = new HashSet<string>(StringComparer.Ordinal) { "--trace" };
		if (mode != "print-algorithms")
		{
			allowed.UnionWith(["--port", "--timeout"]);
		}
		switch (mode)
		{
			case "relay-emulator":
				allowed.UnionWith(["--echo-port", "--expect-host-key", "--bytes"]);
				break;
			case "host":
				allowed.UnionWith(["--forward-port", "--key-out", "--max-sessions"]);
				break;
			case "server":
				allowed.UnionWith(["--key-out", "--max-sessions", "--kex", "--cipher", "--hmac", "--pk", "--kex-guess"]);
				break;
			case "client":
				allowed.UnionWith(["--expect-host-key", "--bytes", "--kex", "--cipher", "--hmac", "--pk", "--kex-guess"]);
				break;
			case "print-algorithms":
				break;
			default:
				throw new ArgumentException($"Unknown mode '{mode}'. Use --help.");
		}

		var values = new Dictionary<string, string>(StringComparer.Ordinal);
		for (var i = 1; i < args.Length; i++)
		{
			var name = args[i];
			if (!allowed.Contains(name))
			{
				throw new ArgumentException($"Unexpected option '{name}' for {mode}.");
			}
			var value = "true";
			if (name != "--trace")
			{
				if (++i == args.Length || args[i].StartsWith("--", StringComparison.Ordinal))
				{
					throw new ArgumentException($"Missing value for {name}.");
				}
				value = args[i];
			}
			if (!values.TryAdd(name, value))
			{
				throw new ArgumentException($"Duplicate option '{name}'.");
			}
		}

		int Number(string name, int fallback, int minimum = 1, int maximum = int.MaxValue)
		{
			if (!values.TryGetValue(name, out var value))
			{
				return fallback;
			}
			if (!int.TryParse(value, NumberStyles.None, CultureInfo.InvariantCulture, out var result) ||
				result < minimum || result > maximum)
			{
				throw new ArgumentException($"{name} must be an integer from {minimum} to {maximum}.");
			}
			return result;
		}

		if (mode != "print-algorithms" && !values.ContainsKey("--port"))
		{
			throw new ArgumentException("--port is required.");
		}
		var expected = values.GetValueOrDefault("--expect-host-key");
		if (expected is not null)
		{
			if (expected.Length == 0 || Convert.FromBase64String(expected).Length == 0 ||
				expected != Convert.ToBase64String(Convert.FromBase64String(expected)))
			{
				throw new ArgumentException("--expect-host-key must be canonical, nonempty base64 (without the HOSTKEY prefix).");
			}
		}

		var keyOut = values.GetValueOrDefault("--key-out");
		if (keyOut is not null)
		{
			var root = Path.GetFullPath(AppContext.BaseDirectory + @"..\..\..\");
			keyOut = Path.GetFullPath(keyOut);
			if (!keyOut.StartsWith(root, StringComparison.OrdinalIgnoreCase))
			{
				throw new ArgumentException("--key-out must be inside this fixture directory.");
			}
		}

		return new Options
		{
			Mode = mode,
			Port = Number("--port", 0, mode is "client" ? 1 : 0, 65535),
			Trace = values.ContainsKey("--trace"),
			Timeout = Number("--timeout", mode is "host" or "server" ? 0 : 60, 1, 86400),
			Bytes = Number("--bytes", 1048576),
			EchoPort = Number("--echo-port", 8080, 1, 65535),
			ForwardPort = Number("--forward-port", 8080, 1, 65535),
			MaxSessions = Number("--max-sessions", 1),
			KeyOut = keyOut,
			ExpectedHostKey = expected,
			Kex = values.GetValueOrDefault("--kex"),
			Cipher = values.GetValueOrDefault("--cipher"),
			Hmac = values.GetValueOrDefault("--hmac"),
			PublicKey = values.GetValueOrDefault("--pk"),
			KexGuess = values.GetValueOrDefault("--kex-guess") == "true",
		};
	}
}
