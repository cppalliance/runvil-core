# Run the same Realtime workload in every order, with separate DLL loads.
param (
    [Parameter(Mandatory)][string]$Probe,
    [Parameter(Mandatory)][string]$Original,
    [Parameter(Mandatory)][string]$Managed,
    # Supplying the previous DLL set compares two forced AVX2 paths by default.
    [string]$Previous,
    # Keep normal feature detection for both DLLs when comparing AVX-512.
    [switch]$CompareAutomatic
)

$ErrorActionPreference = "Stop"
if ($CompareAutomatic -and !$Previous) {
    throw "-CompareAutomatic requires -Previous"
}
# A stale object file can make a rebuild silently produce the old DLL.
$hashes = foreach ($path in @($Original, $Previous, $Managed)) {
    if ($path) {
        $cpu = Join-Path (Split-Path (Resolve-Path -LiteralPath $path).Path) "ggml-cpu.dll"
        (Get-FileHash -LiteralPath $cpu -Algorithm SHA256).Hash
    }
}
if (($hashes | Sort-Object -Unique).Count -ne $hashes.Count) {
    throw "Identical ggml-cpu.dll files. Clean the build and verify the input paths."
}
$reference = $null
"round,case,process_cpu_s,process_wall_s,warm_median_ms"
$index = 0
$libraries = @{ stock = $Original; avx2 = $Managed; previous = $Previous; auto = $Managed }
$middle = if ($Previous) { "previous" } else { "auto" }
$last = if ($CompareAutomatic) { "auto" } else { "avx2" }
foreach ($order in "stock $middle $last","$last $middle stock","$middle stock $last",
                  "$last stock $middle","stock $last $middle","$middle $last stock") {
    $index++
    foreach ($name in $order.Split(" ")) {
        $library = $libraries[$name]
        $p = New-Object System.Diagnostics.Process
        try {
            $p.StartInfo.FileName = (Resolve-Path -LiteralPath $Probe).Path
            $p.StartInfo.Arguments = "3 native"
            $p.StartInfo.UseShellExecute = $false
            $p.StartInfo.RedirectStandardError = $true
            $p.StartInfo.RedirectStandardOutput = $true
            $p.StartInfo.StandardErrorEncoding = [System.Text.Encoding]::UTF8
            $envs = $p.StartInfo.EnvironmentVariables
            $envs["RUNVIL_WHISPER_LIBRARY"] = (Resolve-Path -LiteralPath $library).Path
            $cap = $name -eq "avx2" -or ($name -eq "previous" -and !$CompareAutomatic)
            $envs["RUNVIL_WHISPER_DISABLE_AVX512"] = if ($cap) { "1" } else { "0" }
            $envs["BENCH_TRANSCRIPTS"] = "1"
            $watch = [System.Diagnostics.Stopwatch]::StartNew()
            $null = $p.Start()
            $errorTask = $p.StandardError.ReadToEndAsync()
            $stdout = $p.StandardOutput.ReadToEnd()
            $p.WaitForExit()
            $watch.Stop()
            $stderr = $errorTask.Result
            if ($p.ExitCode -ne 0) { throw $stderr }
            if ($null -eq $reference) { $reference = $stderr }
            if ($stderr -cne $reference -or $stderr.TrimEnd().Split([char]10).Count -ne 4) {
                throw "Unexpected transcripts in round $index ($name)"
            }
            $times = @($stdout.Split([char]10) | Where-Object { $_ -match "^native," } |
                ForEach-Object { [double]$_.Split(",")[2] / 1e6 } | Sort-Object)
            if ($times.Count -ne 3) { throw $stdout }
            [string]::Format([cultureinfo]::InvariantCulture, "{0},{1},{2:F3},{3:F3},{4:F3}",
                $index, $name, $p.TotalProcessorTime.TotalSeconds, $watch.Elapsed.TotalSeconds, $times[1])
        } finally {
            $p.Dispose()
        }
    }
}
