# SPDX-License-Identifier: GPL-3.0-or-later
# Original steering-wheel mark, generated at notification-area and app-icon sizes.
Add-Type -AssemblyName System.Drawing
$assetDirectory = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..\src\LogiControl.UI\Assets'))
[System.IO.Directory]::CreateDirectory($assetDirectory) | Out-Null
$images = [System.Collections.Generic.List[byte[]]]::new()
$sizes = @(16, 20, 24, 32, 48, 64, 256)
foreach ($size in $sizes) {
    $bitmap = [System.Drawing.Bitmap]::new($size, $size)
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $graphics.Clear([System.Drawing.Color]::Transparent)
    $graphics.ScaleTransform($size / 64.0, $size / 64.0)
    $fill = [System.Drawing.SolidBrush]::new([System.Drawing.Color]::FromArgb(255, 20, 103, 198))
    $pen = [System.Drawing.Pen]::new([System.Drawing.Color]::White, 4.5)
    $pen.StartCap = [System.Drawing.Drawing2D.LineCap]::Round
    $pen.EndCap = [System.Drawing.Drawing2D.LineCap]::Round
    $graphics.FillEllipse($fill, 1, 1, 62, 62)
    $graphics.DrawEllipse($pen, 12, 12, 40, 40)
    $graphics.DrawLine($pen, 13, 29, 26, 32)
    $graphics.DrawLine($pen, 51, 29, 38, 32)
    $graphics.DrawLine($pen, 32, 38, 32, 51)
    $graphics.DrawEllipse($pen, 26, 26, 12, 12)
    $stream = [System.IO.MemoryStream]::new()
    $bitmap.Save($stream, [System.Drawing.Imaging.ImageFormat]::Png)
    $images.Add($stream.ToArray())
    $stream.Dispose()
    $pen.Dispose()
    $fill.Dispose()
    $graphics.Dispose()
    $bitmap.Dispose()
}
$output = [System.IO.File]::Create((Join-Path $assetDirectory 'LogiControl.ico'))
$writer = [System.IO.BinaryWriter]::new($output)
$writer.Write([ushort]0)
$writer.Write([ushort]1)
$writer.Write([ushort]$sizes.Length)
$offset = 6 + 16 * $sizes.Length
for ($i = 0; $i -lt $sizes.Length; $i++) {
    $dimension = if ($sizes[$i] -eq 256) { 0 } else { $sizes[$i] }
    $writer.Write([byte]$dimension)
    $writer.Write([byte]$dimension)
    $writer.Write([byte]0)
    $writer.Write([byte]0)
    $writer.Write([ushort]1)
    $writer.Write([ushort]32)
    $writer.Write([uint]$images[$i].Length)
    $writer.Write([uint]$offset)
    $offset += $images[$i].Length
}
foreach ($bytes in $images) { $writer.Write($bytes) }
$writer.Dispose()
