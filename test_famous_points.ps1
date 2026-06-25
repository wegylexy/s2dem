# test_famous_points.ps1
#
# Verifies that the H3 DEM (detail_elev) matches the source GeoTIFF tiles
# (tile_elev) at the same H3 cell centres.  No hardcoded "expected" elevations
# from external sources — the GeoTIFF is the ground truth.
#
# Tolerance is 2.0 m, which covers:
#   - u16 encoding quantization (one step ≈ 0.12 m for an 8000 m range)
#   - f32 rounding during encode/decode
#   - The detail layer stores the peak of a 2x2 pixel window; the group layer
#     stores the max over all detail cells, so detail == tile always within 1 step.
#
# Usage:
#   .\test_famous_points.ps1
#   .\test_famous_points.ps1 -TileDir .\data\dem -Dem .\dist\dem-r3-8.h3dem -Geoid .\dist\egm96-r5.h3g

param(
    [string]$TileDir = ".\data\dem",
    [string]$Dem     = ".\dist\dem-r3-8.h3dem",
    [string]$Geoid   = ".\dist\egm96-r5.h3g",
    [string]$Bin     = ".\target\release\h3dem.exe",
    [double]$Tol     = 2.0
)

$ErrorActionPreference = "Stop"

# Diverse sample points spanning mountains, cities, coast, ocean.
# The labels are for display only — correctness is judged purely against tiles.
$points = @(
    # Mountains
    "27.9881,86.9250",    # Everest area
    "35.8826,76.5133",    # K2 area
    "45.8325,6.8650",     # Mont Blanc area
    "63.0694,-151.0027",  # Denali area
    "56.7969,-5.0035",    # Ben Nevis area
    "-3.0674,37.3556",    # Kilimanjaro area
    "-32.6532,-70.0109",  # Aconcagua area
    "43.3499,42.4453",    # Elbrus area
    # Cities / flat terrain
    "51.5074,-0.1278",    # London
    "48.8566,2.3522",     # Paris
    "39.7392,-104.9903",  # Denver
    "19.4326,-99.1332",   # Mexico City
    "9.0320,38.7469",     # Addis Ababa
    "52.3676,4.9041",     # Amsterdam
    # Ocean (expect 0 from both)
    "0.0,-30.0",
    "5.0,-160.0"
)

# Run query with all sources at once
$raw = & $Bin query --tiles $TileDir --dem $Dem --geoid $Geoid -- $points 2>$null
if ($LASTEXITCODE -ne 0) { Write-Error "h3dem query failed"; exit 1 }

$lines = $raw | Where-Object { $_ -notmatch '^lat' -and $_.Trim() -ne '' }

$pass = 0; $fail = 0

Write-Host ""
Write-Host ("  {0,-22} {1,9} {2,9} {3,7}  {4}" -f "Label", "tile_m", "detail_m", "delta_m", "Result")
Write-Host ("  " + ("-" * 60))

$labels = @(
    "Everest area","K2 area","Mont Blanc area","Denali area","Ben Nevis area",
    "Kilimanjaro area","Aconcagua area","Elbrus area",
    "London","Paris","Denver","Mexico City","Addis Ababa","Amsterdam",
    "Ocean (Atlantic)","Ocean (Pacific)"
)

for ($i = 0; $i -lt $lines.Count; $i++) {
    $cols  = $lines[$i] -split "`t"
    # cols: lat lng cell_lat cell_lng tile_elev group_peak detail_elev geoid_und ellipsoidal_peak
    $tile   = if ($cols[4] -eq "ocean") { 0.0 } else { [double]$cols[4] }
    $detail = if ($cols[6] -eq "ocean") { 0.0 } else { [double]$cols[6] }
    $delta  = [Math]::Abs($tile - $detail)
    $ok     = $delta -le $Tol
    $pass  += if ($ok) { 1 } else { 0 }
    $fail  += if ($ok) { 0 } else { 1 }
    $label  = if ($i -lt $labels.Count) { $labels[$i] } else { "point $i" }
    $status = if ($ok) { "PASS" } else { "FAIL" }
    $color  = if ($ok) { "Green" } else { "Red" }
    Write-Host ("  {0,-22} {1,9:F1} {2,9:F1} {3,7:F1}  " -f $label, $tile, $detail, $delta) -NoNewline
    Write-Host $status -ForegroundColor $color
}

Write-Host ""
$summaryColor = if ($fail -eq 0) { "Green" } else { "Yellow" }
Write-Host ("  Total: $pass passed, $fail failed  (tolerance $Tol m)") -ForegroundColor $summaryColor
Write-Host ""

if ($fail -gt 0) { exit 1 }
