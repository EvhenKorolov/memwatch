# Рисует assets\memwatch.ico и memwatch.png. Запуск: pwsh assets\make-icon.ps1
Add-Type -AssemblyName System.Drawing
function New-RoundRect($x, $y, $w, $h, $r) {
    $p = New-Object Drawing.Drawing2D.GraphicsPath
    $d = 2 * $r
    $p.AddArc($x, $y, $d, $d, 180, 90)
    $p.AddArc($x + $w - $d, $y, $d, $d, 270, 90)
    $p.AddArc($x + $w - $d, $y + $h - $d, $d, $d, 0, 90)
    $p.AddArc($x, $y + $h - $d, $d, $d, 90, 90)
    $p.CloseFigure()
    , $p
}
$images = foreach ($s in 16, 20, 24, 32, 48, 64, 128, 256) {
    $bmp = New-Object Drawing.Bitmap $s, $s
    $g = [Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = 'AntiAlias'
    $g.PixelOffsetMode = 'HighQuality'
    $k = $s / 256
    $area = New-Object Drawing.RectangleF 0, 0, $s, $s
    $bg = New-Object Drawing.Drawing2D.LinearGradientBrush $area, ([Drawing.Color]::FromArgb(124, 92, 255)), ([Drawing.Color]::FromArgb(0, 184, 217)), 45
    $g.FillPath($bg, (New-RoundRect (8 * $k) (8 * $k) (240 * $k) (240 * $k) (58 * $k)))
    $white = [Drawing.Brushes]::White
    if ($s -ge 32) {
        # Микросхема с ножками, внутри растущие столбики.
        foreach ($i in 0..3) {
            $o = (81 + $i * 28) * $k
            foreach ($e in 40, 194) {
                $g.FillPath($white, (New-RoundRect $o ($e * $k) (12 * $k) (22 * $k) (5 * $k)))
                $g.FillPath($white, (New-RoundRect ($e * $k) $o (22 * $k) (12 * $k) (5 * $k)))
            }
        }
        $pen = New-Object Drawing.Pen ([Drawing.Color]::White), (13 * $k)
        $g.DrawPath($pen, (New-RoundRect (66 * $k) (66 * $k) (124 * $k) (124 * $k) (20 * $k)))
        $bars = @(92, 134, 32), @(120, 116, 50), @(148, 94, 72)
        foreach ($b in $bars) {
            $g.FillPath($white, (New-RoundRect ($b[0] * $k) ($b[1] * $k) (17 * $k) ($b[2] * $k) (5 * $k)))
        }
    } else {
        # В мелком размере ножки сливаются, оставляем только столбики.
        foreach ($b in @(58, 138, 60), @(108, 98, 100), @(158, 58, 140)) {
            $g.FillPath($white, (New-RoundRect ($b[0] * $k) ($b[1] * $k) (36 * $k) ($b[2] * $k) (10 * $k)))
        }
    }
    $g.Dispose()
    $ms = New-Object IO.MemoryStream
    $bmp.Save($ms, [Drawing.Imaging.ImageFormat]::Png)
    [pscustomobject]@{ Size = $s; Data = $ms.ToArray() }
}
$out = New-Object IO.BinaryWriter ([IO.File]::Create("$PSScriptRoot\memwatch.ico"))
$out.Write([uint16]0); $out.Write([uint16]1); $out.Write([uint16]$images.Count)
$offset = 6 + 16 * $images.Count
foreach ($i in $images) {
    $side = [byte]($i.Size % 256)
    $out.Write($side); $out.Write($side); $out.Write([uint16]0)
    $out.Write([uint16]1); $out.Write([uint16]32)
    $out.Write([uint32]$i.Data.Length); $out.Write([uint32]$offset)
    $offset += $i.Data.Length
}
foreach ($i in $images) { $out.Write([byte[]]$i.Data) }
[IO.File]::WriteAllBytes("$PSScriptRoot\memwatch.png", ($images | Where-Object Size -eq 128).Data)
$out.Close()
