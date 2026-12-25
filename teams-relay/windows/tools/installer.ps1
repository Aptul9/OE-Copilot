[CmdletBinding()]
param(
    [string]$OutputDirectory=(Join-Path (Split-Path $PSScriptRoot -Parent) 'artifacts\release'),
    [string]$Compiler='',
    [string]$Icon=(Join-Path (Split-Path $PSScriptRoot -Parent) 'bin\icons\app.ico')
)
# TeamsRelay-Windows-x64-Setup.exe from the ZIP in OutputDirectory (tools/package.ps1), so that the installer carries
# exactly the files of the ZIP. It is added to TeamsRelay-Windows-x64.json as "setup" and to SHA256SUMS.txt.
$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem
$root=Split-Path $PSScriptRoot -Parent
$OutputDirectory=(Resolve-Path $OutputDirectory).Path
$archive=Join-Path $OutputDirectory 'TeamsRelay-Windows-x64.zip'
$metaPath=Join-Path $OutputDirectory 'TeamsRelay-Windows-x64.json'
$setupName='TeamsRelay-Windows-x64-Setup.exe'
$setup=Join-Path $OutputDirectory $setupName
if(Test-Path $setup){throw "Installer already exists; use a new output directory: $setup"}
if(-not $Compiler){
    $Compiler=@($env:ISCC,(Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe'),(Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe'),(Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'))|Where-Object{$_ -and (Test-Path $_)}|Select-Object -First 1
}
if(-not $Compiler){throw 'Inno Setup 6 compiler (ISCC.exe) not found.'}
$meta=Get-Content $metaPath -Raw|ConvertFrom-Json
if((Get-FileHash $archive).Hash.ToLowerInvariant() -ne $meta.sha256){throw 'ZIP does not match its JSON.'}
$payload=Join-Path $OutputDirectory ('payload-'+[guid]::NewGuid().ToString('N'))
[IO.Compression.ZipFile]::ExtractToDirectory($archive,$payload)
& $Compiler /Q "/DAppVersion=$($meta.version)" "/DPayloadDir=$payload" "/DIconFile=$Icon" "/O$OutputDirectory" (Join-Path $root 'installer\TeamsRelay.iss')
if($LASTEXITCODE -ne 0){throw "Inno Setup compiler failed ($LASTEXITCODE)."}
Remove-Item $payload -Recurse -Force

$hash=(Get-FileHash $setup).Hash.ToLowerInvariant()
$update=[ordered]@{}
foreach($property in $meta.PSObject.Properties){$update[$property.Name]=$property.Value}
$update['file']='TeamsRelay-Windows-x64.zip'
$update['setup']=[ordered]@{file=$setupName;sha256=$hash;bytes=(Get-Item $setup).Length}
[IO.File]::WriteAllText($metaPath,($update|ConvertTo-Json -Compress -Depth 4)+"`n",[Text.UTF8Encoding]::new($false))
[IO.File]::AppendAllText((Join-Path $OutputDirectory 'SHA256SUMS.txt'),"$hash  $setupName`n",[Text.Encoding]::ASCII)
[pscustomobject]@{setup=$setup;version=$meta.version;sha256=$hash;bytes=(Get-Item $setup).Length}|ConvertTo-Json -Compress
