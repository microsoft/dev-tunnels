// Copyright (c) Microsoft Corporation. Licensed under the MIT license.
// Black-box fixture: only the packages' public .d.ts API and README were consulted.
// No package .js implementation files or other SSH implementations were read/copied.
'use strict';

const net = require('node:net');
const { performance } = require('node:perf_hooks');
const {
	NodeStream,
	SshAlgorithms,
	SshAuthenticationType,
	SshChannelOpenFailureReason,
	SshClientSession,
	SshDisconnectReason,
	SshProtocolExtensionNames,
	SshServerSession,
	SshSessionConfiguration,
	SshStream,
	SshVersionInfo,
} = require('@microsoft/dev-tunnels-ssh');
const { PortForwardChannelOpenMessage } = require('@microsoft/dev-tunnels-ssh-tcp');

const chunkSize = 32 * 1024;
const usage = `Usage:
  node peer.js version
  node peer.js print-algorithms
  node peer.js server --port <0-65535> [--max-sessions <n>] [--trace]
  node peer.js client --port <1-65535> --expect-host-key <base64>
    [--bytes <n>] [--hold <seconds>] [--no-reconnect] [--trace]
Network modes also accept --timeout <seconds> (default: 60 + client hold time).`;

function options(args) {
	const mode = args.shift();
	if (!['version', 'print-algorithms', 'server', 'client', 'help', '--help'].includes(mode)) {
		throw new Error(usage);
	}
	const result = { mode, trace: false, reconnect: true, bytes: 1048576, hold: 0, maxSessions: 1 };
	const allowed = mode === 'server'
		? new Set(['port', 'max-sessions', 'timeout', 'trace'])
		: mode === 'client'
			? new Set(['port', 'expect-host-key', 'bytes', 'hold', 'timeout', 'trace', 'no-reconnect'])
			: new Set();
	const seen = new Set();
	while (args.length) {
		const flag = args.shift();
		const name = flag.startsWith('--') ? flag.slice(2) : '';
		if (!allowed.has(name) || seen.has(name)) {
			throw new Error(`Unknown or duplicate option: ${flag}`);
		}
		seen.add(name);
		if (name === 'trace') {
			result.trace = true;
		} else if (name === 'no-reconnect') {
			result.reconnect = false;
		} else {
			const value = args.shift();
			if (!value || value.startsWith('--')) {
				throw new Error(`Missing value for ${flag}`);
			}
			const property = name === 'max-sessions' ? 'maxSessions' : name === 'expect-host-key' ? 'expectedHostKey' : name;
			if (property === 'expectedHostKey') {
				if (Buffer.from(value, 'base64').toString('base64') !== value) {
					throw new Error('Host-key pin must be canonical base64.');
				}
				result[property] = value;
			} else {
				const number = Number(value);
				if (!Number.isSafeInteger(number) || number < 0 || !/^\d+$/.test(value)) {
					throw new Error(`${flag} must be a nonnegative safe integer.`);
				}
				result[property] = number;
			}
		}
	}
	if (mode === 'server' || mode === 'client') {
		if (result.port === undefined || result.port > 65535 || (mode === 'client' && result.port === 0)) {
			throw new Error('A valid --port is required (server allows port 0).');
		}
		if (mode === 'client' && !result.expectedHostKey) {
			throw new Error('--expect-host-key is required; unpinned connections are not allowed.');
		}
		result.timeout ??= 60 + (mode === 'client' ? result.hold : 0);
		if (result.maxSessions < 1 || result.timeout < 1 || result.timeout > 2147483) {
			throw new Error('--max-sessions and --timeout must be positive; timeout must be at most 2147483 seconds.');
		}
	}
	return result;
}

function configuration(reconnect = false) {
	const config = new SshSessionConfiguration();
	if (reconnect) {
		for (const extension of [SshProtocolExtensionNames.sessionLatency, SshProtocolExtensionNames.sessionReconnect]) {
			if (!config.protocolExtensions.includes(extension)) {
				config.protocolExtensions.push(extension);
			}
		}
	}
	return config;
}

function printAlgorithms() {
	for (const reconnect of [false, true]) {
		const config = configuration(reconnect);
		console.log(reconnect ? '[reconnect-enabled]' : '[default]');
		for (const [label, property] of [
			['kex', 'keyExchangeAlgorithms'],
			['pk', 'publicKeyAlgorithms'],
			['cipher', 'encryptionAlgorithms'],
			['hmac', 'hmacAlgorithms'],
			['compression', 'compressionAlgorithms'],
		]) {
			console.log(`${label}: ${config[property].map(algorithm => algorithm?.name ?? 'none').join(', ')}`);
		}
		console.log(`extensions: ${config.protocolExtensions.join(', ')}`);
	}
}

