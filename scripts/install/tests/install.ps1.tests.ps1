# Requires -Version 5.1
# Run with: Invoke-Pester ./scripts/install/tests/install.ps1.tests.ps1
BeforeAll {
    $installerPath = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\install.ps1'))
    # The registry provider's dynamic -Type parameter does not exist on Unix.
    # A command double gives Pester the same interface on every host and cannot
    # write to the real registry even if a mock accidentally stops matching.
    function Set-ItemProperty {
        [CmdletBinding()]
        param($Path, $Name, $Value, [Microsoft.Win32.RegistryValueKind]$Type)
        throw 'unmocked registry write'
    }
    function New-EndedProcess {
        param($ExitCode)
        $process = [pscustomobject]@{ ExitCode = $ExitCode; Handle = 1 }
        $process | Add-Member ScriptMethod WaitForExit {}
        $process
    }
}

Describe 'native ck installer' {
    BeforeEach {
        $originalLocalAppData = $env:LOCALAPPDATA
        $originalPath = $env:Path
        $originalArchitecture = $env:PROCESSOR_ARCHITECTURE
        $originalWowArchitecture = $env:PROCESSOR_ARCHITEW6432
        $originalUserProfile = $env:USERPROFILE
        $env:LOCALAPPDATA = Join-Path $TestDrive 'local-app-data'
        $env:Path = 'C:\Windows\System32;C:\Fixture\Other'
        $env:USERPROFILE = Join-Path $TestDrive 'profile-home'
        $env:PROCESSOR_ARCHITECTURE = 'AMD64'
        Remove-Item Env:PROCESSOR_ARCHITEW6432 -ErrorAction SilentlyContinue

        $archiveBytes = [System.Text.Encoding]::UTF8.GetBytes('fixture archive')
        $archiveDigest = [System.BitConverter]::ToString(
            [System.Security.Cryptography.SHA256]::Create().ComputeHash($archiveBytes)
        ).Replace('-', '').ToLowerInvariant()
        $setupMarker = Join-Path $TestDrive 'setup-started'
        $primaryArchiveFailure = $null
        Mock Get-Host { [pscustomobject]@{ Name = 'ServerRemoteHost' } }
        Mock Read-Host { throw 'installer must leave questions to ck setup' }

        Mock Invoke-WebRequest {
            param($Uri, $OutFile)
            if ($Uri.ToString().EndsWith('index.json')) {
                $index = @{
                    schema = 1
                    channel = 'alpha'
                    generated_at_ms = 1788425000000
                    components = @{
                        core = @{
                            repository = 'cortexkit/subconscious'
                            release = 'subc-core-v0.16.0'
                            version = '0.16.0'
                            assets = @{
                                'windows-arm64' = @{
                                    ck = @{
                                        url = 'https://release.fixture.example/ck-windows-arm64.zip'
                                        sha256 = $archiveDigest
                                        bytes = 16
                                        reports = '0.16.0'
                                    }
                                }
                                'windows-x64' = @{
                                    ck = @{
                                        url = 'https://release.fixture.example/ck-windows-x64.zip'
                                        sha256 = $archiveDigest
                                        bytes = 16
                                        reports = '0.16.0'
                                    }
                                }
                            }
                        }
                    }
                }
                if ($primaryArchiveFailure) {
                    $index.components.core.assets.'windows-x64'.ck.source_url = 'https://mirror.fixture.example/ck-windows-x64.zip'
                }
                ($index | ConvertTo-Json -Depth 8) | Set-Content -LiteralPath $OutFile -Encoding UTF8
            }
            elseif ($Uri.ToString() -eq 'https://release.fixture.example/ck-windows-x64.zip' -and $primaryArchiveFailure) {
                if ($primaryArchiveFailure -eq 'network') {
                    throw [Net.WebException]::new('could not connect', [Net.WebExceptionStatus]::ConnectFailure)
                }
                [System.IO.File]::WriteAllText($OutFile, 'wrong archive bytes')
            }
            else {
                [System.IO.File]::WriteAllBytes($OutFile, $archiveBytes)
            }
        }
        Mock Expand-Archive {
            param($LiteralPath, $DestinationPath)
            New-Item -ItemType Directory -Path $DestinationPath -Force | Out-Null
            # Process invocation is mocked; never run a file from the fixture.
            [System.IO.File]::WriteAllText((Join-Path $DestinationPath 'ck.exe'), 'not an executable')
        }
        $registryKey = [pscustomobject]@{
            RawPath = 'C:\Existing\Bin'
            PathKind = [Microsoft.Win32.RegistryValueKind]::ExpandString
        }
        $registryKey | Add-Member ScriptMethod GetValue {
            param($Name, $Default, $Options)
            if ($Name -eq 'PATHEXT') { return '.COM;.EXE;.BAT;.CMD' }
            if ($Options -eq [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames -or
                $this.PathKind -eq [Microsoft.Win32.RegistryValueKind]::String) {
                return $this.RawPath
            }
            return [Environment]::ExpandEnvironmentVariables($this.RawPath)
        }
        $registryKey | Add-Member ScriptMethod GetValueKind { param($Name) return $this.PathKind }
        $registryKey | Add-Member ScriptMethod Dispose {}
        $machineKey = [pscustomobject]@{ RawPath = $null }
        $machineKey | Add-Member ScriptMethod GetValue { param($Name, $Default, $Options) if ($Name -eq 'Path') { return $this.RawPath } }
        $machineKey | Add-Member ScriptMethod GetValueKind { param($Name) return [Microsoft.Win32.RegistryValueKind]::ExpandString }
        $machineKey | Add-Member ScriptMethod Dispose {}
        Mock Get-Item { $registryKey } -ParameterFilter { $LiteralPath -eq 'HKCU:\Environment' }
        Mock Get-Item { $machineKey } -ParameterFilter { $LiteralPath -like 'HKLM:*' }
        $registryKey | Add-Member ScriptMethod GetValueNames { return @('Path') }
        Mock Start-Process {
            param($FilePath, $ArgumentList)
            $destination = Join-Path $env:LOCALAPPDATA 'cortexkit\cmd\ck.exe'
            if ($ArgumentList[0] -eq '__install-bootstrap') {
                $ArgumentList[1] | Should -Be $archiveDigest
                $ArgumentList[2] | Should -Be '0.16.0'
                New-Item -ItemType Directory -Path (Split-Path -Parent $destination) -Force | Out-Null
                Copy-Item -LiteralPath $FilePath -Destination $destination -Force
            }
            else {
                $FilePath | Should -Be $destination
                $ArgumentList[0] | Should -Be 'setup'
                $env:CK_BOOTSTRAP_WINDOWS_PATH | Should -Be '1'
                $registryKey.RawPath = "$(Split-Path -Parent $destination);$($registryKey.RawPath)"
            }
            New-EndedProcess 0
        }
        Mock Set-ItemProperty { throw 'bootstrap must not write to the registry' }
    }

    AfterEach {
        $env:LOCALAPPDATA = $originalLocalAppData
        if ($null -eq $originalPath) {
            Remove-Item Env:Path -ErrorAction SilentlyContinue
        }
        else {
            $env:Path = $originalPath
        }
        $env:PROCESSOR_ARCHITECTURE = $originalArchitecture
        if ($null -eq $originalUserProfile) {
            Remove-Item Env:USERPROFILE -ErrorAction SilentlyContinue
        }
        else {
            $env:USERPROFILE = $originalUserProfile
        }
        if ($null -eq $originalWowArchitecture) {
            Remove-Item Env:PROCESSOR_ARCHITEW6432 -ErrorAction SilentlyContinue
        }
        else {
            $env:PROCESSOR_ARCHITEW6432 = $originalWowArchitecture
        }
    }

    It 'gives the extracted helper the archive digest and release version and runs installed setup' {
        $env:CK_RELEASE_INDEX_URL = 'https://release.fixture.example/releases/v1/index.json'
        & $installerPath | Out-Null
        Should -Invoke Invoke-WebRequest -Times 1 -ParameterFilter { $Uri -like '*ck-windows-x64.zip' }
        Should -Invoke Start-Process -Times 1 -ParameterFilter {
            $ArgumentList[0] -eq '__install-bootstrap' -and $ArgumentList[1] -eq $archiveDigest -and $ArgumentList[2] -eq '0.16.0'
        }
        Should -Invoke Start-Process -Times 1 -ParameterFilter { $ArgumentList[0] -eq 'setup' -and $ArgumentList.Count -eq 1 }
        Should -Invoke Read-Host -Times 0 -Exactly
        Test-Path (Join-Path $env:LOCALAPPDATA 'cortexkit\installer-manifest.bootstrap.json') | Should -BeFalse
        Should -Invoke Set-ItemProperty -Times 0
    }

    It 'uses the other address after a <problem> failure' -ForEach @(@{problem = 'network'}, @{problem = 'digest'}) {
        $primaryArchiveFailure = $problem
        & $installerPath | Out-Null
        Should -Invoke Invoke-WebRequest -Times 1 -Exactly -ParameterFilter { $Uri -eq 'https://release.fixture.example/ck-windows-x64.zip' }
        Should -Invoke Invoke-WebRequest -Times 1 -Exactly -ParameterFilter { $Uri -eq 'https://mirror.fixture.example/ck-windows-x64.zip' }
        Should -Invoke Start-Process -Times 1 -Exactly -ParameterFilter { $ArgumentList[0] -eq '__install-bootstrap' }
    }

    It 'runs setup in the existing console without asking for the computer choice' {
        Mock Get-Host { [pscustomobject]@{ Name = 'ConsoleHost'; UI = @{ RawUI = @{ KeyAvailable = $false } } } }
        & $installerPath | Out-Null
        Should -Invoke Read-Host -Times 0 -Exactly
        Should -Invoke Start-Process -Times 1 -Exactly -ParameterFilter {
            $ArgumentList[0] -eq 'setup' -and $ArgumentList.Count -eq 1 -and $NoNewWindow
        }
    }

    It 'selects the native arm64 archive' {
        $env:PROCESSOR_ARCHITECTURE = 'ARM64'
        & $installerPath | Out-Null
        Should -Invoke Invoke-WebRequest -Times 1 -ParameterFilter { $Uri -like '*ck-windows-arm64.zip' }
    }

    It 'selects the native arm64 archive in an emulated x64 shell' {
        Mock Get-ItemProperty { [pscustomobject]@{ PROCESSOR_ARCHITECTURE = 'ARM64' } } -ParameterFilter {
            "$LiteralPath" -like 'HKLM:*Session Manager*'
        }
        & $installerPath | Out-Null
        Should -Invoke Invoke-WebRequest -Times 1 -ParameterFilter { $Uri -like '*ck-windows-arm64.zip' }
        Should -Invoke Invoke-WebRequest -Times 0 -ParameterFilter { $Uri -like '*ck-windows-x64.zip' }
    }

    It 'refuses a non-string PATH before invoking the helper' {
        $registryKey.PathKind = [Microsoft.Win32.RegistryValueKind]::DWord
        $originalError = [Console]::Error
        $capturedError = [IO.StringWriter]::new()
        try {
            [Console]::SetError($capturedError)
            & $installerPath | Out-Null
        }
        finally {
            [Console]::SetError($originalError)
        }
        $LASTEXITCODE | Should -Be 1
        $capturedError.ToString().Trim() | Should -BeExactly 'refusal: path-update-failed: HKCU Environment Path has an unsupported registry value type'
        Should -Invoke Start-Process -Times 0
    }

    It 'names a machine PATH shadow without changing it' {
        $machineKey.RawPath = Join-Path $TestDrive 'machine-bin'
        New-Item -ItemType Directory -Path $machineKey.RawPath -Force | Out-Null
        $shadow = Join-Path $machineKey.RawPath 'ck.cmd'
        [IO.File]::WriteAllText($shadow, 'machine CLI')
        $sessionPath = $env:Path
        $originalError = [Console]::Error
        $capturedError = [IO.StringWriter]::new()
        try {
            [Console]::SetError($capturedError)
            & $installerPath | Out-Null
        }
        finally {
            [Console]::SetError($originalError)
        }
        $message = $capturedError.ToString()
        $capturedError.Dispose()
        $message | Should -Match 'cli-shadowed'
        $message | Should -Match ([regex]::Escape($shadow))
        $message | Should -Match ([regex]::Escape("PATH entry $($machineKey.RawPath)"))
        [IO.File]::ReadAllText($shadow) | Should -BeExactly 'machine CLI'
        $env:Path | Should -BeExactly $sessionPath
        Should -Invoke Set-ItemProperty -Times 0
    }

    It 'does not run setup if placement refuses' {
        Mock Start-Process { New-EndedProcess 1 }
        & $installerPath 2>&1 | Out-Null
        Should -Invoke Start-Process -Times 1 -ParameterFilter { $ArgumentList[0] -eq '__install-bootstrap' }
        Should -Invoke Start-Process -Times 0 -ParameterFilter { $ArgumentList[0] -eq 'setup' }
    }
    It 'refuses an architecture the release does not ship before any fetch' {
        # Windows re-derives PROCESSOR_ARCHITECTURE for every new process from
        # the real machine, so a child cannot be told it is IA64; the arm runs
        # in-process. Refuse writes the console error stream and exits the
        # script, which yields no exception here, so the observable is what
        # did NOT happen: no index fetch, no archive, no placement.
        # Earlier arms in this Describe placed ck.exe under the same
        # LOCALAPPDATA; clear it so the absence below is this arm's own.
        Remove-Item -Recurse -Force (Join-Path $env:LOCALAPPDATA 'cortexkit') -ErrorAction SilentlyContinue
        $env:PROCESSOR_ARCHITECTURE = 'IA64'
        $env:CK_RELEASE_INDEX_URL = 'https://release.fixture.example/releases/v1/index.json'
        & $installerPath 2>&1 | Out-Null
        Should -Invoke Invoke-WebRequest -Times 0
        Should -Invoke Expand-Archive -Times 0
        Test-Path -LiteralPath (Join-Path $env:LOCALAPPDATA 'cortexkit\cmd\ck.exe') | Should -BeFalse
        $env:PROCESSOR_ARCHITECTURE = 'AMD64'
    }

}

Describe 'waiting for ck' {
    It 'ends when ck ends and leaves running what ck has started' {
        $ast = [System.Management.Automation.Language.Parser]::ParseFile($installerPath, [ref]$null, [ref]$null)
        $invokeCk = $ast.Find({
                param($node)
                $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Invoke-Ck'
            }, $true)
        . ([scriptblock]::Create($invokeCk.Extent.Text))
        $shell = (Get-Process -Id $PID).Path
        $idFile = Join-Path $TestDrive 'started-id'
        # It stands in for setup, which starts the CortexKit menu and ends.
        $script = "(Start-Process -FilePath '$shell' -ArgumentList '-NoProfile','-Command','Start-Sleep 60' -PassThru).Id | Set-Content '$idFile'; exit 7"
        $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($script))

        $code = Invoke-Ck -FilePath $shell -ArgumentList @('-NoProfile', '-EncodedCommand', $encoded)

        $started = Get-Process -Id (Get-Content $idFile) -ErrorAction SilentlyContinue
        try {
            $code | Should -Be 7
            $started | Should -Not -BeNullOrEmpty
        }
        finally {
            if ($started) { Stop-Process -Id $started.Id -Force }
        }
    }
}

