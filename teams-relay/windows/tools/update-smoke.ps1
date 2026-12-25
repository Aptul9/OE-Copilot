[CmdletBinding()]
param([string]$OutputDir=(Join-Path $env:LOCALAPPDATA ('Temp/opencode/teamsrelay-update-'+(Get-Date -Format 'yyyyMMdd-HHmmss'))),[string]$Setup='')
# Updates against a local web server, with tests/fake-relay.cjs as the relay: a wrong SHA-256 is refused; a version that ends
# at its start and one that hangs are replaced by the version before; a good one installs itself. The published packages are
# this source with a higher version. -Setup starts from the installed app instead of a copy of bin, and checks Installed apps.
$ErrorActionPreference='Stop'
$root=Split-Path $PSScriptRoot -Parent
New-Item -ItemType Directory -Force $OutputDir|Out-Null
$OutputDir=(Resolve-Path $OutputDir).Path
$work=Join-Path $OutputDir ('run-'+[guid]::NewGuid().ToString('N').Substring(0,8))
$served=Join-Path $work 'served';$data=Join-Path $work 'data dir';$folder=Join-Path $work 'relay folder'
$install=if($Setup){Join-Path $env:LOCALAPPDATA 'Programs\TeamsRelay Windows'}else{Join-Path $work 'app dir'}
$entry='HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\{4f3a1c52-6d0e-4b8e-9a77-2f1c0de5b6a4}_is1'
if($Setup -and ((Test-Path $entry) -or (Test-Path $install))){throw 'TeamsRelay Windows is installed here already.'}
New-Item -ItemType Directory -Force $served,$data,"$folder\dist"|Out-Null
$exe=Join-Path $install 'TeamsRelay.Windows.exe'
$log=Join-Path $data 'Logs\relay.log'
$results=[ordered]@{};$server=$null
function Wait-Test([string]$Label,[scriptblock]$Condition,[int]$Seconds=30){$until=[DateTime]::UtcNow.AddSeconds($Seconds);do{$value=& $Condition;if($value){return $value};Start-Sleep -Milliseconds 250}while([DateTime]::UtcNow -lt $until);throw "Timed out: $Label"}
function Read-Log{if(Test-Path $log){Get-Content $log -Raw}else{''}}
function Count-Log([string]$Pattern){[regex]::Matches((Read-Log),$Pattern).Count}
function Version{[Reflection.AssemblyName]::GetAssemblyName($exe).Version.ToString(3)}
function Hashes{(Get-ChildItem $install -File|Where-Object Name -notlike 'unins*'|Sort-Object Name|ForEach-Object{$_.Name+' '+(Get-FileHash $_.FullName).Hash}) -join "`n"}
function Running{@(Get-CimInstance Win32_Process|Where-Object{$_.ExecutablePath -eq $exe -and $_.CommandLine -notmatch '--send-stop|--close-running'})}
function Start-App{Start-Process $exe -ArgumentList "--data-dir `"$data`" --update-url $url"}
function Close-App{$p=Start-Process $exe -ArgumentList "--close-running --data-dir `"$data`"" -Wait -PassThru;if($p.ExitCode -ne 3){throw "Close: $($p.ExitCode)."}}
# this source at patch version +$Step, with the given change in Program.cs
function New-Package([string]$Name,[int]$Step,[string]$From='',[string]$To=''){
    $src=Join-Path $work "src-$Name"
    Copy-Item (Join-Path $root 'src') $src -Recurse
    $program=Join-Path $src 'Program.cs'
    $text=[IO.File]::ReadAllText($program)
    if($From){if(-not $text.Contains($From)){throw "Program.cs no longer has: $From"};$text=$text.Replace($From,$To)}
    [IO.File]::WriteAllText($program,[regex]::Replace($text,'AssemblyVersion\("(\d+)\.(\d+)\.(\d+)\.0"\)',{param($m)"AssemblyVersion(`"$($m.Groups[1].Value).$($m.Groups[2].Value).$([int]$m.Groups[3].Value+$Step).0`")"}))
    & (Join-Path $root 'build.ps1') -SourceDir $src -OutputDir "$work\bin-$Name"|Out-Null
    & (Join-Path $root 'tools\package.ps1') -OutputDirectory "$work\package-$Name" -BinDir "$work\bin-$Name"|Out-Null
    (Get-Content "$work\package-$Name\TeamsRelay-Windows-x64.json" -Raw|ConvertFrom-Json).version
}
function Publish([string]$Name){Copy-Item "$work\package-$Name\TeamsRelay-Windows-x64.zip","$work\package-$Name\TeamsRelay-Windows-x64.json" $served -Force}
try{
    Copy-Item "$root\tests\fake-relay.cjs" "$folder\dist\relay.cjs"
    [IO.File]::WriteAllText("$folder\control.json",'{"state":"connected"}')
    $run='return Run(args, root);'
    $ends=New-Package 'ends' 1 $run 'return 9;'
    $hangs=New-Package 'hangs' 2 $run 'System.Threading.Thread.Sleep(-1); return 0;'
    $good=New-Package 'good' 3
    if($Setup){
        $p=Start-Process (Resolve-Path $Setup).Path -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART','/MERGETASKS="!startup"',"/DATADIR=`"$data`"","/RELAYDIR=`"$folder`"" -Wait -PassThru
        if($p.ExitCode -ne 0){throw "Setup exit $($p.ExitCode)."}
    }else{
        New-Item -ItemType Directory $install|Out-Null
        Copy-Item "$root\bin\TeamsRelay.Windows.exe","$root\bin\TeamsRelay.Windows.exe.config" $install
        @{RelayFolder=$folder}|ConvertTo-Json|Set-Content "$data\settings.json"
    }
    $results.installed=Version;$results.published="$ends (ends), $hangs (hangs), $good (good)"
    $before=Hashes
    $port=Get-Random -Minimum 20000 -Maximum 40000
    $url="http://127.0.0.1:$port/TeamsRelay-Windows-x64.json"
    $server=Start-Process python -ArgumentList "-m http.server $port --bind 127.0.0.1 --directory `"$served`"" -PassThru -WindowStyle Hidden

    # 1. SHA-256 published for another file: refused, nothing changed, the app and its relay go on
    Publish 'good'
    $json=Join-Path $served 'TeamsRelay-Windows-x64.json'
    [IO.File]::WriteAllText($json,([IO.File]::ReadAllText($json) -replace '"sha256":"[0-9a-f]{64}"',('"sha256":"'+('f'*64)+'"')))
    Wait-Test 'server' {try{(Invoke-WebRequest $url -TimeoutSec 2).StatusCode -eq 200}catch{$false}} 15|Out-Null
    Start-App
    Wait-Test 'wrong hash refused' {(Read-Log) -match 'tray: update_failed (SHA-256.*)'}|Out-Null
    $results.wrongHash=[regex]::Match((Read-Log),'tray: update_failed (SHA-256[^\r\n]*)').Groups[1].Value
    Start-Sleep 2
    if((Hashes) -ne $before -or (Running).Count -ne 1 -or (Count-Log 'relay_stopped')){throw 'The refused package changed something.'}
    Close-App

    # 2. and 3. a version that does not start: the one before comes back, runs, and does not try that version again by itself
    foreach($case in @(@{name='ends';version=$ends;reason='ended at start \(exit code 9\)'},@{name='hangs';version=$hangs;reason='did not start within 60 s'})){
        Publish $case.name
        $started=Count-Log 'tray: start version'
        Start-App
        Wait-Test "$($case.version) applied" {(Read-Log) -match "update_applied $([regex]::Escape($case.version))"}|Out-Null
        Wait-Test "$($case.version) given up" {(Read-Log) -match "update_failed Version $([regex]::Escape($case.version)) $($case.reason)"} 90|Out-Null
        Wait-Test 'previous version running' {(Count-Log 'tray: start version') -eq $started+2 -and (Count-Log 'state Connected') -and (Running).CommandLine -match '--update-failed'}|Out-Null
        if((Hashes) -ne $before){throw 'The previous files are not back.'}
        $tries=Count-Log 'update_started'
        Start-Sleep 9
        if((Count-Log 'update_started') -ne $tries){throw 'Refused version tried again.'}
        if((Running).Count -ne 1){throw "$((Running).Count) copies running."}
        $results[$case.name]="$($case.version) given up, $(Version) back and running"
        Close-App
    }

    # 4. a good version installs itself, starts with the same relay and is not offered again
    Publish 'good'
    $connected=Count-Log 'state Connected'
    Start-App
    Wait-Test 'good version confirmed' {(Read-Log) -match "update_confirmed $([regex]::Escape($good))"} 60|Out-Null
    Wait-Test 'relay connected again' {(Count-Log 'state Connected') -gt $connected}|Out-Null
    if((Version) -ne $good){throw "Installed $(Version)."}
    $manifest=Get-Content (Join-Path $install 'package-manifest.json') -Raw|ConvertFrom-Json
    foreach($file in $manifest.files){if((Get-FileHash (Join-Path $install $file.path)).Hash.ToLowerInvariant() -ne $file.sha256){throw "Installed file differs: $($file.path)"}}
    if((Get-Content "$data\settings.json" -Raw|ConvertFrom-Json).RelayFolder -ne $folder){throw 'Settings lost.'}
    $tries=Count-Log 'update_started'
    Start-Sleep 9
    if((Count-Log 'update_started') -ne $tries -or (Running).Count -ne 1){throw 'Updated again.'}
    if($Setup){
        $results.installedApps=(Get-ItemProperty $entry).DisplayVersion
        if($results.installedApps -ne $good){throw "Installed apps shows $($results.installedApps)."}
    }
    $results.good="$(Version) installed by itself, relay started again"
    Close-App
    if(Running){throw 'App processes left.'}
    $results.passed=$true
    $results|ConvertTo-Json|Tee-Object (Join-Path $OutputDir 'update.json')
}finally{
    Get-CimInstance Win32_Process -Filter "Name='TeamsRelay.Windows.exe'"|Where-Object{$_.ExecutablePath -eq $exe -or "$($_.ExecutablePath)".StartsWith($work,[StringComparison]::OrdinalIgnoreCase)}|ForEach-Object{Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue}
    if($server -and -not $server.HasExited){Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue}
    if($Setup -and (Test-Path (Join-Path $install 'unins000.exe'))){Start-Process (Join-Path $install 'unins000.exe') -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART' -Wait|Out-Null}
    if(Test-Path $log){Copy-Item $log (Join-Path $OutputDir 'update-relay.log') -Force}
    Get-ChildItem 'HKCU:\Control Panel\NotifyIconSettings' -ErrorAction SilentlyContinue|Where-Object{(Get-ItemProperty $_.PSPath).ExecutablePath -eq $exe}|Remove-Item -Recurse
    Start-Sleep 1
    Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
}
