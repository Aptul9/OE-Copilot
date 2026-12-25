[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Setup,
    [string]$OutputDir=(Join-Path $env:LOCALAPPDATA ('Temp/opencode/teamsrelay-installer-'+(Get-Date -Format 'yyyyMMdd-HHmmss')))
)
# Silent install, reinstall over a running copy and uninstall for the current user, in the real program folder, with its own
# data folder (/DATADIR) and tests/fake-relay.cjs as the relay. Refuses to run where the app is installed already. The value
# that starts the app at sign-in is saved first and put back at the end.
$ErrorActionPreference='Stop'
$Setup=(Resolve-Path $Setup).Path
$root=Split-Path $PSScriptRoot -Parent
New-Item -ItemType Directory -Force $OutputDir|Out-Null
$OutputDir=(Resolve-Path $OutputDir).Path
$install=Join-Path $env:LOCALAPPDATA 'Programs\TeamsRelay Windows'
$exe=Join-Path $install 'TeamsRelay.Windows.exe'
$data=Join-Path $OutputDir 'data dir';$folder=Join-Path $OutputDir 'relay folder'
$log=Join-Path $data 'Logs\relay.log'
$runKey='HKCU:\Software\Microsoft\Windows\CurrentVersion\Run';$runName='TeamsRelayWindows'
$entry='HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\{4f3a1c52-6d0e-4b8e-9a77-2f1c0de5b6a4}_is1'
$shortcut=Join-Path ([Environment]::GetFolderPath('Programs')) 'TeamsRelay Windows.lnk'
if((Test-Path $entry) -or (Test-Path $install)){throw 'TeamsRelay Windows is installed here already.'}
$results=[ordered]@{};$step=0
$saved=(Get-ItemProperty $runKey -ErrorAction SilentlyContinue).$runName
function Wait-Test([string]$Label,[scriptblock]$Condition,[int]$Seconds=30){$until=[DateTime]::UtcNow.AddSeconds($Seconds);do{$value=& $Condition;if($value){return $value};Start-Sleep -Milliseconds 250}while([DateTime]::UtcNow -lt $until);throw "Timed out: $Label"}
function Run-Value{(Get-ItemProperty $runKey -ErrorAction SilentlyContinue).$runName}
function Running{Get-CimInstance Win32_Process|Where-Object{$_.ExecutablePath -eq $exe -and $_.CommandLine -notmatch '--send-stop'}}
function Read-Log{if(Test-Path $log){Get-Content $log -Raw}else{''}}
function Install([string]$More){
    $script:step++
    $p=Start-Process $Setup -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART',"/DATADIR=`"$data`"","/LOG=`"$OutputDir\setup-$script:step.log`"",$More -PassThru
    # -Wait would also wait for the app that the setup starts again
    if(-not $p.WaitForExit(120000)){throw "Setup still running, log setup-$script:step.log"}
    if($p.ExitCode -ne 0){throw "Setup exit $($p.ExitCode), log setup-$script:step.log"}
}
function Uninstall{
    Start-Process (Join-Path $install 'unins000.exe') -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART' -Wait|Out-Null
    Wait-Test 'uninstalled' {-not (Test-Path $install) -and -not (Test-Path $entry)} 90|Out-Null
}
try{
    New-Item -ItemType Directory -Force "$folder\dist"|Out-Null
    Copy-Item "$root\tests\fake-relay.cjs" "$folder\dist\relay.cjs"
    [IO.File]::WriteAllText("$folder\control.json",'{"state":"connected"}')

    # 1. program, shortcut, entry in Installed apps, start at sign-in, relay folder
    Install "/RELAYDIR=`"$folder`""
    $manifest=Get-Content (Join-Path $install 'package-manifest.json') -Raw|ConvertFrom-Json
    foreach($file in $manifest.files){if((Get-FileHash (Join-Path $install $file.path)).Hash.ToLowerInvariant() -ne $file.sha256){throw "Installed file differs: $($file.path)"}}
    $results.version=(Get-ItemProperty $entry).DisplayVersion
    if($results.version -ne $manifest.version){throw 'Version in Installed apps differs.'}
    if((New-Object -ComObject WScript.Shell).CreateShortcut($shortcut).TargetPath -ne $exe){throw 'Start menu shortcut wrong.'}
    if((Run-Value) -ne "`"$exe`""){throw "Run value: $(Run-Value)"}
    if((Get-Content "$data\settings.json" -Raw|ConvertFrom-Json).RelayFolder -ne $folder){throw 'Relay folder not saved.'}
    if(Running){throw 'A silent first install started the app.'}
    $results.installed=$install

    # 2. what the sign-in to Windows would run, then a reinstall over it: relay stopped, app running again, settings kept
    Start-Process $exe -ArgumentList "--data-dir `"$data`" --update-url http://127.0.0.1:9/none.json"
    Wait-Test 'relay connected' {(Read-Log) -match 'tray: state Connected'}|Out-Null
    $first=(Running).ProcessId
    Install '/MERGETASKS="!startup"'
    if((Read-Log) -notmatch 'fake: stopping'){throw 'The relay was not stopped by the reinstall.'}
    if(Get-Process -Id $first -ErrorAction SilentlyContinue){throw 'The old copy still runs.'}
    Wait-Test 'app running again' {(Running) -and [regex]::Matches((Read-Log),'tray: state Connected').Count -eq 2}|Out-Null
    if($null -ne (Run-Value)){throw 'Start at sign-in left after turning it off.'}
    if((Get-Content "$data\settings.json" -Raw|ConvertFrom-Json).RelayFolder -ne $folder){throw 'Relay folder lost.'}
    $results.reinstall='running copy closed with its relay and started again, settings kept'

    # 3. uninstall while it runs: relay stopped, everything of the program gone, settings and log left
    Install '/MERGETASKS="startup"'
    Wait-Test 'running' {[regex]::Matches((Read-Log),'tray: state Connected').Count -eq 3}|Out-Null
    Uninstall
    if(Running){throw 'The app still runs.'}
    if([regex]::Matches((Read-Log),'fake: stopping').Count -ne 3){throw 'The relay was not stopped by the uninstall.'}
    if(Test-Path $shortcut){throw 'Start menu shortcut left.'}
    if($null -ne (Run-Value)){throw 'Start at sign-in left.'}
    if(-not (Test-Path "$data\settings.json")){throw 'Settings removed.'}
    $results.uninstall='folder, shortcut, entry and start at sign-in gone, settings and log kept'

    # 4. a start at sign-in that belongs to another copy survives
    Install '/MERGETASKS="!startup"'
    Set-ItemProperty $runKey $runName '"C:\Other copy\TeamsRelay.Windows.exe"'
    Uninstall
    if((Run-Value) -ne '"C:\Other copy\TeamsRelay.Windows.exe"'){throw 'Start at sign-in of another copy removed.'}
    $results.otherCopy='its start at sign-in kept'
    $results.passed=$true
    $results|ConvertTo-Json|Tee-Object (Join-Path $OutputDir 'installer.json')
}finally{
    Running|ForEach-Object{Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue}
    if(Test-Path (Join-Path $install 'unins000.exe')){Start-Process (Join-Path $install 'unins000.exe') -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART' -Wait|Out-Null}
    if($null -eq $saved){Remove-ItemProperty $runKey $runName -ErrorAction SilentlyContinue}else{Set-ItemProperty $runKey $runName $saved}
    Get-ChildItem 'HKCU:\Control Panel\NotifyIconSettings' -ErrorAction SilentlyContinue|Where-Object{(Get-ItemProperty $_.PSPath).ExecutablePath -eq $exe}|Remove-Item -Recurse
}
