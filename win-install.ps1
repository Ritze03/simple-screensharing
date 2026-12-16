<#
.SYNOPSIS
  Installs, updates or removes simple-screensharing on Windows by building it from source.
  No admin rights needed (one optional step, the Visual C++ runtime, may ask for them).

.DESCRIPTION
  Install or update (the same command):
      irm https://raw.githubusercontent.com/Ritze03/simple-screensharing/master/win-install.ps1 | iex
  Another branch (for testing):
      & ([scriptblock]::Create((irm https://raw.githubusercontent.com/Ritze03/simple-screensharing/dev/win-install.ps1))) -Branch dev
  Uninstall (also deletes the build tools):
      & ([scriptblock]::Create((irm https://raw.githubusercontent.com/Ritze03/simple-screensharing/master/win-install.ps1))) -Remove

  What it does: finds the newest commit of the branch on GitHub, downloads that source as a zip, sets up a
  small private build toolchain in %LOCALAPPDATA%\simple-screensharing-build (Rust, a portable MinGW-w64
  compiler, the official GStreamer runtime; your PATH and any Rust you already have are not touched),
  builds the app, and installs it to %LOCALAPPDATA%\Programs\simple-screensharing. The old version stays
  until the new one is complete, so a failed update leaves a working app. Settings
  (%APPDATA%\simple-screensharing) are never touched.

  "Up to date": the installed build already contains the branch's newest commit that changes what the app
  is built from (client/, protocol/, framegen/, third_party/, Cargo.toml, Cargo.lock). A docs-only commit
  does not trigger a rebuild. Format and rules: superdoc/features/windows.md.

  Parameters for the app's own update button (the app copies this script to a temp folder first):
    -WaitForPid N     wait (up to -WaitTimeoutSec, default 60) until process N has exited
    -Restart          start the app again afterwards (the previous version again if the update failed)
    -NoPause          do not wait for Enter after an error (with -WaitForPid the window otherwise stays
                      open so the message can be read)
    -CheckOnly        only say whether an update is available (exit code 0 = up to date, 10 = update)
  Test seams: -ApiBase, -CodeloadBase, -InstallDir, -ToolsDir, -StartMenuDir, -DesktopDir, and the
  environment variable SSS_TEST_FAKE_BUILD=1 (skips toolchain and compiler, installs a stand-in exe).
#>
param(
  [switch]$Remove,
  [string]$Branch = "",
  [int]$WaitForPid = 0,
  [int]$WaitTimeoutSec = 60,
  [switch]$Restart,
  [switch]$NoPause,
  [switch]$CheckOnly,
  [string]$ApiBase = "https://api.github.com",
  [string]$CodeloadBase = "https://codeload.github.com",
  [string]$InstallDir = "",
  [string]$ToolsDir = "",
  [string]$StartMenuDir = "",
  [string]$DesktopDir = ""
)

function Invoke-SssInstall {
  param($Remove, $Branch, $WaitForPid, $WaitTimeoutSec, $Restart, $NoPause, $CheckOnly, $ApiBase, $CodeloadBase, $InstallDir, $ToolsDir, $StartMenuDir, $DesktopDir)
  $ErrorActionPreference = "Stop"      # function scope only: the caller's preferences stay as they were
  $ProgressPreference = "SilentlyContinue"
  $isWin = ($env:OS -eq "Windows_NT")
  $fake = [bool]$env:SSS_TEST_FAKE_BUILD

  # ---- pinned inputs (all official sources; every download is checked against its SHA-256) ----
  $Repo = "Ritze03/simple-screensharing"
  $RustVersion = "1.96.1"
  $Rustup = @{ Url = "https://static.rust-lang.org/rustup/archive/1.28.2/x86_64-pc-windows-gnu/rustup-init.exe"; Sha = "ccbfd951d8024856043b3a0c3903a59f39937bce8d3074768b0d3da55f21e817"; Name = "rustup-init.exe" }
  $Mingw = @{ Url = "https://github.com/brechtsanders/winlibs_mingw/releases/download/16.2.0posix-23.1.3-14.0.0-ucrt-r3/winlibs-x86_64-posix-seh-gcc-16.2.0-mingw-w64ucrt-14.0.0-r3.7z"; Sha = "db014a73b71907c6c778fd1c938056cddcae9023f89f8dfff7783d9e45baf975"; Name = "winlibs-gcc-16.2.0-ucrt-r3.7z" }
  $SevenZip = @{ Url = "https://github.com/ip7z/7zip/releases/download/26.06/7zr.exe"; Sha = "e80db2dad715a6c5adabe292d31ed54e11f4e9b99ca349827b50573b175891bc"; Name = "7zr.exe" }
  $Gst = @{ Url = "https://gstreamer.freedesktop.org/data/pkg/windows/1.26.9/msvc/gstreamer-1.0-msvc-x86_64-1.26.9.msi"; Sha = "ef56a1e9077c6cadcf8384369d1e435a0f3bc0d5a26594773256cffe79f40ecb"; Name = "gstreamer-1.0-msvc-x86_64-1.26.9.msi" }
  $BuildPaths = @("client/", "protocol/", "framegen/", "third_party/")
  $BuildFiles = @("Cargo.toml", "Cargo.lock")
  # gst libraries the exe links against (the DLL file is NAME-0.dll; the linker wants libNAME.dll)
  $GstLibs = @{ "GSTREAMER_1_0" = "gstreamer-1.0"; "GSTREAMER_BASE_1_0" = "gstbase-1.0"; "GSTREAMER_APP_1_0" = "gstapp-1.0"; "GSTREAMER_VIDEO_1_0" = "gstvideo-1.0"; "GSTREAMER_ALLOCATORS_1_0" = "gstallocators-1.0"; "GLIB_2_0" = "glib-2.0"; "GOBJECT_2_0" = "gobject-2.0"; "GIO_2_0" = "gio-2.0"; "GMODULE_2_0" = "gmodule-2.0" }

  $AppName = "simple-screensharing"
  $ExeName = "simple-screensharing-client.exe"
  if (-not $InstallDir) { $InstallDir = Join-Path $env:LOCALAPPDATA "Programs\$AppName" }
  # The build tools (MinGW ld/gcc, strip, objdump) are not safe with a space or a non-ASCII letter in their folder
  # (a real Wine build failed on both: `ld: cannot find Z:/.../John`, and a wrong code page for "J<o-umlaut>rg"), and both are
  # common in user names. So the tools live in an ASCII path without spaces: LOCALAPPDATA if it is one, else ProgramData (any
  # user may create a folder there), else the system drive. -Remove cleans every candidate.
  $toolsCandidates = @()
  foreach ($b in @($env:LOCALAPPDATA, $env:ProgramData, $env:SystemDrive)) { if ($b) { $toolsCandidates += (Join-Path $b "$AppName-build") } }
  if (-not $ToolsDir) {
    $ToolsDir = $toolsCandidates[0]
    foreach ($c in $toolsCandidates) { if ($c -and $c -cmatch '^[\x21-\x7E]+$') { $ToolsDir = $c; break } }
  } else { $toolsCandidates = @($ToolsDir) }
  $InstallDir = $InstallDir.TrimEnd("\", "/"); $ToolsDir = $ToolsDir.TrimEnd("\", "/")
  if (-not $StartMenuDir) { $StartMenuDir = [Environment]::GetFolderPath("Programs") }
  if (-not $DesktopDir) { $DesktopDir = [Environment]::GetFolderPath("DesktopDirectory") }
  $startLnk = Join-Path $StartMenuDir "Simple Screensharing.lnk"
  $deskLnk = Join-Path $DesktopDir "Simple Screensharing.lnk"
  $oldStartLnk = Join-Path $StartMenuDir "$AppName.lnk"      # the names of the first version of this script
  $oldDeskLnk = Join-Path $DesktopDir "$AppName.lnk"
  $newDir = "$InstallDir.new"; $oldDir = "$InstallDir.old"
  $exe = Join-Path $InstallDir $ExeName
  $infoFile = Join-Path $InstallDir "install.json"
  $dl = Join-Path $ToolsDir "downloads"
  $srcDir = Join-Path $ToolsDir "src"
  $targetDir = Join-Path $ToolsDir "target"
  $mingwDir = Join-Path $ToolsDir "mingw64"
  $rustupHome = Join-Path $ToolsDir "rustup"
  $cargoHome = Join-Path $ToolsDir "cargo"
  $gstDir = Join-Path $ToolsDir "gstreamer"          # reduced runtime: bundle\ (what ships) and lib\ (link stubs)
  $oldTls = [Net.ServicePointManager]::SecurityProtocol
  $oldLoc = (Get-Location).Path
  $oldCwd = [Environment]::CurrentDirectory
  $work = Join-Path ([IO.Path]::GetTempPath()) ("sss-install-" + [Guid]::NewGuid().ToString("N"))
  $swapped = $false
  $savedEnv = @{}

  function Say($m) { Write-Host $m }
  function Test-Under($path, $dir) { $p = [IO.Path]::GetFullPath($path); $d = [IO.Path]::GetFullPath($dir).TrimEnd("\", "/"); return ($p -eq $d -or $p.StartsWith($d + [IO.Path]::DirectorySeparatorChar) -or $p.StartsWith($d + "/")) }
  function Set-Env($name, $value) {
    if (-not $savedEnv.ContainsKey($name)) { $savedEnv[$name] = [Environment]::GetEnvironmentVariable($name, "Process") }
    [Environment]::SetEnvironmentVariable($name, $value, "Process")
  }
  function New-Lnk($lnk, $target, $dir) {
    New-Item -ItemType Directory -Force (Split-Path $lnk) | Out-Null
    if ($isWin) {
      $s = (New-Object -ComObject WScript.Shell).CreateShortcut($lnk)
      $s.TargetPath = $target; $s.WorkingDirectory = $dir; $s.IconLocation = "$target,0"; $s.Description = "Simple Screensharing"; $s.Save()
    } else { Set-Content -Path $lnk -Value $target }   # test stand-in off Windows
  }
  # Start Menu always; Desktop only on the first install (a deleted one stays deleted) or to rename one with the old name.
  function Update-Shortcuts($first) {
    New-Lnk $startLnk $exe $InstallDir
    if ($first -or (Test-Path $oldDeskLnk)) { New-Lnk $deskLnk $exe $InstallDir }
    foreach ($l in @($oldStartLnk, $oldDeskLnk)) { if (Test-Path $l) { Remove-Item -Force $l } }
  }
  function Get-Running {
    $list = @()
    foreach ($p in (Get-Process -ErrorAction SilentlyContinue)) {
      try { $pp = $p.Path } catch { $pp = $null }
      if ($pp -and (Test-Under $pp $InstallDir)) { $list += $p }
    }
    return $list
  }
  function Start-App($why) { if (Test-Path $exe) { Say $why; Start-Process -FilePath $exe -WorkingDirectory $InstallDir } }
  function Get-Json($url) {
    try { return Invoke-RestMethod -UseBasicParsing -Uri $url -Headers @{ "User-Agent" = "simple-screensharing-installer"; "Accept" = "application/vnd.github+json" } }
    catch { $code = 0; try { $code = [int]$_.Exception.Response.StatusCode } catch { }; $e = New-Object System.Exception("GitHub answered '$url' with an error: $($_.Exception.Message)"); $e.Data["code"] = $code; throw $e }
  }
  function Get-Text($url, $accept) {
    $r = Invoke-WebRequest -UseBasicParsing -Uri $url -Headers @{ "User-Agent" = "simple-screensharing-installer"; "Accept" = $accept }
    $c = $r.Content; if ($c -is [byte[]]) { $c = [Text.Encoding]::ASCII.GetString($c) }
    return ([string]$c).Trim()
  }
  function Get-Sha($file) { return (Get-FileHash -Algorithm SHA256 -Path $file).Hash.ToLower() }

  # Download with resume and retries (gstreamer.freedesktop.org is sometimes slow or flaky), progress, optional SHA-256.
  function Get-File($url, $out, $sha, $label) {
    if ((Test-Path $out) -and $sha -and ((Get-Sha $out) -eq $sha)) { return }
    New-Item -ItemType Directory -Force (Split-Path $out) | Out-Null
    $part = "$out.part"
    for ($try = 1; $try -le 8; $try++) {
      try {
        $have = 0; if (Test-Path $part) { $have = (Get-Item $part).Length }
        $req = [Net.HttpWebRequest]::Create($url)
        $req.UserAgent = "simple-screensharing-installer"; $req.AllowAutoRedirect = $true; $req.Timeout = 60000; $req.ReadWriteTimeout = 60000
        if ($have -gt 0) { $req.AddRange([long]$have) }
        $resp = $req.GetResponse()
        $total = $resp.ContentLength
        $mode = "Append"
        if ($have -gt 0 -and [int]$resp.StatusCode -ne 206) { $mode = "Create"; $have = 0 }   # server ignored the range
        if ($total -gt 0) { $total += $have }
        $fs = New-Object IO.FileStream($part, [IO.FileMode]::$mode, [IO.FileAccess]::Write)
        try {
          $st = $resp.GetResponseStream(); $buf = New-Object byte[] 262144; $got = $have; $last = -1
          while (($n = $st.Read($buf, 0, $buf.Length)) -gt 0) {
            $fs.Write($buf, 0, $n); $got += $n
            if ($total -gt 0) { $pct = [int](100 * $got / $total); if ($pct -ge $last + 10) { $last = $pct - ($pct % 10); Say ("  {0}: {1}% ({2} of {3} MB)" -f $label, $pct, [int]($got / 1MB), [int]($total / 1MB)) } }
          }
        } finally { $fs.Close(); $resp.Close() }
        if ($total -gt 0 -and (Get-Item $part).Length -lt $total) { throw "connection closed early" }
        break
      } catch {
        $code = 0; try { $code = [int]$_.Exception.InnerException.Response.StatusCode } catch { }
        if ($code -ge 400 -and $code -lt 500 -and $code -ne 408 -and $code -ne 429) { throw "Download of $label failed: the server answered $code. Nothing was changed." }
        if ($try -eq 8) { throw "Download of $label failed after 8 tries ($($_.Exception.Message)). Run the command again to continue." }
        Say "  ${label}: $($_.Exception.Message); retrying ($try of 8)..."; Start-Sleep -Seconds (2 * $try)
      }
    }
    if ($sha) {
      $got = Get-Sha $part
      if ($got -ne $sha) { Remove-Item -Force $part; throw "$label is damaged or was changed (SHA-256 $got, expected $sha). Nothing was installed." }
    }
    Move-Item -Force $part $out
  }
  # Run a program, showing its output; returns the exit code.
  function Invoke-Tool($file, $argList, $dir) {
    $a = @{ FilePath = $file; ArgumentList = $argList; Wait = $true; PassThru = $true; NoNewWindow = $true }
    if ($dir) { $a["WorkingDirectory"] = $dir }
    $p = Start-Process @a
    return $p.ExitCode
  }
  function Get-Imports($file, $objdump) {
    $lines = & $objdump -p $file 2>$null
    $names = @()
    foreach ($l in $lines) { if ($l -match "DLL Name:\s*(\S+)") { $names += $Matches[1] } }
    return $names
  }
  function Get-FreeGB($path) {
    try { $root = [IO.Path]::GetPathRoot([IO.Path]::GetFullPath($path)); return ([IO.DriveInfo]$root).AvailableFreeSpace / 1GB } catch { return 1000 }
  }

  # ---- toolchain: each piece is installed once and then reused ----
  function Ensure-Tools {
    $stamp = Join-Path $ToolsDir "tools.stamp"
    New-Item -ItemType Directory -Force $dl | Out-Null
    $z = Join-Path $dl $SevenZip.Name
    if (-not (Test-Path (Join-Path $mingwDir "bin\gcc.exe"))) {
      Say "Setting up the compiler (MinGW-w64, about 110 MB download)..."
      Get-File $SevenZip.Url $z $SevenZip.Sha "7-Zip"
      $arc = Join-Path $dl $Mingw.Name
      Get-File $Mingw.Url $arc $Mingw.Sha "MinGW-w64"
      $tmp = Join-Path $ToolsDir "mingw.tmp"; if (Test-Path $tmp) { Remove-Item -Recurse -Force $tmp }
      Say "  unpacking the compiler..."
      $rc = Invoke-Tool $z @("x", "-y", "-o`"$tmp`"", "`"$arc`"") $null
      if ($rc -ne 0 -or -not (Test-Path (Join-Path $tmp "mingw64\bin\gcc.exe"))) { throw "Could not unpack the compiler (7-Zip exit code $rc)." }
      Move-Item (Join-Path $tmp "mingw64") $mingwDir; Remove-Item -Recurse -Force $tmp
      Remove-Item -Force $arc
    }
    $rustStamp = Join-Path $rustupHome "sss-rust-$RustVersion.stamp"
    if (-not (Test-Path $rustStamp)) {
      Say "Setting up Rust $RustVersion (about 140 MB download)..."
      $ri = Join-Path $dl $Rustup.Name
      Get-File $Rustup.Url $ri $Rustup.Sha "rustup"
      Set-Env "RUSTUP_HOME" $rustupHome; Set-Env "CARGO_HOME" $cargoHome
      $rc = Invoke-Tool $ri @("-y", "--no-modify-path", "--profile", "minimal", "--default-host", "x86_64-pc-windows-gnu", "--default-toolchain", $RustVersion) $null
      if ($rc -ne 0) { throw "The Rust installer failed (exit code $rc)." }
      Set-Content -Path $rustStamp -Value $RustVersion
    }
  }

  # The GStreamer runtime: unpacked without admin rights (an "administrative install" of the MSI into a
  # folder), cut down to the DLL closure of the plugins in windows-plugins.txt, then thrown away.
  function Ensure-Gst($pluginsTxt) {
    $objdump = Join-Path $mingwDir "bin\objdump.exe"
    $want = (Get-Sha $pluginsTxt) + "|" + $Gst.Sha
    $stamp = Join-Path $gstDir "gst.stamp"
    if ((Test-Path $stamp) -and ((Get-Content $stamp -Raw).Trim() -eq $want)) { return }
    $msi = Join-Path $dl $Gst.Name
    Say "Setting up GStreamer (about 90 MB download)..."
    Get-File $Gst.Url $msi $Gst.Sha "GStreamer"
    $full = Join-Path $ToolsDir "gst-full"; if (Test-Path $full) { Remove-Item -Recurse -Force $full }
    New-Item -ItemType Directory -Force $full | Out-Null
    Say "  unpacking GStreamer (this takes a minute)..."
    $rc = Invoke-Tool "msiexec.exe" @("/a", "`"$msi`"", "/qn", "ADDLOCAL=ALL", "TARGETDIR=`"$full`"") $null
    $core = Get-ChildItem -Path $full -Recurse -Filter "gstreamer-1.0-0.dll" -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $core) { throw "Could not unpack GStreamer (msiexec exit code $rc). If Windows asked for permission and you said no, run again and allow it." }
    $root = Split-Path $core.DirectoryName       # <root>\bin\gstreamer-1.0-0.dll
    $rbin = Join-Path $root "bin"
    $plugins = Get-Content $pluginsTxt | ForEach-Object { ($_ -replace "#.*", "").Trim() } | Where-Object { $_ }
    $bundle = Join-Path $gstDir "bundle.tmp"; $lib = Join-Path $gstDir "lib.tmp"
    foreach ($d in @($bundle, $lib)) { if (Test-Path $d) { Remove-Item -Recurse -Force $d } }
    New-Item -ItemType Directory -Force (Join-Path $bundle "gst-plugins"), $lib | Out-Null
    $queue = New-Object System.Collections.Queue; $have = @{}
    foreach ($p in $plugins) {
      $f = Join-Path $root "lib\gstreamer-1.0\gst$p.dll"
      if (-not (Test-Path $f)) { throw "GStreamer plugin gst$p.dll (windows-plugins.txt) is not in the GStreamer runtime." }
      Copy-Item $f (Join-Path $bundle "gst-plugins"); $queue.Enqueue($f)
    }
    $scanner = Join-Path $root "libexec\gstreamer-1.0\gst-plugin-scanner.exe"
    Copy-Item $scanner $bundle; $queue.Enqueue($scanner)
    foreach ($n in $GstLibs.Values) {        # what the exe links against
      $f = Join-Path $rbin "$n-0.dll"
      if (Test-Path $f) { Copy-Item $f (Join-Path $lib "lib$n.dll"); $queue.Enqueue($f) }
    }
    while ($queue.Count -gt 0) {
      $f = $queue.Dequeue()
      foreach ($d in (Get-Imports $f $objdump)) {
        $k = $d.ToLower(); if ($have.ContainsKey($k)) { continue }
        $src = Join-Path $rbin $d
        if (Test-Path $src) { $have[$k] = $true; Copy-Item $src $bundle; $queue.Enqueue($src) } else { $have[$k] = $false }
      }
    }
    foreach ($n in $GstLibs.Values) { $f = Join-Path $rbin "$n-0.dll"; if ((Test-Path $f) -and -not (Test-Path (Join-Path $bundle "$n-0.dll"))) { Copy-Item $f $bundle } }
    foreach ($d in @((Join-Path $gstDir "bundle"), (Join-Path $gstDir "lib"))) { if (Test-Path $d) { Remove-Item -Recurse -Force $d } }
    Move-Item $bundle (Join-Path $gstDir "bundle"); Move-Item $lib (Join-Path $gstDir "lib")
    Remove-Item -Recurse -Force $full
    Set-Content -Path $stamp -Value $want
  }

  function Invoke-Build($srcRoot) {
    $cargo = Join-Path $cargoHome "bin\cargo.exe"
    $libDir = Join-Path $gstDir "lib"
    Set-Env "RUSTUP_HOME" $rustupHome; Set-Env "CARGO_HOME" $cargoHome
    Set-Env "PATH" ((Join-Path $mingwDir "bin") + ";" + (Join-Path $cargoHome "bin") + ";" + $env:PATH)
    Set-Env "CARGO_TARGET_DIR" $targetDir
    # Encoded flags (separated by U+001F) survive spaces in the path (a user name like "John Doe"); cargo uses
    # CARGO_ENCODED_RUSTFLAGS before any other rustflags, and the user's own RUSTFLAGS are cleared for this build.
    Set-Env "CARGO_ENCODED_RUSTFLAGS" ("-L" + [char]0x1f + "native=$libDir")
    Set-Env "RUSTFLAGS" $null
    Set-Env "CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS" $null
    foreach ($k in $GstLibs.Keys) {          # no pkg-config on Windows: tell the gstreamer-rs build scripts directly
      Set-Env "SYSTEM_DEPS_${k}_NO_PKG_CONFIG" "1"
      Set-Env "SYSTEM_DEPS_${k}_LIB" $GstLibs[$k]
      Set-Env "SYSTEM_DEPS_${k}_SEARCH_NATIVE" $libDir
    }
    Say "Building simple-screensharing. The first build takes several minutes (up to half an hour on a slow PC); later updates are much faster."
    $rc = Invoke-Tool $cargo @("build", "--locked", "--release", "-p", "simple-screensharing-client") $srcRoot
    if ($rc -ne 0) { throw "The build failed (cargo exit code $rc, see the messages above). Nothing was changed." }
    return (Join-Path $targetDir "release\$ExeName")
  }

  try {
    # Never run from, or sit in, the folder that gets swapped.
    New-Item -ItemType Directory -Force $work | Out-Null
    Set-Location $work
    [Environment]::CurrentDirectory = $work
    try { [Net.ServicePointManager]::SecurityProtocol = $oldTls -bor [Net.SecurityProtocolType]::Tls12 } catch { }

    if ($WaitForPid -gt 0) {
      Say "Waiting for simple-screensharing (process $WaitForPid) to close..."
      $p = Get-Process -Id $WaitForPid -ErrorAction SilentlyContinue
      if ($p -and -not $p.WaitForExit($WaitTimeoutSec * 1000)) {
        throw "simple-screensharing (process $WaitForPid) did not close within $WaitTimeoutSec seconds. Nothing was changed. Close it and try again."
      }
    }

    if ($Remove) {
      if (Get-Running) { throw "simple-screensharing is running. Close it and run this again. Nothing was removed." }
      foreach ($d in (@($InstallDir, $newDir, $oldDir, $ToolsDir) + $toolsCandidates)) { if (Test-Path $d) { Remove-Item -Recurse -Force $d } }
      foreach ($l in @($startLnk, $deskLnk, $oldStartLnk, $oldDeskLnk)) { if (Test-Path $l) { Remove-Item -Force $l } }
      Say "simple-screensharing and its build tools were removed. Your settings (in %APPDATA%\$AppName) were left alone."
      return $true
    }

    # 1. Which branch, which commit.
    $info = $null
    if (Test-Path $infoFile) { try { $info = Get-Content $infoFile -Raw | ConvertFrom-Json } catch { $info = $null } }
    $fresh = (-not (Test-Path $exe)) -or (-not $info)
    $branchGiven = [bool]$Branch
    if (-not $Branch) { $Branch = $env:SSS_BRANCH }
    if (-not $Branch -and $info -and $info.branch) { $Branch = [string]$info.branch }
    if (-not $Branch) { $Branch = "master" }
    Say "Looking for the newest version on branch '$Branch'..."
    $sha = $null
    try { $sha = Get-Text "$ApiBase/repos/$Repo/commits/$Branch" "application/vnd.github.sha" }
    catch {
      $code = 0; try { $code = [int]$_.Exception.Response.StatusCode } catch { }
      if ($code -eq 404 -and $Branch -ne "master") {
        Say "Branch '$Branch' no longer exists on GitHub; using 'master' instead."
        $Branch = "master"; $branchGiven = $true
        try { $sha = Get-Text "$ApiBase/repos/$Repo/commits/$Branch" "application/vnd.github.sha" }
        catch { throw "Could not read branch 'master' from GitHub ($($_.Exception.Message)). Nothing was changed." }
      } else { throw "Could not read branch '$Branch' from GitHub ($($_.Exception.Message)). Are you online? Nothing was changed." }
    }
    if ($sha -notmatch "^[0-9a-f]{40}$") { throw "GitHub did not return a commit for '$Branch'. Nothing was changed." }

    # 2. Up to date? Only commits that touch the build inputs count.
    $needBuild = $true
    if (-not $fresh -and $info.branch -eq $Branch) {
      $checked = [string]$info.checked
      if ($checked -eq $sha) { $needBuild = $false }
      else {
        try {
          $cmp = Get-Json "$ApiBase/repos/$Repo/compare/$checked...$sha"
          $files = @($cmp.files | ForEach-Object { $_.filename })
          $touch = ($files.Count -ge 300)
          foreach ($f in $files) { foreach ($b in $BuildPaths) { if ($f.StartsWith($b)) { $touch = $true } }; if ($BuildFiles -contains $f) { $touch = $true } }
          $needBuild = $touch
        } catch { $needBuild = $true }
      }
    }
    if (-not $needBuild) {
      $info.checked = $sha
      Set-Content -Path $infoFile -Value ($info | ConvertTo-Json) -Encoding ASCII
      if (-not $CheckOnly) { Update-Shortcuts $false }      # renames shortcuts of an older install
      Say "simple-screensharing is up to date (branch $Branch, built from $(([string]$info.commit).Substring(0,7)))."
      if ($Restart) { Start-App "Starting simple-screensharing..." }
      return $true
    }
    if ($CheckOnly) { Say "An update is available (branch $Branch, commit $($sha.Substring(0,7)))."; $script:sssCode = 10; return $true }
    if (Get-Running) { throw "simple-screensharing is running. Close it (also from the tray) and run this again. Nothing was changed." }

    # 3. Disk space and what to expect.
    $firstTools = -not (Test-Path (Join-Path $ToolsDir "tools.ok"))
    if (-not $fake) {
      if ($firstTools) {
        $need = 7
        Say "First install: this downloads about 350 MB (compiler 110, Rust 140, GStreamer 90), uses about 5 GB of disk"
        Say "(all of it stays for later updates, which are then much faster) and the first build takes several minutes."
      } else { $need = 1.5 }
      $free = Get-FreeGB $env:LOCALAPPDATA
      if ($free -lt $need) { throw ("Not enough free disk space on the drive of %LOCALAPPDATA%: {0:N1} GB free, about {1} GB needed. Nothing was changed." -f $free, $need) }
    }

    # 4. Source.
    $zip = Join-Path $work "source.zip"
    Say "Downloading the source ($($sha.Substring(0,7)))..."
    Get-File "$CodeloadBase/$Repo/zip/$sha" $zip $null "source"
    $ex = Join-Path $work "src"
    Expand-Archive -Path $zip -DestinationPath $ex -Force
    $top = @(Get-ChildItem $ex -Directory)
    if ($top.Count -ne 1 -or -not (Test-Path (Join-Path $top[0].FullName "Cargo.toml"))) { throw "The downloaded source looks wrong (no Cargo.toml). Nothing was changed." }
    $srcNew = $top[0].FullName
    $pluginsTxt = Join-Path $srcNew "client\packaging\windows\windows-plugins.txt"

    # 5. Toolchain, then build, then assemble the new folder beside the old one.
    # the stage folder is handed to strip and objdump, so it lives in the (ASCII) tools folder, not in %TEMP%
    if ($fake) { $stage = Join-Path $work "stage" } else { $stage = Join-Path $ToolsDir "stage"; if (Test-Path $stage) { Remove-Item -Recurse -Force $stage } }
    New-Item -ItemType Directory -Force $stage | Out-Null
    if ($fake) {
      Set-Content -Path (Join-Path $stage $ExeName) -Value "#!/bin/sh`necho started >> `"`$(dirname `"`$0`")/started.log`""
      if (-not $isWin) { & chmod +x (Join-Path $stage $ExeName) }
    } else {
      New-Item -ItemType Directory -Force $ToolsDir | Out-Null
      Ensure-Tools
      Ensure-Gst $pluginsTxt
      if (Test-Path $srcDir) { Remove-Item -Recurse -Force $srcDir }
      Move-Item $srcNew $srcDir        # fixed source path, fixed target dir: later builds are incremental
      $built = Invoke-Build $srcDir
      if (-not (Test-Path $built)) { throw "The build produced no $ExeName. Nothing was changed." }
      Copy-Item (Join-Path $gstDir "bundle\*") $stage -Recurse
      & (Join-Path $mingwDir "bin\strip.exe") -o (Join-Path $stage $ExeName) $built
      if (-not (Test-Path (Join-Path $stage $ExeName))) { Copy-Item $built (Join-Path $stage $ExeName) }
      Copy-Item (Join-Path $srcDir "win-install.ps1") $stage -ErrorAction SilentlyContinue
      # every DLL the exe imports must be in the package or part of Windows
      $objdump = Join-Path $mingwDir "bin\objdump.exe"
      foreach ($d in (Get-Imports (Join-Path $stage $ExeName) $objdump)) {
        if ($d -match "^(api-ms-win-|ext-ms-win-)") { continue }
        if (Test-Path (Join-Path $stage $d)) { continue }
        if ($isWin -and (Test-Path (Join-Path $env:SystemRoot "System32\$d"))) { continue }
        throw "The build needs $d, which is not part of the package. Nothing was changed."
      }
      Set-Content -Path (Join-Path $ToolsDir "tools.ok") -Value "ok"
    }
    $newInfo = [ordered]@{ branch = $Branch; commit = $sha; checked = $sha; built = (Get-Date).ToString("yyyy-MM-dd HH:mm:ss"); format = 1 }
    Set-Content -Path (Join-Path $stage "install.json") -Value ($newInfo | ConvertTo-Json) -Encoding ASCII

    # 6. Swap with rollback.
    foreach ($d in @($newDir, $oldDir)) { if (Test-Path $d) { Remove-Item -Recurse -Force $d } }
    New-Item -ItemType Directory -Force (Split-Path $InstallDir) | Out-Null
    Copy-Item $stage $newDir -Recurse
    if (-not $fake) { Remove-Item -Recurse -Force $stage -ErrorAction SilentlyContinue }
    if (Get-Running) { Remove-Item -Recurse -Force $newDir; throw "simple-screensharing was started meanwhile. Close it and run this again. Nothing was changed." }
    $hadOld = Test-Path $InstallDir
    try {
      if ($hadOld) { Rename-Item -Path $InstallDir -NewName (Split-Path $oldDir -Leaf) }
      if ($env:SSS_TEST_FAIL_SWAP) { throw "simulated failure (test)" }
      Rename-Item -Path $newDir -NewName (Split-Path $InstallDir -Leaf)
      $swapped = $true
    } catch {
      $err = $_.Exception.Message
      if ($hadOld -and -not (Test-Path $InstallDir) -and (Test-Path $oldDir)) { Rename-Item -Path $oldDir -NewName (Split-Path $InstallDir -Leaf) }
      if (Test-Path $newDir) { Remove-Item -Recurse -Force $newDir -ErrorAction SilentlyContinue }
      throw "Could not put the new version in place ($err). The old version was kept."
    }
    if (Test-Path $oldDir) { try { Remove-Item -Recurse -Force $oldDir } catch { Say "Note: could not delete the old copy at $oldDir; it is harmless." } }

    # 7. Shortcuts.
    Update-Shortcuts $fresh

    # 8. The Microsoft VC++ runtime the GStreamer DLLs need.
    if ($isWin -and -not $fake) {
      $sys = [Environment]::SystemDirectory
      $need = @("vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll")
      if ($need | Where-Object { -not (Test-Path (Join-Path $sys $_)) }) {
        Say "The Microsoft Visual C++ runtime is missing. Installing it with winget; this one step may show a Windows admin prompt."
        $done = $false
        if (Get-Command winget -ErrorAction SilentlyContinue) {
          try { Start-Process winget -ArgumentList @("install", "--id", "Microsoft.VCRedist.2015+.x64", "-e", "--silent", "--accept-package-agreements", "--accept-source-agreements") -Wait | Out-Null } catch { }
          $done = -not ($need | Where-Object { -not (Test-Path (Join-Path $sys $_)) })
        }
        if (-not $done) { Say "Could not install it automatically. Please install it from https://aka.ms/vs/17/release/vc_redist.x64.exe, otherwise the app will not start." }
      }
    }

    Say "simple-screensharing ($Branch, $($sha.Substring(0,7))) is installed. Start it from the Start Menu or the Desktop shortcut."
    if ($Restart) { Start-App "Starting simple-screensharing..." }
    return $true
  } catch {
    Write-Host ""
    Write-Host ("ERROR: " + $_.Exception.Message) -ForegroundColor Red
    if ($Restart -and -not $swapped) { Start-App "Starting the previous version again..." }
    if ($WaitForPid -gt 0 -and -not $NoPause) { Read-Host "Press Enter to close this window" | Out-Null }
    return $false
  } finally {
    foreach ($k in $savedEnv.Keys) { [Environment]::SetEnvironmentVariable($k, $savedEnv[$k], "Process") }
    try { [Net.ServicePointManager]::SecurityProtocol = $oldTls } catch { }
    if (-not (Test-Under $oldLoc $InstallDir)) { try { Set-Location $oldLoc; [Environment]::CurrentDirectory = $oldCwd } catch { } }
    else { try { Set-Location $env:USERPROFILE } catch { } }
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
  }
}

$script:sssCode = 0
$sssOk = @(Invoke-SssInstall $Remove $Branch $WaitForPid $WaitTimeoutSec $Restart $NoPause $CheckOnly $ApiBase $CodeloadBase $InstallDir $ToolsDir $StartMenuDir $DesktopDir)[-1]
# As a file, give the result an exit code; piped to iex never `exit` (it would close the user's window).
if ($MyInvocation.MyCommand.CommandType -eq "ExternalScript") {
  if ($sssOk -ne $true) { exit 1 } elseif ($script:sssCode -ne 0) { exit $script:sssCode } else { exit 0 }
}
