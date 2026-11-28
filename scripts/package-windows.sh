#!/usr/bin/env bash
# Bundle the Windows GUI with its GTK4/libadwaita runtime so the resulting
# folder can be copied to any Windows PC and run without MSYS2 installed.
# Run this from the MSYS2 UCRT64 shell after build-windows.ps1.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET="${TARGET:-x86_64-pc-windows-gnu}"
DIST="$ROOT/dist/alpine-launcher"
EXE="$ROOT/target/$TARGET/release/alpine-launcher.exe"

[ -f "$EXE" ] || { echo "Сначала соберите: powershell -File scripts/build-windows.ps1" >&2; exit 1; }

PREFIX=""
for candidate in /ucrt64 /mingw64; do
    [ -d "$candidate/share/icons" ] && PREFIX="$candidate" && break
done
[ -n "$PREFIX" ] || { echo "Запустите скрипт из MSYS2 UCRT64" >&2; exit 1; }

rm -rf "$DIST"
mkdir -p "$DIST/bin" "$DIST/share" "$DIST/lib"
cp "$EXE" "$DIST/bin/"

echo "== Копируем DLL =="
ldd "$EXE" | grep -oE '/(ucrt64|mingw64|usr)/[^ ]+\.dll' | sort -u | while read -r dll; do
    cp -f "$dll" "$DIST/bin/"
done

echo "== Копируем данные GTK =="
for dir in icons themes glib-2.0; do
    [ -d "$PREFIX/share/$dir" ] && cp -r "$PREFIX/share/$dir" "$DIST/share/"
done
if [ -d "$PREFIX/lib/gdk-pixbuf-2.0" ]; then
    cp -r "$PREFIX/lib/gdk-pixbuf-2.0" "$DIST/lib/"
fi
if [ -x "$PREFIX/bin/glib-compile-schemas.exe" ] && [ -d "$DIST/share/glib-2.0/schemas" ]; then
    "$PREFIX/bin/glib-compile-schemas.exe" "$DIST/share/glib-2.0/schemas" 2>/dev/null || true
fi

echo "== Готово =="
echo "Папка: $DIST"
echo "Запуск: dist\\alpine-launcher\\bin\\alpine-launcher.exe"
echo "При первом запуске лаунчер сам настроит WSL2."
