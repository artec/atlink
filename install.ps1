# ATLink 一键安装脚本（Windows PowerShell 5.1+ / PowerShell 7+，零 Node.js 依赖）。
#
# 用法：
#   irm https://cdn.artec.net/atlink/install.ps1 | iex
#
# 安全不变量：
# - 校验 latest.json 的 schema（atlink.update.v1）与内置正式生产 keyId；
# - 强制校验下载包精确字节数与 SHA-256；
# - 解压前预检 tar 条目，拒绝路径穿越、绝对路径、盘符、软/硬链接，解压后拒绝 ReparsePoint；
# - 复核 Authenticode 签名状态（拒绝 HashMismatch / NotTrusted 篡改包）；
# - 安装进标准 %USERPROFILE%\.atlink\program\ 布局，与 npx @artec/atlink 完全同源。
param(
    [string]$Lang = "",
    [switch]$NoLaunch
)
$ErrorActionPreference = "Stop"

$CdnBase = if ($env:ATLINK_CDN_BASE) { $env:ATLINK_CDN_BASE.TrimEnd('/') } else { "https://cdn.artec.net/atlink" }
$NpmRegistry = if ($env:ATLINK_NPM_REGISTRY_URL) { $env:ATLINK_NPM_REGISTRY_URL.TrimEnd('/') } else { "https://registry.npmjs.org" }
$ExpectedKeyId = if ($env:ATLINK_EXPECTED_KEY_ID) { $env:ATLINK_EXPECTED_KEY_ID.Trim() } else { "ed25519:ac6c2d76d3f34edf0768c839243d4fc8" }
$SkipLaunch = $NoLaunch.IsPresent -or ($env:ATLINK_INSTALL_NO_LAUNCH -eq "1")

function Info($m) { Write-Host "> $m" -ForegroundColor Cyan }
function Warn($m) { Write-Host "! $m" -ForegroundColor Yellow }
function Fail($m) { Write-Host "x $m" -ForegroundColor Red; exit 1 }

$pref = if ($Lang) { $Lang } elseif ($env:ATLINK_LANG) { $env:ATLINK_LANG } else { "system" }
$detected = if ($pref -eq "system") { [Globalization.CultureInfo]::CurrentUICulture.Name } else { $pref }
$normLocale = $detected.ToLowerInvariant().Replace('_', '-')
$script:Locale = switch -Regex ($normLocale) {
    'zh.*hant|^zh-(tw|hk|mo)' { 'zh-Hant'; break }
    '^zh' { 'zh-Hans'; break }
    default { 'en' }
}

