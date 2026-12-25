[CmdletBinding()]
param([switch]$Test,[int]$BuildNumber=0,[string]$SourceDir,[string]$OutputDir)

$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$src = if ($SourceDir) { $SourceDir } else { Join-Path $root 'src' }
$compiler = Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
if (-not (Test-Path $compiler)) { throw 'The Windows .NET Framework 4.x compiler is required.' }
$output = if ($OutputDir) { $OutputDir } else { Join-Path $root 'bin' }
New-Item -ItemType Directory -Force -Path $output | Out-Null
$icons = Join-Path $output 'icons'
& (Join-Path $root 'tools\make-icons.ps1') -Output $icons | Out-Null
$references = @('System.dll', 'System.Core.dll', 'System.Drawing.dll', 'System.Windows.Forms.dll', 'System.Web.Extensions.dll', 'System.Net.Http.dll', 'System.IO.Compression.dll', 'System.IO.Compression.FileSystem.dll')
$common = @('/nologo', '/warn:4', '/warnaserror+', '/optimize+', '/platform:x64', '/langversion:5')
$common += $references | ForEach-Object { "/reference:$_" }
$resources = Get-ChildItem $icons -Filter '*.ico' | Where-Object Name -ne 'app.ico' | ForEach-Object { "/resource:$($_.FullName),TeamsRelayWindows.$($_.Name)" }
# version.txt has the first two numbers; the third is the number of the CI run, 0 for a build by hand
$version = Join-Path $output 'Version.cs'
Set-Content $version "[assembly: System.Reflection.AssemblyVersion(`"$((Get-Content (Join-Path $root 'version.txt') -Raw).Trim()).$BuildNumber.0`")]"
$sources = Get-ChildItem $src -Filter '*.cs' | Sort-Object Name | Select-Object -ExpandProperty FullName
$exe = Join-Path $output 'TeamsRelay.Windows.exe'
& $compiler @common /target:winexe "/out:$exe" "/win32icon:$icons\app.ico" "/win32manifest:$src\app.manifest" @resources $version @sources
if ($LASTEXITCODE -ne 0) { throw 'Application compilation failed.' }
Remove-Item $version
Copy-Item (Join-Path $src 'App.config') "$exe.config"
if ($Test) {
    & $compiler @common /target:exe "/out:$output\TeamsRelay.Windows.Tests.exe" "/reference:$exe" (Join-Path $root 'tests\TrayTests.cs')
    if ($LASTEXITCODE -ne 0) { throw 'Test compilation failed.' }
    & $compiler @common /target:exe "/out:$output\TeamsRelay.Windows.SetupTests.exe" "/reference:$exe" (Join-Path $root 'tests\SetupTests.cs')
    if ($LASTEXITCODE -ne 0) { throw 'Setup test compilation failed.' }
    & (Join-Path $output 'TeamsRelay.Windows.Tests.exe')
    if ($LASTEXITCODE -ne 0) { throw 'Regression tests failed.' }
}
[pscustomobject]@{ executable = $exe; bytes = (Get-Item $exe).Length } | ConvertTo-Json -Compress
