$ErrorActionPreference = "Stop"
$ws = Join-Path $env:TEMP ("smk_bench_" + [guid]::NewGuid().ToString("N"))
New-Item -Path $ws -ItemType Directory | Out-Null

# Генерируем 10 МБ бинарный файл (имитация чекпоинта модели) и его 2-ю версию со вставкой 8 байт в начало
$file = Join-Path $ws "checkpoint.bin"
$rng = [System.Random]::new(42)
$buf = New-Object byte[] (10 * 1024 * 1024)
$rng.NextBytes($buf)
[System.IO.File]::WriteAllBytes($file, $buf)

$shifted = New-Object byte[] ($buf.Length + 8)
[Array]::Copy([System.Text.Encoding]::ASCII.GetBytes("HEADER_2"), 0, $shifted, 0, 8)
[Array]::Copy($buf, 0, $shifted, 8, $buf.Length)

# --- Замер Git ---
$gitDir = Join-Path $ws "git_repo"
New-Item -Path $gitDir -ItemType Directory | Out-Null
Copy-Item $file (Join-Path $gitDir "checkpoint.bin")
Push-Location $gitDir
git init -q
git config user.email "bench@local"
git config user.name "Bench"
$tGit1 = Measure-Command { git add .; git commit -q -m "v1" }
[System.IO.File]::WriteAllBytes((Join-Path $gitDir "checkpoint.bin"), $shifted)
$tGit2 = Measure-Command { git add .; git commit -q -m "v2" }
git gc --aggressive --quiet
$gitSize = (Get-ChildItem .git -Recurse -File | Measure-Object -Property Length -Sum).Sum
Pop-Location

# --- Замер SMK ---
$smkDir = Join-Path $ws "smk_repo"
New-Item -Path $smkDir -ItemType Directory | Out-Null
Push-Location $smkDir
smk init | Out-Null
$tSmk1 = Measure-Command { smk snap $file -m "v1" }
[System.IO.File]::WriteAllBytes($file, $shifted)
$tSmk2 = Measure-Command { smk snap $file -m "v2" }
$smkSize = (Get-ChildItem .smk -Recurse -File | Measure-Object -Property Length -Sum).Sum
Pop-Location

Write-Host "=== Benchmark: 10 MB Binary + 8-byte Prefix Shift ==="
Write-Host ("Git total .git size : {0:N2} MB (snap v1: {1:N0} ms, v2: {2:N0} ms)" -f ($gitSize / 1MB), $tGit1.TotalMilliseconds, $tGit2.TotalMilliseconds)
Write-Host ("SMK total .smk size : {0:N2} MB (snap v1: {1:N0} ms, v2: {2:N0} ms)" -f ($smkSize / 1MB), $tSmk1.TotalMilliseconds, $tSmk2.TotalMilliseconds)

Remove-Item -Recurse -Force $ws
