[CmdletBinding()]
param(
    [string]$OutputDir=(Join-Path $env:LOCALAPPDATA ('Temp/opencode/teamsrelay-update-'+(Get-Date -Format 'yyyyMMdd-HHmmss'))),
    # a relay built by tools/build-relay.ps1 for the first and the good version, in the place of tests/fake-relay.cjs;
    # on its Rust engine
    [string]$RelayDir=''
)
# Updates of the installed app against a local web server. Refused or given up, with app and relay of before back: a wrong
# SHA-256, a version that ends at its start, one that hangs, one whose relay keeps stopping. Put off: a good version during a
# call. Then the good one replaces app and relay. The packages are this source with higher version numbers. Installs in the
# real program folder and removes it at the end; refuses to run where the app is installed already.
$ErrorActionPreference='Stop'
. (Join-Path $PSScriptRoot 'test-support.ps1')
New-Item -ItemType Directory -Force $OutputDir|Out-Null
$OutputDir=(Resolve-Path $OutputDir).Path
$work=Join-Path $OutputDir ('run-'+[guid]::NewGuid().ToString('N').Substring(0,8))
$served=Join-Path $work 'served';$data=Join-Path $work 'settings dir';$folder=Join-Path $work 'data folder'
$install=Join-Path $env:LOCALAPPDATA 'Programs\TeamsRelay Windows'
$entry='HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\{4f3a1c52-6d0e-4b8e-9a77-2f1c0de5b6a4}_is1'
if((Test-Path $entry) -or (Test-Path $install)){throw 'TeamsRelay Windows is installed here already.'}
New-Item -ItemType Directory -Force $served,$data|Out-Null
$exe=Join-Path $install 'TeamsRelay.Windows.exe'
$log=Join-Path $data 'Logs\relay.log'
$results=[ordered]@{};$server=$null;$site=$null
# what a relay that works shows here: the real one has no Teams to connect to
$works='state (Connected|Offline|Sign-in needed)'
$settle=if($RelayDir){400}else{60}
function Read-Log{if(Test-Path $log){Get-Content $log -Raw}else{''}}
function Count-Log([string]$Pattern){[regex]::Matches((Read-Log),$Pattern).Count}
function Version{[Reflection.AssemblyName]::GetAssemblyName($exe).Version.ToString(3)}
function Hashes{(Get-ChildItem $install -File -Recurse|Where-Object Name -notlike 'unins*'|Sort-Object FullName|ForEach-Object{$_.FullName+' '+(Get-FileHash $_.FullName).Hash}) -join "`n"}
function Running{@(Get-CimInstance Win32_Process|Where-Object{$_.ExecutablePath -eq $exe -and $_.CommandLine -notmatch '--send-stop|--close-running'})}
function Start-App{Start-Process $exe -ArgumentList "--data-dir `"$data`" --update-url $url"}
function Close-App{$p=Start-Process $exe -ArgumentList "--close-running --data-dir `"$data`"" -PassThru;$null=$p.Handle;if(-not $p.WaitForExit(90000) -or $p.ExitCode -ne 3){throw "Close: $($p.ExitCode)."}}
# this source as build $Build, with a change in Program.cs, and with $Relay as its relay
function New-Package([string]$Name,[int]$Build,[string]$Relay,[string]$To=''){
    $src=Join-Path $work "src-$Name";$run='return Run(args, root);'
    Copy-Item (Join-Path $root 'src') $src -Recurse
    $program=Join-Path $src 'Program.cs';$text=[IO.File]::ReadAllText($program)
    if(-not $text.Contains($run)){throw "Program.cs no longer has: $run"}
    if($To){[IO.File]::WriteAllText($program,$text.Replace($run,$To))}
    & (Join-Path $root 'build.ps1') -SourceDir $src -OutputDir "$work\bin-$Name" -BuildNumber $Build|Out-Null
    & (Join-Path $root 'tools\package.ps1') -OutputDirectory "$work\package-$Name" -BinDir "$work\bin-$Name" -RelayDir $Relay|Out-Null
    (Get-Content "$work\package-$Name\TeamsRelay-Windows-x64.json" -Raw|ConvertFrom-Json).version
}
function Publish([string]$Name){Copy-Item "$work\package-$Name\TeamsRelay-Windows-x64.zip","$work\package-$Name\TeamsRelay-Windows-x64.json" $served -Force}
try{
    $port=Get-Random -Minimum 20000 -Maximum 40000;$token=[guid]::NewGuid().ToString('N')
    New-DataFolder $folder $port $token -Engine $(if($RelayDir){'rust'}else{'browser'})
    $site=Start-FakeSite $port $token (Join-Path $OutputDir 'site.log')
    if($RelayDir){$RelayDir=(Resolve-Path $RelayDir).Path}else{$RelayDir=Join-Path $work 'relay';New-FakeRelay $RelayDir}
    New-FakeRelay "$work\relay-broken" 'console.error("relay: broken on purpose"); process.exit(3);'
    $first=New-Package 'first' 1 $RelayDir
    & (Join-Path $root 'tools\installer.ps1') -OutputDirectory "$work\package-first" -Icon "$work\bin-first\icons\app.ico"|Out-Null
    $ends=New-Package 'ends' 2 $RelayDir 'return 9;'
    $hangs=New-Package 'hangs' 3 $RelayDir 'System.Threading.Thread.Sleep(-1); return 0;'
    $relay=New-Package 'relay' 4 "$work\relay-broken"
    $good=New-Package 'good' 5 $RelayDir
    $p=Start-Process "$work\package-first\TeamsRelay-Windows-x64-Setup.exe" -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART','/MERGETASKS="!startup"',"/DATADIR=`"$data`"","/DATAFOLDER=`"$folder`"" -PassThru
    $null=$p.Handle
    if(-not $p.WaitForExit(180000)){throw 'Setup still running.'}
    if($p.ExitCode -ne 0){throw "Setup exit $($p.ExitCode)."}
    if((Version) -ne $first){throw "Installed $(Version)."}
    $results.installed=$first;$results.published="$ends (ends), $hangs (hangs), $relay (broken relay), $good (good)"
    $before=Hashes
    $web=$port+2
    $url="http://127.0.0.1:$web/TeamsRelay-Windows-x64.json"
    $server=Start-Process python -ArgumentList "-m http.server $web --bind 127.0.0.1 --directory `"$served`"" -PassThru -WindowStyle Hidden

    # 1. SHA-256 published for another file: refused, nothing changed, the app and its relay go on
    Publish 'good'
    $json=Join-Path $served 'TeamsRelay-Windows-x64.json'
    [IO.File]::WriteAllText($json,([IO.File]::ReadAllText($json) -replace '"sha256":"[0-9a-f]{64}"',('"sha256":"'+('f'*64)+'"')))
    Wait-Test 'server' {try{(Invoke-WebRequest $url -TimeoutSec 2).StatusCode -eq 200}catch{$false}} 15|Out-Null
    Start-App
    Wait-Test 'wrong hash refused' {(Read-Log) -match 'tray: update_failed (SHA-256.*)'} $settle|Out-Null
    $results.wrongHash=[regex]::Match((Read-Log),'tray: update_failed (SHA-256[^\r\n]*)').Groups[1].Value
    Start-Sleep 2
    if((Hashes) -ne $before -or (Running).Count -ne 1 -or (Count-Log 'relay_stopped')){throw 'The refused package changed something.'}
    Close-App

    # 2. versions that do not work: app and relay of before come back, run, and do not try that version again by themselves
    $cases=@(
        @{name='ends';version=$ends;reason="Version $([regex]::Escape($ends)) ended at start \(exit code 9\)"},
        @{name='hangs';version=$hangs;reason="Version $([regex]::Escape($hangs)) did not start in time"},
        @{name='relay';version=$relay;reason="The relay of version $([regex]::Escape($relay)) does not work here"}
    )
    foreach($case in $cases){
        Publish $case.name
        $started=Count-Log 'tray: start version'
        Start-App
        Wait-Test "$($case.version) applied" {(Read-Log) -match "update_applied $([regex]::Escape($case.version))"} $settle|Out-Null
        Wait-Test "$($case.version) given up" {(Read-Log) -match "update_failed $($case.reason)"} 120|Out-Null
        $starts=if($case.name -eq 'relay'){3}else{2}
        Wait-Test 'version of before running' {(Count-Log 'tray: start version') -eq $started+$starts -and (Running).CommandLine -match '--update-failed'}|Out-Null
        $text=Read-Log;$back=$text.LastIndexOf('tray: start version')
        Wait-Test 'its relay works' {(Read-Log).Substring($back) -match $works} $settle|Out-Null
        $tries=Count-Log 'update_started'
        Start-Sleep 9
        if((Count-Log 'update_started') -ne $tries){throw 'Refused version tried again.'}
        if((Running).Count -ne 1){throw "$((Running).Count) copies running."}
        if((Hashes) -ne $before){throw 'The files of before are not back.'}
        $results[$case.name]="$($case.version) given up, $(Version) back with its relay"
        Close-App
    }

    # 3. a good version during a call waits for its end, then replaces app and relay
    Publish 'good'
    if(Test-Path "$work\relay"){
        [IO.File]::WriteAllText("$folder\control.json",'{"state":"connected","busy":true}')
        Start-App
        Wait-Test 'put off' {(Read-Log) -match "update_postponed $([regex]::Escape($good))"}|Out-Null
        $tries=Count-Log 'update_started'
        Start-Sleep 12
        if((Count-Log 'update_started') -ne $tries -or (Version) -ne $first){throw 'Updated during a call.'}
        [IO.File]::WriteAllText("$folder\control.json",'{"state":"connected"}')
        $results.call="$good put off until its end"
    }else{Start-App}
    Wait-Test 'good version confirmed' {(Read-Log) -match "update_confirmed $([regex]::Escape($good))"} ($settle*2)|Out-Null
    if((Version) -ne $good -or (Get-Content "$install\relay\version.txt" -Raw) -ne $good){throw "Installed $(Version)."}
    if((Test-Path "$work\relay") -and (Read-Log) -notmatch "package=$([regex]::Escape($good)) "){throw 'The relay is not the one of the new version.'}
    $manifest=Get-Content (Join-Path $install 'package-manifest.json') -Raw|ConvertFrom-Json
    foreach($file in $manifest.files){if((Get-FileHash (Join-Path $install $file.path)).Hash.ToLowerInvariant() -ne $file.sha256){throw "Installed file differs: $($file.path)"}}
    if((Get-Content "$data\settings.json" -Raw|ConvertFrom-Json).DataFolder -ne $folder){throw 'Settings lost.'}
    $tries=Count-Log 'update_started'
    Start-Sleep 9
    if((Count-Log 'update_started') -ne $tries -or (Running).Count -ne 1){throw 'Updated again.'}
    if(Get-ChildItem $install|Where-Object Name -match '\.(old|new)$'){throw 'Files of the swap left.'}
    $results.installedApps=(Get-ItemProperty $entry).DisplayVersion
    if($results.installedApps -ne $good){throw "Installed apps shows $($results.installedApps)."}
    $results.good="$(Version) installed by itself with its relay, $($manifest.files.Count) files as in the manifest"
    Close-App
    if(Running){throw 'App processes left.'}
    $results.passed=$true
    $results|ConvertTo-Json|Tee-Object (Join-Path $OutputDir 'update.json')
}finally{
    Get-CimInstance Win32_Process -Filter "Name='TeamsRelay.Windows.exe'"|Where-Object{$_.ExecutablePath -eq $exe -or "$($_.ExecutablePath)".StartsWith($work,[StringComparison]::OrdinalIgnoreCase)}|ForEach-Object{Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue}
    foreach($owned in $server,$site){if($owned -and -not $owned.HasExited){Stop-Process -Id $owned.Id -Force -ErrorAction SilentlyContinue}}
    if(Test-Path (Join-Path $install 'unins000.exe')){Start-Process (Join-Path $install 'unins000.exe') -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART' -Wait|Out-Null}
    if(Test-Path $log){Copy-Item $log (Join-Path $OutputDir 'update-relay.log') -Force}
    Get-ChildItem 'HKCU:\Control Panel\NotifyIconSettings' -ErrorAction SilentlyContinue|Where-Object{(Get-ItemProperty $_.PSPath).ExecutablePath -eq $exe}|Remove-Item -Recurse
    Start-Sleep 1
    Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
}
