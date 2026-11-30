# -Yes confirms the adapter install. Use -Manager to select the optional Manager.
[CmdletBinding()]
param([string]$Version, [switch]$Upgrade, [switch]$Local, [switch]$Uninstall, [switch]$Yes, [switch]$Manager)

$ErrorActionPreference = 'Stop'
$CarryFSRepository = 'carry-fs/carryfs'
$CarryFSReleaseIndex = 'https://carryfs.com/releases.txt'

function ConvertTo-CarryFSVersion([string]$Value) {
    $identifier = '(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)'
    $pattern = "^v?((?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*))(?:-($identifier(?:\.$identifier)*))?$"
    if (-not ($Value -cmatch $pattern)) {
        throw "Invalid version '$Value'; use X.Y.Z or vX.Y.Z, optionally with a prerelease such as -rc.1."
    }
    $pre = $Matches[2]
    $text = $Matches[1]
    if ($pre) { $text += "-$pre" }
    return [pscustomobject]@{ Text = $text; Core = [version]$Matches[1]; Pre = @(if ($pre) { $pre -split '\.' }) }
}

function Compare-CarryFSVersion($A, $B) {
    $order = $A.Core.CompareTo($B.Core)
    if ($order -ne 0) { return [Math]::Sign($order) }
    if (-not $A.Pre.Count -and -not $B.Pre.Count) { return 0 }
    if (-not $A.Pre.Count) { return 1 }
    if (-not $B.Pre.Count) { return -1 }
    $shared = [Math]::Min($A.Pre.Count, $B.Pre.Count)
    for ($i = 0; $i -lt $shared; $i++) {
        $x = $A.Pre[$i]
        $y = $B.Pre[$i]
        $xNumeric = $x -match '^[0-9]+$'
        $yNumeric = $y -match '^[0-9]+$'
        if ($xNumeric -and $yNumeric) {
            if ($x.Length -ne $y.Length) { return [Math]::Sign($x.Length - $y.Length) }
        } elseif ($xNumeric) { return -1 } elseif ($yNumeric) { return 1 }
        $order = [string]::CompareOrdinal($x, $y)
        if ($order -ne 0) { return [Math]::Sign($order) }
    }
    return [Math]::Sign($A.Pre.Count - $B.Pre.Count)
}

function Get-CarryFSVersions {
    try {
        $index = Invoke-RestMethod -Uri $CarryFSReleaseIndex -UseBasicParsing -TimeoutSec 300
    } catch {
        throw "Cannot read CarryFS release index at $CarryFSReleaseIndex. $($_.Exception.Message)"
    }
    foreach ($line in ([string]$index -split "\r?\n")) {
        if ($line -eq '') { continue }
        if ($line -cnotmatch '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$') {
            throw 'Invalid release index from carryfs.com.'
        }
        $line
    }
}

# The release line an installation stays on: its major version, or 0.MINOR
# before 1.0, where a minor release may break compatibility.
function Get-CarryFSLine($Version) {
    if ($Version.Core.Major -eq 0) { return "0.$($Version.Core.Minor)" }
    return "$($Version.Core.Major)"
}

function Select-CarryFSVersion($Versions, $Installed, [switch]$Upgrade) {
    $best = $null
    foreach ($value in $Versions) {
        $candidate = ConvertTo-CarryFSVersion $value
        if ($Installed -and -not $Upgrade -and (Get-CarryFSLine $candidate) -ne (Get-CarryFSLine $Installed)) { continue }
        if (-not $best -or (Compare-CarryFSVersion $candidate $best) -gt 0) {
            $best = $candidate
        }
    }
    if (-not $best) { throw 'No published stable release matches this installation. Use -Version for an explicit published tag.' }
    return $best
}

function Save-CarryFSDownload([string]$Uri, [string]$Path) {
    try {
        Invoke-WebRequest -Uri $Uri -OutFile $Path -UseBasicParsing -TimeoutSec 300 | Out-Null
    } catch {
        throw "Download failed: $Uri. $($_.Exception.Message)"
    }
}

