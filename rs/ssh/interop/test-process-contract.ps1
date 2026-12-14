# Copyright (c) Microsoft Corporation.
# Licensed under the MIT license.
#
# Offline regression: powershell -NoProfile -File .\test-process-contract.ps1
# Uses only owned PowerShell child processes; no SSH peers, builds, installs, or network.

$ErrorActionPreference = 'Stop'
. "$PSScriptRoot\peer-process.ps1"
$shell = (Get-Process -Id $PID).Path
$logDir = Join-Path $PSScriptRoot "logs\process-contract-$PID-$([guid]::NewGuid().ToString('N'))"
New-Item -ItemType Directory -Path $logDir | Out-Null

$fixtures = @(
	@{ Name = 'marker-exit0'; Body = "exit 0"; Failure = $null },
	@{ Name = 'marker-exit1-fail'; Body = "[Console]::WriteLine('FAIL fixture failure'); exit 1"; Failure = "exit code '1'" },
	@{ Name = 'marker-hang'; Body = "[Console]::WriteLine('HOLD_OK 1'); [Console]::Out.Flush(); Start-Sleep -Seconds 60"; Failure = 'timed out' },
	@{ Name = 'marker-exit0-stdout-fail'; Body = "[Console]::WriteLine('FAIL fixture failure'); exit 0"; Failure = 'reported FAIL' },
	@{ Name = 'marker-exit0-stderr-fail'; Body = "[Console]::Error.WriteLine('FAIL fixture failure'); exit 0"; Failure = 'reported FAIL' }
)

try {
	foreach ($fixture in $fixtures) {
		$peer = $null
		try {
			$body = "[Console]::WriteLine('ECHO_OK 1'); [Console]::Out.Flush(); $($fixture.Body)"
			$encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($body))
			$peer = Start-Peer $fixture.Name $shell @('-NoProfile', '-NonInteractive', '-EncodedCommand', $encoded)

			# Wait for fixture startup without applying the corrected FAIL-line contract.
			$deadline = (Get-Date).AddSeconds(10)
			do {
				$marker = Select-String -LiteralPath $peer.Out -Pattern '^ECHO_OK 1$'
				if ($marker) { break }
				if ($peer.Process.HasExited -or (Get-Date) -ge $deadline) {
					throw "fixture $($fixture.Name) did not emit its marker"
				}
				Start-Sleep -Milliseconds 25
			} while ($true)

			# The old harness ignored this Boolean and accepted stdout, even after failure/timeout.
			$oldCompleted = $peer.Process.WaitForExit(500)
			$oldPassed = [bool](Select-String -LiteralPath $peer.Out -Pattern '^ECHO_OK 1$')
			if (-not $oldPassed) { throw "fixture $($fixture.Name) did not reproduce the old marker-only PASS" }

			if ($fixture.Name -eq 'marker-hang') {
				if ($oldCompleted -or $peer.Process.HasExited) { throw 'hang fixture unexpectedly exited' }
				# Persistent server/host readiness and hold markers do not require process exit.
				Wait-Line $peer '^HOLD_OK 1$' 1 | Out-Null
				if ($peer.Process.HasExited) { throw 'readiness check stopped the persistent fixture' }
			}

			$failure = $null
			try { Wait-PeerExit $peer 500 } catch { $failure = $_.Exception.Message }
			if ($fixture.Failure) {
				if (-not $failure -or $failure -notmatch $fixture.Failure) {
					throw "fixture $($fixture.Name) expected '$($fixture.Failure)', got '$failure'"
				}
				Write-Output "PASS $($fixture.Name): old contract falsely passed; corrected contract rejected ($failure)"
			} else {
				if ($failure) { throw "successful fixture was rejected: $failure" }
				Wait-Line $peer '^ECHO_OK 1$' 1 | Out-Null
				Write-Output "PASS $($fixture.Name): successful terminating peer accepted"
			}
		} finally {
			if ($peer) {
				try {
					Stop-Peer $peer
					if (-not $peer.Process.WaitForExit(5000)) { throw "fixture $($peer.Process.Id) cleanup timed out" }
				} finally { $peer.Process.Dispose() }
			}
		}
	}
	Write-Output 'PROCESS_CONTRACT_OK'
} finally {
	Remove-Item -LiteralPath $logDir -Recurse -Force
}
