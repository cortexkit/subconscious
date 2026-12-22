$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$id = [Guid]::NewGuid().ToString('N').Substring(0, 8)
$root = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$scratch = Join-Path $root "target/scratch/wa-$id"
$source = Join-Path $scratch 'source files'
$dist = Join-Path $scratch 'release archives'
New-Item -ItemType Directory -Force -Path $source | Out-Null
try {
    # A native executable supplies the x64 packager's existing build-shape probe.
    $stub = Join-Path $scratch 'ck.rs'
    @'
fn main() {
    assert_eq!(std::env::args().nth(1).as_deref(), Some("--ck-build-shape"));
    println!("test-support: off");
}
'@ | Set-Content -LiteralPath $stub -Encoding ascii
    # Keep MSVC's output path short enough in deeply nested checkouts.
    Push-Location $scratch
    try {
        & rustc ck.rs -C target-feature=+crt-static -o ck.exe
        if ($LASTEXITCODE -ne 0) { throw 'Failed to build ck fixture' }
        & rustc ck.rs -C target-feature=-crt-static -o dynamic-crt.exe
        if ($LASTEXITCODE -ne 0) { throw 'Failed to build dynamic CRT fixture' }
        Move-Item -LiteralPath ck.exe -Destination $source
    } finally {
        Pop-Location
    }

    $companions = @('ck-subc', 'ck-subc-mcp', 'ck-script-runner-bun', 'ck-script-runner-python', 'ck-nats-server', 'ck-nats-engine', 'ck-bus', 'ck-menu', 'ck-mcp-stdio-adapter')
    foreach ($binary in $companions) {
        Copy-Item -LiteralPath (Join-Path $source 'ck.exe') -Destination (Join-Path $source "$binary.exe")
    }

    foreach ($binary in (@('ck') + $companions)) {
        $folder = Join-Path $source "notices/$binary"
        New-Item -ItemType Directory -Force -Path $folder | Out-Null
        "$binary notices" | Set-Content -LiteralPath (Join-Path $folder 'THIRD-PARTY-NOTICES.md') -Encoding ascii
    }

    foreach ($arch in @('x64', 'arm64')) {
        & "$PSScriptRoot/package-windows-archives.ps1" -SourceDirectory $source -DistDirectory $dist -Arch $arch
        foreach ($binary in (@('ck') + $companions)) {
            $archiveName = "$binary-windows-$arch.zip"
            $path = Join-Path $dist $archiveName
            $zip = [IO.Compression.ZipFile]::OpenRead($path)
            try {
                $entries = @($zip.Entries | ForEach-Object { $_.FullName })
                if ($entries.Count -ne 2 -or $entries -cnotcontains "$binary.exe" -or
                    $entries -cnotcontains 'THIRD-PARTY-NOTICES.md') {
                    throw "$archiveName must contain only $binary.exe and its notices at the root"
                }
            } finally {
                $zip.Dispose()
            }
            $digest = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
            $record = @(Get-Content -LiteralPath "$path.sha256")
            if ($record.Count -ne 1 -or $record[0] -cne "$digest  $archiveName") {
                throw "Invalid sidecar for $archiveName"
            }
        }
        if (Test-Path -Path (Join-Path $dist 'ck-sandbox-launch-*')) {
            throw 'The sandbox launcher must not have a Windows archive'
        }
        Write-Output "Windows package fixtures passed for ${arch}: 10 archives and sidecars"
    }

    $withoutNotices = Join-Path $scratch 'archives without notices'
    $notices = Join-Path $source 'notices/ck-bus/THIRD-PARTY-NOTICES.md'
    Remove-Item -LiteralPath $notices
    $rejected = $false
    try {
        & "$PSScriptRoot/package-windows-archives.ps1" -SourceDirectory $source -DistDirectory $withoutNotices -Arch x64
    } catch {
        if ($_.Exception.Message -notlike 'Refusing to package ck-bus: missing third-party notices:*') { throw }
        $rejected = $true
    }
    if (-not $rejected -or (Test-Path -LiteralPath $withoutNotices)) {
        throw 'A program without third-party notices must stop packaging before any archive is written'
    }
    'ck-bus notices' | Set-Content -LiteralPath $notices -Encoding ascii
    Write-Output 'Windows package fixture passed: rejected a program without third-party notices'

    # Replace a companion rather than ck to test the whole package inventory.
    Copy-Item -LiteralPath (Join-Path $scratch 'dynamic-crt.exe') -Destination (Join-Path $source 'ck-script-runner-bun.exe') -Force
    $rejectedDist = Join-Path $scratch 'rejected archives'
    $diagnostics = @()
    $rejected = $false
    try {
        & "$PSScriptRoot/package-windows-archives.ps1" -SourceDirectory $source -DistDirectory $rejectedDist -Arch x64 2>&1 |
            ForEach-Object { $diagnostics += "$_" }
    } catch {
        if ($_.Exception.Message -cne 'Refusing to package Windows x64: runtime import check failed') { throw }
        $rejected = $true
    }
    if (-not $rejected -or ($diagnostics -join "`n") -notmatch 'ck-script-runner-bun\.exe: non-inbox VC runtime imports: .*VCRUNTIME') {
        throw "Expected rejection of the dynamic CRT fixture: $($diagnostics -join '; ')"
    }
    if (Test-Path -LiteralPath $rejectedDist) {
        throw 'Package with a non-inbox runtime must not write any archives'
    }
    Write-Output 'Windows package fixture passed: rejected dynamic CRT companion before writing archives'
} finally {
    Remove-Item -LiteralPath $scratch -Recurse -Force
}
