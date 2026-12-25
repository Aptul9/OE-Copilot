[CmdletBinding()]
param([Parameter(Mandatory)][string]$OutputDir)
# Pictures to judge the tray icons by eye: each one as the built exe loads it for a scale of 100% and 200%, on the light and
# the dark taskbar colour. One PNG per icon at its true size, and sheet.png with the same ones enlarged six times.
$ErrorActionPreference='Stop'
Add-Type -AssemblyName System.Drawing,System.Windows.Forms
$exe=Join-Path (Split-Path $PSScriptRoot -Parent) 'bin\TeamsRelay.Windows.exe'
[void][Reflection.Assembly]::Load([IO.File]::ReadAllBytes($exe))
New-Item -ItemType Directory -Force $OutputDir|Out-Null
$OutputDir=(Resolve-Path $OutputDir).Path
$states=[Enum]::GetValues([TeamsRelayWindows.TrayState])
$themes=[ordered]@{light='#EEEEEE';dark='#1C1C1C'}
$scales=[ordered]@{100=16;200=32}
$cell=48*6;$sheet=[Drawing.Bitmap]::new($cell*4,$cell*$states.Count);$all=[Drawing.Graphics]::FromImage($sheet)
$all.InterpolationMode='NearestNeighbor';$all.PixelOffsetMode='Half'
$row=0
foreach($state in $states){
    $column=0
    foreach($theme in $themes.Keys){foreach($scale in $scales.Keys){
        $size=$scales[[object]$scale]
        $picture=[Drawing.Bitmap]::new($size+16,$size+16);$g=[Drawing.Graphics]::FromImage($picture)
        $g.Clear([Drawing.ColorTranslator]::FromHtml($themes[$theme]))
        $icon=[TeamsRelayWindows.Tray]::LoadIcon($state,$size)
        $g.DrawIconUnstretched($icon,[Drawing.Rectangle]::new(8,8,$size,$size))
        $picture.Save((Join-Path $OutputDir "$("$state".ToLowerInvariant())-$scale-$theme.png"))
        $all.FillRectangle([Drawing.SolidBrush]::new([Drawing.ColorTranslator]::FromHtml($themes[$theme])),$column*$cell,$row*$cell,$cell,$cell)
        $all.DrawImage($picture,$column*$cell,$row*$cell,$picture.Width*6,$picture.Height*6)
        $icon.Dispose();$g.Dispose();$picture.Dispose()
        $column++
    }}
    $row++
}
$all.Dispose();$sheet.Save((Join-Path $OutputDir 'sheet.png'));$sheet.Dispose()
[pscustomobject]@{sheet=(Join-Path $OutputDir 'sheet.png');icons=$states.Count*4}|ConvertTo-Json -Compress
