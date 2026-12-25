param([string]$Script)
# Runs a script of this folder on a Windows desktop of its own, where its windows and menus show to nobody and take no focus
# from the person at the PC. There is no taskbar there: tray icons and balloons do not show, smoke.ps1 -Screenshots needs the
# real desktop.   pwsh -File tools/on-hidden-desktop.ps1 smoke.ps1 -OutputDir C:\somewhere
$ErrorActionPreference='Stop'
$minutes=45
$arguments=@($args|ForEach-Object{if("$_" -match '^-[A-Za-z]+:?$'){"$_"}else{"'$("$_".Replace("'","''"))'"}}) -join ' '
Add-Type -Namespace Hidden -Name Native -MemberDefinition @"
[StructLayout(LayoutKind.Sequential,CharSet=CharSet.Unicode)] public struct Startup{public int Size;public string Reserved,Desktop,Title;public int X,Y,Width,Height,Columns,Rows,Fill,Flags;public short Show,Extra;public IntPtr More,Input,Output,Error;}
[StructLayout(LayoutKind.Sequential)] public struct Started{public IntPtr Process,Thread;public int ProcessId,ThreadId;}
[DllImport("user32.dll",CharSet=CharSet.Unicode,SetLastError=true)] public static extern IntPtr CreateDesktop(string name,IntPtr device,IntPtr mode,int flags,uint access,IntPtr attributes);
[DllImport("user32.dll")] public static extern bool CloseDesktop(IntPtr desktop);
[DllImport("kernel32.dll",CharSet=CharSet.Unicode,SetLastError=true)] public static extern bool CreateProcess(string file,string command,IntPtr process,IntPtr thread,bool inherit,int flags,IntPtr environment,string folder,ref Startup startup,out Started started);
[DllImport("kernel32.dll")] public static extern bool CloseHandle(IntPtr handle);
[DllImport("kernel32.dll")] public static extern uint WaitForSingleObject(IntPtr handle,uint milliseconds);
[DllImport("kernel32.dll")] public static extern bool GetExitCodeProcess(IntPtr handle,out uint code);
"@
$name='teamsrelay-tests-'+[guid]::NewGuid().ToString('N').Substring(0,6)
$output=Join-Path ([IO.Path]::GetTempPath()) "$name.txt"
$desktop=[Hidden.Native]::CreateDesktop($name,[IntPtr]::Zero,[IntPtr]::Zero,0,0x10000000,[IntPtr]::Zero)
if($desktop -eq [IntPtr]::Zero){throw 'No desktop could be made.'}
try{
    $startup=[Hidden.Native+Startup]::new();$startup.Size=[Runtime.InteropServices.Marshal]::SizeOf($startup);$startup.Desktop="winsta0\$name"
    $started=[Hidden.Native+Started]::new()
    $command="& '$(Join-Path $PSScriptRoot $Script)' $arguments *> '$output'; if(-not `$?){exit 1}"
    $encoded=[Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes("try{$command}catch{`$_|Out-String|Add-Content '$output';`$_.ScriptStackTrace|Add-Content '$output';exit 1}"))
    # 0x08000000: no console window
    if(-not [Hidden.Native]::CreateProcess([NullString]::Value,"pwsh.exe -NoProfile -EncodedCommand $encoded",[IntPtr]::Zero,[IntPtr]::Zero,$false,0x08000000,[IntPtr]::Zero,$PWD.ProviderPath,[ref]$startup,[ref]$started)){throw 'The script could not be started.'}
    $done=[Hidden.Native]::WaitForSingleObject($started.Process,$minutes*60000) -eq 0
    $code=[uint32]0;[void][Hidden.Native]::GetExitCodeProcess($started.Process,[ref]$code)
    [void][Hidden.Native]::CloseHandle($started.Process);[void][Hidden.Native]::CloseHandle($started.Thread)
    if(Test-Path $output){Get-Content $output}
    if(-not $done){Stop-Process -Id $started.ProcessId -Force;throw "$Script did not end in $minutes minutes."}
    if($code -ne 0){throw "$Script failed ($code)."}
}finally{
    [void][Hidden.Native]::CloseDesktop($desktop)
    Remove-Item $output -ErrorAction SilentlyContinue
}
