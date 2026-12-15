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
        & rustc ck.rs -o ck.exe
        if ($LASTEXITCODE -ne 0) { throw 'Failed to build ck fixture' }
        Move-Item -LiteralPath ck.exe -Destination $source
    } finally {
        Pop-Location
    }

    $companions = @('ck-subc', 'ck-subc-mcp', 'ck-script-runner-bun', 'ck-script-runner-python', 'ck-nats-server', 'ck-nats-engine', 'ck-bus', 'ck-menu')
    foreach ($binary in $companions) {
        "$binary fixture" | Set-Content -LiteralPath (Join-Path $source "$binary.exe") -Encoding ascii
    }

    foreach ($arch in @('x64', 'arm64')) {
        & "$PSScriptRoot/package-windows-archives.ps1" -SourceDirectory $source -DistDirectory $dist -Arch $arch
        foreach ($binary in (@('ck') + $companions)) {
            $archiveName = "$binary-windows-$arch.zip"
            $path = Join-Path $dist $archiveName
            $zip = [IO.Compression.ZipFile]::OpenRead($path)
            try {
                if ($zip.Entries.Count -ne 1 -or $zip.Entries[0].FullName -cne "$binary.exe") {
                    throw "$archiveName must contain only $binary.exe at the root"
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
        Write-Output "Windows package fixtures passed for ${arch}: 9 archives and sidecars"
    }
} finally {
    Remove-Item -LiteralPath $scratch -Recurse -Force
}
