<#
.SYNOPSIS
  Install or upgrade the VexDesk Windows viewer with winget, from a GitHub release.

.DESCRIPTION
  Downloads vexdesk-<version>-x86_64-windows.msi from the repo's win-v<version>
  release, writes a winget manifest for it (type wix, per machine) and runs
  `winget install --manifest`. The MSI adds the Start menu and desktop
  shortcuts and asks once for admin rights. Run it again with a newer
  -Version to upgrade.

  vexdesk.exe is not signed, and Defender may quarantine it. -DefenderExclusion
  has the MSI add a Defender exclusion for its install folder (the silent
  install never shows the MSI's checkbox for it). Uninstalling removes it.

  Releases up to 0.3.0 installed per user; that copy is uninstalled first,
  as an MSI cannot upgrade across the two.

  Earlier versions of this script installed the zip as a winget portable
  package; that copy is uninstalled first, so only the MSI's is left.

  winget only installs from a local manifest after this is run once in an
  elevated terminal:  winget settings --enable LocalManifestFiles

.EXAMPLE
  .\scripts\winget-install.ps1              # the latest release
  .\scripts\winget-install.ps1 -Version 0.2.0
  .\scripts\winget-install.ps1 -DefenderExclusion
#>
param(
    [string]$Version,
    [string]$Repo = 'VictoryTek/vexdesk',
    # Hash this local MSI instead of downloading the release's (for testing;
    # the manifest still names the release URL).
    [string]$MsiFile,
    # Write and validate the manifest, but do not install.
    [switch]$ManifestOnly,
    # Pass DEFENDER_EXCLUSION=1 to the MSI.
    [switch]$DefenderExclusion
)
$ErrorActionPreference = 'Stop'

$settings = winget settings export | ConvertFrom-Json
if (-not $ManifestOnly -and -not $settings.adminSettings.LocalManifestFiles) {
    Write-Error "winget has local manifests turned off. In an ELEVATED terminal run: winget settings --enable LocalManifestFiles"
}

if (-not $Version -and $MsiFile) {
    Write-Error "-MsiFile needs -Version"
}
if (-not $Version) {
    # The fork's viewer releases are tagged win-v<version>; its other releases
    # (upstream-style v* tags) are not ours to install.
    $releases = Invoke-RestMethod "https://api.github.com/repos/$Repo/releases?per_page=30"
    $latest = $releases | Where-Object { $_.tag_name -like 'win-v*' -and -not $_.draft -and -not $_.prerelease } | Select-Object -First 1
    if (-not $latest) {
        Write-Error "no win-v* release in $Repo yet"
    }
    $Version = $latest.tag_name -replace '^win-v', ''
}
$msiName = "vexdesk-$Version-x86_64-windows.msi"
# Releases up to 0.3.0 are per-user MSIs with no Defender option.
$perUser = [version]$Version -le [version]'0.3.0'
if ($perUser -and $DefenderExclusion) {
    Write-Error "-DefenderExclusion needs a release after 0.3.0"
}
$scope = if ($perUser) { "Scope: user" } else { "Scope: machine`nElevationRequirement: elevatesSelf" }
$url = "https://github.com/$Repo/releases/download/win-v$Version/$msiName"

# winget reads every file in the manifest folder as a manifest, so the MSI
# goes beside it, not in it.
$work = Join-Path ([IO.Path]::GetTempPath()) "vexdesk-winget-$Version"
$manifests = Join-Path $work 'manifest'
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory $manifests | Out-Null

if ($MsiFile) {
    $msi = $MsiFile
} else {
    $msi = Join-Path $work $msiName
    Write-Host "Downloading $url"
    Invoke-WebRequest $url -OutFile $msi
}
$sha = (Get-FileHash $msi -Algorithm SHA256).Hash

$id = 'VictoryTek.VexDesk'
$schema = '1.6.0'
Set-Content (Join-Path $manifests "$id.yaml") -Encoding utf8 @"
PackageIdentifier: $id
PackageVersion: $Version
DefaultLocale: en-US
ManifestType: version
ManifestVersion: $schema
"@
Set-Content (Join-Path $manifests "$id.locale.en-US.yaml") -Encoding utf8 @"
PackageIdentifier: $id
PackageVersion: $Version
PackageLocale: en-US
Publisher: VictoryTek
PackageName: VexDesk
ShortDescription: Native Windows viewer for gliff-server remote desktops
License: MIT
Moniker: vexdesk
ManifestType: defaultLocale
ManifestVersion: $schema
"@
# The UpgradeCode is the one in packaging/windows/vexdesk.wxs.
$upgradeCode = '{DD4FDBAE-F7CA-4F91-9185-88F92AE456E3}'
Set-Content (Join-Path $manifests "$id.installer.yaml") -Encoding utf8 @"
PackageIdentifier: $id
PackageVersion: $Version
InstallerType: wix
$scope
AppsAndFeaturesEntries:
- UpgradeCode: '$upgradeCode'
Installers:
- Architecture: x64
  InstallerUrl: $url
  InstallerSha256: $sha
ManifestType: installer
ManifestVersion: $schema
"@

if ($ManifestOnly) {
    winget validate --manifest $manifests
    Write-Host "Manifest in $manifests"
    exit $LASTEXITCODE
}

# A portable install from an earlier version of this script.
$uninstall = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall'
Get-ChildItem $uninstall -ErrorAction SilentlyContinue | Where-Object {
    $_.GetValue('WinGetPackageIdentifier') -eq $id -and $_.GetValue('WinGetInstallerType') -eq 'portable'
} | ForEach-Object {
    Write-Host "Removing the portable VexDesk winget installed earlier"
    winget uninstall --product-code $_.PSChildName --silent --accept-source-agreements --disable-interactivity
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

# Remove a per-user MSI install from a release up to 0.3.0.
$installer = New-Object -ComObject WindowsInstaller.Installer
$t = $installer.GetType()
foreach ($code in $t.InvokeMember('RelatedProducts', 'GetProperty', $null, $installer, @($upgradeCode))) {
    if (-not $perUser -and $t.InvokeMember('ProductInfo', 'GetProperty', $null, $installer, @($code, 'AssignmentType')) -eq '0') {
        Write-Host "Removing the per-user VexDesk an earlier release installed"
        $p = Start-Process msiexec -ArgumentList '/x', $code, '/qn' -Wait -PassThru
        if ($p.ExitCode -ne 0) { exit $p.ExitCode }
    }
}

$custom = if ($DefenderExclusion) { @('--custom', 'DEFENDER_EXCLUSION=1') } else { @() }
winget install --manifest $manifests --accept-source-agreements --disable-interactivity @custom
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Write-Host "Installed. Start VexDesk from the Start menu or the desktop."