function Test-CarryFSPrerequisites([switch]$Local) {
    if ($Local -and -not (Get-Command cargo -ErrorAction SilentlyContinue)) { throw 'Missing cargo: https://rustup.rs/' }
    if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) { throw 'Run install.ps1 in Windows PowerShell; Linux and macOS use install.sh.' }
    if ($PSVersionTable.PSVersion -lt [version]'5.1') { throw 'PowerShell 5.1 or newer is required: https://learn.microsoft.com/powershell/scripting/install/installing-powershell-on-windows' }
    if ([Environment]::OSVersion.Version.Major -lt 10) { throw 'CarryFS requires Windows 10 or later.' }
    $architecture = $env:PROCESSOR_ARCHITEW6432
    if (-not $architecture) { $architecture = $env:PROCESSOR_ARCHITECTURE }
    if ($architecture -ne 'AMD64' -or -not [Environment]::Is64BitProcess) { throw 'CarryFS packages require x86-64 Windows and a 64-bit PowerShell process.' }
    $key = 'HKLM:\SOFTWARE\WOW6432Node\WinFsp'
    if (-not (Test-Path $key)) { throw 'Install WinFsp 2.1 or later: https://winfsp.dev/rel/' }
    $directory = (Get-ItemProperty $key).InstallDir
    $dll = Join-Path $directory 'bin\winfsp-x64.dll'
    if (-not (Test-Path $dll -PathType Leaf)) { throw 'WinFsp is incomplete. Install WinFsp 2.1 or later: https://winfsp.dev/rel/' }
    $fileVersion = (Get-Item $dll).VersionInfo
    if ($fileVersion.FileMajorPart -lt 2 -or ($fileVersion.FileMajorPart -eq 2 -and $fileVersion.FileMinorPart -lt 1)) {
        throw 'Update WinFsp to 2.1 or later: https://winfsp.dev/rel/'
    }
    if (-not (Test-Path (Join-Path $directory 'License.txt') -PathType Leaf)) { throw 'The WinFsp license notice is missing; reinstall WinFsp: https://winfsp.dev/rel/' }
}

function Expand-CarryFSPackage([string]$Archive, [string]$Destination) {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead($Archive)
    try {
        foreach ($entry in $zip.Entries) {
            if ($entry.FullName -match '^/|(^|/)\.\.(/|$)|[^a-zA-Z0-9_./-]') { throw "Unsafe archive path: $($entry.FullName)" }
            $kind = ($entry.ExternalAttributes -shr 16) -band 0xF000
            if ($kind -notin @(0, 0x8000, 0x4000)) { throw "Archive entry is not a regular file or directory: $($entry.FullName)" }
        }
    } finally { $zip.Dispose() }
    [IO.Compression.ZipFile]::ExtractToDirectory($Archive, $Destination)
}

function Get-CarryFSArchiveChecksum([string]$Base, [string]$Asset, [string]$Work) {
    $checksums = Join-Path $Work 'SHA256SUMS'
    if (-not (Test-Path $checksums -PathType Leaf)) { Save-CarryFSDownload "$Base/SHA256SUMS" $checksums }
    $pattern = '^([0-9a-fA-F]{64}) [ *]' + [regex]::Escape($Asset) + '$'
    $lines = @(Get-Content $checksums | Where-Object { $_ -cmatch $pattern })
    if ($lines.Count -gt 1) { throw "Duplicate SHA-256 checksum for $Asset." }
    if ($lines.Count -eq 1) { return [regex]::Match($lines[0], $pattern).Groups[1].Value }
}

function Receive-CarryFSPackage([string]$Base, [string]$Asset, [string]$Work, [string]$Payload, [string]$Checksum) {
    if (-not $Checksum) { throw "Missing SHA-256 checksum for $Asset." }
    $archive = Join-Path $Work $Asset
    Save-CarryFSDownload "$Base/$Asset" $archive
    if ((Get-FileHash $archive -Algorithm SHA256).Hash -ne $Checksum) { throw "Checksum mismatch for $Asset; nothing was installed." }
    Expand-CarryFSPackage $archive $Payload
}

function Get-CarryFSCheckoutVersion([string]$Checkout) {
    $manifest = Join-Path $Checkout 'Cargo.toml'
    if (-not (Test-Path $manifest -PathType Leaf) -or
        -not (Test-Path (Join-Path $Checkout 'windows\packaging\install.ps1') -PathType Leaf)) {
        throw '-Local needs a CarryFS checkout: run .\install.ps1 -Local in the cloned repository.'
    }
    $line = Get-Content $manifest | Where-Object { $_ -cmatch '^version = ".+"$' } | Select-Object -First 1
    if (-not $line) { throw 'Cannot read the version from Cargo.toml.' }
    return ConvertTo-CarryFSVersion ($line -replace '^version = "|"$', '')
}

