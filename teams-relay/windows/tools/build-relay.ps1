[CmdletBinding()]
param(
    [string]$Output=(Join-Path (Split-Path $PSScriptRoot -Parent) 'bin\relay'),
    # teams-relay/app of this checkout
    [string]$App=(Join-Path (Split-Path $PSScriptRoot -Parent) '..\app'),
    # a folder with the two engine executables ready: no cargo build
    [string]$EngineDir='',
    # short on purpose: the CMake build of opus goes past 260 characters under a longer one
    [string]$TargetDir=(Join-Path ([IO.Path]::GetTempPath()) 'tr-cargo'),
    [switch]$SkipInstall
)
# The relay as the package carries it (relay/): dist/relay.cjs with the packages it needs, the two executables of the Rust
# engine and the pinned Node.js. Needs npm, and for the engine Rust, the C++ build tools and CMake.
$ErrorActionPreference='Stop'
$nodeVersion='v24.24.0'
$nodeSha256='97cde0e6f2bfc44422cdb37ea507ca06f257b8bd70852ee532d44684e46561fc'
$engines='teamsrelay-light','teamsrelay-calling'
$target='x86_64-pc-windows-msvc'
$root=Split-Path $PSScriptRoot -Parent
$App=(Resolve-Path $App).Path
Add-Type -AssemblyName System.IO.Compression.FileSystem
function Step([string]$What){if($LASTEXITCODE -ne 0){throw "$What failed ($LASTEXITCODE)."}}

if(Test-Path $Output){Remove-Item $Output -Recurse -Force}
New-Item -ItemType Directory -Force $Output|Out-Null
$Output=(Resolve-Path $Output).Path

$cache=Join-Path $root '.deps';$name="node-$nodeVersion-win-x64";$zip=Join-Path $cache "$name.zip"
New-Item -ItemType Directory -Force $cache|Out-Null
if(-not (Test-Path $zip)){
    Invoke-WebRequest "https://nodejs.org/dist/$nodeVersion/$name.zip" -OutFile "$zip.part"
    Move-Item "$zip.part" $zip
}
if((Get-FileHash $zip).Hash -ne $nodeSha256){Remove-Item $zip;throw "SHA-256 of $name.zip differs from the pinned one."}
$archive=[IO.Compression.ZipFile]::OpenRead($zip)
try{foreach($pair in @(@('node.exe','node.exe'),@('LICENSE','node.LICENSE.txt'))){[IO.Compression.ZipFileExtensions]::ExtractToFile($archive.GetEntry("$name/$($pair[0])"),(Join-Path $Output $pair[1]))}}
finally{$archive.Dispose()}

Push-Location $App
try{
    # no install scripts, as in scripts/check.sh: the packages ship their binaries
    if(-not $SkipInstall){npm ci --ignore-scripts --no-audit --no-fund|Out-Host;Step 'npm ci'}
    npm run build:relay|Out-Host;Step 'npm run build:relay'
}finally{Pop-Location}
node (Join-Path $PSScriptRoot 'stage-relay.mjs') $App $Output|Out-Host;Step 'stage-relay.mjs'

if(-not $EngineDir){
    if(-not (Get-Command cmake -ErrorAction SilentlyContinue)){
        $where=Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
        $cmake=if(Test-Path $where){& $where -products * -latest -find 'Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe'|Select-Object -First 1}
        if(-not $cmake){throw 'CMake not found, neither in PATH nor in the C++ build tools.'}
    }
    New-Item -ItemType Directory -Force $TargetDir|Out-Null
    $TargetDir=(Resolve-Path $TargetDir).Path
    $cargoHome=if($env:CARGO_HOME){$env:CARGO_HOME}else{Join-Path $env:USERPROFILE '.cargo'}
    $saved=@{};foreach($key in 'PATH','CARGO_TARGET_DIR','CMAKE_POLICY_VERSION_MINIMUM','CARGO_ENCODED_RUSTFLAGS','CFLAGS'){$saved[$key]=[Environment]::GetEnvironmentVariable($key)}
    Push-Location (Join-Path $App 'webapp-rs')
    try{
        if($cmake){$env:PATH="$(Split-Path $cmake);$env:PATH"}
        $env:CARGO_TARGET_DIR=$TargetDir;$env:CMAKE_POLICY_VERSION_MINIMUM='3.5'
        # the C runtime inside, so that a PC without the Visual C++ package runs them; no path of this machine in the text
        # of a panic, nor in the assertions of the C libraries (/d1trimfile, for __FILE__)
        $env:CFLAGS="/d1trimfile:$cargoHome\registry\src\"
        $env:CARGO_ENCODED_RUSTFLAGS=@('-Ctarget-feature=+crt-static',"--remap-path-prefix=$cargoHome=cargo","--remap-path-prefix=$App=app","--remap-path-prefix=$TargetDir=target") -join [char]0x1f
        cargo "+stable-$target" build --release --locked --target $target @($engines|ForEach-Object{'--bin',$_})|Out-Host;Step 'cargo build'
    }finally{
        Pop-Location
        foreach($key in $saved.Keys){[Environment]::SetEnvironmentVariable($key,$saved[$key])}
    }
    $EngineDir=Join-Path $TargetDir "$target\release"
}
foreach($engine in $engines){Copy-Item (Join-Path $EngineDir "$engine.exe") (Join-Path $Output 'dist')}

# each part starts from where it will be, with nothing of this checkout around it
Push-Location ([IO.Path]::GetTempPath())
try{
    & "$Output\node.exe" "$Output\dist\relay.cjs" --check|Out-Host;Step 'relay.cjs --check'
    foreach($engine in $engines){& "$Output\dist\$engine.exe" --check|Out-Host;Step "$engine --check"}
}finally{Pop-Location}
$files=Get-ChildItem $Output -Recurse -File
[pscustomobject]@{relay=$Output;node=$nodeVersion;files=$files.Count;bytes=($files|Measure-Object Length -Sum).Sum}|ConvertTo-Json -Compress