function oneLine(value) {
	return String(value).replace(/[\r\n]+/g, ' ');
}

function trace(session, enabled) {
	if (enabled) {
		session.trace = (level, eventId, message, error) => {
			console.error(`TRACE ${level} ${eventId} ${oneLine(message)}${error ? `: ${oneLine(error.message)}` : ''}`);
		};
	}
}

function lifetime(seconds) {
	const cleanup = new Set();
	let rejectFailure;
	const failure = new Promise((resolve, reject) => { rejectFailure = reject; });
	// A failure can precede the first wait (for example, an immediate socket error).
	failure.catch(() => {});
	const timer = setTimeout(() => rejectFailure(new Error(`Timeout after ${seconds}s`)), seconds * 1000);
	return {
		fail: error => rejectFailure(error),
		wait: promise => Promise.race([promise, failure]),
		own(dispose) {
			const release = () => {
				if (cleanup.delete(release)) {
					dispose();
				}
			};
			cleanup.add(release);
			return release;
		},
		dispose() {
			clearTimeout(timer);
			for (const release of [...cleanup].reverse()) {
				release();
			}
		},
	};
}

async function publicKeyBase64(key) {
	const bytes = await key.getPublicKeyBytes(key.keyAlgorithmName);
	if (!bytes) {
		throw new Error('The SDK did not publish public-key bytes.');
	}
	return bytes.toString('base64');
}

async function echoChannel(channel, context) {
	// Install the SDK's data handler before the channel-open confirmation is sent.
	const stream = new SshStream(channel);
	const transport = new NodeStream(stream);
	const release = context.own(() => transport.dispose());
	try {
		for (;;) {
			const data = await transport.read(chunkSize);
			if (data === null) {
				break;
			}
			await transport.write(data);
		}
	} catch (error) {
		if (!channel.isClosed && !channel.session.isClosed) {
			throw error;
		}
	} finally {
		release();
	}
}

async function serve(socket, key, opts, context) {
	socket.setNoDelay(true);
	const transport = new NodeStream(socket);
	const session = new SshServerSession(configuration());
	const subscriptions = [];
	const echoes = new Set();
	const release = context.own(() => {
		for (const subscription of subscriptions) {
			subscription.dispose();
		}
		session.dispose();
		transport.dispose();
		socket.destroy();
	});
	socket.on('error', error => {
		if (!session.isClosed) {
			context.fail(error);
		}
	});
	trace(session, opts.trace);
	session.credentials = { publicKeys: [key] };
	const ended = new Promise(resolve => {
		subscriptions.push(session.onClosed(event => {
			if (![SshDisconnectReason.byApplication, SshDisconnectReason.connectionLost].includes(event.reason)) {
				context.fail(event.error ?? new Error(`SSH closed: ${event.reason}: ${event.message}`));
			}
			resolve();
		}));
		subscriptions.push(session.onDisconnected(() => resolve()));
	});
	subscriptions.push(session.onAuthenticating(event => {
		event.authenticationPromise = Promise.resolve(
			event.authenticationType === SshAuthenticationType.clientNone ? { username: 'tunnel' } : null,
		);
	}));
	subscriptions.push(session.onChannelOpening(event => {
		if (!event.isRemoteRequest) {
			return;
		}
		if (!['direct-tcpip', 'session'].includes(event.request.channelType)) {
			event.failureReason = SshChannelOpenFailureReason.unknownChannelType;
			return;
		}
		const echo = echoChannel(event.channel, context);
		echoes.add(echo);
		echo.then(() => echoes.delete(echo), error => {
			echoes.delete(echo);
			context.fail(error);
		});
	}));
	try {
		await context.wait(session.connect(transport));
		await context.wait(ended);
	} finally {
		release();
		await Promise.allSettled([...echoes]);
	}
}

async function server(opts, context) {
	const key = await context.wait(SshAlgorithms.publicKey.rsaWithSha512.generateKeyPair(2048));
	context.own(() => key.dispose());
	console.log(`HOSTKEY ${await context.wait(publicKeyBase64(key))}`);
	let accept;
	const listener = net.createServer(socket => {
		if (!accept) {
			socket.destroy();
			return;
		}
		const resolve = accept;
		accept = undefined;
		resolve(socket);
	});
	context.own(() => listener.close());
	listener.on('error', context.fail);
	const next = () => new Promise(resolve => { accept = resolve; });
	let incoming = next();
	await context.wait(new Promise(resolve => listener.listen(opts.port, '127.0.0.1', resolve)));
	console.log(`READY ${listener.address().port}`);
	for (let i = 0; i < opts.maxSessions; i++) {
		const socket = await context.wait(incoming);
		await context.wait(serve(socket, key, opts, context));
		if (i + 1 < opts.maxSessions) {
			incoming = next();
		}
	}
}

