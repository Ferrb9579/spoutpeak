# Builds the Android app for phones: dist\spoutpeak-<version>-arm64.apk
#
#   .\build-apk.ps1
#   .\build-apk.ps1 -Keystore my.keystore -Alias me    (asks for the password)
#
# `cargo incular build android` only makes debug packages, so this runs
# Gradle's release build on the project it generates, then aligns and signs.
# Without -Keystore it signs with Android's debug key: good for your own
# phone, not for a store.
param(
    [string]$Keystore,
    [string]$Alias
)
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

function Invoke-Step([string]$Program, [string[]]$Arguments) {
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$(Split-Path -Leaf $Program) failed with exit code $LASTEXITCODE" }
}

$sdk = @($env:ANDROID_HOME, $env:ANDROID_SDK_ROOT, "$env:LOCALAPPDATA\Android\Sdk") |
    Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
if (-not $sdk) { throw 'No Android SDK found. Set ANDROID_HOME.' }
$tools = Get-ChildItem "$sdk\build-tools" -Directory | Where-Object { $_.Name -match '^[\d.]+$' } |
    Sort-Object { [version]$_.Name } | Select-Object -Last 1 -ExpandProperty FullName
if (-not $tools) { throw 'The Android SDK has no build-tools.' }

$studio = "$env:ProgramFiles\Android\Android Studio\jbr"
if (-not $env:JAVA_HOME -and (Test-Path $studio)) { $env:JAVA_HOME = $studio }
if (-not $env:JAVA_HOME) { throw 'No Java found. Set JAVA_HOME.' }

# Incular reads the same variable.
if (-not $env:INCULAR_GRADLE) {
    $env:INCULAR_GRADLE = Get-ChildItem "$HOME\.gradle\wrapper\dists\*\*\*\bin\gradle.bat" -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime | Select-Object -Last 1 -ExpandProperty FullName
}
if (-not $env:INCULAR_GRADLE) { $env:INCULAR_GRADLE = (Get-Command gradle.bat).Source }

$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
$project = 'target\incular\spoutpeak\android'
$unsigned = "$project\app\build\outputs\apk\release\app-release-unsigned.apk"
$aligned = "$project\app\build\outputs\apk\release\app-release-aligned.apk"
$package = "dist\spoutpeak-$version-arm64.apk"

Invoke-Step cargo @('incular', 'build', 'android', '--release', '--abi', 'arm64-v8a', '--locked')
Invoke-Step $env:INCULAR_GRADLE @('-p', $project, '-I', "$PSScriptRoot\ci\arm64-only.gradle", 'assembleRelease', '--quiet')

New-Item -ItemType Directory -Force dist | Out-Null
Invoke-Step "$tools\zipalign.exe" @('-f', '-P', '16', '4', $unsigned, $aligned)
$signing = if ($Keystore) {
    @('--ks', $Keystore) + $(if ($Alias) { @('--ks-key-alias', $Alias) })
} else {
    @('--ks', "$HOME\.android\debug.keystore", '--ks-pass', 'pass:android', '--ks-key-alias', 'androiddebugkey')
}
$signer = @('-jar', "$tools\lib\apksigner.jar")
Invoke-Step "$env:JAVA_HOME\bin\java.exe" ($signer + @('sign', '--v4-signing-enabled', 'false') + $signing + @('--out', $package, $aligned))
Invoke-Step "$env:JAVA_HOME\bin\java.exe" ($signer + @('verify', $package))
Write-Host "Built $((Resolve-Path $package).Path)"
