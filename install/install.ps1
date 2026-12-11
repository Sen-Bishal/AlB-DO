# Install albedo on Windows x64.
#
#   irm https://github.com/Sen-Bishal/AlB-DO/releases/latest/download/install.ps1 | iex
#   $env:ALBEDO_VERSION = "v1.1.0-rc.1"; irm .../install.ps1 | iex     # a pre-release
#
# Downloads the Windows zip from the release, checks it against the release's
# SHA256SUMS, refuses on any mismatch, puts albedo.exe in
# %LOCALAPPDATA%\albedo\bin (or $env:ALBEDO_INSTALL) and adds that folder to
# the user PATH. No admin rights, no telemetry. The MSI on the release page
# does the same with an uninstaller.
#
# ALBEDO_VERSION   a release tag (default: the latest full release)
# ALBEDO_INSTALL   where the binary goes
# ALBEDO_BASE_URL  where releases live; for testing against a local server
# ALBEDO_NO_MODIFY_PATH  set to leave the user PATH alone

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$releases = 'https://github.com/Sen-Bishal/AlB-DO/releases'
$version = if ($env:ALBEDO_VERSION) { $env:ALBEDO_VERSION } else { 'latest' }
$base = if ($env:ALBEDO_BASE_URL) { $env:ALBEDO_BASE_URL }
        elseif ($version -eq 'latest') { "$releases/latest/download" }
        else { "$releases/download/$version" }
$dest = if ($env:ALBEDO_INSTALL) { $env:ALBEDO_INSTALL } else { Join-Path $env:LOCALAPPDATA 'albedo\bin' }
$target = 'x86_64-pc-windows-msvc'

function Stop-Install([string]$message) {
    Write-Host "albedo install: error: $message" -ForegroundColor Red
    throw "albedo install failed: $message"
}

if (-not [Environment]::Is64BitOperatingSystem) { Stop-Install "only Windows x64 is built; see $releases" }

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("albedo-install-" + [Guid]::NewGuid())
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    $sums = Join-Path $tmp 'SHA256SUMS'
    try { Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile $sums }
    catch { Stop-Install "could not download $base/SHA256SUMS" }

    $lines = @(Get-Content $sums | Where-Object { $_ -match "-$([regex]::Escape($target))\.zip$" })
    if ($lines.Count -eq 0) { Stop-Install "this release has no build for $target" }
    if ($lines.Count -ne 1) { Stop-Install "this release has multiple builds for $target" }
    $line = $lines[0]
    $want, $file = ($line -split '\s+', 2)
    $file = $file.TrimStart('*').Trim()

    Write-Host "albedo install: downloading $file"
    $zip = Join-Path $tmp $file
    try { Invoke-WebRequest -UseBasicParsing -Uri "$base/$file" -OutFile $zip }
    catch { Stop-Install "could not download $base/$file" }

    $got = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLower()
    if ($got -ne $want.ToLower()) {
        Stop-Install "checksum mismatch for $file (expected $want, got $got); nothing installed"
    }

    Expand-Archive -Path $zip -DestinationPath (Join-Path $tmp 'x') -Force
    $exe = Get-ChildItem -Path (Join-Path $tmp 'x') -Recurse -Filter 'albedo.exe' | Select-Object -First 1
    if (-not $exe) { Stop-Install 'the archive holds no albedo.exe' }

    # Validate the candidate before replacing a working installation. Native
    # process failures do not throw under Windows PowerShell.
    $installed = & $exe.FullName --version
    if ($LASTEXITCODE -ne 0) { Stop-Install "the downloaded binary failed --version (exit $LASTEXITCODE); nothing installed" }
    New-Item -ItemType Directory -Force -Path $dest | Out-Null
    [IO.File]::Copy($exe.FullName, (Join-Path $dest 'albedo.exe'), $true)
    Write-Host "albedo install: installed $installed to $dest\albedo.exe"

    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if ($env:ALBEDO_NO_MODIFY_PATH) {
        Write-Host "albedo install: ALBEDO_NO_MODIFY_PATH set; add $dest to PATH yourself"
    }
    elseif (-not (($userPath -split ';') -contains $dest)) {
        $newPath = if ($userPath) { "$userPath;$dest" } else { $dest }
        [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
        Write-Host "albedo install: added $dest to your user PATH; open a new terminal to use albedo"
    }
}
finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
