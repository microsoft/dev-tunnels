# Copyright (c) Microsoft Corporation.
# Licensed under the MIT license.

$obj = Join-Path $PSScriptRoot 'obj'
$env:DOTNET_CLI_HOME = Join-Path $obj 'dotnet-home'
$env:DOTNET_CLI_TELEMETRY_OPTOUT = '1'
$env:DOTNET_GENERATE_ASPNET_CERTIFICATE = 'false'
$env:DOTNET_SKIP_FIRST_TIME_EXPERIENCE = '1'
$env:NUGET_PACKAGES = Join-Path $obj 'packages'
$env:NUGET_HTTP_CACHE_PATH = Join-Path $obj 'nuget-http-cache'
$env:NUGET_SCRATCH = Join-Path $obj 'nuget-scratch'
$env:NUGET_PLUGINS_CACHE_PATH = Join-Path $obj 'nuget-plugins'
