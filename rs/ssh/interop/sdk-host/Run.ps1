# Copyright (c) Microsoft Corporation.
# Licensed under the MIT license.

$ErrorActionPreference = 'Stop'
. "$PSScriptRoot\Environment.ps1"
$root = (Resolve-Path "$PSScriptRoot\..\..\..").Path
$stdout = "$PSScriptRoot\obj\host.stdout.log"
$stderr = "$PSScriptRoot\obj\host.stderr.log"
$peer = Join-Path $PSScriptRoot 'bin/Debug/net10.0/SdkHost.dll'
$exe = if ($IsLinux -or $IsMacOS) { 'relay_interop' } else { 'relay_interop.exe' }
$example = Join-Path $root "target/debug/examples/$exe"
$process = Start-Process (Get-Command dotnet).Source -ArgumentList @($peer, '180') `
	-RedirectStandardOutput $stdout -RedirectStandardError $stderr -PassThru -NoNewWindow
Write-Output "HOST_PID $($process.Id)"
try {
	$deadline = (Get-Date).AddSeconds(30)
	$ready = $null
	while ((Get-Date) -lt $deadline) {
		$ready = Get-Content $stdout | Where-Object { $_ -match '^READY \d+$' } | Select-Object -First 1
		if ($ready) { break }
		if ($process.HasExited) { throw "C# host exited before readiness: $(Get-Content $stderr -Raw)" }
		Start-Sleep -Milliseconds 100
	}
	if (!$ready) { throw 'C# host readiness timed out' }
	Get-Content $stdout
	$port = [int]($ready -split ' ')[1]
	& $example $port 2>&1 | Tee-Object -FilePath "$PSScriptRoot\obj\rust.stdout.log"
	$rustExitCode = $LASTEXITCODE
	if (!$process.WaitForExit(15000)) { throw 'C# host shutdown timed out' }
	$process.Refresh()
	if ($process.ExitCode -ne 0) { throw "C# host failed with exit code $($process.ExitCode)" }
	Get-Content $stdout | Where-Object { $_ -match '^(HOST_FORWARD_READY|ACTUAL_HOST_CHANNEL|REMAPPED|STOPPED)' }
	if ($rustExitCode -ne 0) { throw "Rust example failed with exit code $rustExitCode" }
	Write-Output 'INTEROP_OK'
}
catch {
	if (Test-Path $stderr) { Get-Content $stderr -Tail 40 | Write-Host }
	throw
}
finally {
	$process.Refresh()
	if (!$process.HasExited) {
		Stop-Process -Id $process.Id
		$process.WaitForExit()
	}
}
