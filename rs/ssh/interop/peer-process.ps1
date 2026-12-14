# Copyright (c) Microsoft Corporation.
# Licensed under the MIT license.
#
# Dot-source only: the caller supplies $logDir; no peers are started on import.

function Start-Peer([string]$name, [string]$exe, [string[]]$arguments) {
	$safe = $name -replace '[^\w.-]', '_'
	$out = Join-Path $logDir "$safe.out"; $err = Join-Path $logDir "$safe.err"
	Remove-Item -LiteralPath $out, $err -ErrorAction SilentlyContinue
	$p = Start-Process $exe -ArgumentList $arguments -RedirectStandardOutput $out -RedirectStandardError $err -PassThru -NoNewWindow
	# Retain the native handle so Start-Process peers have a reliable ExitCode after exit.
	$null = $p.Handle
	[pscustomobject]@{ Process = $p; Out = $out; Err = $err }
}

function Assert-PeerOutput($peer) {
	$failure = Select-String -LiteralPath $peer.Out, $peer.Err -Pattern '^FAIL(?:\s|$)' | Select-Object -First 1
	if ($failure) { throw "peer $($peer.Process.Id) reported $($failure.Line) in $($failure.Path)" }
}

function Wait-PeerExit($peer, [int]$milliseconds = 120000) {
	if (-not $peer.Process.WaitForExit($milliseconds)) {
		throw "peer $($peer.Process.Id) timed out after ${milliseconds}ms; see $($peer.Out) and $($peer.Err)"
	}
	$peer.Process.Refresh()
	if (-not $peer.Process.HasExited) {
		throw "peer $($peer.Process.Id) has not exited; see $($peer.Out) and $($peer.Err)"
	}
	$exitCode = $peer.Process.ExitCode
	if ($null -eq $exitCode -or $exitCode -ne 0) {
		throw "peer $($peer.Process.Id) failed with exit code '$exitCode'; see $($peer.Out) and $($peer.Err)"
	}
	Assert-PeerOutput $peer
}

function Wait-Line($peer, [string]$pattern, [int]$seconds = 30) {
	$deadline = (Get-Date).AddSeconds($seconds)
	while ((Get-Date) -lt $deadline) {
		Assert-PeerOutput $peer
		$m = Select-String -Path $peer.Out -Pattern $pattern -ErrorAction SilentlyContinue | Select-Object -First 1
		if ($m) { return $m.Matches[0] }
		if ($peer.Process.HasExited) { break }
		Start-Sleep -Milliseconds 100
	}
	throw "timed out waiting for '$pattern' in $($peer.Out)"
}

function Stop-Peer($peer) {
	if (-not $peer.Process.HasExited) { $peer.Process.WaitForExit(5000) | Out-Null }
	if (-not $peer.Process.HasExited) { Stop-Process -Id $peer.Process.Id -ErrorAction SilentlyContinue }
}
