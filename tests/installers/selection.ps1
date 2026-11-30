$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$source = Get-Content (Join-Path $root 'install.ps1') -Raw
$source = $source -replace '(?m)^Invoke-CarryFSInstall @PSBoundParameters\r?$', ''
. ([scriptblock]::Create($source))

function Assert($Condition, [string]$Message) {
    if (-not $Condition) { throw $Message }
}
function Must-Fail([scriptblock]$Action, [string]$Message) {
    $failed = $false
    try { & $Action | Out-Null } catch {
        if ($_.Exception.Message -notlike "*$Message*") { throw }
        $failed = $true
    }
    Assert $failed "Expected failure: $Message"
}
function Invoke-RestMethod {
    param($Uri, [switch]$UseBasicParsing, $TimeoutSec)
    Assert ($Uri -eq 'https://carryfs.com/releases.txt') "Unexpected metadata request: $Uri"
    $script:index
}

$script:index = "0.1.9`r`n0.1.10`r`n`r`n1.0.0`r`n"
$versions = @(Get-CarryFSVersions)
Assert ((Select-CarryFSVersion $versions $null).Text -eq '1.0.0') 'Fresh install selected the wrong version'
$installed = ConvertTo-CarryFSVersion '0.1.0'
Assert ((Select-CarryFSVersion $versions $installed).Text -eq '0.1.10') 'Default selection crossed a major version'
Assert ((Select-CarryFSVersion $versions $installed -Upgrade).Text -eq '1.0.0') 'Upgrade did not select the newest major'
Must-Fail { Select-CarryFSVersion @('1.0.0') $installed } 'No published stable release'
# Before 1.0 a minor release starts a new line; after it, a major release does.
$versions = @('0.1.10', '0.2.0', '0.2.1', '1.3.0', '2.0.0')
Assert ((Select-CarryFSVersion $versions $installed).Text -eq '0.1.10') 'Default selection crossed a 0.x minor version'
Assert ((Select-CarryFSVersion $versions (ConvertTo-CarryFSVersion '0.2.0')).Text -eq '0.2.1') 'Default selection left the 0.2 line'
Assert ((Select-CarryFSVersion $versions (ConvertTo-CarryFSVersion '1.0.0')).Text -eq '1.3.0') 'Default selection left major 1'
$script:index = ''
Must-Fail { Select-CarryFSVersion @(Get-CarryFSVersions) $null } 'No published stable release'
foreach ($invalid in @('<html>unavailable</html>', '0.1.1-rc.1', 'v0.1.1', '01.1.1', ' 0.1.1')) {
    $script:index = "0.1.10`n$invalid`n"
    Must-Fail { Get-CarryFSVersions } 'Invalid release index'
}
'PowerShell release-index selection checks passed.'

