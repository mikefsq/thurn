# Run in a separate PowerShell process. Use only the extracted files and Windows.
param([Parameter(Mandatory)][string]$Archive)
$ErrorActionPreference = 'Stop'
$Archive = (Resolve-Path -LiteralPath $Archive).Path
$expected = ((Get-Content -LiteralPath "$Archive.sha256" -Raw) -split '\s+')[0]
if ((Get-FileHash -LiteralPath $Archive -Algorithm SHA256).Hash -ne $expected) {
    throw 'Package checksum mismatch'
}

$work = Join-Path ([IO.Path]::GetTempPath()) ("Thurn ZIP " + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
Push-Location $work
try {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [IO.Compression.ZipFile]::ExtractToDirectory($Archive, $work)
    $bin = Join-Path $work 'Thurn\bin'
    $cli = Join-Path $bin 'thurn-cli.exe'
    python -I "$PSScriptRoot\..\..\scripts\fixture.py" check --expect production "$bin\thurn.exe" $cli
    if ($LASTEXITCODE -ne 0) { throw 'Unexpected build features in Windows ZIP' }
    $env:PATH = "$env:SystemRoot\System32;$env:SystemRoot"
    foreach ($name in 'GSETTINGS_SCHEMA_DIR','GDK_PIXBUF_MODULE_FILE','GDK_PIXBUF_MODULEDIR',
                      'GTK_PATH','GIO_EXTRA_MODULES','XDG_DATA_DIRS','THURN_SHOT_ACTIONS') {
        Remove-Item "Env:$name" -ErrorAction SilentlyContinue
    }
    $env:THURN_HOME = Join-Path $work 'Private profile'
    $env:THURN_KEYRING = '0'
    $env:GSK_RENDERER = 'cairo'

    function Invoke-ThurnCli {
        $result = & $cli @args
        if ($LASTEXITCODE -ne 0) { throw "CLI failed with exit code $LASTEXITCODE ($args)" }
        return $result
    }

    Invoke-ThurnCli --version
    Invoke-ThurnCli --help | Out-Null
    $paths = Invoke-ThurnCli paths
    if (-not ($paths -match 'Private profile.*config\.toml')) { throw 'Unexpected profile location' }
    $mail = Join-Path $work 'Test archive'
    Invoke-ThurnCli account add-local Test $mail --create
    [IO.File]::WriteAllText((Join-Path $mail 'new\fixture'),
        "From: test@example.org`r`nSubject: Zipcheck`r`nMessage-ID: <zip@example.org>`r`n`r`nOffline test`r`n")
    Invoke-ThurnCli sync --once
    if (-not ((Invoke-ThurnCli search --ids Zipcheck) -match 'Zipcheck')) { throw 'Indexing failed' }
    Invoke-ThurnCli db check

    $reader = Start-Process -FilePath (Join-Path $bin 'thurn.exe') -PassThru -ArgumentList '--screenshot reader.png'
    if (-not $reader.WaitForExit(60000)) {
        $reader.Kill()
        $reader.WaitForExit()
        throw 'Packaged desktop timed out'
    }
    if ($reader.ExitCode -ne 0 -or (Get-Item reader.png).Length -lt 1024) {
        throw "Packaged reader failed with exit code $($reader.ExitCode)"
    }
} finally {
    Pop-Location
    # GLib can leave its session bus running after the screenshot window exits.
    # Only stop a helper launched from this disposable extraction.
    $helper = Join-Path $work 'Thurn\bin\gdbus.exe'
    Get-Process -Name gdbus -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -eq $helper } |
        ForEach-Object { $_.Kill(); $_.WaitForExit() }
    for ($attempt = 1; $attempt -le 10; $attempt++) {
        try {
            Remove-Item -LiteralPath $work -Force -Recurse
            break
        } catch {
            if ($attempt -eq 10) { throw }
            Start-Sleep -Milliseconds 500
        }
    }
}
Write-Host 'PASS: Windows desktop and CLI ran from the extracted ZIP.'