function Build-CarryFSCheckout([string]$Checkout, $Selected, [string]$Payload) {
    New-Item -ItemType Directory $Payload | Out-Null
    Push-Location $Checkout
    try {
        & cargo build --release --locked -p carryfs-core -p carryfs-windows
        if ($LASTEXITCODE -ne 0) { throw 'Local build failed; nothing was installed.' }
        $target = 'target'
        if ($env:CARGO_TARGET_DIR) { $target = $env:CARGO_TARGET_DIR }
        foreach ($file in @('carryfs.exe', 'carryfs-windows.exe')) {
            Copy-Item -LiteralPath (Join-Path $target "release\$file") -Destination $Payload
        }
        Copy-Item -LiteralPath 'windows\packaging\install.ps1' -Destination (Join-Path $Payload 'install-system.ps1')
    } finally { Pop-Location }
    Set-Content -LiteralPath (Join-Path $Payload 'VERSION') -Value $Selected.Text -Encoding Ascii
}

function Invoke-CarryFSElevated([string]$Arguments) {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    $shell = (Get-Process -Id $PID).Path
    if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        $process = Start-Process -FilePath $shell -ArgumentList $Arguments -NoNewWindow -Wait -PassThru
    } else {
        $process = Start-Process -FilePath $shell -Verb RunAs -ArgumentList $Arguments -Wait -PassThru
    }
    return $process.ExitCode
}

function Confirm-CarryFS([string]$Prompt, [switch]$Yes) {
    if ($Yes) { return $true }
    return (Read-Host $Prompt) -match '^(y|yes)$'
}

function Install-CarryFSManager([string]$Payload, [string]$Version) {
    $install = {
        param([string]$Payload, [string]$Version)
        $ErrorActionPreference = 'Stop'
        $target = Join-Path $env:ProgramFiles 'CarryFS Manager'
        $mutex = New-Object Threading.Mutex($false, 'Global\CarryFSManagerInstaller')
        $locked = $false
        try {
            try { $locked = $mutex.WaitOne(0) } catch [Threading.AbandonedMutexException] { $locked = $true }
            if (-not $locked) { throw 'Another CarryFS Manager installation is running.' }
            if (Test-Path $target) {
                if (((Get-Item -LiteralPath $target -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) -or
                    -not (Test-Path (Join-Path $target '.carryfs-installed') -PathType Leaf)) {
                    throw "Manager destination is already in use: $target"
                }
            }
            $stage = Join-Path $env:ProgramFiles ('.CarryFS-Manager-' + [guid]::NewGuid().ToString('N'))
            $ready = Join-Path $stage 'ready'
            $previous = Join-Path $stage 'previous'
            try {
                New-Item -ItemType Directory -Path $stage | Out-Null
                Copy-Item -LiteralPath $Payload -Destination $ready -Recurse
                Set-Content -LiteralPath (Join-Path $ready '.carryfs-installed') -Value $Version -Encoding Ascii
                if (Test-Path $target) { [IO.Directory]::Move($target, $previous) }
                try {
                    [IO.Directory]::Move($ready, $target)
                } catch {
                    if (Test-Path $previous) { [IO.Directory]::Move($previous, $target) }
                    throw
                }
                if (Test-Path $previous) { Remove-Item -LiteralPath $previous -Recurse -Force }
            } finally {
                if ((Test-Path $stage) -and -not (Test-Path $previous)) { Remove-Item -LiteralPath $stage -Recurse -Force }
            }
        } finally {
            if ($locked) { $mutex.ReleaseMutex() }
            $mutex.Dispose()
        }
    }
    $command = "& { $install } '$($Payload.Replace("'", "''"))' '$Version'"
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($command))
    $code = Invoke-CarryFSElevated "-NoProfile -EncodedCommand $encoded"
    if ($code -ne 0) { throw "Manager installation failed with exit code $code. Close CarryFS Manager and retry." }
    Write-Host "Installed CarryFS Manager $Version in $(Join-Path $env:ProgramFiles 'CarryFS Manager')."
}

