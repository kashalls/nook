# Install nookctl on Windows:
#   irm https://raw.githubusercontent.com/kashalls/nook/main/docs/install.ps1 | iex
# Environment:
#   NOOK_VERSION      a version such as 0.3.0 (default: the latest release, or
#                     the latest pre-release while there is no release)
#   NOOK_INSTALL_DIR  where to put it (default: %LOCALAPPDATA%\Programs\nookctl)

# A block of its own, so that nothing is left behind in the shell that runs it.
& {
    $ErrorActionPreference = 'Stop'
    # Windows PowerShell draws its progress bar so often that downloads crawl.
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $repo = 'https://github.com/kashalls/nook'
    $dir = if ($env:NOOK_INSTALL_DIR) { $env:NOOK_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\nookctl' }
    # An x64 PowerShell on an Arm PC says AMD64, so ask for the machine's own.
    $machine = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment').PROCESSOR_ARCHITECTURE
    $arch = switch ($machine) {
        'AMD64' { 'x86_64' }
        'ARM64' { 'aarch64' }
        default { throw "nookctl wasn't installed: there is no build for $machine" }
    }
    $name = "nookctl-$arch-pc-windows-msvc"

    if ($env:NOOK_VERSION) {
        $from = "$repo/releases/download/v$($env:NOOK_VERSION -replace '^v', '')"
    } else {
        $from = "$repo/releases/latest/download"
        try {
            Invoke-WebRequest -UseBasicParsing -Method Head "$from/$name.zip" | Out-Null
        } catch {
            # The feed, newest first, because the API answers only 60 times an hour.
            $feed = (Invoke-WebRequest -UseBasicParsing "$repo/releases.atom").Content
            if ($feed -isnot [string]) { $feed = [Text.Encoding]::UTF8.GetString($feed) }
            if ($feed -notmatch '/releases/tag/(v[^"]+)"') {
                throw "nookctl wasn't installed: couldn't find the latest version. Set NOOK_VERSION"
            }
            $from = "$repo/releases/download/$($Matches[1])"
        }
    }
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid())
    New-Item -ItemType Directory $tmp | Out-Null
    try {
        Write-Host "Downloading $from/$name.zip"
        Invoke-WebRequest -UseBasicParsing "$from/$name.zip" -OutFile "$tmp\$name.zip"
        Invoke-WebRequest -UseBasicParsing "$from/SHA256SUMS.binaries" -OutFile "$tmp\sums"
        $want = Get-Content "$tmp\sums" | ForEach-Object { , ($_ -split '\s+') } | Where-Object { $_[1] -eq "$name.zip" } | ForEach-Object { $_[0] }
        if (-not $want -or (Get-FileHash -Algorithm SHA256 "$tmp\$name.zip").Hash -ne $want) {
            throw "nookctl wasn't installed: the checksum is wrong"
        }
        Expand-Archive "$tmp\$name.zip" $tmp
        New-Item -ItemType Directory -Force $dir | Out-Null
        Copy-Item -Force "$tmp\$name\nookctl.exe" "$dir\nookctl.exe"
    } finally {
        Remove-Item -Recurse -Force $tmp
    }
    Write-Host "Installed $(& "$dir\nookctl.exe" --version) as $dir\nookctl.exe"

    $path = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (($path -split ';') -notcontains $dir) {
        [Environment]::SetEnvironmentVariable('Path', (@($path -split ';' | Where-Object { $_ }) + $dir) -join ';', 'User')
        Write-Host "Added $dir to your PATH. New terminals find it there."
    }
    if (($env:Path -split ';') -notcontains $dir) { $env:Path += ";$dir" }
}