Describe 'a refused install in <_>' -ForEach @('powershell.exe', 'pwsh.exe') {
    BeforeAll {
        $shell = $_
        # An account folder with letters that no single old code page has together.
        $account = Join-Path $TestDrive ('J' + [char]0xfc + 'rgen ' + [char]0x142 + ' ' + [char]0x65e5 + [char]0x672c)
        New-Item -ItemType Directory -Path $account -Force | Out-Null
        $documented = "Get-Content -Raw -LiteralPath '$installerPath' | Invoke-Expression"

        # The result of a new shell that gets $Typed like a person's keyboard.
        function Invoke-Shell {
            param([string]$Arguments, [string[]]$Typed = @())
            $start = [Diagnostics.ProcessStartInfo]::new($shell, $Arguments)
            $start.UseShellExecute = $false
            $start.RedirectStandardInput = $true
            $start.RedirectStandardOutput = $true
            $start.RedirectStandardError = $true
            $start.EnvironmentVariables['LOCALAPPDATA'] = $account
            $start.EnvironmentVariables['NO_COLOR'] = '1'
            # Nothing listens there, so the first download fails.
            $start.EnvironmentVariables['CK_RELEASE_INDEX_URL'] = 'http://127.0.0.1:9/index.json'
            $process = [Diagnostics.Process]::Start($start)
            $errors = $process.StandardError.ReadToEndAsync()
            foreach ($line in $Typed) { $process.StandardInput.WriteLine($line) }
            $process.StandardInput.Close()
            $output = $process.StandardOutput.ReadToEnd()
            $process.WaitForExit()
            @{ Code = $process.ExitCode; Output = $output; Errors = $errors.Result.Trim() }
        }
        # One sentence, and no lines of the script behind it.
        $reason = '^refusal: release-incomplete: release index unavailable: http://127\.0\.0\.1:9/index\.json \([^\r\n]*\)$'
    }

    It 'leaves the window open with the reason, and the session as it was' {
        $result = Invoke-Shell '-NoLogo -NoProfile -NoExit' @(
            $documented
            "'still ' + 'here ' + `$ErrorActionPreference + (Test-Path function:Refuse)"
            'exit 7'
        )
        $result.Code | Should -Be 7
        $result.Output | Should -Match 'still here ContinueFalse'
        $result.Output | Should -Not -Match 'CortexKitRefused'
        $result.Errors | Should -Match $reason
    }

    It 'ends with exit code 1 as a file and as the one command of a shell' {
        foreach ($arguments in @(
                "-NoProfile -ExecutionPolicy Bypass -File `"$installerPath`""
                "-NoProfile -Command `"$documented`""
            )) {
            $result = Invoke-Shell $arguments
            $result.Code | Should -Be 1 -Because $arguments
            $result.Output | Should -Not -Match 'CortexKitRefused'
            $result.Errors | Should -Match $reason
        }
    }
}