$script:Texts = @{
    'zh-Hans' = @{
        installing    = "正在安装 ATLink（$CdnBase）"
        arch_bad      = "暂不支持的 Windows 架构：{arch}（当前提供 x64 版本）"
        manifest_fail = "无法获取或解析发布清单：{url}"
        bad_key       = "发布清单 keyId 与内置正式信任根不匹配，已中止安装"
        downloading   = "正在下载 ATLink v{version}（win32-x64）"
        fallback_npm  = "CDN 暂未同步该版本，正在回退从 npmjs 下载……"
        download_fail = "下载安装包失败，请检查网络连接后重试"
        verifying     = "正在校验文件大小与 SHA-256 摘要……"
        checksum_fail = "安装包摘要校验失败，已中止安装"
        tar_missing   = "缺少系统 tar.exe（需 Windows 10 1803 或更高版本）"
        archive_bad   = "发布归档包含不安全路径或链接，已中止安装：{entry}"
        sig_tampered  = "Windows 代码签名校验异常（{status}），已拒绝安装"
        sig_valid     = "已验证 Windows 数字签名：{subject}"
        installed     = "已安装 ATLink v{version} 到 {dest}"
        path_added    = "已将 {dest} 加入当前用户 PATH（新开终端后可直接输入 atlink）"
        launching     = "正在启动 ATLink 后台服务与系统托盘……"
        done          = "安装完成"
    }
    'zh-Hant' = @{
        installing    = "正在安裝 ATLink（$CdnBase）"
        arch_bad      = "暫不支援的 Windows 架構：{arch}（目前提供 x64 版本）"
        manifest_fail = "無法取得或解析發佈清單：{url}"
        bad_key       = "發佈清單 keyId 與內建正式信任根不符，已中止安裝"
        downloading   = "正在下載 ATLink v{version}（win32-x64）"
        fallback_npm  = "CDN 暫未同步該版本，正在回退從 npmjs 下載……"
        download_fail = "下載安裝包失敗，請檢查網路連線後重試"
        verifying     = "正在校驗檔案大小與 SHA-256 摘要……"
        checksum_fail = "安裝包摘要校驗失敗，已中止安裝"
        tar_missing   = "缺少系統 tar.exe（需 Windows 10 1803 或更高版本）"
        archive_bad   = "發佈封存檔包含不安全路徑或連結，已中止安裝：{entry}"
        sig_tampered  = "Windows 數位簽章校驗異常（{status}），已拒絕安裝"
        sig_valid     = "已驗證 Windows 數位簽章：{subject}"
        installed     = "已安裝 ATLink v{version} 至 {dest}"
        path_added    = "已將 {dest} 加入目前使用者 PATH（重開終端後可直接輸入 atlink）"
        launching     = "正在啟動 ATLink 背景服務與系統匣……"
        done          = "安裝完成"
    }
    'en' = @{
        installing    = "Installing ATLink ($CdnBase)"
        arch_bad      = "Unsupported Windows architecture: {arch} (x64 is supported)"
        manifest_fail = "Failed to fetch or parse release manifest: {url}"
        bad_key       = "Manifest keyId does not match the embedded production trust root; aborting"
        downloading   = "Downloading ATLink v{version} (win32-x64)"
        fallback_npm  = "CDN mirror unavailable; falling back to npmjs..."
        download_fail = "Failed to download package; check your network and retry"
        verifying     = "Verifying package size and SHA-256 digest..."
        checksum_fail = "Package integrity verification failed; aborting"
        tar_missing   = "System tar.exe not found (Windows 10 1803+ required)"
        archive_bad   = "Unsafe entry detected in archive; aborting: {entry}"
        sig_tampered  = "Windows Authenticode signature check failed ({status}); aborting"
        sig_valid     = "Verified Windows Authenticode signature: {subject}"
        installed     = "Installed ATLink v{version} to {dest}"
        path_added    = "Added {dest} to user PATH (reopen terminal to run 'atlink')"
        launching     = "Starting ATLink resident service and system tray..."
        done          = "Done"
    }
}

function T($key, $vars = @{}) {
    $val = $script:Texts[$script:Locale][$key]
    if ($null -eq $val) { $val = $script:Texts['en'][$key] }
    foreach ($k in $vars.Keys) {
        $val = $val.Replace("{$k}", [string]$vars[$k])
    }
    return $val
}

function Write-Utf8NoBom([string]$Path, [string]$Content) {
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($Path, $Content, $utf8NoBom)
}

