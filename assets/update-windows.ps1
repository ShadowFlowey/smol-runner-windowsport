param(
    [string]$Root,
    [string]$Zip,
    [int]$AppPid
)

$ErrorActionPreference = 'Stop'
$log = Join-Path $Root 'update.log'

function Write-Log($message) {
    $line = "$(Get-Date -Format 'yyyy-MM-dd HH:mm:ss') $message"
    Add-Content -LiteralPath $log -Value $line -ErrorAction SilentlyContinue
}

Write-Log "Updater started: pid=$AppPid root=$Root zip=$Zip"

try {
    # The launcher quits right after starting us; give it time to release files.
    if ($AppPid -gt 0) {
        Wait-Process -Id $AppPid -Timeout 60 -ErrorAction SilentlyContinue
    }
    Start-Sleep -Milliseconds 800

    $stage = Join-Path $Root 'update-stage'
    Remove-Item -Recurse -Force -LiteralPath $stage -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Force -Path $stage | Out-Null

    Expand-Archive -Force -LiteralPath $Zip -DestinationPath $stage
    $source = Join-Path $stage 'alpine-launcher'
    if (-not (Test-Path -LiteralPath $source)) { $source = $stage }

    foreach ($dir in @('bin', 'lib', 'share')) {
        $from = Join-Path $source $dir
        $to = Join-Path $Root $dir
        if (Test-Path -LiteralPath $from) {
            $backup = Join-Path $Root ("update-backup-" + $dir)
            Remove-Item -Recurse -Force -LiteralPath $backup -ErrorAction SilentlyContinue
            if (Test-Path -LiteralPath $to) {
                Move-Item -Force -LiteralPath $to -Destination $backup
            }
            Copy-Item -Recurse -Force -LiteralPath $from -Destination $to
            Remove-Item -Recurse -Force -LiteralPath $backup -ErrorAction SilentlyContinue
        }
    }

    Remove-Item -Recurse -Force -LiteralPath $stage -ErrorAction SilentlyContinue
    Remove-Item -Force -LiteralPath $Zip -ErrorAction SilentlyContinue

    $exe = Join-Path $Root 'bin\alpine-launcher.exe'
    Write-Log "Restarting: $exe"
    Start-Process -FilePath $exe -WorkingDirectory $Root
    Write-Log "Update finished"
}
catch {
    Write-Log "ERROR: $($_.Exception.Message)"
}
