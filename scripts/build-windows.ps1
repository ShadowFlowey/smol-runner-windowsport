# One-command Windows build + portable bundle.
#
# One-time setup (MSYS2 UCRT64 shell):
#   pacman -Syu
#   pacman -S --needed mingw-w64-ucrt-x86_64-gtk4 `
#                      mingw-w64-ucrt-x86_64-libadwaita `
#                      mingw-w64-ucrt-x86_64-adwaita-icon-theme `
#                      mingw-w64-ucrt-x86_64-pkgconf `
#                      mingw-w64-ucrt-x86_64-gcc
param(
    [string]$Msys2 = "C:\msys64"
)

$ErrorActionPreference = "Stop"
$env:PATH = "$Msys2\ucrt64\bin;$env:PATH"
$env:PKG_CONFIG_PATH = "$Msys2\ucrt64\lib\pkgconfig"
$env:PKG_CONFIG_ALLOW_CROSS = "1"

rustup target add x86_64-pc-windows-gnu
cargo build --release --target x86_64-pc-windows-gnu

# Bundle GTK DLLs, icon themes and schemas into a portable folder.
$projectUnix = ($PWD.Path -replace '\\','/' -replace '^([A-Za-z]):','/$1').ToLower()
& "$Msys2\usr\bin\bash.exe" -lc "cd '$projectUnix' && bash scripts/package-windows.sh"

Write-Host ""
Write-Host "Готово: dist\alpine-launcher (запуск: dist\alpine-launcher\bin\alpine-launcher.exe)"
Write-Host "При первом запуске лаунчер автоматически подготовит WSL2."
