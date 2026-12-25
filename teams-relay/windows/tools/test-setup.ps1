[CmdletBinding()]
param([string]$OutputDir=(Join-Path $env:LOCALAPPDATA ('Temp/opencode/teamsrelay-setup-'+(Get-Date -Format 'yyyyMMdd-HHmmss'))))
# The setup window of a new PC (tests/SetupTests.cs) against tests/fake-site.mjs and tests/fake-relay.cjs: good and wrong
# token, site unreachable, sign-in cancelled, a second run. Nothing shows on the desktop; the pages are saved as pictures.
$ErrorActionPreference='Stop'
. (Join-Path $PSScriptRoot 'test-support.ps1')
New-Item -ItemType Directory -Force $OutputDir|Out-Null
$OutputDir=(Resolve-Path $OutputDir).Path
$work=Join-Path $OutputDir ('run-'+[guid]::NewGuid().ToString('N').Substring(0,8))
$program=Join-Path $work 'program dir';$site=$null
New-Item -ItemType Directory -Force $program|Out-Null
try{
    New-FakeRelay "$program\relay"
    $port=Get-Random -Minimum 20000 -Maximum 40000
    $tokens=1..2|ForEach-Object{[guid]::NewGuid().ToString('N')+[guid]::NewGuid().ToString('N').Substring(0,11)}
    $site=Start-FakeSite $port ($tokens -join ',') "$work\site.log"
    Wait-Test 'site' {try{(Invoke-WebRequest "http://127.0.0.1:$port/" -SkipHttpErrorCheck -TimeoutSec 2).StatusCode -eq 401}catch{$false}} 15|Out-Null
    & "$root\bin\TeamsRelay.Windows.SetupTests.exe" $program "$work\settings dir" "http://127.0.0.1:$port" $tokens[0] $tokens[1] $OutputDir
    $code=$LASTEXITCODE
    if(Test-Path "$work\settings dir\Logs\relay.log"){Copy-Item "$work\settings dir\Logs\relay.log" "$OutputDir\setup-relay.log" -Force}
    if($code -ne 0){throw "Setup window tests failed ($code)."}
    # the check before joining only looks: no sync before the relay runs
    $asked=@(Get-Content "$work\site.log"|Where-Object{$_ -ne 'GET / 401'})
    if($asked[0] -ne 'GET /api/relay/browser 401' -or $asked[1] -ne 'GET /api/relay/browser'){throw "Asked the site: $($asked[0..3] -join ', ')"}
    [pscustomobject]@{passed=$true;pictures=@(Get-ChildItem $OutputDir -Filter *.png).Count;output=$OutputDir}|ConvertTo-Json -Compress
}finally{
    if($site -and -not $site.HasExited){Stop-Process -Id $site.Id -Force -ErrorAction SilentlyContinue}
    Start-Sleep 1
    Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
}
