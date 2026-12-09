<#
.SYNOPSIS
  Measures the streaming path: prepare a media key, then time first-byte and
  throughput for a head read, a mid-file seek, and a tail read.

.EXAMPLE
  .\scripts\spike.ps1 -Key sintel
#>
param(
  [string]$Base = "http://127.0.0.1:8080",
  [string]$Key = "sintel",
  [int]$ChunkMB = 4,
  [string]$OutFile = ""
)

$ErrorActionPreference = "Stop"
$chunk = $ChunkMB * 1MB
$tmp = Join-Path $env:TEMP "flexnit-spike-$Key.bin"
$rows = @()

function Timed-Range([string]$label, [long]$start, [long]$len) {
  $end = $start + $len - 1
  $fmt = "%{http_code}|%{time_starttransfer}|%{time_total}|%{speed_download}|%{size_download}"
  $raw = curl.exe -s -o $tmp -w $fmt --max-time 120 -H "Range: bytes=$start-$end" "$Base/api/media/$Key/stream"
  $parts = $raw.Split("|")
  $row = [pscustomobject]@{
    Test        = $label
    Range       = "bytes=$start-$end"
    Status      = $parts[0]
    TTFB_s      = [math]::Round([double]$parts[1], 3)
    Total_s     = [math]::Round([double]$parts[2], 3)
    MBps        = [math]::Round([double]$parts[3] / 1MB, 2)
    Bytes       = [long]$parts[4]
  }
  Write-Host ("{0,-10} {1,-28} {2}  ttfb={3}s  total={4}s  {5} MB/s" -f `
      $row.Test, $row.Range, $row.Status, $row.TTFB_s, $row.Total_s, $row.MBps)
  return $row
}

Write-Host "== catalog =="
curl.exe -s "$Base/api/media" | Out-Host

Write-Host "`n== prepare $Key =="
$sw = [Diagnostics.Stopwatch]::StartNew()
$prep = curl.exe -s -X POST --max-time 120 "$Base/api/media/$Key/prepare"
$sw.Stop()
$prep | Out-Host
Write-Host ("prepare took {0:N2}s" -f $sw.Elapsed.TotalSeconds)

$len = 0
try { $len = [long](($prep | ConvertFrom-Json).file_len) } catch { }
if ($len -le 0) {
  Write-Warning "prepare returned no file_len; aborting measurements"
  exit 1
}
$mid = [long]($len / 2)
$tail = [long]($len - $chunk)
if ($tail -lt 0) { $tail = 0 }

Write-Host "`n== streaming =="
$rows += Timed-Range "head"     0      $chunk
$rows += Timed-Range "seek-mid" $mid   $chunk
$rows += Timed-Range "seek-tail" $tail $chunk

Write-Host "`n== session status =="
curl.exe -s "$Base/api/media/$Key" | Out-Host

if ($OutFile) {
  $rows | Export-Csv -NoTypeInformation -Path $OutFile
  Write-Host "wrote $OutFile"
}

Remove-Item $tmp -ErrorAction SilentlyContinue