# Use real ZIP extraction and Manager placement with an isolated Program Files.
$fixture = Join-Path ([IO.Path]::GetTempPath()) ('carryfs-manager-test-' + [guid]::NewGuid().ToString('N'))
$programFiles = $env:ProgramFiles
function Test-CarryFSPrerequisites([switch]$Local) {}
function Save-CarryFSDownload([string]$Uri, [string]$Path) {
    $name = ($Uri -split '/')[-1]
    $script:downloads += $name
    Copy-Item -LiteralPath (Join-Path $fixture $name) -Destination $Path
}
function Confirm-CarryFS([string]$Prompt, [switch]$Yes) {
    if ($Yes) { return $true }
    $script:prompts += $Prompt
    if ($Prompt -eq 'Reinstall CarryFS 0.2.0? [y/N]') { return $script:adapterAnswer }
    return $script:answer
}
function Invoke-CarryFSElevated([string]$Arguments) {
    if ($Arguments -match ' -File ".*install-system\.ps1" -ExpectedVersion "0\.2\.0"$') {
        $script:adapterInstalls++
        return 0
    }
    if ($Arguments -notmatch '^-NoProfile -EncodedCommand (.+)$') { throw 'Unexpected elevated command.' }
    $command = [Text.Encoding]::Unicode.GetString([Convert]::FromBase64String($Matches[1]))
    & ([scriptblock]::Create($command))
    return 0
}
try {
    $env:ProgramFiles = Join-Path $fixture 'Program Files'
    $adapter = Join-Path $env:ProgramFiles 'CarryFS'
    $target = Join-Path $env:ProgramFiles 'CarryFS Manager'
    $inputFiles = Join-Path $fixture 'input'
    New-Item -ItemType Directory -Path $adapter, $inputFiles | Out-Null
    Set-Content -LiteralPath (Join-Path $adapter 'VERSION') -Value '0.2.0' -Encoding Ascii
    Set-Content -LiteralPath (Join-Path $inputFiles 'carryfs.exe') -Value 'companion' -Encoding Ascii
    Set-Content -LiteralPath (Join-Path $inputFiles 'carryfs-manager.exe') -Value 'manager' -Encoding Ascii
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $asset = 'carryfs-manager-0.2.0-windows-x86_64.zip'
    $archive = Join-Path $fixture $asset
    $checksums = Join-Path $fixture 'SHA256SUMS'
    [IO.Compression.ZipFile]::CreateFromDirectory($inputFiles, $archive)
    $hash = (Get-FileHash $archive -Algorithm SHA256).Hash
    Set-Content -LiteralPath $checksums -Value "$hash  $asset" -Encoding Ascii

    $script:downloads = @()
    $script:prompts = @()
    $script:adapterAnswer = $false
    $script:adapterInstalls = 0
    Invoke-CarryFSInstall -Version '0.2.0' -Yes
    Assert ($script:downloads.Count -eq 0) 'Unattended install downloaded Manager without an opt-in'
    $script:answer = $false
    Invoke-CarryFSInstall -Version '0.2.0'
    Assert ($script:prompts -contains 'Reinstall CarryFS 0.2.0? [y/N]') 'Current adapter did not offer a reinstall'
    Assert ($script:prompts -like 'Also install CarryFS Manager*') 'Current adapter did not offer Manager'
    Assert ($script:downloads -notcontains $asset) 'Declining the prompt downloaded Manager'

    $script:answer = $true
    Invoke-CarryFSInstall -Version '0.2.0'
    Assert (Test-Path (Join-Path $target 'carryfs-manager.exe') -PathType Leaf) 'Manager was not installed'
    Assert (Test-Path (Join-Path $target 'carryfs.exe') -PathType Leaf) 'Manager companion was not installed'
    Assert ($script:adapterInstalls -eq 0) 'Installing Manager should honor the declined adapter reinstall'

    $adapterAsset = 'carryfs-0.2.0-windows-x86_64.zip'
    $adapterFiles = Join-Path $fixture 'adapter-input'
    New-Item -ItemType Directory -Path $adapterFiles | Out-Null
    foreach ($file in @('carryfs.exe', 'carryfs-windows.exe', 'install-system.ps1', 'VERSION')) {
        Set-Content -LiteralPath (Join-Path $adapterFiles $file) -Value '0.2.0' -Encoding Ascii
    }
    $adapterZip = Join-Path $fixture $adapterAsset
    [IO.Compression.ZipFile]::CreateFromDirectory($adapterFiles, $adapterZip)
    Add-Content -LiteralPath $checksums -Value "$((Get-FileHash $adapterZip -Algorithm SHA256).Hash)  $adapterAsset" -Encoding Ascii
    $script:adapterAnswer = $true
    $script:answer = $false
    $script:downloads = @()
    Invoke-CarryFSInstall -Version '0.2.0' -Manager
    Assert ($script:prompts -contains 'Reinstall CarryFS Manager 0.2.0? [y/N]') 'Current Manager did not offer a reinstall'
    Assert ($script:adapterInstalls -eq 1) 'Accepted adapter reinstall did not run'
    Assert ($script:downloads -notcontains $asset) 'Declining a Manager reinstall downloaded Manager'

    Set-Content -LiteralPath $checksums -Value "$(('0' * 64))  $asset" -Encoding Ascii
    Must-Fail { Invoke-CarryFSInstall -Version '0.2.0' -Manager -Yes } 'Checksum mismatch'
    Assert ((Get-Content -LiteralPath (Join-Path $target '.carryfs-installed')).Trim() -eq '0.2.0') 'Failed download disturbed Manager'
} finally {
    $env:ProgramFiles = $programFiles
    if (Test-Path $fixture) { Remove-Item -LiteralPath $fixture -Recurse -Force }
}
'PowerShell Manager installation checks passed.'
