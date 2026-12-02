# Unified release builder for Audio-Sock (Windows single-file + Android arm64 APK -> dist/).
$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
$DistDir = Join-Path $RepoRoot "dist"
New-Item -ItemType Directory -Force -Path $DistDir | Out-Null

# Locate JDK 17+, Android SDK/NDK, and Gradle
if (-not $env:JAVA_HOME) {
    $jdk = Get-ChildItem "C:\Program Files\Eclipse Adoptium" -Directory -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($jdk) { $env:JAVA_HOME = $jdk.FullName }
}
if (-not $env:ANDROID_HOME) { $env:ANDROID_HOME = "$env:LOCALAPPDATA\Android\Sdk" }
if (-not $env:ANDROID_NDK_HOME) {
    $ndk = Get-ChildItem "$env:ANDROID_HOME\ndk" -Directory -ErrorAction SilentlyContinue | Sort-Object Name -Descending | Select-Object -First 1
    if ($ndk) { $env:ANDROID_NDK_HOME = $ndk.FullName }
}
$GradleBin = "$env:LOCALAPPDATA\Gradle\gradle-8.11.1\bin\gradle.bat"
if (-not (Test-Path $GradleBin)) { $GradleBin = "gradle" }
$env:Path = "$env:JAVA_HOME\bin;$env:USERPROFILE\.cargo\bin;$env:ANDROID_HOME\platform-tools;$env:Path"
$env:GRADLE_OPTS = "-Xmx128m -XX:+UseSerialGC"

Write-Host "[1/4] Running Rust workspace unit tests..." -ForegroundColor Cyan
Push-Location $RepoRoot
cargo test --offline
if ($LASTEXITCODE -ne 0) { throw "cargo test failed" }

Write-Host "[2/4] Building Windows Release single-file executable..." -ForegroundColor Cyan
cargo build --release --offline -p audio-sock
if ($LASTEXITCODE -ne 0) { throw "Windows build failed" }
Copy-Item -Force "$RepoRoot\target\release\audio-sock.exe" "$DistDir\TinySpeaker-windows-x64.exe"
Pop-Location

Write-Host "[3/4] Cross-compiling Android libaudio_sock.so (arm64-v8a)..." -ForegroundColor Cyan
$JniLibs = Join-Path $RepoRoot "android-app\app\src\main\jniLibs"
Push-Location (Join-Path $RepoRoot "crates\android-core")
cargo ndk -t arm64-v8a -P 28 -o $JniLibs build --release
if ($LASTEXITCODE -ne 0) { throw "cargo ndk failed" }
Pop-Location

Write-Host "[4/4] Assembling Android Release APK..." -ForegroundColor Cyan
$escapedSdk = $env:ANDROID_HOME -replace '\\', '\\\\'
Set-Content -Path (Join-Path $RepoRoot "android-app\local.properties") -Value "sdk.dir=$escapedSdk" -Encoding ASCII
Push-Location (Join-Path $RepoRoot "android-app")
& $GradleBin assembleRelease --no-daemon -x lintVitalAnalyzeRelease
if ($LASTEXITCODE -ne 0) { throw "gradle assembleRelease failed" }
Pop-Location
Copy-Item -Force "$RepoRoot\android-app\app\build\outputs\apk\release\app-release.apk" "$DistDir\TinySpeaker-android-arm64.apk"

$pcSize = (Get-Item "$DistDir\TinySpeaker-windows-x64.exe").Length / 1MB
$apkSize = (Get-Item "$DistDir\TinySpeaker-android-arm64.apk").Length / 1MB
Write-Host ("`nRelease artifacts ready in dist/:") -ForegroundColor Green
Write-Host ("  - TinySpeaker-windows-x64.exe : {0:N2} MB" -f $pcSize)
Write-Host ("  - TinySpeaker-android-arm64.apk: {0:N2} MB" -f $apkSize)