function Ensure-UserPath([string]$Dir) {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $entries = @()
    if (-not [string]::IsNullOrWhiteSpace($userPath)) {
        $entries = @($userPath -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    }
    $normTarget = $Dir.TrimEnd('\')
    $exists = $false
    foreach ($entry in $entries) {
        if ($entry.TrimEnd('\').Equals($normTarget, [StringComparison]::OrdinalIgnoreCase)) {
            $exists = $true
            break
        }
    }
    if (-not $exists) {
        $newPath = ($entries + $Dir) -join ';'
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Info (T "path_added" @{ dest = $Dir })
    }
    if (-not (($env:Path -split ';') -contains $Dir)) {
        $env:Path = "$Dir;$env:Path"
    }
}

function Verify-TarSafety([string]$TarExe, [string]$ArchivePath) {
    $entries = & $TarExe -tzf $ArchivePath
    if ($LASTEXITCODE -ne 0) { Fail (T "archive_bad" @{ entry = $ArchivePath }) }
    foreach ($entry in $entries) {
        $name = [string]$entry
        $parts = @($name -split '[\\/]')
        if ([string]::IsNullOrWhiteSpace($name) -or
            $name.StartsWith('/') -or
            $name.Contains('\') -or
            $name -match '^[a-zA-Z]:' -or
            $parts -contains '..') {
            Fail (T "archive_bad" @{ entry = $name })
        }
    }
    $verbose = & $TarExe -tvzf $ArchivePath
    if ($LASTEXITCODE -ne 0) { Fail (T "archive_bad" @{ entry = $ArchivePath }) }
    foreach ($line in $verbose) {
        $text = [string]$line
        if ($text -match '^[lh]' -or $text -match ' link to ') {
            Fail (T "archive_bad" @{ entry = $text })
        }
    }
}

Info (T "installing")

$arch = $env:PROCESSOR_ARCHITECTURE
if ($arch -ne "AMD64" -and $env:PROCESSOR_ARCHITEW6432 -ne "AMD64") {
    Fail (T "arch_bad" @{ arch = $arch })
}

$tarExe = Join-Path $env:SystemRoot "System32\tar.exe"
if (-not (Test-Path -LiteralPath $tarExe -PathType Leaf)) {
    $cmdTar = Get-Command tar.exe -ErrorAction SilentlyContinue
    if ($null -eq $cmdTar) { Fail (T "tar_missing") }
    $tarExe = $cmdTar.Source
}

# 确保 PowerShell 5.1 启用 TLS 1.2
try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {}

$manifestUrl = "$CdnBase/latest.json"
try {
    $manifest = Invoke-RestMethod -Uri $manifestUrl -Headers @{ "Cache-Control" = "no-cache" } -UseBasicParsing
} catch {
    Fail (T "manifest_fail" @{ url = $manifestUrl })
}

if ($manifest.schema -ne "atlink.update.v1") {
    Fail (T "manifest_fail" @{ url = $manifestUrl })
}
if ($manifest.keyId -ne $ExpectedKeyId) {
    Fail (T "bad_key")
}
$version = [string]$manifest.version
if ($version -notmatch '^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$') {
    Fail (T "manifest_fail" @{ url = $manifestUrl })
}
$pkg = $manifest.packages | Where-Object { $_.name -eq "@artec/atlink-win32-x64" } | Select-Object -First 1
if ($null -eq $pkg) {
    Fail (T "manifest_fail" @{ url = $manifestUrl })
}
$file = [string]$pkg.locator.file
$expectedSize = [int64]$pkg.size
$expectedHex = ([string]$pkg.digest.hex).ToLowerInvariant()
if ($file -notmatch '^[A-Za-z0-9._-]+\.tgz$' -or $expectedSize -le 0 -or $expectedHex -notmatch '^[0-9a-f]{64}$') {
    Fail (T "manifest_fail" @{ url = $manifestUrl })
}

$tmp = Join-Path $env:TEMP ("atlink-install-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
try {
    $archive = Join-Path $tmp $file
    $cdnPkgUrl = "$CdnBase/v$version/$file"
    $npmPkgUrl = "$NpmRegistry/@artec/atlink-win32-x64/-/atlink-win32-x64-$version.tgz"

    Info (T "downloading" @{ version = $version })
    $downloaded = $false
    try {
        Invoke-WebRequest -Uri $cdnPkgUrl -OutFile $archive -UseBasicParsing
        $downloaded = $true
    } catch {
        Warn (T "fallback_npm")
    }
    if (-not $downloaded) {
        try {
            Invoke-WebRequest -Uri $npmPkgUrl -OutFile $archive -UseBasicParsing
        } catch {
            Fail (T "download_fail")
        }
    }

    Info (T "verifying")
    $actualSize = (Get-Item -LiteralPath $archive).Length
    if ($actualSize -ne $expectedSize) { Fail (T "checksum_fail") }
    $actualHex = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualHex -ne $expectedHex) { Fail (T "checksum_fail") }

    Verify-TarSafety $tarExe $archive
    $extractDir = Join-Path $tmp "extract"
    New-Item -ItemType Directory -Force -Path $extractDir | Out-Null
    & $tarExe -xzf $archive -C $extractDir
    if ($LASTEXITCODE -ne 0) { Fail (T "archive_bad" @{ entry = $file }) }

    $reparse = Get-ChildItem -LiteralPath $extractDir -Recurse -Force |
        Where-Object { $_.Attributes -band [IO.FileAttributes]::ReparsePoint } |
        Select-Object -First 1
    $srcBin = Join-Path $extractDir "package\bin\atlink.exe"
    if ($null -ne $reparse -or -not (Test-Path -LiteralPath $srcBin -PathType Leaf)) {
        Fail (T "archive_bad" @{ entry = "package/bin/atlink.exe" })
    }

    $sig = Get-AuthenticodeSignature -LiteralPath $srcBin
    if ($sig.Status -eq "HashMismatch" -or $sig.Status -eq "NotTrusted") {
        Fail (T "sig_tampered" @{ status = $sig.Status })
    }
    if ($sig.Status -eq "Valid" -and $null -ne $sig.SignerCertificate) {
        Info (T "sig_valid" @{ subject = $sig.SignerCertificate.Subject })
    }

    $stateDir = if ($env:ATLINK_STATE_DIR) { $env:ATLINK_STATE_DIR.Trim() } else { Join-Path $env:USERPROFILE ".atlink" }
    $programDir = if ($env:ATLINK_PROGRAM_DIR) { $env:ATLINK_PROGRAM_DIR.Trim() } else { Join-Path $stateDir "program" }
    $runtimeDir = Join-Path $stateDir "runtime"
    $verDir = Join-Path $programDir "versions\$version\win32-x64"

    New-Item -ItemType Directory -Force -Path $stateDir, $runtimeDir, $programDir, $verDir | Out-Null

    $currentPath = Join-Path $programDir "current"
    $prevVer = if (Test-Path -LiteralPath $currentPath -PathType Leaf) {
        (Get-Content -LiteralPath $currentPath -Raw).Trim()
    } else { "" }

    $launcherExe = Join-Path $programDir "ATLink.exe"
    if (-not [string]::IsNullOrWhiteSpace($prevVer) -and $prevVer -ne $version -and (Test-Path -LiteralPath $launcherExe -PathType Leaf)) {
        try {
            $env:ATLINK_STATE_DIR = $stateDir
            & $launcherExe service stop | Out-Null
            Start-Sleep -Milliseconds 400
        } catch {}
    }

    $destBin = Join-Path $verDir "atlink.exe"
    Copy-Item -LiteralPath $srcBin -Destination $destBin -Force

    try {
        Copy-Item -LiteralPath $srcBin -Destination $launcherExe -Force
    } catch {
        # 若旧版 ATLink.exe 仍被占用则不强行覆盖，切换 current 指针即可由启动器分发到新版。
        if (-not (Test-Path -LiteralPath $launcherExe -PathType Leaf)) { throw }
    }

    if (-not [string]::IsNullOrWhiteSpace($prevVer) -and $prevVer -ne $version) {
        Write-Utf8NoBom (Join-Path $programDir "previous") $prevVer
    }
    Write-Utf8NoBom $currentPath $version

    $installRecord = @{
        launcherPath = $launcherExe
        programPath  = $launcherExe
        serviceCwd   = $stateDir
    } | ConvertTo-Json -Compress
    Write-Utf8NoBom (Join-Path $runtimeDir "install.json") $installRecord

    Ensure-UserPath $programDir
    Info (T "installed" @{ version = $version; dest = $programDir })

    if (-not $SkipLaunch) {
        Info (T "launching")
        $env:ATLINK_STATE_DIR = $stateDir
        & $launcherExe
    }
    Info (T "done")
} finally {
    Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
