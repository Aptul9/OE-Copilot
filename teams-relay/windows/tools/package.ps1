[CmdletBinding()]
param([string]$OutputDirectory=(Join-Path (Split-Path $PSScriptRoot -Parent) 'artifacts\release'),[string]$BinDir='')
# TeamsRelay-Windows-x64.zip from bin/, with the manifest the app checks file by file, and the version file read by its
# update check, published beside it.
$ErrorActionPreference='Stop'
$root=Split-Path $PSScriptRoot -Parent
$bin=if($BinDir){$BinDir}else{Join-Path $root 'bin'}
$version=[Reflection.AssemblyName]::GetAssemblyName((Join-Path $bin 'TeamsRelay.Windows.exe')).Version.ToString(3)
$commit=git -C $root rev-parse HEAD
if($LASTEXITCODE -ne 0){throw 'Source commit unavailable.'}
New-Item -ItemType Directory -Force $OutputDirectory|Out-Null
$OutputDirectory=(Resolve-Path $OutputDirectory).Path
$archive=Join-Path $OutputDirectory 'TeamsRelay-Windows-x64.zip'
if(Test-Path $archive){throw "Archive already exists; use a new output directory: $archive"}
$stage=Join-Path $OutputDirectory ('stage-'+[guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory $stage|Out-Null
foreach($name in 'TeamsRelay.Windows.exe','TeamsRelay.Windows.exe.config'){Copy-Item (Join-Path $bin $name) $stage}
Copy-Item (Join-Path $root 'packaging/README.txt') $stage
$files=@(Get-ChildItem $stage -File|Sort-Object Name|ForEach-Object{[ordered]@{path=$_.Name;bytes=$_.Length;sha256=(Get-FileHash $_.FullName).Hash.ToLowerInvariant()}})
[ordered]@{version=$version;commit=$commit;architecture='x64';files=$files}|ConvertTo-Json -Depth 5|Set-Content (Join-Path $stage 'package-manifest.json') -Encoding utf8
[IO.Compression.ZipFile]::CreateFromDirectory($stage,$archive,[IO.Compression.CompressionLevel]::Optimal,$false)
Remove-Item $stage -Recurse -Force
$hash=(Get-FileHash $archive).Hash.ToLowerInvariant()
[IO.File]::WriteAllText((Join-Path $OutputDirectory 'SHA256SUMS.txt'),"$hash  TeamsRelay-Windows-x64.zip`n",[Text.Encoding]::ASCII)
$update=[ordered]@{version=$version;sha256=$hash;bytes=(Get-Item $archive).Length;commit=$commit}
[IO.File]::WriteAllText((Join-Path $OutputDirectory 'TeamsRelay-Windows-x64.json'),($update|ConvertTo-Json -Compress)+"`n",[Text.UTF8Encoding]::new($false))
[pscustomobject]@{archive=$archive;version=$version;commit=$commit;files=$files.Count;bytes=(Get-Item $archive).Length}|ConvertTo-Json -Compress
