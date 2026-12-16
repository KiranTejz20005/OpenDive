# End-to-end checks of opendive.exe on a real Windows desktop (GitHub's
# windows runner). A scripted model plays the planner, so no API key is used:
# everything below the model (capture, UI Automation, input, safety gate,
# hook, tray, MCP, bench, replay) runs for real.
param([string]$Exe = "target\release\opendive.exe")
$ErrorActionPreference = "Stop"
$Exe = (Resolve-Path $Exe).Path
$work = Join-Path $env:RUNNER_TEMP "opendive-e2e"
New-Item -ItemType Directory -Force $work | Out-Null
$env:OPENDIVE_HOME = Join-Path $work "home"
New-Item -ItemType Directory -Force $env:OPENDIVE_HOME | Out-Null
'{"onboarded": true, "mode": "drive", "decider": "local", "log_runs": true}' | Set-Content -Encoding utf8 (Join-Path $env:OPENDIVE_HOME "config.json")
$failed = @()
# Speed numbers for the CI log; informational, never a failure.
function Timing($name, $ms) {
    if ($null -ne $ms) { Write-Host ("TIMING {0}: {1:N0} ms" -f $name, [double]$ms) }
}
function Check($name, $ok, $detail) {
    if ($ok) { Write-Host "PASS  $name" } else { Write-Host "FAIL  $name  $detail"; $script:failed += $name }
}
function Shot($name) {
    Add-Type -AssemblyName System.Windows.Forms, System.Drawing
    $b = [System.Windows.Forms.SystemInformation]::VirtualScreen
    $bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size)
    $bmp.Save((Join-Path $work "$name.png"))
    $g.Dispose(); $bmp.Dispose()
}
function NotepadText {
    # The Windows 11 Notepad keeps its text away from the .NET UI Automation
    # client, so copy it out: bring Notepad forward, select all, copy, read
    # the clipboard. A sentinel shows whether the copy really happened.
    $p = Get-Process notepad -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
    if (-not $p) { return $null }
    Add-Type -AssemblyName System.Windows.Forms
    $ws = New-Object -ComObject WScript.Shell
    Set-Clipboard -Value "__none__"
    for ($i = 0; $i -lt 3; $i++) {
        $null = $ws.AppActivate($p.Id)
        Start-Sleep -Milliseconds 400
        [System.Windows.Forms.SendKeys]::SendWait("^a")
        Start-Sleep -Milliseconds 150
        [System.Windows.Forms.SendKeys]::SendWait("^c")
        Start-Sleep -Milliseconds 400
        $c = Get-Clipboard -Raw
        if ($c -ne "__none__") { break }
    }
    [System.Windows.Forms.SendKeys]::SendWait("{END}")
    if ($null -eq $c -or $c -eq "__none__") { return "" }
    return $c
}

# 1. The basics.
$v = & $Exe --version
Check "version" ($v -match "^opendive \d") $v
$h = & $Exe help | Out-String
Check "help" ($h -match "opendive run") ""
$d = & $Exe doctor | Out-String
Write-Host $d
Check "doctor sees a screen" ($d -match "screen 0: \d+x\d+") ""
$demo = & $Exe demo | Out-String
Check "demo" ($demo -match "done") $demo

# 2. Bench: real screen capture and JPEG encoding.
$sw = [System.Diagnostics.Stopwatch]::StartNew()
$bench = & $Exe bench 5 | Out-String
$benchCode = $LASTEXITCODE
$sw.Stop()
Write-Host $bench
Check "bench captures" ($benchCode -eq 0 -and $bench -match "capture") $bench
if ($bench -match "median ([\d.]+) ms, worst ([\d.]+) ms") {
    Timing "bench_capture_median" $Matches[1]
    Timing "bench_capture_worst" $Matches[2]
}
Timing "bench_process_total" $sw.ElapsedMilliseconds

