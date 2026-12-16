# Build from the verified standalone ZIP. No UCRT64 tools or source checkout needed.
param(
    [Parameter(Mandatory)][string]$Archive,
    [string]$ToolCache = (Join-Path $PSScriptRoot '..\..\target\wix')
)
$ErrorActionPreference = 'Stop'
$Archive = (Resolve-Path -LiteralPath $Archive).Path
$expected = ((Get-Content -LiteralPath "$Archive.sha256" -Raw) -split '\s+')[0]
if ((Get-FileHash -LiteralPath $Archive -Algorithm SHA256).Hash -ne $expected) {
    throw 'Package checksum mismatch'
}
$destination = [IO.Path]::ChangeExtension($Archive, 'msi')
$work = Join-Path ([IO.Path]::GetTempPath()) ("Thurn-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
New-Item -ItemType Directory -Path $ToolCache -Force | Out-Null
Add-Type -AssemblyName System.IO.Compression.FileSystem

# Cache only the pinned NuGet archives. Check their hashes on every build.
function Expand-WixTool([string]$Name, [string]$Hash) {
    $version = '5.0.2'
    $file = "$Name.$version.nupkg"
    $path = Join-Path $ToolCache $file
    if (-not (Test-Path -LiteralPath $path)) {
        Invoke-WebRequest -UseBasicParsing -Uri "https://api.nuget.org/v3-flatcontainer/$Name/$version/$file" -OutFile $path
    }
    if ((Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash -ne $Hash) {
        throw "Unexpected checksum for $file"
    }
    [IO.Compression.ZipFile]::ExtractToDirectory($path, (Join-Path $work $Name))
}

# WixUI uses a 493 x 312 dialog with a 164-pixel side panel and a 493 x 58 banner.
function New-SetupImage($Name, $Height, $Color, $X, $Y, $Size) {
    $icon = [Drawing.Icon]::new("$PSScriptRoot\Thurn.ico", $Size, $Size)
    $image = [Drawing.Bitmap]::new(493, $Height, [Drawing.Imaging.PixelFormat]::Format24bppRgb)
    $canvas = [Drawing.Graphics]::FromImage($image)
    try {
        $canvas.Clear([Drawing.ColorTranslator]::FromHtml($Color))
        if ($Name -eq 'dialog') { $canvas.FillRectangle([Drawing.Brushes]::White, 164, 0, 329, $Height) }
        $canvas.DrawIcon($icon, $X, $Y)
        $image.Save("$work\$Name.bmp", [Drawing.Imaging.ImageFormat]::Bmp)
    } finally {
        $canvas.Dispose()
        $image.Dispose()
        $icon.Dispose()
    }
}

try {
    Add-Type -AssemblyName System.Drawing
    New-SetupImage dialog 312 '#173e36' 18 92 128
    New-SetupImage banner 58 '#ffffff' 435 5 48
    Expand-WixTool wix f30ef0c74e2a986126539c5780be93ac24e8136eaf723b1937b26272703ae173
    Expand-WixTool wixtoolset.ui.wixext 5ef2c707614b9f70b6bbadd2d4abcb4124efee215e9b16bfbc80113079a604c7
    $wix = Join-Path $work 'wix\tools\net6.0\any\wix.dll'
    $ui = Join-Path $work 'wixtoolset.ui.wixext\wixext5\WixToolset.UI.wixext.dll'
    [IO.Compression.ZipFile]::ExtractToDirectory($Archive, $work)
    $app = Join-Path $work 'Thurn'
    $manifest = Get-Content -Raw -LiteralPath "$app\manifest.json" | ConvertFrom-Json
    $version = [version]$manifest.version
    if ($manifest.target -ne 'x86_64-pc-windows-gnu' -or $version.Revision -ne -1 -or
        $version.Build -lt 0 -or $version.Major -gt 255 -or $version.Minor -gt 255 -or $version.Build -gt 65535) {
        throw 'Expected an x64 Windows package with a three-part MSI version'
    }
    $license = [IO.File]::ReadAllText("$app\LICENSE").Replace('\','\\').Replace('{','\{').Replace('}','\}')
    $rtf = '{\rtf1\ansi{\fonttbl{\f0 Segoe UI;}}\pard\plain\f0\fs18 ' +
        (($license -replace '(?m)^ {10,}', '') -replace '\r?\n','\par ') + '}'
    [IO.File]::WriteAllText("$work\license.rtf", $rtf, [Text.Encoding]::ASCII)
    $msi = Join-Path $work 'Thurn.msi'
    & dotnet $wix build "$PSScriptRoot\Thurn.wxs" -arch x64 -ext $ui -pdbtype none -intermediateFolder "$work\obj" `
        -d "Artwork=$work" -d "Version=$version" -d "License=$work\license.rtf" -d "AppIcon=$PSScriptRoot\Thurn.ico" -d "Payload=$app" -o $msi
    if ($LASTEXITCODE -ne 0) { throw "WiX failed with exit code $LASTEXITCODE" }
    Move-Item -LiteralPath $msi -Destination $destination -Force
    $checksum = (Get-FileHash -LiteralPath $destination -Algorithm SHA256).Hash.ToLowerInvariant()
    Set-Content -LiteralPath "$destination.sha256" -Encoding ASCII -Value "$checksum  $([IO.Path]::GetFileName($destination))"
    Write-Host "Created $destination  SHA-256 $checksum"
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force
}
