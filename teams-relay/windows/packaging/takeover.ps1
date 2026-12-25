<#
Hands a relay that pm2 runs on this PC over to the tray app, and back with -Undo. No administrator rights.
  powershell -NoProfile -ExecutionPolicy Bypass -File takeover.ps1 -DataFolder C:\path\to\teamsrelay\app [-Engine browser]
  powershell -NoProfile -ExecutionPolicy Bypass -File takeover.ps1 -Undo [-RestoreDb]

Takeover: copies of relay.env, relay.db, the pm2 list and the settings of the app go aside; the relay leaves pm2 (pm2 save)
and the scheduled task is disabled; the app gets the data folder, the engine and its start at sign-in, and starts. A step
that fails puts everything back. dist/ and node_modules of the old relay are not touched.
-Undo: the app closes and no longer starts at sign-in; relay.env, task and pm2 are as before and pm2 starts its relay again.
relay.db stays the current one, with the messages that came in meanwhile, unless -RestoreDb puts the copy back.
#>
[CmdletBinding()]
param(
    [string]$DataFolder='',
    # what reads Teams from now on, RELAY_ENGINE in relay.env
    [ValidateSet('rust','browser')][string]$Engine='rust',
    [switch]$Undo,
    [switch]$RestoreDb,
    # leaves the scheduled task on, for a PC where pm2 runs something else that it has to start
    [switch]$KeepTask,
    [string]$Pm2App='teamsrelay',
    [string]$TaskName='TeamsRelay',
    [string]$Pm2='',
    # settings and logs of the app, and the copies in takeover\; another one only for tests
    [string]$AppData=(Join-Path $env:LOCALAPPDATA 'TeamsRelayWindows')
)
$ErrorActionPreference='Stop'
$exe=Join-Path $PSScriptRoot 'TeamsRelay.Windows.exe'
$node=Join-Path $PSScriptRoot 'relay\node.exe'
$helper=Join-Path $PSScriptRoot 'relay\takeover.cjs'
$aside=Join-Path $AppData 'takeover'
$record=Join-Path $aside 'takeover.json'
$settings=Join-Path $AppData 'settings.json'
$dump=Join-Path $(if($env:PM2_HOME){$env:PM2_HOME}else{Join-Path $env:USERPROFILE '.pm2'}) 'dump.pm2'
foreach($file in $exe,$node,$helper){if(-not (Test-Path -LiteralPath $file)){throw "Missing: $file"}}

function Say([string]$Text){Write-Output "takeover: $Text"}
# programs that write to stderr on success too: judged by their exit code
function Run([string]$File,[string[]]$Arguments){
    $ErrorActionPreference='Continue'
    $out=(& $File @Arguments 2>&1|ForEach-Object{"$_"}|Out-String).Trim()
    if($LASTEXITCODE -ne 0){throw "$(Split-Path $File -Leaf) $($Arguments[0]) failed ($LASTEXITCODE): $out"}
    $out
}
function App([string]$Arguments,[int[]]$Good=@(0)){
    $p=Start-Process $exe -ArgumentList "$Arguments --data-dir `"$AppData`"" -PassThru
    $null=$p.Handle
    if(-not $p.WaitForExit(90000)){throw "TeamsRelay $Arguments does not end."}
    if($Good -notcontains $p.ExitCode){throw "TeamsRelay $Arguments failed ($($p.ExitCode)), see $AppData\Logs\relay.log"}
}
# above 0 running, 0 known but stopped, -1 unknown to pm2
function Relay-Pid{
    $found=-1
    foreach($line in (Run $Pm2 @('pid',$Pm2App)) -split "`r?`n"){$number=0;if([int]::TryParse($line.Trim(),[ref]$number)){$found=$number}}
    $found
}
function Wait-For([string]$What,[int]$Seconds,[scriptblock]$Condition){
    for($until=(Get-Date).AddSeconds($Seconds);(Get-Date) -lt $until;Start-Sleep -Milliseconds 500){if(& $Condition){return}}
    throw "$What did not happen within $Seconds s."
}
# not Get-FileHash: Windows PowerShell started from PowerShell 7 does not find it
function Hash([string]$File){
    $sha=[Security.Cryptography.SHA256]::Create()
    try{[BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($File)))}finally{$sha.Dispose()}
}
function Holder{
    try{$lock=[IO.File]::ReadAllText((Join-Path $was.stateDir 'relay.lock'))|ConvertFrom-Json}catch{return 0}
    if(Get-Process -Id $lock.pid -ErrorAction SilentlyContinue){$lock.pid}else{0}
}
function Save-Record{[IO.File]::WriteAllText($record,($was|ConvertTo-Json))}

function Put-Back{
    App '--close-running' @(0,3)
    App '--install-settings --startup off'
    $envFile=Join-Path $was.dataFolder 'relay.env'
    if($was.envAfter -and (Hash $envFile) -ne $was.envAfter){
        App "--install-settings --startup off --data-folder `"$($was.dataFolder)`" --engine $(if($was.engine){$was.engine}else{'browser'})"
        Say 'relay.env was edited after the takeover: only its engine is as before'
    }else{Copy-Item -LiteralPath (Join-Path $aside 'relay.env') $envFile}
    if(Test-Path -LiteralPath (Join-Path $aside 'settings.json')){Copy-Item -LiteralPath (Join-Path $aside 'settings.json') $settings}
    else{Remove-Item -LiteralPath $settings -ErrorAction SilentlyContinue}
    if($RestoreDb){
        $db=Join-Path $was.stateDir 'relay.db'
        Remove-Item -LiteralPath "$db-wal","$db-shm" -ErrorAction SilentlyContinue
        Copy-Item -LiteralPath (Join-Path $aside 'relay.db') $db
        Say 'relay.db is the copy taken at the takeover'
    }
    if($was.taskDisabled){[void](Enable-ScheduledTask -TaskName $was.task);Say "scheduled task $($was.task) enabled"}
    if((Relay-Pid) -le 0){
        # the relay as pm2 knew it, beside what pm2 runs now
        [void](Run $node @($helper,'merge',$dump,(Join-Path $aside 'dump.pm2'),$Pm2App))
        [void](Run $Pm2 @('resurrect'))
        if((Relay-Pid) -le 0){[void](Run $Pm2 @('start',$Pm2App))}
    }
    Wait-For "The start of $Pm2App in pm2" 30 {(Relay-Pid) -gt 0}
    [void](Run $Pm2 @('save'))
    Move-Item -LiteralPath $aside "$aside-undone-$(Get-Date -Format 'yyyyMMdd-HHmmss')"
    Say "pm2 runs $Pm2App again (pid $(Relay-Pid)); the copies are in $aside-undone-*"
}

