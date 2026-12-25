[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Setup,
    [string]$OutputDir=(Join-Path $env:LOCALAPPDATA ('Temp/opencode/teamsrelay-installer-'+(Get-Date -Format 'yyyyMMdd-HHmmss')))
)
# Silent install, reinstall over a running copy and uninstall of the real package for the current user, in the real program
# folder. The relay in it runs on its own Node.js against tests/fake-site.mjs, with a data folder and settings of the test:
# headless Edge, no Teams. Refuses to run where the app is installed already. The value that starts the app at sign-in is
# saved first and put back at the end.
$ErrorActionPreference='Stop'
. (Join-Path $PSScriptRoot 'test-support.ps1')
$Setup=(Resolve-Path $Setup).Path
New-Item -ItemType Directory -Force $OutputDir|Out-Null
$OutputDir=(Resolve-Path $OutputDir).Path
$install=Join-Path $env:LOCALAPPDATA 'Programs\TeamsRelay Windows'
$exe=Join-Path $install 'TeamsRelay.Windows.exe'
$data=Join-Path $OutputDir 'settings dir';$folder=Join-Path $OutputDir 'data folder'
$log=Join-Path $data 'Logs\relay.log';$hits=Join-Path $OutputDir 'site.log'
$runKey='HKCU:\Software\Microsoft\Windows\CurrentVersion\Run';$runName='TeamsRelayWindows'
$entry='HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\{4f3a1c52-6d0e-4b8e-9a77-2f1c0de5b6a4}_is1'
$shortcut=Join-Path ([Environment]::GetFolderPath('Programs')) 'TeamsRelay Windows.lnk'
if((Test-Path $entry) -or (Test-Path $install)){throw 'TeamsRelay Windows is installed here already.'}
$results=[ordered]@{};$step=0;$site=$null
$saved=(Get-ItemProperty $runKey -ErrorAction SilentlyContinue).$runName
function Run-Value{(Get-ItemProperty $runKey -ErrorAction SilentlyContinue).$runName}
function Running{Get-CimInstance Win32_Process|Where-Object{$_.ExecutablePath -eq $exe -and $_.CommandLine -notmatch '--send-stop'}}
function Ours{@(Get-CimInstance Win32_Process|Where-Object{"$($_.ExecutablePath)".StartsWith($install,[StringComparison]::OrdinalIgnoreCase) -or "$($_.CommandLine)".Contains($folder)})}
function Read-Log{if(Test-Path $log){Get-Content $log -Raw}else{''}}
function Count-Log([string]$Pattern){[regex]::Matches((Read-Log),$Pattern).Count}
function Install([string]$More){
    $script:step++
    $p=Start-Process $Setup -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART',"/DATADIR=`"$data`"","/LOG=`"$OutputDir\setup-$script:step.log`"",$More -PassThru
    # -Wait would also wait for the app that the setup starts again
    if(-not $p.WaitForExit(180000)){throw "Setup still running, log setup-$script:step.log"}
    if($p.ExitCode -ne 0){throw "Setup exit $($p.ExitCode), log setup-$script:step.log"}
}
function Uninstall{
    Start-Process (Join-Path $install 'unins000.exe') -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART' -Wait|Out-Null
    Wait-Test 'uninstalled' {-not (Test-Path $install) -and -not (Test-Path $entry)} 90|Out-Null
}
try{
    $port=Get-Random -Minimum 20000 -Maximum 40000;$token=[guid]::NewGuid().ToString('N')
    New-DataFolder $folder $port $token
    $site=Start-FakeSite $port $token $hits
    $envBefore=(Get-FileHash "$folder\relay.env").Hash

    # 1. program, relay, shortcut, entry in Installed apps, start at sign-in, data folder
    Install "/DATAFOLDER=`"$folder`""
    $manifest=Get-Content (Join-Path $install 'package-manifest.json') -Raw|ConvertFrom-Json
    foreach($file in $manifest.files){if((Get-FileHash (Join-Path $install $file.path)).Hash.ToLowerInvariant() -ne $file.sha256){throw "Installed file differs: $($file.path)"}}
    $results.version=(Get-ItemProperty $entry).DisplayVersion;$results.files=$manifest.files.Count
    if($results.version -ne $manifest.version){throw 'Version in Installed apps differs.'}
    if((New-Object -ComObject WScript.Shell).CreateShortcut($shortcut).TargetPath -ne $exe){throw 'Start menu shortcut wrong.'}
    if((Run-Value) -ne "`"$exe`""){throw "Run value: $(Run-Value)"}
    if((Get-Content "$data\settings.json" -Raw|ConvertFrom-Json).DataFolder -ne $folder){throw 'Data folder not saved.'}
    if(Running){throw 'A silent first install started the app.'}
    $results.installed=$install

    # 2. the relay of the package, from its own Node.js, reaches the site it joins
    Start-Process $exe -ArgumentList "--data-dir `"$data`" --update-url http://127.0.0.1:9/none.json"
    Wait-Test 'sync at the site' {(Test-Path $hits) -and (Get-Content $hits -Raw) -match 'POST /api/relay/sync\r?\n'} 60|Out-Null
    Wait-Test 'Edge started by the relay' {(Read-Log) -match 'browser=msedge' -and (Read-Log) -match 'browser: started'} 30|Out-Null
    if((Get-Content $hits -Raw) -match ' 401'){throw 'The site refused the token.'}
    $relay=@(Get-CimInstance Win32_Process -Filter "Name='node.exe'"|Where-Object ParentProcessId -eq (Running).ProcessId)
    if($relay.Count -ne 1 -or $relay[0].ExecutablePath -ne "$install\relay\node.exe"){throw "Relay on $($relay.ExecutablePath)."}
    if(-not (Test-Path "$folder\state\relay.db")){throw 'No relay.db in the data folder.'}
    $results.relay="$($relay[0].CommandLine)";$results.site=@(Get-Content $hits|Group-Object|ForEach-Object Name) -join ', '

    # 3. a reinstall over it: relay stopped, app running again, settings kept
    $first=(Running).ProcessId;$starts=Count-Log 'relay: start '
    Install '/MERGETASKS="!startup"'
    if(Get-Process -Id $first -ErrorAction SilentlyContinue){throw 'The old copy still runs.'}
    if((Count-Log 'tray: relay_stopped\r?\n') -ne 1){throw 'The relay was not stopped cleanly by the reinstall.'}
    Wait-Test 'app running again' {(Running) -and (Count-Log 'relay: start ') -gt $starts} 60|Out-Null
    if($null -ne (Run-Value)){throw 'Start at sign-in left after turning it off.'}
    if((Get-Content "$data\settings.json" -Raw|ConvertFrom-Json).DataFolder -ne $folder){throw 'Data folder lost.'}
    $results.reinstall='running copy closed with its relay and started again, settings kept'

    # 4. uninstall while it runs: relay stopped, everything of the program gone, settings and data left
    Install '/MERGETASKS="startup"'
    Wait-Test 'running' {(Count-Log 'relay: start ') -gt $starts+1} 60|Out-Null
    Uninstall
    if(Ours){throw "Still running: $((Ours).CommandLine -join '; ')"}
    if((Count-Log 'tray: relay_stopped\r?\n') -ne 3){throw 'The relay was not stopped cleanly by the uninstall.'}
    if(Test-Path $shortcut){throw 'Start menu shortcut left.'}
    if($null -ne (Run-Value)){throw 'Start at sign-in left.'}
    if(-not (Test-Path "$data\settings.json") -or -not (Test-Path "$folder\state\relay.db") -or (Get-FileHash "$folder\relay.env").Hash -ne $envBefore){throw 'Settings or data changed.'}
    $results.uninstall='program with its relay, shortcut, entry and start at sign-in gone, settings and data kept'

    # 5. a start at sign-in that belongs to another copy survives
    Install '/MERGETASKS="!startup"'
    Set-ItemProperty $runKey $runName '"C:\Other copy\TeamsRelay.Windows.exe"'
    Uninstall
    if((Run-Value) -ne '"C:\Other copy\TeamsRelay.Windows.exe"'){throw 'Start at sign-in of another copy removed.'}
    $results.otherCopy='its start at sign-in kept'
    $results.passed=$true
    $results|ConvertTo-Json|Tee-Object (Join-Path $OutputDir 'installer.json')
}finally{
    Running|ForEach-Object{Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue}
    if($site -and -not $site.HasExited){Stop-Process -Id $site.Id -Force -ErrorAction SilentlyContinue}
    if(Test-Path (Join-Path $install 'unins000.exe')){Start-Process (Join-Path $install 'unins000.exe') -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART' -Wait|Out-Null}
    if($null -eq $saved){Remove-ItemProperty $runKey $runName -ErrorAction SilentlyContinue}else{Set-ItemProperty $runKey $runName $saved}
    Get-ChildItem 'HKCU:\Control Panel\NotifyIconSettings' -ErrorAction SilentlyContinue|Where-Object{(Get-ItemProperty $_.PSPath).ExecutablePath -eq $exe}|Remove-Item -Recurse
}
