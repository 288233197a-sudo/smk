$ErrorActionPreference = "Stop"

function Run-Measured($exe, $argList, $workDir) {
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $p = Start-Process -FilePath $exe -ArgumentList $argList -WorkingDirectory $workDir -NoNewWindow -PassThru
    $peakRam = 0L
    while (-not $p.HasExited) {
        try {
            $p.Refresh()
            if ($p.PeakWorkingSet64 -gt $peakRam) { $peakRam = $p.PeakWorkingSet64 }
        } catch {}
        Start-Sleep -Milliseconds 5
    }
    try {
        $p.Refresh()
        if ($p.PeakWorkingSet64 -gt $peakRam) { $peakRam = $p.PeakWorkingSet64 }
    } catch {}
    $sw.Stop()
    return [PSCustomObject]@{
        Ms = $sw.Elapsed.TotalMilliseconds
        PeakMB = [Math]::Round($peakRam / 1MB, 2)
    }
}

$ws = Join-Path $env:TEMP ("smk_fast_bench_" + [guid]::NewGuid().ToString("N"))
New-Item -Path $ws -ItemType Directory | Out-Null

try {
    Write-Host "========================================================================="
    Write-Host "  SMK vs GIT BENCHMARK (50 MB Binary + 2,000 Files)"
    Write-Host "========================================================================="

    # [1] 50 MB Binary + 16-byte Prefix Insertion
    $file50 = Join-Path $ws "model_50mb.bin"
    $rng = [System.Random]::new(101)
    $buf50 = New-Object byte[] (50 * 1024 * 1024)
    $rng.NextBytes($buf50)
    [System.IO.File]::WriteAllBytes($file50, $buf50)

    $shifted50 = New-Object byte[] ($buf50.Length + 16)
    [Array]::Copy([System.Text.Encoding]::ASCII.GetBytes("SMK_BENCH_HEADER"), 0, $shifted50, 0, 16)
    [Array]::Copy($buf50, 0, $shifted50, 16, $buf50.Length)

    $g1 = Join-Path $ws "git_50"
    New-Item -Path $g1 -ItemType Directory | Out-Null
    Copy-Item $file50 (Join-Path $g1 "model_50mb.bin")
    git -C $g1 init -q
    git -C $g1 config user.email "b@local"
    git -C $g1 config user.name "Bench"
    $null = Run-Measured "git" @("add", "model_50mb.bin") $g1
    $null = Run-Measured "git" @("commit", "-q", "-m", "v1") $g1
    [System.IO.File]::WriteAllBytes((Join-Path $g1 "model_50mb.bin"), $shifted50)
    $mGit1_v2 = Run-Measured "git" @("add", "model_50mb.bin") $g1
    $mGit1_c2 = Run-Measured "git" @("commit", "-q", "-m", "v2") $g1
    $mGit1_diff = Run-Measured "git" @("diff", "--stat", "HEAD~1", "HEAD") $g1
    $gitTotalDisk1 = (Get-ChildItem $g1 -Recurse -Force -File | Measure-Object Length -Sum).Sum

    $s1 = Join-Path $ws "smk_50"
    New-Item -Path $s1 -ItemType Directory | Out-Null
    smk --repo (Join-Path $s1 ".smk") init | Out-Null
    $null = Run-Measured "smk" @("--repo", (Join-Path $s1 ".smk"), "snap", $file50, "-m", "v1") $s1
    [System.IO.File]::WriteAllBytes($file50, $shifted50)
    $mSmk1_v2 = Run-Measured "smk" @("--repo", (Join-Path $s1 ".smk"), "snap", $file50, "-m", "v2") $s1
    $mSmk1_diff = Run-Measured "smk" @("--repo", (Join-Path $s1 ".smk"), "diff", "1", "2") $s1
    $smkSize1 = (Get-ChildItem (Join-Path $s1 ".smk") -Recurse -File | Measure-Object Length -Sum).Sum

    Write-Host "`n[1] 50 MB Binary + 16-byte Prefix Insertion:"
    Write-Host ("  Git : total_disk={0:N2} MB | v2_snap={1:N0} ms (Peak RAM: {2} MB) | diff={3:N0} ms" -f ($gitTotalDisk1/1MB), ($mGit1_v2.Ms + $mGit1_c2.Ms), ([Math]::Max($mGit1_v2.PeakMB, $mGit1_c2.PeakMB)), $mGit1_diff.Ms)
    Write-Host ("  SMK : total_disk={0:N2} MB | v2_snap={1:N0} ms (Peak RAM: {2} MB) | diff={3:N0} ms" -f ($smkSize1/1MB), $mSmk1_v2.Ms, $mSmk1_v2.PeakMB, $mSmk1_diff.Ms)

    # [2] Directory Tree: 2,000 Files (10 modified in v2)
    $fileCount = 2000
    $modCount = 10
    $treeDir = Join-Path $ws "dataset_2000"
    New-Item -Path $treeDir -ItemType Directory | Out-Null
    $shardCount = 100
    for ($s = 0; $s -lt $shardCount; $s++) {
        New-Item -Path (Join-Path $treeDir ("shard_" + $s)) -ItemType Directory | Out-Null
    }
    for ($i = 0; $i -lt $fileCount; $i++) {
        $sub = Join-Path $treeDir ("shard_" + ($i % $shardCount))
        [System.IO.File]::WriteAllText((Join-Path $sub "item_$i.txt"), ("Record #$i payload content " * 25))
    }

    $gTree = Join-Path $ws "git_tree_2000"
    Copy-Item $treeDir $gTree -Recurse
    git -C $gTree init -q
    git -C $gTree config user.email "b@local"
    git -C $gTree config user.name "Bench"
    $mGt1_a = Run-Measured "git" @("add", ".") $gTree
    $mGt1_c = Run-Measured "git" @("commit", "-q", "-m", "v1") $gTree

    $sTree = Join-Path $ws "smk_tree_2000"
    New-Item -Path $sTree -ItemType Directory | Out-Null
    smk --repo (Join-Path $sTree ".smk") init | Out-Null
    $mSt1 = Run-Measured "smk" @("--repo", (Join-Path $sTree ".smk"), "snap", $treeDir, "-m", "v1") $sTree

    for ($i = 0; $i -lt $modCount; $i++) {
        $p = Join-Path $treeDir ("shard_" + ($i % $shardCount) + "\item_$i.txt")
        [System.IO.File]::WriteAllText($p, ("UPDATED Record #$i payload content " * 25))
        Copy-Item $p (Join-Path $gTree ("shard_" + ($i % $shardCount) + "\item_$i.txt")) -Force
    }

    $mGt2_a = Run-Measured "git" @("add", ".") $gTree
    $mGt2_c = Run-Measured "git" @("commit", "-q", "-m", "v2") $gTree
    $mGt_diff = Run-Measured "git" @("diff", "--stat", "HEAD~1", "HEAD") $gTree
    $gtDisk = (Get-ChildItem $gTree -Recurse -Force -File | Measure-Object Length -Sum).Sum

    $mSt2 = Run-Measured "smk" @("--repo", (Join-Path $sTree ".smk"), "snap", $treeDir, "-m", "v2") $sTree
    $mSt_diff = Run-Measured "smk" @("--repo", (Join-Path $sTree ".smk"), "diff", "1", "2") $sTree
    $stDisk = (Get-ChildItem (Join-Path $sTree ".smk") -Recurse -File | Measure-Object Length -Sum).Sum

    Write-Host "`n[2] Directory Tree ($fileCount Files, $modCount modified in v2):"
    Write-Host ("  Git : total_disk={0:N2} MB | v1_snap={1:N0} ms | v2_snap={2:N0} ms (Peak RAM: {3} MB) | diff={4:N0} ms" -f ($gtDisk/1MB), ($mGt1_a.Ms+$mGt1_c.Ms), ($mGt2_a.Ms+$mGt2_c.Ms), ([Math]::Max($mGt2_a.PeakMB,$mGt2_c.PeakMB)), $mGt_diff.Ms)
    Write-Host ("  SMK : total_disk={0:N2} MB | v1_snap={1:N0} ms | v2_snap={2:N0} ms (Peak RAM: {3} MB) | diff={4:N0} ms" -f ($stDisk/1MB), $mSt1.Ms, $mSt2.Ms, $mSt2.PeakMB, $mSt_diff.Ms)
    Write-Host "========================================================================="
} finally {
    Remove-Item -Recurse -Force $ws -ErrorAction SilentlyContinue
}
