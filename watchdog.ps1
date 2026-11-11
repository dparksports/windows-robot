# Overnight watchdog: keep timelapser running until the sunrise deadline.
# If the recorder dies (crash, OOM, camera wedge), relaunch it; the app's
# startup pass auto-recovers any interrupted segment from its journal.
# Stops relaunching at 06:30 to avoid rolling --until into the next day.
$stopRelaunchAfter = Get-Date '2026-11-12 06:30:00'
$exe = 'C:\Users\nov8\windows-robot\target\release\timelapser.exe'
$wd = 'C:\Users\nov8\windows-robot'
$relaunch = 0

while ((Get-Date) -lt $stopRelaunchAfter) {
    $p = Get-Process timelapser -ErrorAction SilentlyContinue
    if (-not $p) {
        $relaunch++
        $ts = Get-Date -Format 'yyyy-MM-dd HH:mm:ss'
        Add-Content "$wd\watchdog.log" "[$ts] timelapser not running; relaunch #$relaunch"
        Start-Process -FilePath $exe `
            -ArgumentList '--out', "$wd\recordings", '--until', '06:35', '--anchor-repo', 'dparksports/windows-robot', '--adaptive' `
            -WorkingDirectory $wd `
            -RedirectStandardError "$wd\run_overnight_$relaunch.log" `
            -WindowStyle Hidden
        Start-Sleep -Seconds 10
    }
    Start-Sleep -Seconds 60
}
Add-Content "$wd\watchdog.log" "[(Get-Date -Format 'yyyy-MM-dd HH:mm:ss')] watchdog exit (past relaunch deadline)"