# 3. A real task in Drive mode: open Notepad and type into it.
Get-Process notepad -ErrorAction SilentlyContinue | Stop-Process -Force
$script1 = Join-Path $work "notepad.txt"
@'
open "notepad"
wait 2500
---
type "Hello from OpenDive e2e"
wait 500
---
done "Typed the greeting in Notepad."
'@ | Set-Content -Encoding utf8 $script1
$sw = [System.Diagnostics.Stopwatch]::StartNew()
$out = & $Exe run "open notepad and type a greeting" --mode drive --provider "fake:script:$script1" 2>&1 | Out-String
$driveCode = $LASTEXITCODE
$sw.Stop()
Write-Host $out
# Includes the script's own 3 s of waits.
Timing "drive_notepad_task_with_waits" $sw.ElapsedMilliseconds
Shot "after-notepad"
$text = NotepadText
Write-Host "Notepad says: [$text]"
Get-Process notepad -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "notepad pid $($_.Id) window '$($_.MainWindowTitle)'" }
Check "drive task exit code" ($driveCode -eq 0) $out
Check "notepad opened" ($null -ne $text) ""
Check "text typed into notepad" ($text -like "*Hello from OpenDive e2e*") "got [$text]"

# 3b. Timing probe: the same kind of task with no scripted waits, so the
# number is OpenDive's own time (launch Notepad, type, settle, finish).
# Informational: it prints numbers and what Notepad got, and never fails.
Get-Process notepad -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 500
$probe = Join-Path $work "probe.txt"
@'
open "notepad"
type "OpenDive timing probe"
---
done "Typed the probe."
'@ | Set-Content -Encoding utf8 $probe
$sw = [System.Diagnostics.Stopwatch]::StartNew()
$probeOut = & $Exe run "timing probe" --mode drive --provider "fake:script:$probe" 2>&1 | Out-String
$sw.Stop()
Write-Host $probeOut
Timing "drive_open_type_done_total" $sw.ElapsedMilliseconds
if ($probeOut -match "first action[^\d]*([\d.]+)\s*(ms|s)\b") {
    $v = [double]$Matches[1]; if ($Matches[2] -eq "s") { $v *= 1000 }
    Timing "drive_first_action" $v
}
$probeText = NotepadText
Write-Host "INFO timing probe text in Notepad: [$probeText]"
Get-Process notepad -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 300
# The safety check below types into a fresh Notepad, as before.
Start-Process notepad
Start-Sleep -Seconds 2

# 4. The safety gate: a dangerous shell line typed in pieces is refused.
$script2 = Join-Path $work "danger.txt"
@'
type "Remove-"
type "Item -Recurse C:\Windows\Temp\x"
---
done "tried"
'@ | Set-Content -Encoding utf8 $script2
$out2 = & $Exe run "clean up" --mode drive --provider "fake:script:$script2" 2>&1 | Out-String
Write-Host $out2
$text2 = NotepadText
Check "dangerous text refused" ($out2 -match "(?i)refus|denied|blocked") $out2
Check "dangerous text not typed" ($text2 -notlike "*Remove-*") "got [$text2]"
Get-Process notepad -ErrorAction SilentlyContinue | Stop-Process -Force

