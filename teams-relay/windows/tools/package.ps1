[CmdletBinding()]
param([string]$OutputDirectory=(Join-Path (Split-Path $PSScriptRoot -Parent) 'artifacts\release'),[string]$BinDir='',[string]$RelayDir='')
# TeamsRelay-Windows-x64.zip from bin/ and bin/relay (tools/build-relay.ps1), with the manifest the app checks file by file,
# and the version file read by its update check, published beside it. tools/check-package.mjs looks at every file first.
$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem
$root=Split-Path $PSScriptRoot -Parent
$bin=if($BinDir){$BinDir}else{Join-Path $root 'bin'}
$relay=if($RelayDir){$RelayDir}else{Join-Path $root 'bin\relay'}
if(-not (Test-Path (Join-Path $relay 'dist\relay.cjs'))){throw "No relay in ${relay}: run tools/build-relay.ps1 first."}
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
Copy-Item (Join-Path $root 'packaging/README.txt'),(Join-Path $root 'packaging/takeover.ps1') $stage
Copy-Item $relay (Join-Path $stage 'relay') -Recurse
Copy-Item (Join-Path $root 'packaging/takeover.cjs') (Join-Path $stage 'relay')
[IO.File]::WriteAllText((Join-Path $stage 'relay\version.txt'),$version)
$files=@(Get-ChildItem $stage -File -Recurse|Sort-Object FullName|ForEach-Object{[ordered]@{path=[IO.Path]::GetRelativePath($stage,$_.FullName).Replace('\','/');bytes=$_.Length;sha256=(Get-FileHash $_.FullName).Hash.ToLowerInvariant()}})
# an update unpacks under %LOCALAPPDATA%\TeamsRelayWindows\Updates, and a path there has 260 characters at most
$longest=($files|ForEach-Object{$_.path.Length}|Measure-Object -Maximum).Maximum
if($longest -gt 140){throw "A path in the package has $longest characters: $(($files|Where-Object{$_.path.Length -eq $longest}|Select-Object -First 1).path)"}
[ordered]@{version=$version;commit=$commit;architecture='x64';files=$files}|ConvertTo-Json -Depth 5|Set-Content (Join-Path $stage 'package-manifest.json') -Encoding utf8
node (Join-Path $PSScriptRoot 'check-package.mjs') $stage|Out-Host
if($LASTEXITCODE -ne 0){throw "Private data in the package, see above. Left for a look: $stage"}
[IO.Compression.ZipFile]::CreateFromDirectory($stage,$archive,[IO.Compression.CompressionLevel]::Optimal,$false)
Remove-Item $stage -Recurse -Force
$hash=(Get-FileHash $archive).Hash.ToLowerInvariant()
[IO.File]::WriteAllText((Join-Path $OutputDirectory 'SHA256SUMS.txt'),"$hash  TeamsRelay-Windows-x64.zip`n",[Text.Encoding]::ASCII)
$update=[ordered]@{version=$version;sha256=$hash;bytes=(Get-Item $archive).Length;commit=$commit}
[IO.File]::WriteAllText((Join-Path $OutputDirectory 'TeamsRelay-Windows-x64.json'),($update|ConvertTo-Json -Compress)+"`n",[Text.UTF8Encoding]::new($false))
[pscustomobject]@{archive=$archive;version=$version;commit=$commit;files=$files.Count;bytes=(Get-Item $archive).Length;longestPath=$longest}|ConvertTo-Json -Compress
