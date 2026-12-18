# Run on a disposable Windows runner without an existing Thurn installation.
param(
    [Parameter(Mandatory)][string]$Installer,
    [string]$ToolCache = (Join-Path $PSScriptRoot '..\..\target\wix'),
    [switch]$PerMachine
)
$ErrorActionPreference = 'Stop'
$Installer = (Resolve-Path -LiteralPath $Installer).Path
$expected = ((Get-Content -LiteralPath "$Installer.sha256" -Raw) -split '\s+')[0]
if ((Get-FileHash -LiteralPath $Installer -Algorithm SHA256).Hash -ne $expected) {
    throw 'Installer checksum mismatch'
}
$root = 'HKCU:\Software'
$folder = "$env:LOCALAPPDATA\Programs\Thurn"
$programs = [Environment]::GetFolderPath('Programs')
$scope = ''
if ($PerMachine) {
    $root = 'HKLM:\Software'
    $folder = "$env:ProgramFiles\Thurn"
    $programs = [Environment]::GetFolderPath('CommonPrograms')
    $scope = 'ALLUSERS=1'
}
$link = Join-Path $programs 'Thurn.lnk'
$registered = "$root\RegisteredApplications"
if ((Test-Path $folder) -or (Test-Path $link) -or (Test-Path "$root\Thurn\Capabilities") -or
    (Get-ItemProperty $registered -Name Thurn -ErrorAction SilentlyContinue)) {
    throw 'Use a clean Windows test environment. Thurn is already present.'
}
$work = Join-Path $env:TEMP ("Thurn MSI " + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
$log = Join-Path $work 'install.log'
function Invoke-Installer($action, $file) {
    $p = Start-Process msiexec.exe -PassThru -Wait -ArgumentList "$action `"$file`" $scope /qn /norestart /l*v `"$log`""
    if ($p.ExitCode -ne 0) {
        Select-String -LiteralPath $log -Pattern 'Return value 3' -Context 12,0 | Select-Object -First 1 | Out-Host
        throw "msiexec $action failed with code $($p.ExitCode)"
    }
}
function Check-Registration {
    $capabilities = (Get-ItemPropertyValue $registered Thurn)
    if ($capabilities -ne 'Software\Thurn\Capabilities') { throw 'Missing Default Apps registration' }
    $handlers = @{'.ics'='Calendar'; '.vcs'='Calendar'; '.vcf'='Contact'; '.eml'='Message'; 'mailto'='Mailto'}
    foreach ($name in $handlers.Keys) {
        $kind = if ($name -eq 'mailto') { 'URLAssociations' } else { 'FileAssociations' }
        $id = Get-ItemPropertyValue "$root\Thurn\Capabilities\$kind" $name
        $command = (Get-Item "$root\Classes\$id\shell\open\command").GetValue('')
        if ($id -ne "Thurn.$($handlers[$name])" -or $command -ne "`"$folder\bin\thurn.exe`" `"%1`"") {
            throw "Invalid handler for $name ($id, $command)"
        }
    }
    $shortcut = (New-Object -ComObject WScript.Shell).CreateShortcut($link)
    if (!(Test-Path $link) -or $shortcut.TargetPath -ne "$folder\bin\thurn.exe") {
        throw "Invalid Start menu shortcut: $($shortcut.TargetPath)"
    }
}
$installed = $null
Push-Location $work
try {
    # Exercise a real MSI upgrade, including removal of an obsolete file.
    $old = "$work\previous"
    New-Item -ItemType Directory -Path "$old\Thurn\bin" | Out-Null
    Set-Content "$old\Thurn\manifest.json" '{"version":"0.0.0","target":"x86_64-pc-windows-gnu"}' -Encoding ASCII
    Set-Content "$old\Thurn\LICENSE" 'Installer test fixture' -Encoding ASCII
    Set-Content "$old\Thurn\bin\obsolete.txt" 'old' -Encoding ASCII
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [IO.Compression.ZipFile]::CreateFromDirectory($old, "$work\old.zip")
    Set-Content "$work\old.zip.sha256" (Get-FileHash "$work\old.zip").Hash -Encoding ASCII
    & "$PSScriptRoot\build-msi.ps1" -Archive "$work\old.zip" -ToolCache $ToolCache
    $env:THURN_HOME = "$work\Profile"
    New-Item -ItemType Directory -Path $env:THURN_HOME | Out-Null
    Set-Content "$env:THURN_HOME\keep.txt" 'preserved'
    Invoke-Installer /i "$work\old.msi"
    $installed = "$work\old.msi"
    if (!(Test-Path "$folder\bin\obsolete.txt")) { throw "Missing old installation at $folder" }
    Write-Host "Installed the previous version in $folder"
    Invoke-Installer /i $Installer
    $installed = $Installer
    if (Test-Path "$folder\bin\obsolete.txt") { throw 'Upgrade left an obsolete file behind' }
    Check-Registration
    $exe = "$folder\bin\thurn.exe"
    $cli = "$folder\bin\thurn-cli.exe"
    $env:THURN_KEYRING = '0'
    $env:GSK_RENDERER = 'cairo'
    $env:PATH = "$env:SystemRoot\System32;$env:SystemRoot"
    & $cli --version
    if ($LASTEXITCODE -ne 0) { throw 'Installed CLI failed' }
    $mail = Join-Path $work 'Installed archive'
    & $cli account add-local Test $mail --create
    if ($LASTEXITCODE -ne 0) { throw 'Could not create test archive' }
    [IO.File]::WriteAllText((Join-Path $mail 'new\fixture'),
        "From: test@example.org`r`nSubject: Msicheck`r`nMessage-ID: <msi@example.org>`r`nContent-Type: text/html`r`n`r`n<p>Test body</p>`r`n")
    & $cli sync --once
    if ($LASTEXITCODE -ne 0) { throw 'Could not index test mail' }
    $reader = Start-Process $exe -PassThru -ArgumentList '--check-render'
    if (!$reader.WaitForExit(60000)) { $reader.Kill(); $reader.WaitForExit(); throw 'Installed desktop timed out' }
    if ($reader.ExitCode -ne 0) { throw 'Installed desktop failed' }
    Write-Host 'Upgrade, registration and installed binaries passed.'
} finally {
    Pop-Location
    if ($installed) {
        Get-Process gdbus -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq "$folder\bin\gdbus.exe" } |
            ForEach-Object { $_.Kill(); $_.WaitForExit() }
        Invoke-Installer /x $installed
    }
    if ((Test-Path $link) -or (Test-Path "$folder\bin\thurn.exe") -or
        (Get-ItemProperty $registered -Name Thurn -ErrorAction SilentlyContinue)) {
        throw 'Uninstall left files or registration behind'
    }
    if ($installed -and (Get-Content "$work\Profile\keep.txt") -ne 'preserved') {
        throw 'Profile lost during upgrade or uninstall'
    }
    Remove-Item -LiteralPath $work -Recurse -Force
}
Write-Host "PASS: installed, upgraded and uninstalled Thurn in $folder"