function Invoke-CarryFSUninstall([switch]$Yes) {
    $target = Join-Path $env:ProgramFiles 'CarryFS'
    $service = Get-CimInstance Win32_Service -Filter "Name='CarryFS'"
    if (-not $service -and -not (Test-Path $target)) { Write-Host 'CarryFS is not installed.'; return }
    $servicePid = 0
    if ($service) { $servicePid = $service.ProcessId }
    $foreground = @(Get-Process -Name carryfs-windows -ErrorAction SilentlyContinue | Where-Object { $_.Id -ne $servicePid })
    if ($foreground.Count) { throw 'A foreground CarryFS adapter is running. Stop it and retry.' }
    Write-Host "Remove CarryFS from $target with its automount service. Mounted CarryFS volumes will be ejected."
    Write-Host 'WinFsp and disk contents will be left alone. Removal requires administrator permission.'
    if (-not (Confirm-CarryFS 'Uninstall? [y/N]' -Yes:$Yes)) { Write-Host 'Uninstall cancelled.'; return }
    $removal = {
        $ErrorActionPreference = 'Stop'
        $service = Get-Service CarryFS -ErrorAction SilentlyContinue
        if ($service) {
            Stop-Service CarryFS
            $service.WaitForStatus([ServiceProcess.ServiceControllerStatus]::Stopped, [TimeSpan]::FromSeconds(60))
            & sc.exe delete CarryFS
            if ($LASTEXITCODE -ne 0) { throw "Service command failed with exit code $LASTEXITCODE." }
        }
        $target = Join-Path $env:ProgramFiles 'CarryFS'
        if (Test-Path $target) { Remove-Item -LiteralPath $target -Recurse -Force }
    }
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($removal.ToString()))
    $code = Invoke-CarryFSElevated "-NoProfile -EncodedCommand $encoded"
    if ($code -ne 0) { throw "Uninstall failed with exit code $code." }
    Write-Host 'Uninstalled CarryFS. WinFsp and disk contents were left alone.'
}

