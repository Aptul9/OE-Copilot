[CmdletBinding()]
param([string]$OutputDir=(Join-Path $env:LOCALAPPDATA ('Temp/opencode/teamsrelay-smoke-'+(Get-Date -Format 'yyyyMMdd-HHmmss'))),[switch]$Screenshots)
# The built app (bin) with tests/fake-relay.cjs in the place of the relay, in its own folder and data folder: every state,
# the menu, restarts, the lock of another relay, the sign-in, the fallback, and nothing left running at the end. The menu
# opens on the desktop for a moment. -Screenshots also saves the icon in the real taskbar, where the test icon is made
# visible (its own entry under NotifyIconSettings, removed at the end).
$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Drawing
Add-Type -Namespace Smoke -Name Native -UsingNamespace System.Collections.Generic,System.Text -MemberDefinition @'
public delegate bool EnumProc(IntPtr window,IntPtr parameter);
[StructLayout(LayoutKind.Sequential)] public struct Rect{public int Left,Top,Right,Bottom;}
[StructLayout(LayoutKind.Sequential)] public struct IconId{public int Size;public IntPtr Window;public int Id;public Guid Guid;}
[DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc callback,IntPtr parameter);
[DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr window,out uint pid);
[DllImport("user32.dll",CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr window,StringBuilder name,int count);
[DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr window);
[DllImport("user32.dll")] public static extern bool PostMessage(IntPtr window,int message,IntPtr first,IntPtr second);
[DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr window,int message,IntPtr first,IntPtr second);
[DllImport("user32.dll")] public static extern int GetMenuItemCount(IntPtr menu);
[DllImport("user32.dll",CharSet=CharSet.Unicode)] public static extern int GetMenuString(IntPtr menu,int item,StringBuilder text,int count,int flags);
[DllImport("user32.dll")] public static extern int GetMenuState(IntPtr menu,int item,int flags);
[DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr window,out Rect rect);
[DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr context);
[DllImport("shell32.dll")] public static extern int Shell_NotifyIconGetRect(ref IconId id,out Rect rect);
public static List<IntPtr> Windows(int pid,string name){var found=new List<IntPtr>();EnumWindows(delegate(IntPtr window,IntPtr parameter){uint owner;GetWindowThreadProcessId(window,out owner);var text=new StringBuilder(256);GetClassName(window,text,256);if(owner==pid&&text.ToString().StartsWith(name))found.Add(window);return true;},IntPtr.Zero);return found;}
public static int[] TrayRect(int pid){foreach(IntPtr window in Windows(pid,"WindowsForms10"))for(int id=0;id<8;id++){var icon=new IconId{Window=window,Id=id};icon.Size=Marshal.SizeOf(typeof(IconId));Rect rect;if(Shell_NotifyIconGetRect(ref icon,out rect)==0)return new[]{rect.Left,rect.Top,rect.Right-rect.Left,rect.Bottom-rect.Top};}return null;}
'@
[void][Smoke.Native]::SetProcessDpiAwarenessContext([IntPtr]-4)
. (Join-Path $PSScriptRoot 'test-support.ps1')
New-Item -ItemType Directory -Force $OutputDir|Out-Null
$OutputDir=(Resolve-Path $OutputDir).Path
$work=Join-Path $OutputDir ('run-'+[guid]::NewGuid().ToString('N').Substring(0,8))
$program=Join-Path $work 'app';$data=Join-Path $work 'data';$folder=Join-Path $work 'data folder'
New-Item -ItemType Directory -Force $program,$data,"$folder\my state"|Out-Null
$exe=Join-Path $program 'TeamsRelay.Windows.exe'
Copy-Item "$root\bin\TeamsRelay.Windows.exe","$root\bin\TeamsRelay.Windows.exe.config" $program
New-FakeRelay (Join-Path $program 'relay')
[IO.File]::WriteAllText("$folder\my state\token",'x')
$envBefore="# fake`r`nSERVER_TOKEN=smoke-secret-value`r`nSTATE_DIR=my state`r`nRELAY_ENGINE=rust`r`nHOST_LABEL=x"
[IO.File]::WriteAllText("$folder\relay.env",$envBefore)
$log=Join-Path $data 'Logs\relay.log'
$results=[ordered]@{};$app=$null;$other=$null
$noUpdate='http://127.0.0.1:9/none.json'

function Set-Relay($Values){[IO.File]::WriteAllText("$folder\control.json.new",($Values|ConvertTo-Json -Compress));Move-Item "$folder\control.json.new" "$folder\control.json" -Force}
function Read-Log{if(Test-Path $log){Get-Content $log -Raw}else{''}}
function Count-Log([string]$Pattern){[regex]::Matches((Read-Log),$Pattern).Count}
function Fakes{@(Get-CimInstance Win32_Process -Filter "Name='node.exe'"|Where-Object{$_.CommandLine -match 'dist.relay\.cjs' -and $_.ParentProcessId -eq $app.Id})}
function Start-App([string]$More=''){Start-Process $exe -ArgumentList "--data-dir `"$data`" --update-url $noUpdate $More" -PassThru}
# a second start opens the menu of the running copy; returns its items and closes it unless an item is chosen
function Use-Menu([string]$Choose='',[string]$Picture=''){
    Start-App|Out-Null
    $menu=Wait-Test 'menu' {[Smoke.Native]::Windows($app.Id,'#32768')|Where-Object{[Smoke.Native]::IsWindowVisible($_)}|Select-Object -First 1} 10
    Start-Sleep -Milliseconds 400
    if($Picture){$r=[Smoke.Native+Rect]::new();[void][Smoke.Native]::GetWindowRect($menu,[ref]$r);Save-Screen $Picture $r.Left $r.Top ($r.Right-$r.Left) ($r.Bottom-$r.Top)}
    # MN_GETHMENU; the state of an item is 1 or 2 when greyed, 8 when checked, 0x800 for a separator
    $handle=[Smoke.Native]::SendMessage($menu,0x1E1,[IntPtr]::Zero,[IntPtr]::Zero)
    $list=@(for($i=0;$i -lt [Smoke.Native]::GetMenuItemCount($handle);$i++){
        $flags=[Smoke.Native]::GetMenuState($handle,$i,0x400)
        if($flags -band 0x800){continue}
        $text=[Text.StringBuilder]::new(256);[void][Smoke.Native]::GetMenuString($handle,$i,$text,256,0x400)
        [pscustomobject]@{name="$text".Replace('&&','&');enabled=-not ($flags -band 3);checked=[bool]($flags -band 8);index=$i}
    })
    $target=$list|Where-Object{$Choose -and $_.name -like "$Choose*"}|Select-Object -First 1
    if($Choose -and -not $target){throw "Menu item missing: $Choose in $($list.name -join ', ')"}
    # MN_SELECTITEM, then Enter; Escape when only looking. Sent again when the desktop in use swallowed it
    [void](Wait-Test 'menu closed' {
        if(-not [Smoke.Native]::IsWindowVisible($menu)){return $true}
        if($target){[void][Smoke.Native]::SendMessage($menu,0x1E5,[IntPtr]$target.index,[IntPtr]::Zero)}
        [void][Smoke.Native]::PostMessage($menu,0x100,[IntPtr]$(if($target){0x0D}else{0x1B}),[IntPtr]::Zero)
        Start-Sleep -Milliseconds 400
        -not [Smoke.Native]::IsWindowVisible($menu)
    } 10)
    $list
}
function Save-Screen([string]$Name,[int]$X,[int]$Y,[int]$Width,[int]$Height){
    $bitmap=[Drawing.Bitmap]::new($Width,$Height);$g=[Drawing.Graphics]::FromImage($bitmap)
    $g.CopyFromScreen($X,$Y,0,0,$bitmap.Size);$g.Dispose();$bitmap.Save((Join-Path $OutputDir "$Name.png"));$bitmap.Dispose()
}
# the last state the running copy wrote in the log
function Title{$text=Read-Log;$found=[regex]::Matches($text.Substring([Math]::Max(0,$text.LastIndexOf('tray: start version'))),'(?m) tray: state (.*?)\r?$');if($found.Count){$found[$found.Count-1].Groups[1].Value}else{''}}
function Expect-Title([string]$Expected,[int]$Seconds=15){[void](Wait-Test "state '$Expected', last '$script:last'" {$script:last=Title;$script:last -like $Expected} $Seconds)}
$iconSettings='HKCU:\Control Panel\NotifyIconSettings'
function Icon-Entries{Get-ChildItem $iconSettings -ErrorAction SilentlyContinue|Where-Object{(Get-ItemProperty $_.PSPath).ExecutablePath -like "*$(Split-Path $work -Leaf)*"}}

try{
    # 1. nothing set up: no relay and no data folder until the setup (tools/test-setup.ps1), which opens by itself only once
    $app=Start-App
    $window=Wait-Test 'setup window' {[Smoke.Native]::Windows($app.Id,'WindowsForms10')|Where-Object{[Smoke.Native]::IsWindowVisible($_)}|Select-Object -First 1}
    [void][Smoke.Native]::PostMessage($window,0x10,[IntPtr]::Zero,[IntPtr]::Zero)
    Wait-Test 'setup window closed' {-not [Smoke.Native]::IsWindowVisible($window)}|Out-Null
    Use-Menu 'Exit'|Out-Null
    if(-not $app.WaitForExit(10000)){throw 'App did not exit.'}
    $app=Start-App
    Expect-Title 'Not set up yet'
    Start-Sleep 3
    if([Smoke.Native]::Windows($app.Id,'WindowsForms10')|Where-Object{[Smoke.Native]::IsWindowVisible($_)}){throw 'The setup opened by itself again.'}
    $menu=Use-Menu
    if($menu[1].name -ne 'Choose Set up... from this menu' -or -not ($menu|Where-Object name -eq 'Set up...').enabled -or ($menu|Where-Object name -eq 'Sign in...').enabled){throw "Menu before the setup: $($menu.name -join ' | ')"}
    if((Test-Path "$data\relay") -or (Read-Log) -match 'relay_started'){throw 'Started before the setup.'}
    $results.notSetUp="setup opened once by itself, then: $($menu[1].name)"
    Use-Menu 'Exit'|Out-Null
    if(-not $app.WaitForExit(10000)){throw 'App did not exit.'}
    @{DataFolder="$folder gone";SetupShown=$true}|ConvertTo-Json|Set-Content "$data\settings.json"
    $app=Start-App
    Expect-Title 'Relay cannot start'
    $menu=Use-Menu
    if($menu[1].name -notlike 'Data folder not found*' -or -not ($menu.name -contains 'Choose data folder...')){throw "Menu without a data folder: $($menu.name -join ' | ')"}
    $results.noDataFolder=$menu[1].name -replace ': .*'
    Use-Menu 'Exit'|Out-Null
    if(-not $app.WaitForExit(10000)){throw 'App did not exit.'}
    @{DataFolder=$folder;SetupShown=$true}|ConvertTo-Json|Set-Content "$data\settings.json"
    # 2. every state the relay can report
    Set-Relay @{state='connecting'}
    $app=Start-App
    if($Screenshots){Wait-Test 'icon entry' {Icon-Entries} 15|ForEach-Object{Set-ItemProperty $_.PSPath IsPromoted 1 -Type DWord};Start-Sleep 2}
    $states=[ordered]@{
        connecting=@{state='connecting';account='name@example.com'}
        connected=@{state='connected';account='name@example.com'}
        signin=@{state='signin';account='name@example.com';detail='The session has expired'}
        failed=@{state='failed';account='name@example.com';detail='The server refused the token'}
        offline=@{state='offline';account='name@example.com';detail='No network'}
    }
    $titles=@{connecting='Connecting: name*';connected='Connected: name*';signin='Sign-in needed: name*';failed='Failed: name*';offline='Offline: name*'}
    $results.states=[ordered]@{}
    foreach($name in $states.Keys){
        Set-Relay $states[$name]
        Expect-Title $titles[$name]
        $results.states[$name]=Title
        if($Screenshots){
            $r=[Smoke.Native]::TrayRect($app.Id)
            if(-not $r){throw 'Tray icon not found.'}
            Save-Screen "taskbar-$name" ($r[0]-60) $r[1] ($r[2]+120) $r[3]
        }
    }
    if($Screenshots){$results.taskbarIconRect=$r -join ','}
    $results.balloons=Count-Log 'tray: notice'
    $menu=Use-Menu -Picture $(if($Screenshots){'menu-offline'}else{''})
    if($menu[0].name -ne 'Offline: name@example.com' -or $menu[1].name -ne 'No network'){throw "Menu: $($menu.name -join ' | ')"}
    $results.menu=@($menu|ForEach-Object{$_.name+$(if(-not $_.enabled){' (off)'})})
    # no data folder, sign-in, failed: one each
    if($results.balloons -ne 3){throw "$($results.balloons) balloons."}

    # the mail: a line of its own, and one balloon when it alone wants a sign-in
    Set-Relay @{state='connected';account='name@example.com';mail='ok'}
    Expect-Title 'Connected: name*'
    Start-Sleep 1
    $menu=Use-Menu
    if($menu[1].name -ne 'Mail: connected' -or $menu[1].enabled){throw "Mail line: $($menu.name -join ' | ')"}
    Set-Relay @{state='connected';account='name@example.com';mail='signin'}
    Wait-Test 'mail sign-in told' {(Read-Log) -match 'tray: notice Mail: sign in needed'}|Out-Null
    $menu=Use-Menu
    if($menu[0].name -ne 'Connected: name@example.com' -or $menu[1].name -ne 'Mail: sign in needed'){throw "Mail line: $($menu.name -join ' | ')"}
    $results.mail='Mail: connected, Mail: sign in needed'

    # a call: no update from the menu, which says why
    Set-Relay @{state='connected';busy=$true}
    Expect-Title 'Connected'
    Start-Sleep 1
    $item=Use-Menu|Where-Object name -like 'Check for updates*'
    if($item.enabled -or $item.name -notlike '*(not during a call)'){throw "During a call: $($item.name), enabled $($item.enabled)"}
    $results.call=$item.name

    # 3. "Use Node fallback": one line of relay.env changes, the relay starts again with it
    Set-Relay @{state='connected';account='name@example.com'}
    Expect-Title 'Connected*'
    $stops=Count-Log 'fake: stopping'
    if((Use-Menu|Where-Object name -eq 'Use Node fallback').checked){throw 'Fallback already on.'}
    Use-Menu 'Use Node fallback'|Out-Null
    Wait-Test 'relay on the fallback' {(Count-Log 'engine=browser') -eq 1}|Out-Null
    if([IO.File]::ReadAllText("$folder\relay.env") -ne $envBefore.Replace('RELAY_ENGINE=rust','RELAY_ENGINE=browser')){throw 'relay.env changed elsewhere.'}
    Expect-Title 'Connected*'
    if(-not (Use-Menu|Where-Object name -eq 'Use Node fallback').checked){throw 'Fallback not marked.'}
    Use-Menu 'Use Node fallback'|Out-Null
    Wait-Test 'relay on its engine' {(Count-Log 'engine=rust') -ge 2}|Out-Null
    if([IO.File]::ReadAllText("$folder\relay.env") -ne $envBefore){throw 'relay.env not as before.'}
    $results.fallback='one line changed and back, relay restarted'
    if((Count-Log 'fake: stopping') -ne $stops+2){throw 'The relay was not asked to stop.'}
    if((Read-Log) -notmatch 'engine_dir=own node=v24\.\S+ flags=--use-system-ca'){throw 'Not on the Node.js, the engine folder and the Windows certificates of the package.'}

    # 4. Sign in: the relay stops, the login runs, the relay starts again
    Expect-Title 'Connected*'
    $starts=Count-Log 'tray: relay_started'
    Use-Menu 'Sign in'|Out-Null
    Expect-Title 'Signing in'
    if((Fakes).Count -ne 1){throw "$((Fakes).Count) processes during the sign-in."}
    Set-Relay @{state='connected';account='other@example.com';login=0}
    Expect-Title 'Connected: other*'
    if((Count-Log 'tray: relay_started') -ne $starts+1){throw 'Relay not started once after the sign-in.'}
    $results.signIn='relay stopped, login run, relay started'

    # 5. a relay that ends is started again, later each time; at the third it is a failure
    Set-Relay @{exit=7}
    Expect-Title 'Relay keeps stopping' 40
    $results.crashes=@([regex]::Matches((Read-Log),'relay_exited code=7 after=\d+s next_in=(\d+)s')|ForEach-Object{$_.Groups[1].Value}) -join ','
    if($results.crashes -ne '2,4,8'){throw "Waits: $($results.crashes)"}
    Set-Relay @{state='connected';account='name@example.com'}
    Expect-Title 'Connected: name*' 25

    # 6. a heartbeat that stops is a failure although the process runs
    Set-Relay @{silent=$true}
    Use-Menu 'Restart'|Out-Null
    Wait-Test 'restarted' {(Title) -eq 'Starting'} 15|Out-Null
    Wait-Test 'silent relay seen' {(Title) -eq 'Relay is not answering'} 140|Out-Null
    $results.silent='failed two minutes after the start without a status'

    # 7. a relay that ignores the request to stop goes after 15 s with everything it started
    Set-Relay @{state='connected';deaf=$true}
    Expect-Title 'Connected'
    $child=[int]([regex]::Matches((Read-Log),'child=(\d+)')|Select-Object -Last 1).Groups[1].Value
    if(-not (Get-Process -Id $child -ErrorAction SilentlyContinue)){throw 'Grandchild not running.'}
    Use-Menu 'Exit'|Out-Null
    if(-not $app.WaitForExit(30000)){throw 'App did not exit.'}
    if((Count-Log 'ended by force') -ne 1){throw 'Forced stop not logged.'}
    Wait-Test 'grandchild gone' {-not (Get-Process -Id $child -ErrorAction SilentlyContinue)} 5|Out-Null
    $results.forcedStop='relay and its child gone'

    # 8. the app killed: the relay and its child go with it
    Set-Relay @{state='connected'}
    $runs=Count-Log 'tray: start version';$app=Start-App
    Wait-Test 'started again' {(Count-Log 'tray: start version') -gt $runs}|Out-Null
    Expect-Title 'Connected'
    $relay=(Fakes)[0].ProcessId
    $child=[int]([regex]::Matches((Read-Log),'child=(\d+)')|Select-Object -Last 1).Groups[1].Value
    Stop-Process -Id $app.Id -Force
    Wait-Test 'nothing left' {-not (Get-Process -Id $relay,$child -ErrorAction SilentlyContinue)} 5|Out-Null
    $results.killedApp='relay and its child gone'

    # 9. a relay already running on the state folder, as under pm2: said, never started twice
    $other=Start-Process "$program\relay\node.exe" -ArgumentList "`"$program\relay\dist\relay.cjs`"" -WorkingDirectory $folder -PassThru -WindowStyle Hidden
    Wait-Test 'other relay' {(Get-Content "$folder\my state\relay.lock" -Raw -ErrorAction SilentlyContinue) -match "$($other.Id)"}|Out-Null
    $starts=Count-Log 'tray: relay_started'
    $runs=Count-Log 'tray: start version';$app=Start-App
    Wait-Test 'started beside the other' {(Count-Log 'tray: start version') -gt $runs}|Out-Null
    Expect-Title 'Connected'
    Start-Sleep 12
    $menu=Use-Menu -Picture $(if($Screenshots){'menu-other-relay'}else{''})
    if($menu[1].name -notlike "Run by another program (pid $($other.Id)*"){throw "Other relay not said: $($menu.name -join ' | ')"}
    if(($menu|Where-Object name -eq 'Sign in...').enabled){throw 'Sign in offered on the relay of another program.'}
    if((Count-Log 'tray: relay_started') -ne $starts){throw 'Started beside another relay.'}
    $results.otherRelay=$menu[1].name
    Stop-Process -Id $other.Id -Force
    Use-Menu 'Restart'|Out-Null
    Wait-Test 'taken over' {(Count-Log 'tray: relay_started') -eq $starts+1}|Out-Null
    $results.takenOver='after the other one ended, through Restart'
    Use-Menu 'Exit'|Out-Null
    if(-not $app.WaitForExit(30000)){throw 'App did not exit.'}
    if($app.ExitCode -ne 0){throw "Exit code $($app.ExitCode)."}

    if((Read-Log) -match 'smoke-secret-value'){throw 'relay.env content in the log.'}
    if((Read-Log) -match 'supervisor_error|ui_error|crash'){throw 'Errors in the log.'}
    if(@(Get-CimInstance Win32_Process|Where-Object{$_.ExecutablePath -eq $exe}).Count){throw 'App processes left.'}
    $results.passed=$true
    $results|ConvertTo-Json -Depth 4|Tee-Object (Join-Path $OutputDir 'smoke.json')
}finally{
    Get-CimInstance Win32_Process|Where-Object{$_.ExecutablePath -eq $exe}|ForEach-Object{Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue}
    if($other -and -not $other.HasExited){Stop-Process -Id $other.Id -Force -ErrorAction SilentlyContinue}
    Icon-Entries|Remove-Item -Recurse
    if(Test-Path $log){Copy-Item $log (Join-Path $OutputDir 'smoke-relay.log') -Force}
    Start-Sleep 1
    Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
}
