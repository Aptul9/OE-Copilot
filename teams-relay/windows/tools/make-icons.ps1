[CmdletBinding()]
param([string]$Output=(Join-Path (Split-Path $PSScriptRoot -Parent) 'bin\icons'))
# Icons of the tray and of the exe, drawn from the shapes and gradients of ../app/public/static/icon.svg (the icon of the
# web app). Tray icons put a mark at the bottom right, one shape per state, so that the state reads without its colour.
$ErrorActionPreference='Stop'
Add-Type -AssemblyName WindowsBase,PresentationCore
$source=Join-Path (Split-Path $PSScriptRoot -Parent) '..\app\public\static\icon.svg'
[xml]$svg=Get-Content $source -Raw
$invariant=[Globalization.CultureInfo]::InvariantCulture
function Num($Value){[double]::Parse("$Value",$invariant)}
function New-Brush([string]$Color){$brush=[Windows.Media.SolidColorBrush]::new([Windows.Media.ColorConverter]::ConvertFromString($Color));$brush.Freeze();$brush}

$gradients=@{}
foreach($node in $svg.svg.defs.linearGradient){
    $brush=[Windows.Media.LinearGradientBrush]::new()
    $brush.MappingMode='Absolute'
    $brush.StartPoint=[Windows.Point]::new((Num $node.x1),(Num $node.y1));$brush.EndPoint=[Windows.Point]::new((Num $node.x2),(Num $node.y2))
    foreach($stop in $node.stop){$brush.GradientStops.Add([Windows.Media.GradientStop]::new([Windows.Media.ColorConverter]::ConvertFromString($stop.'stop-color'),(Num $stop.offset)))}
    $gradients["url(#$($node.id))"]=$brush
}
# two heads and two bodies first, then the arrow with its head; the hairlines of the large icon are left out
$people=[Collections.Generic.List[object]]::new();$arrow=[Collections.Generic.List[object]]::new()
foreach($node in $svg.svg.g.ChildNodes){
    if($node.NodeType -ne 'Element' -or $node.fill -eq 'none'){continue}
    $shape=switch($node.LocalName){
        'circle'{[Windows.Media.EllipseGeometry]::new([Windows.Point]::new((Num $node.cx),(Num $node.cy)),(Num $node.r),(Num $node.r))}
        'rect'{[Windows.Media.RectangleGeometry]::new([Windows.Rect]::new((Num $node.x),(Num $node.y),(Num $node.width),(Num $node.height)),(Num $node.rx),(Num $node.rx))}
        'path'{[Windows.Media.Geometry]::Parse($node.d)}
        default{throw "Unknown shape in icon.svg: $($node.LocalName)"}
    }
    $fill=if($gradients.ContainsKey($node.fill)){$gradients[$node.fill]}else{New-Brush $node.fill}
    if($people.Count -lt 4){$people.Add(@{shape=$shape;fill=$fill})}else{$arrow.Add(@{shape=$shape;fill=$fill})}
}
if($people.Count -ne 4 -or $arrow.Count -ne 2){throw "icon.svg changed: $($people.Count) figures and $($arrow.Count) arrow shapes; update make-icons.ps1."}
$bounds=[Windows.Rect]::Empty
foreach($item in $people){$bounds.Union($item.shape.Bounds)}

$states=[ordered]@{
    connected=@{figure='';mark='#15803D'}
    connecting=@{figure='#F2A100';mark='#9A5B00'}
    signin=@{figure='#F2600C';mark='#B23A00'}
    failed=@{figure='#E5262B';mark='#AE141B'}
    stopped=@{figure='#8A919C';mark='#4B5563'}
}

# The mark of a state in a square of the given side: white on a filled disc
function Add-Mark($Context,[string]$State,[double]$X,[double]$Y,[double]$Side){
    $white=New-Brush '#FFFFFF'
    $unit=$Side/9
    $at={param($px,$py)[Windows.Point]::new($X+$px*$unit,$Y+$py*$unit)}
    $pen=[Windows.Media.Pen]::new($white,1.7*$unit);$pen.StartLineCap='Round';$pen.EndLineCap='Round';$pen.LineJoin='Round'
    switch($State){
        'connected'{
            $figure=[Windows.Media.PathFigure]::new((& $at 2.3 4.7),[Windows.Media.PathSegment[]]@([Windows.Media.LineSegment]::new((& $at 3.9 6.3),$true),[Windows.Media.LineSegment]::new((& $at 6.8 2.9),$true)),$false)
            $Context.DrawGeometry($null,$pen,[Windows.Media.PathGeometry]::new([Windows.Media.PathFigure[]]@($figure)))
        }
        'connecting'{foreach($px in 2.2,4.5,6.8){$Context.DrawEllipse($white,$null,(& $at $px 4.5),0.95*$unit,0.95*$unit)}}
        'signin'{
            $Context.DrawRoundedRectangle($white,$null,[Windows.Rect]::new((& $at 3.5 1.5),(& $at 5.5 5.4)),0.6*$unit,0.6*$unit)
            $Context.DrawRoundedRectangle($white,$null,[Windows.Rect]::new((& $at 3.5 6),(& $at 5.5 7.8)),0.6*$unit,0.6*$unit)
        }
        'failed'{
            $Context.DrawLine($pen,(& $at 2.8 2.8),(& $at 6.2 6.2))
            $Context.DrawLine($pen,(& $at 6.2 2.8),(& $at 2.8 6.2))
        }
        'stopped'{$Context.DrawRectangle($white,$null,[Windows.Rect]::new((& $at 3 3),(& $at 6 6)))}
    }
}

