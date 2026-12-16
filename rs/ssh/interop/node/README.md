# Node.js SSH interoperability peer

Loopback-only, black-box CommonJS fixture using the MIT packages `@microsoft/dev-tunnels-ssh` and `@microsoft/dev-tunnels-ssh-tcp`, pinned to **3.12.42**. API discovery used only their public `.d.ts` typings and READMEs and the sibling .NET fixture; no package implementation files or other SSH implementations were read/copied. No build step; tested with Node.js 26 on Windows.

## Install and run

Run from `Q:\dev-tunnels\rs\ssh\interop\node`:

```powershell
npm install --registry https://registry.npmjs.org --cache Q:\dev-tunnels\rs\target\ts-probe\.npm-cache --no-audit --no-fund --package-lock=false
node .\peer.js print-algorithms
node .\peer.js version
node .\peer.js server --port 0 --max-sessions 1 --timeout 60 --trace
# In another terminal, copy READY's port and HOSTKEY's base64 (without the prefixes):
node .\peer.js client --port <port> --expect-host-key <base64> --bytes 1048576 --hold 5 --trace
```

Server listeners and client connections use only `127.0.0.1`. Read stdout for readiness; a TCP readiness probe consumes a session. The server generates an ephemeral RSA-2048 key using `SshAlgorithms.publicKey.rsaWithSha512.generateKeyPair()`, accepts only none authentication, and echoes arbitrary `direct-tcpip` and `session` channels without opening their destination TCP ports. `--max-sessions` defaults to 1; sessions are served sequentially, and concurrent connections are rejected.

The client pins exactly `getPublicKeyBytes(key.keyAlgorithmName).toString('base64')`, authenticates with `{ username: 'tunnel' }` (no password), and opens `PortForwardChannelOpenMessage` for `127.0.0.1:8080` using `openChannel()`. No listener on port 8080 is needed. The payload is deterministic xorshift32 (seed `0x515348`, low byte after each update), verified in bounded 32 KiB write/read exchanges. `--bytes` defaults to 1048576 and permits zero. `--hold` repeats exchanges on the same channel for the requested whole seconds, including at least one byte per exchange when `--bytes 0`; `HOLD_OK` counts only these additional bytes. Rekey initiation belongs to the external peer.

This TypeScript version has **no `enableReconnect` constructor option**. The client adds the public `sessionLatency` and `sessionReconnect` protocol extension names instead. `--no-reconnect` uses the unchanged default configuration; the server always uses defaults. `print-algorithms` prints both configurations. Reconnection/resumption itself is not exercised; a dropped client session fails.

`version` prints `SshVersionInfo.getLocalVersion().toString()`. Status (`HOSTKEY`, `READY`, `HOSTKEY_VALIDATION MATCH|MISMATCH`, `ECHO_OK`, `HOLD_OK`) goes to stdout; `FAIL <reason>` and optional `session.trace` messages go to stderr. Missing pins fail before connecting; `UNPINNED` is intentionally never accepted. Success exits 0; failure exits 1. Both network modes have an overall `--timeout <seconds>` (default 60, plus the client's hold time), covering key generation, listen/connect, transfers, and shutdown; timeout disposes only this process's sessions, streams, and listener. None authentication and ephemeral keys are for local testing only.

## Validation

On Node.js v26.13.0, `node --check .\peer.js`, `node .\peer.js print-algorithms`, `node .\peer.js version`, and `npm ls --depth=0 --offline` passed. A spawned loopback `server --port 0 --timeout 15 --trace` and pinned `client --bytes 1048576 --hold 2 --timeout 12 --trace` returned `MATCH`, `ECHO_OK 1048576`, `HOLD_OK 95191040`, and exit 0 on both sides; tracing appeared only on stderr. Additional public-API harness checks passed for unchanged-default clients (1048593 bytes), zero bytes, zero-byte hold, wrong pins (both peers exit 1), session-channel echo, unsupported-channel rejection, two sequential sessions, required pins, and idle/active-transport timeouts. No Rust peer, rekey initiation, or actual reconnection was exercised.