async function checkEcho(transport, count, context) {
	let state = 0x515348;
	for (let offset = 0; offset < count;) {
		const expected = Buffer.allocUnsafe(Math.min(chunkSize, count - offset));
		for (let i = 0; i < expected.length; i++) {
			state ^= state << 13;
			state ^= state >>> 17;
			state ^= state << 5;
			expected[i] = state & 0xff;
		}
		// Limit send-ahead independently of the peer's SSH/TCP window sizes.
		await context.wait(transport.write(expected));
		let received = 0;
		while (received < expected.length) {
			const data = await context.wait(transport.read(expected.length - received));
			if (data === null || data.length === 0) {
				throw new Error(`Echo ended at byte ${offset + received}.`);
			}
			if (!data.equals(expected.subarray(received, received + data.length))) {
				throw new Error(`Echo differs at block byte ${offset + received}.`);
			}
			received += data.length;
		}
		offset += expected.length;
	}
}

async function client(opts, context) {
	const socket = new net.Socket();
	context.own(() => socket.destroy());
	const transport = new NodeStream(socket);
	context.own(() => transport.dispose());
	const session = new SshClientSession(configuration(opts.reconnect));
	context.own(() => session.dispose());
	trace(session, opts.trace);
	let complete = false;
	socket.on('error', error => {
		if (!complete && !session.isClosed) {
			context.fail(error);
		}
	});
	const closed = session.onClosed(event => {
		if (!complete) {
			context.fail(event.error ?? new Error(`Session ended before completion: ${event.reason}: ${event.message}`));
		}
	});
	context.own(() => closed.dispose());
	const disconnected = session.onDisconnected(() => {
		if (!complete) {
			context.fail(new Error('Session disconnected; resumption is not tested.'));
		}
	});
	context.own(() => disconnected.dispose());
	const authenticating = session.onAuthenticating(event => {
		if (event.authenticationType !== SshAuthenticationType.serverPublicKey || !event.publicKey) {
			return;
		}
		event.authenticationPromise = (async () => {
			const actual = await publicKeyBase64(event.publicKey);
			const match = actual === opts.expectedHostKey;
			console.log(`HOSTKEY ${actual}`);
			console.log(`HOSTKEY_VALIDATION ${match ? 'MATCH' : 'MISMATCH'}`);
			return match ? { host: '127.0.0.1' } : null;
		})();
	});
	context.own(() => authenticating.dispose());
	socket.setNoDelay(true);
	await context.wait(new Promise(resolve => socket.connect(opts.port, '127.0.0.1', resolve)));
	await context.wait(session.connect(transport));
	if (!await context.wait(session.authenticate({ username: 'tunnel' }))) {
		throw new Error('Host-key validation or tunnel/none authentication was rejected.');
	}
	const request = new PortForwardChannelOpenMessage();
	request.channelType = 'direct-tcpip';
	request.host = '127.0.0.1';
	request.port = 8080;
	request.originatorIPAddress = '127.0.0.1';
	request.originatorPort = 0;
	const channel = await context.wait(session.openChannel(request));
	context.own(() => channel.dispose());
	const echo = new NodeStream(new SshStream(channel));
	context.own(() => echo.dispose());
	await checkEcho(echo, opts.bytes, context);
	console.log(`ECHO_OK ${opts.bytes}`);
	if (opts.hold > 0) {
		const until = performance.now() + opts.hold * 1000;
		const bytes = Math.min(chunkSize, Math.max(1, opts.bytes));
		let total = 0;
		while (performance.now() < until) {
			await checkEcho(echo, bytes, context);
			total += bytes;
		}
		console.log(`HOLD_OK ${total}`);
	}
	await context.wait(channel.close());
	complete = true;
	await context.wait(session.close(SshDisconnectReason.byApplication, 'Interop probe complete.'));
}

async function main() {
	const opts = options(process.argv.slice(2));
	if (opts.mode === 'help' || opts.mode === '--help') {
		console.log(usage);
	} else if (opts.mode === 'version') {
		console.log(SshVersionInfo.getLocalVersion().toString());
	} else if (opts.mode === 'print-algorithms') {
		printAlgorithms();
	} else {
		const context = lifetime(opts.timeout);
		try {
			await context.wait(opts.mode === 'server' ? server(opts, context) : client(opts, context));
		} finally {
			context.dispose();
		}
	}
}

main().catch(error => {
	console.error(`FAIL ${oneLine(error.message)}`);
	if (process.argv.includes('--trace')) {
		console.error(error.stack);
	}
	process.exitCode = 1;
});
