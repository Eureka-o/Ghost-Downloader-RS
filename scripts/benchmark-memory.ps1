param(
    [Parameter(Mandatory = $true)]
    [string]$DaemonExe,
    [string]$PipeName = "\\.\pipe\GhostDownloaderRS.Bench.$PID",
    [string]$DataDir = (Join-Path $PSScriptRoot "..\rust\target\tmp\bench_mem"),
    [int]$WarmIdleSeconds = 25,
    [switch]$Silent
)

$ErrorActionPreference = "Stop"

Add-Type @"
using System;
using System.Runtime.InteropServices;

public static class PsApiMem {
    [StructLayout(LayoutKind.Sequential)]
    public struct PROCESS_MEMORY_COUNTERS_EX2 {
        public uint cb;
        public uint PageFaultCount;
        public UIntPtr PeakWorkingSetSize;
        public UIntPtr WorkingSetSize;
        public UIntPtr QuotaPeakPagedPoolUsage;
        public UIntPtr QuotaPagedPoolUsage;
        public UIntPtr QuotaPeakNonPagedPoolUsage;
        public UIntPtr QuotaNonPagedPoolUsage;
        public UIntPtr PagefileUsage;
        public UIntPtr PeakPagefileUsage;
        public UIntPtr PrivateUsage;
        public UIntPtr PrivateWorkingSetSize;
        public ulong SharedCommitUsage;
    }

    [DllImport("psapi.dll", SetLastError = true)]
    public static extern bool GetProcessMemoryInfo(
        IntPtr hProcess,
        out PROCESS_MEMORY_COUNTERS_EX2 ppsmemCounters,
        uint cb
    );

    public static PROCESS_MEMORY_COUNTERS_EX2 Read(IntPtr handle) {
        var c = new PROCESS_MEMORY_COUNTERS_EX2();
        c.cb = (uint)Marshal.SizeOf(typeof(PROCESS_MEMORY_COUNTERS_EX2));
        if (!GetProcessMemoryInfo(handle, out c, c.cb)) {
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        }
        return c;
    }
}
"@

function Sample-ProcessMem {
    param([int]$ProcessId)
    $p = Get-Process -Id $ProcessId -ErrorAction Stop
    $c = [PsApiMem]::Read($p.Handle)
    [PSCustomObject]@{
        TimestampUtc     = (Get-Date).ToUniversalTime().ToString("o")
        Pid              = $ProcessId
        PrivateWsMB      = [Math]::Round($c.PrivateWorkingSetSize.ToUInt64() / 1MB, 3)
        TotalWsMB        = [Math]::Round($c.WorkingSetSize.ToUInt64() / 1MB, 3)
        PrivateCommitMB  = [Math]::Round($c.PrivateUsage.ToUInt64() / 1MB, 3)
        Handles          = $p.HandleCount
        Threads          = $p.Threads.Count
    }
}

New-Item -ItemType Directory -Force -Path $DataDir | Out-Null
$argsList = @("--no-tray", "--pipe", $PipeName, "--data-dir", $DataDir)
if ($Silent) {
    $argsList = @("--silent", "--pipe", $PipeName, "--data-dir", $DataDir)
}

Write-Host "Starting $DaemonExe $($argsList -join ' ')"
$proc = Start-Process -FilePath $DaemonExe -ArgumentList $argsList -PassThru
try {
    Start-Sleep -Seconds 2
    $cold = Sample-ProcessMem -ProcessId $proc.Id
    Write-Host ("Cold (+2s):  PrivateWS={0} MB | TotalWS={1} MB | Commit={2} MB | Handles={3} | Threads={4}" -f `
        $cold.PrivateWsMB, $cold.TotalWsMB, $cold.PrivateCommitMB, $cold.Handles, $cold.Threads)

    for ($i = 1; $i -le $WarmIdleSeconds; $i++) {
        Start-Sleep -Seconds 1
        if ($i -in @(5, 10, 16, 20, $WarmIdleSeconds)) {
            $s = Sample-ProcessMem -ProcessId $proc.Id
            Write-Host ("Idle (+{0}s): PrivateWS={1} MB | TotalWS={2} MB | Commit={3} MB | Handles={4} | Threads={5}" -f `
                ($i + 2), $s.PrivateWsMB, $s.TotalWsMB, $s.PrivateCommitMB, $s.Handles, $s.Threads)
        }
    }
} finally {
    & $DaemonExe --shutdown --pipe $PipeName --data-dir $DataDir | Out-Null
    if (-not $proc.WaitForExit(5000)) {
        Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
    }
}
