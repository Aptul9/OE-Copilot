# Shared by the test scripts of this folder, dot-sourced
$root=Split-Path $PSScriptRoot -Parent
$app=Join-Path $root '..\app'

function Wait-Test([string]$Label,[scriptblock]$Condition,[int]$Seconds=30){$until=[DateTime]::UtcNow.AddSeconds($Seconds);do{$value=& $Condition;if($value){return $value};Start-Sleep -Milliseconds 200}while([DateTime]::UtcNow -lt $until);throw "Timed out: $Label"}

# relay/ of the package with tests/fake-relay.cjs as the relay, on the Node.js of tools/build-relay.ps1; -Script puts
# another text in its place
function New-FakeRelay([string]$Output,[string]$Script=''){
    $node=Join-Path $root 'bin\relay\node.exe'
    if(-not (Test-Path $node)){throw 'No bin/relay/node.exe: run tools/build-relay.ps1 first.'}
    New-Item -ItemType Directory -Force "$Output\dist","$Output\scripts"|Out-Null
    # a second name of the same file, 90 MB, where the disk allows it
    try{New-Item -ItemType HardLink "$Output\node.exe" -Target $node -ErrorAction Stop|Out-Null}catch{Copy-Item $node $Output}
    if($Script){[IO.File]::WriteAllText("$Output\dist\relay.cjs",$Script)}else{Copy-Item "$root\tests\fake-relay.cjs" "$Output\dist\relay.cjs"}
    Copy-Item "$app\scripts\relay-setup.mjs","$app\scripts\gen-vapid.mjs" "$Output\scripts"
    Copy-Item "$app\relay.env.example" $Output
}

# A data folder as a relay in use has it. The lines for the real relay keep it on this machine and without a window: Teams
# at an address that refuses, headless Edge and the engine behind a proxy that is not there, the site of
# tests/fake-site.mjs.
function New-DataFolder([string]$Folder,[int]$SitePort,[string]$Token,[string]$StateDir='state',[string]$Engine='browser'){
    New-Item -ItemType Directory -Force "$Folder\$StateDir"|Out-Null
    [IO.File]::WriteAllText("$Folder\$StateDir\token",[guid]::NewGuid().ToString('N'))
    [IO.File]::WriteAllText("$Folder\relay.env","# test`r`nSTATE_DIR=$StateDir`r`nRELAY_PORT=$($SitePort+1)`r`nTEAMS_URL=https://127.0.0.1:9443/`r`nBROWSER_CHANNEL=msedge`r`nBROWSER_ARGS=--headless=new --proxy-server=127.0.0.1:9`r`nHTTPS_PROXY=http://127.0.0.1:9`r`nSERVER_URL=http://127.0.0.1:$SitePort`r`nSERVER_TOKEN=$Token`r`nRELAY_ENGINE=$Engine`r`nHOST_LABEL=test`r`n")
    [IO.File]::WriteAllText("$Folder\control.json",'{"state":"connected"}')
}

function Start-FakeSite([int]$Port,[string]$Token,[string]$File){
    Start-Process node -ArgumentList "`"$root\tests\fake-site.mjs`" $Port $Token `"$File`"" -PassThru -WindowStyle Hidden
}
