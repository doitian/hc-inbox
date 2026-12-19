# `mise run install` on Windows: installs the workspace binaries with cargo install, restarting the service when it
# runs. Windows can't replace a program that is running, but can rename it, so each binary that is there is moved
# aside first and its old copy is deleted once nothing runs it; running copies keep going on the old version.
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot)

$bins = 'hc-inbox-server', 'hc-inbox-cli', 'hc-inbox-tui', 'hc-bot'
$root = if ($env:CARGO_INSTALL_ROOT) { $env:CARGO_INSTALL_ROOT }
    elseif ($env:CARGO_HOME) { $env:CARGO_HOME }
    else { Join-Path $HOME '.cargo' }
$binDir = Join-Path $root 'bin'
$server = Join-Path $binDir 'hc-inbox-server.exe'

function Remove-OldCopies {
    Get-ChildItem -Path $binDir -Filter '*.exe.*.old' -ErrorAction SilentlyContinue |
        Where-Object { $bins -contains ($_.Name -replace '\.exe\..*$', '') } |
        ForEach-Object { Remove-Item -LiteralPath $_.FullName -Force -ErrorAction SilentlyContinue }
}

$running = $false
if (Test-Path -LiteralPath $server) {
    # Windows PowerShell turns a native command's redirected stderr into a terminating error while
    # $ErrorActionPreference is Stop.
    $ErrorActionPreference = 'Continue'
    & $server service status *> $null
    $running = $LASTEXITCODE -eq 0
    $ErrorActionPreference = 'Stop'
    if ($running) {
        & $server service stop
        if ($LASTEXITCODE -ne 0) { throw 'hc-inbox-server service stop failed' }
    }
}

Remove-OldCopies
$moved = @{}
try {
    foreach ($bin in $bins) {
        $exe = Join-Path $binDir "$bin.exe"
        if (Test-Path -LiteralPath $exe) {
            $old = "$exe.$([guid]::NewGuid().ToString('N').Substring(0, 8)).old"
            Move-Item -LiteralPath $exe -Destination $old
            $moved[$exe] = $old
        }
        cargo install --locked --force --path "crates/$bin"
        if ($LASTEXITCODE -ne 0) { throw "cargo install --path crates/$bin failed" }
    }
} finally {
    foreach ($exe in $moved.Keys) {
        if (-not (Test-Path -LiteralPath $exe)) { Move-Item -LiteralPath $moved[$exe] -Destination $exe }
    }
    Remove-OldCopies
    if ($running) {
        & $server service start
        if ($LASTEXITCODE -ne 0) { Write-Error 'hc-inbox-server service start failed' }
    }
}