function Invoke-CarryFSInstall([string]$Version, [switch]$Upgrade, [switch]$Local, [switch]$Uninstall, [switch]$Yes, [switch]$Manager) {
    if ($Version -and $Upgrade) { throw '-Version and -Upgrade cannot be combined.' }
    if ($Local -and ($Version -or $Upgrade -or $Uninstall)) { throw '-Local cannot be combined with -Version, -Upgrade, or -Uninstall.' }
    if ($Manager -and ($Local -or $Uninstall)) { throw '-Manager requires a release install.' }
    if ($Uninstall) {
        if ($Version -or $Upgrade) { throw '-Uninstall cannot be combined with -Version or -Upgrade.' }
        Invoke-CarryFSUninstall -Yes:$Yes
        return
    }
    $requested = $null
    if ($Version) { $requested = ConvertTo-CarryFSVersion $Version }
    Test-CarryFSPrerequisites -Local:$Local
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    $target = Join-Path $env:ProgramFiles 'CarryFS'
    $marker = Join-Path $target 'VERSION'
    $installed = $null
    $expected = 'unrecorded'
    $current = $false
    $sameRelease = $false
    if (Test-Path $marker -PathType Leaf) {
        $expected = (Get-Content $marker -Raw).Trim()
        $installed = ConvertTo-CarryFSVersion $expected
    } elseif (Test-Path (Join-Path $target 'carryfs-windows.exe')) {
        if (-not $requested -and -not $Upgrade -and -not $Local) { throw 'This installation has no version record. Select -Version or -Upgrade explicitly.' }
    }
    if ($Local) {
        if (-not $PSScriptRoot) { throw '-Local needs a CarryFS checkout: run .\install.ps1 -Local in the cloned repository.' }
        $selected = Get-CarryFSCheckoutVersion $PSScriptRoot
    } else {
        if ($requested) {
            $selected = $requested
        } else {
            $selected = Select-CarryFSVersion @(Get-CarryFSVersions) $installed -Upgrade:$Upgrade
        }
        $sameRelease = $installed -and (Compare-CarryFSVersion $selected $installed) -eq 0
        if ($installed -and ($sameRelease -or (-not $requested -and (Compare-CarryFSVersion $selected $installed) -lt 0))) {
            Write-Host "CarryFS $($installed.Text) is already current for this selection."
            $current = $true
            $selected = $installed
            if ($Yes -and -not $Manager) { return }
            if ($sameRelease -and -not $Yes) {
                Write-Host 'Eject all CarryFS volumes before reinstalling the adapter.'
                if (Confirm-CarryFS "Reinstall CarryFS $($selected.Text)? [y/N]") { $current = $false }
            }
        }
        if ($Manager -and $selected.Core -lt [version]'0.2.0') { throw "Manager is unavailable for CarryFS $($selected.Text)." }
        $base = "https://github.com/$CarryFSRepository/releases/download/v$($selected.Text)"
    }
    $work = Join-Path ([IO.Path]::GetTempPath()) ('carryfs-install-' + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory $work | Out-Null
    try {
        $payload = Join-Path $work 'payload'
        if ($Local) {
            Build-CarryFSCheckout $PSScriptRoot $selected $payload
            $origin = "Built from $PSScriptRoot."
        } elseif (-not $current) {
            $asset = "carryfs-$($selected.Text)-windows-x86_64.zip"
            Receive-CarryFSPackage $base $asset $work $payload (Get-CarryFSArchiveChecksum $base $asset $work)
            foreach ($file in @('carryfs.exe', 'carryfs-windows.exe', 'install-system.ps1', 'VERSION')) {
                if (-not (Test-Path (Join-Path $payload $file) -PathType Leaf)) { throw "The release package is missing $file." }
            }
            if ((Get-Content (Join-Path $payload 'VERSION') -Raw).Trim() -cne $selected.Text) { throw 'The package version does not match its release tag.' }
            $origin = 'The package is verified.'
        }
        if (-not $current) {
            Write-Host "Install CarryFS $($selected.Text) to $target."
            if ($installed) { Write-Host "Current version: $($installed.Text)." }
            if ($installed -and (Compare-CarryFSVersion $selected $installed) -lt 0) { Write-Host 'This will downgrade CarryFS.' }
            Write-Host "Eject all CarryFS volumes before continuing. $origin System installation requires administrator permission."
            if (-not $sameRelease -and -not (Confirm-CarryFS 'Install? [y/N]' -Yes:$Yes)) { Write-Host 'Installation cancelled.'; return }
        }
        $managerPayload = $null
        if (-not $Local -and (-not $Yes -or $Manager) -and $selected.Core -ge [version]'0.2.0') {
            $asset = "carryfs-manager-$($selected.Text)-windows-x86_64.zip"
            $checksum = Get-CarryFSArchiveChecksum $base $asset $work
            if (-not $checksum -and $Manager) { throw "Manager is unavailable for CarryFS $($selected.Text)." }
            $location = Join-Path $env:ProgramFiles 'CarryFS Manager'
            $managerPrompt = "Also install CarryFS Manager in ${location}? [y/N]"
            $managerReceipt = Join-Path $location '.carryfs-installed'
            $managerConfirmed = $Manager
            if ($checksum -and (Test-Path $managerReceipt -PathType Leaf) -and
                (Get-Content -LiteralPath $managerReceipt -Raw).Trim() -ceq $selected.Text) {
                $managerPrompt = "Reinstall CarryFS Manager $($selected.Text)? [y/N]"
                $managerConfirmed = $Yes
            }
            if ($checksum -and (Confirm-CarryFS $managerPrompt -Yes:$managerConfirmed)) {
                $managerPayload = Join-Path $work 'manager'
                Receive-CarryFSPackage $base $asset $work $managerPayload $checksum
                foreach ($file in @('carryfs-manager.exe', 'carryfs.exe')) {
                    if (-not (Test-Path (Join-Path $managerPayload $file) -PathType Leaf)) { throw "The Manager package is missing $file." }
                }
            }
        }
        if (-not $current) {
            $installer = Join-Path $payload 'install-system.ps1'
            $code = Invoke-CarryFSElevated ('-NoProfile -ExecutionPolicy Bypass -File "{0}" -ExpectedVersion "{1}"' -f $installer, $expected)
            if ($code -ne 0) { throw "System installation failed with exit code $code." }
            Write-Host "Installed CarryFS $($selected.Text)."
        }
        if ($managerPayload) { Install-CarryFSManager $managerPayload $selected.Text }
    } finally { Remove-Item -LiteralPath $work -Recurse -Force }
}

Invoke-CarryFSInstall @PSBoundParameters
