$ErrorActionPreference = 'Stop'
Push-Location $PSScriptRoot
try {
    cargo build --release --locked
    if ($LASTEXITCODE) { throw "Cargo build failed ($LASTEXITCODE)" }
    $work = Join-Path $PSScriptRoot 'target\installer'
    $dist = Join-Path $PSScriptRoot 'dist\kou-movement-win11-x64'
    New-Item -ItemType Directory -Force -Path $work,$dist | Out-Null
    $compiler = Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
    $source = Join-Path $PSScriptRoot 'installer\Setup.cs'
    $icon = Join-Path $PSScriptRoot 'assets\kou-movement.ico'
    $common = @('/nologo','/target:winexe','/platform:x64','/optimize+','/codepage:65001',
        '/r:System.Windows.Forms.dll',"/win32icon:$icon")
    & $compiler @common /define:UNINSTALLER "/out:$work\Uninstall.exe" $source
    if ($LASTEXITCODE) { throw "Uninstaller build failed ($LASTEXITCODE)" }
    $payload = @(
        "/resource:$PSScriptRoot\target\release\kou-movement.exe,kou-movement.exe"
        "/resource:$PSScriptRoot\target\release\kou-cli.exe,kou-cli.exe"
        "/resource:$PSScriptRoot\assets\OFL.txt,OFL.txt"
        "/resource:$work\Uninstall.exe,Uninstall.exe"
    )
    & $compiler @common @payload "/out:$work\Setup.exe" $source
    if ($LASTEXITCODE) { throw "Installer build failed ($LASTEXITCODE)" }
    Copy-Item -LiteralPath "$work\Setup.exe","$PSScriptRoot\installer\README.txt","$PSScriptRoot\assets\OFL.txt" -Destination $dist
    Get-Item -LiteralPath $dist
} finally { Pop-Location }