# 4b. Esc twice stops a running task.
$script3 = Join-Path $work "long.txt"
((1..20 | ForEach-Object { "wait 1500`nnote `"step $_`"" }) -join "`n---`n") | Set-Content -Encoding utf8 $script3
$outFile = Join-Path $work "esc.txt"
$long = Start-Process $Exe -ArgumentList @("run", "wait around", "--mode", "drive", "--provider", "fake:script:$script3") -PassThru -NoNewWindow -RedirectStandardOutput $outFile
Start-Sleep -Seconds 4
Add-Type -AssemblyName System.Windows.Forms
[System.Windows.Forms.SendKeys]::SendWait("{ESC}")
Start-Sleep -Milliseconds 150
[System.Windows.Forms.SendKeys]::SendWait("{ESC}")
$stopped = $long.WaitForExit(8000)
if (-not $stopped) { Stop-Process -Id $long.Id -Force }
$escOut = Get-Content $outFile -Raw
Write-Host $escOut
Check "Esc twice stops a run" ($stopped -and $escOut -match "stopped") $escOut

# 5. Replay the saved run logs.
$log = Get-ChildItem (Join-Path $env:OPENDIVE_HOME "runs") -Filter *.jsonl -ErrorAction SilentlyContinue | Select-Object -First 1
Check "run log written" ($null -ne $log) ""
if ($log) {
    $r = & $Exe replay $log.FullName | Out-String
    Write-Host $r
    Check "replay" ($LASTEXITCODE -eq 0) $r
}

# 6. MCP over stdio, as another agent would use it.
$req = @(
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"e2e","version":"1"}}}',
    '{"jsonrpc":"2.0","method":"notifications/initialized"}',
    '{"jsonrpc":"2.0","id":2,"method":"tools/list"}',
    '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"opendive_observe","arguments":{}}}',
    '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"opendive_elements","arguments":{}}}',
    '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"opendive_act","arguments":{"lines":["move 10 10","type \"rm -rf /\""]}}}'
)
$mcpOut = $req | & $Exe mcp 2>$null
$replies = @($mcpOut | Where-Object { $_.Trim() } | ForEach-Object { $_ | ConvertFrom-Json })
Check "mcp answers each request" ($replies.Count -eq 5) "got $($replies.Count)"
Check "mcp initialize" ($replies[0].result.serverInfo.name -eq "opendive") ""
Check "mcp lists 6 tools" ($replies[1].result.tools.Count -eq 6) ""
$img = $replies[2].result.content | Where-Object { $_.type -eq "image" }
Check "mcp screenshot is a JPEG" ($img -and $img.mimeType -eq "image/jpeg" -and $img.data.Length -gt 1000) ""
Check "mcp elements" ($null -eq $replies[3].error) ($replies[3] | ConvertTo-Json -Depth 6)
$act = $replies[4] | ConvertTo-Json -Depth 6
Write-Host $act
Check "mcp act stays dry run and refuses rm -rf" ($act -match "(?i)dry|would" -and $act -match "(?i)refus|denied|blocked") $act

# 7. The tray app starts, stays up and quits.
$p = Start-Process $Exe -PassThru
Start-Sleep -Seconds 5
Shot "tray"
Check "tray app stays running" (-not $p.HasExited) "exit code $($p.ExitCode)"
Add-Type @'
using System; using System.Text; using System.Collections.Generic; using System.Runtime.InteropServices;
public static class W {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindow(string c, string t);
    delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr h, StringBuilder s, int n);
    public static List<string> ClassesOf(uint pid) {
        var r = new List<string>();
        EnumWindows((h, l) => { uint p; GetWindowThreadProcessId(h, out p); if (p == pid) { var sb = new StringBuilder(256); GetClassName(h, sb, 256); r.Add(sb.ToString()); } return true; }, IntPtr.Zero);
        return r;
    }
}
'@
Write-Host "Windows of the tray app: $([W]::ClassesOf([uint32]$p.Id) -join ', ')"
$applog = Join-Path $env:OPENDIVE_HOME "opendive.log"
if (Test-Path $applog) { Write-Host "App log:"; Get-Content $applog | Select-Object -Last 20 | ForEach-Object { Write-Host "  $_" } }
Check "tray window exists" ([W]::FindWindow("OpenDiveTray", [NullString]::Value) -ne [IntPtr]::Zero) ""
Check "overlay window exists" ([W]::FindWindow("OpenDiveOverlay", [NullString]::Value) -ne [IntPtr]::Zero) ""
if (-not $p.HasExited) {
    $mb = [math]::Round((Get-Process -Id $p.Id).WorkingSet64 / 1MB, 1)
    Write-Host "Tray app memory (working set): $mb MB"
    Stop-Process -Id $p.Id -Force
}

if ($failed.Count) { Write-Host "`n$($failed.Count) failed: $($failed -join ', ')"; exit 1 }
Write-Host "`nAll end-to-end checks passed."