if($Undo){
    if(-not (Test-Path -LiteralPath $record)){throw "Nothing to undo: $record is not there."}
    $was=[IO.File]::ReadAllText($record)|ConvertFrom-Json
    $Pm2=$was.pm2;$Pm2App=$was.app
    Put-Back
    exit 0
}

if(Test-Path -LiteralPath $record){throw "Taken over already ($record): run it with -Undo first."}
if(-not $DataFolder){throw 'Which folder? -DataFolder is the one with relay.env and state.'}
$DataFolder=(Resolve-Path -LiteralPath $DataFolder).ProviderPath.TrimEnd('\')
$envFile=Join-Path $DataFolder 'relay.env'
if(-not (Test-Path -LiteralPath $envFile)){throw "No relay.env in $DataFolder"}
if(-not $Pm2){
    $Pm2=Join-Path $DataFolder 'node_modules\.bin\pm2.cmd'
    if(-not (Test-Path -LiteralPath $Pm2)){$Pm2=(Get-Command pm2.cmd -ErrorAction SilentlyContinue).Source}
    if(-not $Pm2){throw 'pm2 not found: give its path with -Pm2'}
}
if((Relay-Pid) -lt 0){throw "pm2 does not know $Pm2App, nothing to take over. Without pm2, choose the data folder from the menu of the app."}
$task=Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue

New-Item -ItemType Directory -Force $aside|Out-Null
[void](Run $Pm2 @('save'))
Copy-Item -LiteralPath $dump (Join-Path $aside 'dump.pm2')
Copy-Item -LiteralPath $envFile (Join-Path $aside 'relay.env')
if(Test-Path -LiteralPath $settings){Copy-Item -LiteralPath $settings (Join-Path $aside 'settings.json')}
$facts=Run $node @($helper,'facts',$DataFolder,$dump,$Pm2App)|ConvertFrom-Json
$was=[pscustomobject]@{at=(Get-Date -Format 's');dataFolder=$DataFolder;stateDir=$facts.stateDir;engine=$facts.engine;pm2=$Pm2;app=$Pm2App;task=$TaskName;taskDisabled=$false;envAfter=''}
Save-Record
try{
    [void](Run $Pm2 @('stop',$Pm2App))
    Wait-For 'The end of the relay of pm2' 30 {(Holder) -eq 0}
    Say (Run $node @($helper,'backup',(Join-Path $was.stateDir 'relay.db'),(Join-Path $aside 'relay.db')))
    [void](Run $Pm2 @('delete',$Pm2App))
    [void](Run $Pm2 @('save','--force'))
    Say "$Pm2App removed from pm2"
    if(-not $task){Say "no scheduled task $TaskName here"}
    elseif($KeepTask -or $task.State -eq 'Disabled'){Say "scheduled task $TaskName left $($task.State)"}
    else{[void](Disable-ScheduledTask -TaskName $TaskName);$was.taskDisabled=$true;Save-Record;Say "scheduled task $TaskName disabled"}
    if($facts.others -and $was.taskDisabled){Write-Warning "pm2 also runs $($facts.others): without the task nothing starts it at sign-in. -Undo, then again with -KeepTask, leaves the task on."}
    App '--close-running' @(0,3)
    App "--install-settings --startup on --data-folder `"$DataFolder`" --engine $Engine"
    $was.envAfter=Hash $envFile;Save-Record
    Start-Process $exe -ArgumentList "--data-dir `"$AppData`""
    Wait-For 'The start of the relay by the app' 60 {(Holder) -ne 0}
    Say "the app runs the relay (pid $(Holder)) on $DataFolder; the copies are in $aside"
}catch{
    $failure=$_
    Say "failed: $($failure.Exception.Message) Putting everything back."
    Put-Back
    throw $failure
}
