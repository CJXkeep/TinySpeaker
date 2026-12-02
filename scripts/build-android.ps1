# Build script for Android native library (Rust NDK + Oboe) and APK.
# Prerequisites:
#   1. rustup target add aarch64-linux-android
#   2. cargo install cargo-ndk
#   3. Android SDK & NDK installed (ANDROID_HOME / ANDROID_NDK_HOME set)
#   4. JDK 17+ installed

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
$JniLibs = Join-Path $RepoRoot "android-app\app\src\main\jniLibs"

Write-Host "[1/2] Building libaudio_sock.so for arm64-v8a..." -ForegroundColor Cyan
Push-Location (Join-Path $RepoRoot "crates\android-core")
cargo ndk -t arm64-v8a -P 28 -o $JniLibs build --release
Pop-Location

Write-Host "[2/2] Building Android Release APK..." -ForegroundColor Cyan
Push-Location (Join-Path $RepoRoot "android-app")
if (Test-Path ".\gradlew.bat") {
    .\gradlew.bat assembleRelease
} else {
    gradle assembleRelease
}
Pop-Location

Write-Host "Done! APK output: android-app\app\build\outputs\apk\release\" -ForegroundColor Green
