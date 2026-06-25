#Requires -Version 5
$ErrorActionPreference = 'Stop'

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$DataDir   = Join-Path $ScriptDir 'data'

# ── EGM96 geoid ──────────────────────────────────────────────────────────────
$GeoidDir  = Join-Path $DataDir 'geoid'
$GeoidFile = Join-Path $GeoidDir 'egm96-5.pgm'

New-Item -ItemType Directory -Force -Path $GeoidDir | Out-Null

if (Test-Path $GeoidFile) {
    Write-Host "geoid: already exists, skipping"
} else {
    Write-Host "geoid: downloading egm96-5.zip..."
    $tmp    = [IO.Path]::GetTempFileName() + '.zip'
    $tmpDir = Join-Path ([IO.Path]::GetTempPath()) ([IO.Path]::GetRandomFileName())
    New-Item -ItemType Directory -Path $tmpDir | Out-Null
    # curl.exe (Windows 10+) follows SourceForge's redirect chain; Invoke-WebRequest does not
    & curl.exe -fSL -o $tmp 'https://sourceforge.net/projects/geographiclib/files/geoids-distrib/egm96-5.zip/download'
    Expand-Archive -Path $tmp -DestinationPath $tmpDir
    $pgm = Get-ChildItem -Path $tmpDir -Recurse -Filter '*.pgm' | Select-Object -First 1
    Move-Item $pgm.FullName $GeoidFile
    Remove-Item $tmp, $tmpDir -Recurse -Force
    Write-Host "geoid: -> $GeoidFile"
}

# ── 15" DEM tiles (A–X) ──────────────────────────────────────────────────────
# Source: http://viewfinderpanoramas.org/Coverage%20map%20viewfinderpanoramas_org15.htm
$DemDir = Join-Path $DataDir 'dem'
New-Item -ItemType Directory -Force -Path $DemDir | Out-Null

foreach ($letter in 'A','B','C','D','E','F','G','H','I','J','K','L','M','N','O','P','Q','R','S','T','U','V','W','X') {
    $tile     = "15-${letter}.tif"
    $tilePath = Join-Path $DemDir $tile
    if (Test-Path $tilePath) {
        Write-Host "dem: $tile already exists, skipping"
        continue
    }
    Write-Host "dem: downloading $tile..."
    $tmp = [IO.Path]::GetTempFileName() + '.zip'
    Invoke-WebRequest `
        -Uri "https://www.viewfinderpanoramas.org/DEM/TIF15/15-${letter}.zip" `
        -OutFile $tmp
    Expand-Archive -Path $tmp -DestinationPath $DemDir -Force
    # Flatten any sub-directory the archive may have introduced
    Get-ChildItem -Path $DemDir -Recurse -Filter '*.tif' |
        Where-Object { $_.DirectoryName -ne $DemDir } |
        ForEach-Object { Move-Item $_.FullName $DemDir -Force }
    Remove-Item $tmp
    Write-Host "dem: -> $tilePath"
}

Write-Host "Done. Source data is in $DataDir"
