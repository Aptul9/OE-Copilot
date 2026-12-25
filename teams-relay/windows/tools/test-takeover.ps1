[CmdletBinding()]
param([string]$OutputDir=(Join-Path $env:LOCALAPPDATA ('Temp/opencode/teamsrelay-takeover-'+(Get-Date -Format 'yyyyMMdd-HHmmss'))))
# packaging/takeover.ps1 in Windows PowerShell, both ways, on a pm2 with its own PM2_HOME, two apps and a scheduled task under
# names of this test, a data folder and settings of its own, and tests/fake-relay.cjs as the relay of both sides. pm2 on
# Windows has one pipe for the whole machine: refuses to run beside another pm2. The value that starts the app at sign-in is
# saved first and put back at the end.
$ErrorActionPreference='Stop'
. (Join-Path $PSScriptRoot 'test-support.ps1')
if([IO.Directory]::GetFiles('\\.\pipe\') -contains '\\.\pipe\rpc.sock'){throw 'A pm2 runs on this machine already.'}
New-Item -ItemType Directory -Force $OutputDir|Out-Null
$OutputDir=(Resolve-Path $OutputDir).Path
$id=[guid]::NewGuid().ToString('N').Substring(0,6)
$work=Join-Path $OutputDir "run-$id"
$program=Join-Path $work 'program dir';$settings=Join-Path $work 'settings dir';$folder=Join-Path $work 'old relay'
$exe=Join-Path $program 'TeamsRelay.Windows.exe'
$name="tr-test-$id";$otherName="tr-test-other-$id";$task="TeamsRelayTest-$id"
$pm2=(Resolve-Path "$app\node_modules\.bin\pm2.cmd").Path
$savedHome=$env:PM2_HOME;$env:PM2_HOME=Join-Path $work 'pm2'
$runKey='HKCU:\Software\Microsoft\Windows\CurrentVersion\Run';$runName='TeamsRelayWindows'
$saved=(Get-ItemProperty $runKey -ErrorAction SilentlyContinue).$runName
$results=[ordered]@{}
function Run-Value{(Get-ItemProperty $runKey -ErrorAction SilentlyContinue).$runName}
function Pm2-List{@(& $pm2 jlist 2>$null|Out-String|ConvertFrom-Json -AsHashtable|ForEach-Object{"$($_.name)=$($_.pm2_env.status)"}|Sort-Object) -join ' '}
function Dump-List{@(Get-Content (Join-Path $env:PM2_HOME 'dump.pm2') -Raw|ConvertFrom-Json -AsHashtable|ForEach-Object{$_.name}|Sort-Object) -join ' '}
function Task-State{"$((Get-ScheduledTask -TaskName $task).State)"}
function Holder{try{$l=Get-Content "$folder\state\relay.lock" -Raw|ConvertFrom-Json}catch{return ''};$p=Get-CimInstance Win32_Process -Filter "ProcessId=$($l.pid)";if(-not $p){''}elseif($p.ExecutablePath -eq "$program\relay\node.exe"){'app'}else{'pm2'}}
function Rows([string]$Db){& "$program\relay\node.exe" -e "const D=require(process.argv[1]);const d=new D(process.argv[2],{readonly:true});console.log(d.prepare('SELECT count(*) n FROM t').get().n)" "$program\relay\node_modules\better-sqlite3" $Db}
function Takeover([string]$Label,[string[]]$More,[int]$Expected=0){
    # to files: a pm2 daemon started on the way would hold a pipe open for as long as it runs
    $quoted=@($More|ForEach-Object{"`"$_`""}) -join ' '
    $p=Start-Process powershell.exe -ArgumentList "-NoProfile -ExecutionPolicy Bypass -File `"$program\takeover.ps1`" -AppData `"$settings`" $quoted" -PassThru -WindowStyle Hidden -RedirectStandardOutput "$work\out.txt" -RedirectStandardError "$work\err.txt"
    $null=$p.Handle
    if(-not $p.WaitForExit(240000)){throw "$Label does not end."}
    $out=(Get-Content "$work\out.txt","$work\err.txt"|Out-String).Trim()
    [IO.File]::AppendAllText("$OutputDir\takeover.log","== $Label (exit $($p.ExitCode))`n$out`n")
    if(($p.ExitCode -ne 0) -ne ($Expected -ne 0)){throw "${Label}: exit $($p.ExitCode)`n$out"}
    $out
}
$give=@('-DataFolder',$folder,'-Pm2App',$name,'-TaskName',$task,'-Pm2',$pm2)
function Check-Before([string]$Label){
    $now=Pm2-List
    if($now -ne "$name=online $otherName=online"){throw "${Label}: pm2 has $now"}
    if((Dump-List) -ne "$name $otherName"){throw "${Label}: pm2 saved $(Dump-List)"}
    if((Task-State) -ne 'Ready'){throw "${Label}: task $(Task-State)"}
    Wait-Test "${Label}: relay of pm2" {(Holder) -eq 'pm2'}|Out-Null
    if(Get-CimInstance Win32_Process|Where-Object{$_.ExecutablePath -eq $exe}){throw "${Label}: the app runs."}
    if($null -ne (Run-Value)){throw "${Label}: start at sign-in left."}
    if((Get-Content "$settings\settings.json" -Raw) -ne $settingsBefore){throw "${Label}: settings differ."}
}
try{
    # the old relay: its own dist/, relay.env, a database with rows still in its write-ahead log
    New-Item -ItemType Directory -Force $program,$settings,"$folder\dist","$folder\state"|Out-Null
    Copy-Item "$root\tests\fake-relay.cjs" "$folder\dist\relay.cjs"
    [IO.File]::WriteAllText("$folder\relay.env","# mine`r`nSTATE_DIR=state`r`nSERVER_TOKEN=takeover-secret-value")
    [IO.File]::WriteAllText("$folder\state\token",'x');[IO.File]::WriteAllText("$folder\control.json",'{"state":"connected"}')
    $settingsBefore='{"DataFolder":"","RefusedVersion":""}';[IO.File]::WriteAllText("$settings\settings.json",$settingsBefore)
    New-FakeRelay "$program\relay"
    New-Item -ItemType Directory "$program\relay\node_modules"|Out-Null
    Copy-Item "$root\bin\relay\node_modules\better-sqlite3" "$program\relay\node_modules" -Recurse
    Copy-Item "$root\packaging\takeover.cjs" "$program\relay"
    Copy-Item "$root\packaging\takeover.ps1","$root\bin\TeamsRelay.Windows.exe","$root\bin\TeamsRelay.Windows.exe.config" $program
    & "$program\relay\node.exe" -e "const D=require(process.argv[1]);const d=new D(process.argv[2]);d.pragma('journal_mode=WAL');d.exec('CREATE TABLE t(x)');const i=d.prepare('INSERT INTO t VALUES(?)');for(let n=0;n<500;n++)i.run(n);process.kill(process.pid)" "$program\relay\node_modules\better-sqlite3" "$folder\state\relay.db"
    if(-not (Test-Path "$folder\state\relay.db-wal")){throw 'No write-ahead log to test with.'}
    $envBefore=(Get-FileHash "$folder\relay.env").Hash;$distBefore=(Get-FileHash "$folder\dist\relay.cjs").Hash
    Register-ScheduledTask -TaskName $task -Action (New-ScheduledTaskAction -Execute 'cmd.exe' -Argument '/c exit 0') -Description 'Test of takeover.ps1' |Out-Null
    & $pm2 start "$folder\dist\relay.cjs" --name $name --cwd $folder --shutdown-with-message *>$null
    [IO.File]::WriteAllText("$work\other.cjs",'setInterval(() => {}, 1000)')
    & $pm2 start "$work\other.cjs" --name $otherName *>$null
    & $pm2 save *>$null
    if($null -ne $saved){Remove-ItemProperty $runKey $runName}
    Check-Before 'start'

    # 1. taken over
    $out=Takeover 'takeover' $give
    if((Pm2-List) -ne "$otherName=online" -or (Dump-List) -ne $otherName){throw "pm2 after: $(Pm2-List), saved $(Dump-List)"}
    if((Task-State) -ne 'Disabled'){throw "Task after: $(Task-State)"}
    if((Holder) -ne 'app'){throw "Relay after: $(Holder)"}
    if((Run-Value) -ne "`"$exe`""){throw "Start at sign-in after: $(Run-Value)"}
    if([IO.File]::ReadAllText("$folder\relay.env") -ne "# mine`r`nSTATE_DIR=state`r`nSERVER_TOKEN=takeover-secret-value`r`nRELAY_ENGINE=rust`r`n"){throw 'relay.env after differs.'}
    if((Get-FileHash "$settings\takeover\relay.env").Hash -ne $envBefore){throw 'Copy of relay.env differs.'}
    if((Rows "$settings\takeover\relay.db") -ne 500){throw 'Copy of relay.db is not whole.'}
    if($out -notmatch 'pm2 also runs'){throw 'The other app of pm2 is not named.'}
    if($out -match 'takeover-secret-value' -or (Get-Content "$settings\Logs\relay.log" -Raw) -match 'takeover-secret-value'){throw 'relay.env shown.'}
    $results.takeover='relay of pm2 stopped and removed, task disabled, copies whole, app runs the relay on the same data'
    Takeover 'again' $give 1|Out-Null
    if((Holder) -ne 'app'){throw 'A second takeover changed something.'}
    $results.again='refused'

    # 2. and back
    Takeover 'undo' @('-Undo')|Out-Null
    Check-Before 'undo'
    if((Get-FileHash "$folder\relay.env").Hash -ne $envBefore -or (Get-FileHash "$folder\dist\relay.cjs").Hash -ne $distBefore){throw 'relay.env or dist not as before.'}
    $results.undo='pm2 list, task, relay.env, settings and start at sign-in as before, pm2 runs the relay'

    # 3. relay.env edited after a takeover, the pm2 of the other app gone as after a reboot: the edit stays, both apps are back
    Takeover 'takeover 2' $give|Out-Null
    [IO.File]::AppendAllText("$folder\relay.env","HOST_LABEL=new`r`n")
    & $pm2 kill *>$null
    Takeover 'undo 2' @('-Undo')|Out-Null
    Check-Before 'undo 2'
    $text=[IO.File]::ReadAllText("$folder\relay.env")
    if($text -notmatch 'HOST_LABEL=new' -or $text -notmatch 'RELAY_ENGINE=browser'){throw 'Edit lost or engine not back.'}
    $results.edited='later edit of relay.env kept, engine back, both apps of pm2 back after its daemon was gone'

    # 4. a relay of the app that does not start: put back without being asked
    $envBefore=(Get-FileHash "$folder\relay.env").Hash
    [IO.File]::WriteAllText("$program\relay\dist\relay.cjs",'process.exit(3)')
    Takeover 'broken' $give 1|Out-Null
    Check-Before 'broken'
    if((Get-FileHash "$folder\relay.env").Hash -ne $envBefore){throw 'relay.env not as before.'}
    $results.failure='relay of the app does not start: everything put back by itself'
    $results.passed=$true
    $results|ConvertTo-Json|Tee-Object (Join-Path $OutputDir 'takeover.json')
}finally{
    Get-CimInstance Win32_Process|Where-Object{$_.ExecutablePath -eq $exe}|ForEach-Object{Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue}
    & $pm2 kill *>$null
    $env:PM2_HOME=$savedHome
    Unregister-ScheduledTask -TaskName $task -Confirm:$false -ErrorAction SilentlyContinue
    if($null -eq $saved){Remove-ItemProperty $runKey $runName -ErrorAction SilentlyContinue}else{Set-ItemProperty $runKey $runName $saved}
    Get-ChildItem 'HKCU:\Control Panel\NotifyIconSettings' -ErrorAction SilentlyContinue|Where-Object{(Get-ItemProperty $_.PSPath).ExecutablePath -like "*$([IO.Path]::GetFileName($work))*"}|Remove-Item -Recurse
    Start-Sleep 1
    Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
}