function Get-Frame([string]$State,[int]$Size){
    $visual=[Windows.Media.DrawingVisual]::new()
    $context=$visual.RenderOpen()
    $scale=$Size/$bounds.Width
    $brand=$State -eq 'app'
    $height=$bounds.Height*$scale
    $top=if($brand){($Size-$height)/2}else{0}
    if(-not $brand){
        # the figures stop short of the mark, so that it stands out on any taskbar
        $side=[Math]::Round($Size*0.5625)
        $edge=[Math]::Max(1,[Math]::Round($Size/18))
        $corner=$Size-$side
        $centre=[Windows.Point]::new($corner+$side/2,$corner+$side/2)
        $whole=[Windows.Media.RectangleGeometry]::new([Windows.Rect]::new(0,0,$Size,$Size))
        $hole=[Windows.Media.EllipseGeometry]::new($centre,$side/2+$edge,$side/2+$edge)
        $context.PushClip([Windows.Media.CombinedGeometry]::new('Exclude',$whole,$hole))
    }
    $context.PushTransform([Windows.Media.MatrixTransform]::new($scale,0,0,$scale,-$bounds.X*$scale,$top-$bounds.Y*$scale))
    foreach($item in $people){$context.DrawGeometry($(if($brand -or -not $states[$State].figure){$item.fill}else{New-Brush $states[$State].figure}),$null,$item.shape)}
    if($brand){foreach($item in $arrow){$context.DrawGeometry($item.fill,$null,$item.shape)}}
    $context.Pop()
    if(-not $brand){
        $context.Pop()
        $context.DrawEllipse((New-Brush $states[$State].mark),$null,$centre,$side/2,$side/2)
        Add-Mark $context $State $corner $corner $side
    }
    $context.Close()
    $bitmap=[Windows.Media.Imaging.RenderTargetBitmap]::new($Size,$Size,96,96,[Windows.Media.PixelFormats]::Pbgra32)
    $bitmap.Render($visual)
    $bitmap
}

function Get-Png($Bitmap){
    $encoder=[Windows.Media.Imaging.PngBitmapEncoder]::new()
    $encoder.Frames.Add([Windows.Media.Imaging.BitmapFrame]::Create($Bitmap))
    $stream=[IO.MemoryStream]::new()
    $encoder.Save($stream)
    ,$stream.ToArray()
}

# 32-bit DIB with its AND mask: what the taskbar and older icon readers expect below 256 pixels
function Get-Dib($Bitmap){
    $size=$Bitmap.PixelWidth
    $straight=[Windows.Media.Imaging.FormatConvertedBitmap]::new($Bitmap,[Windows.Media.PixelFormats]::Bgra32,$null,0)
    $pixels=[byte[]]::new($size*$size*4)
    $straight.CopyPixels($pixels,$size*4,0)
    $stride=[int][Math]::Ceiling($size/32)*4
    $stream=[IO.MemoryStream]::new();$writer=[IO.BinaryWriter]::new($stream)
    $writer.Write([uint32]40);$writer.Write([int]$size);$writer.Write([int]($size*2));$writer.Write([uint16]1);$writer.Write([uint16]32)
    foreach($value in 0,($size*$size*4+$stride*$size),0,0,0,0){$writer.Write([uint32]$value)}
    for($y=$size-1;$y -ge 0;$y--){$writer.Write($pixels,$y*$size*4,$size*4)}
    for($y=$size-1;$y -ge 0;$y--){
        $row=[byte[]]::new($stride)
        for($x=0;$x -lt $size;$x++){if($pixels[($y*$size+$x)*4+3] -eq 0){$row[$x -shr 3]=$row[$x -shr 3] -bor (0x80 -shr ($x -band 7))}}
        $writer.Write($row)
    }
    $writer.Flush()
    ,$stream.ToArray()
}

function Save-Icon([string]$State,[int[]]$Sizes,[string]$Path){
    $frames=@(foreach($size in $Sizes){$bitmap=Get-Frame $State $size;@{size=$size;bytes=$(if($size -ge 256){Get-Png $bitmap}else{Get-Dib $bitmap})}})
    $writer=[IO.BinaryWriter]::new([IO.File]::Create($Path))
    try{
        $writer.Write([uint16]0);$writer.Write([uint16]1);$writer.Write([uint16]$frames.Count)
        $offset=6+16*$frames.Count
        foreach($frame in $frames){
            $dimension=if($frame.size -ge 256){0}else{$frame.size}
            $writer.Write([byte]$dimension);$writer.Write([byte]$dimension);$writer.Write([byte]0);$writer.Write([byte]0)
            $writer.Write([uint16]1);$writer.Write([uint16]32);$writer.Write([uint32]$frame.bytes.Length);$writer.Write([uint32]$offset)
            $offset+=$frame.bytes.Length
        }
        foreach($frame in $frames){$writer.Write([byte[]]$frame.bytes)}
    }finally{$writer.Dispose()}
}

New-Item -ItemType Directory -Force $Output|Out-Null
$Output=(Resolve-Path $Output).Path
Save-Icon 'app' @(16,20,24,32,40,48,64,96,128,256) (Join-Path $Output 'app.ico')
[IO.File]::WriteAllBytes((Join-Path $Output 'app.png'),(Get-Png (Get-Frame 'app' 256)))
foreach($state in $states.Keys){Save-Icon $state @(16,18,20,22,24,28,32,40,48,64) (Join-Path $Output "$state.ico")}
[pscustomobject]@{icons=$Output;states=@($states.Keys);source=(Get-FileHash $source).Hash.ToLowerInvariant()}|ConvertTo-Json -Compress
