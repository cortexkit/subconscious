[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$SourceDirectory,

    [Parameter(Mandatory = $true)]
    [string]$DistDirectory,

    # Architecture suffix for archive names. Both builds land in target/<triple>/release.
    [ValidateSet("x64", "arm64")]
    [string]$Arch = "x64"
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# Limited access for local MCP servers isn't available on Windows, so its
# launcher, ck-sandbox-launch, has no Windows archive.
$binaries = @("ck", "ck-subc", "ck-subc-mcp", "ck-script-runner-bun", "ck-script-runner-python", "ck-nats-server", "ck-nats-engine", "ck-bus", "ck-menu", "ck-mcp-stdio-adapter")
$sourcePaths = @(foreach ($binary in $binaries) {
    $sourcePath = Join-Path $SourceDirectory "$binary.exe"
    if (-not (Test-Path -LiteralPath $sourcePath -PathType Leaf)) {
        throw "Missing release binary: $sourcePath"
    }
    $sourcePath
})
# third_party_notices.py writes these files before packaging.
foreach ($binary in $binaries) {
    $notices = Join-Path $SourceDirectory "notices/$binary/THIRD-PARTY-NOTICES.md"
    if (-not (Test-Path -LiteralPath $notices -PathType Leaf)) {
        throw "Refusing to package ${binary}: missing third-party notices: $notices"
    }
}

# Inspect exactly the files that will be archived, including cross-built and
# non-Rust binaries, before running ck or writing any archives.
python "$PSScriptRoot/check_windows_imports.py" @sourcePaths
if ($LASTEXITCODE -ne 0) {
    throw "Refusing to package Windows ${Arch}: runtime import check failed"
}

# The shipped ck must not carry the test-only release-index key path; it answers
# for its own build shape. Only the host-native x64 binary can be executed on
# the runner; the arm64 lane is cross-built from the same invocation and
# inherits the x64 verdict.
if ($Arch -eq "x64") {
    $ckPath = Join-Path $SourceDirectory "ck.exe"
    $shape = (& $ckPath --ck-build-shape 2>$null | Out-String).Trim()
    if ($shape -ne "test-support: off") {
        throw "Refusing to package ck: build shape is '$shape', expected 'test-support: off'"
    }
}

New-Item -ItemType Directory -Force -Path $DistDirectory | Out-Null

foreach ($sourcePath in $sourcePaths) {
    $binary = [IO.Path]::GetFileNameWithoutExtension($sourcePath)
    $archiveName = "$binary-windows-$Arch.zip"
    $archivePath = Join-Path $DistDirectory $archiveName
    $sidecarPath = "$archivePath.sha256"

    Remove-Item -LiteralPath $archivePath, $sidecarPath -Force -ErrorAction SilentlyContinue
    $notices = Join-Path $SourceDirectory "notices/$binary/THIRD-PARTY-NOTICES.md"
    Compress-Archive -LiteralPath $sourcePath, $notices -DestinationPath $archivePath -Force

    $hash = (Get-FileHash -LiteralPath $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    # Two spaces and the published basename match `shasum -a 256` sidecars.
    "$hash  $archiveName" | Set-Content -LiteralPath $sidecarPath -Encoding ascii
}
