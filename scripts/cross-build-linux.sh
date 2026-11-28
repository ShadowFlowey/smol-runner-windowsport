#!/usr/bin/env bash
# Build the Windows GUI entirely on Linux.
#
# MSYS2 packages are just archives with Windows GTK4/libadwaita DLLs, import
# libraries, headers and data. We download them from the public MSYS2 mirror,
# unpack into a local sysroot, point pkg-config at it and cross-compile with
# mingw-w64 + the Rust `x86_64-pc-windows-gnu` target. No MSYS2 install needed.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SYSROOT="${SYSROOT:-$ROOT/.msys2-sysroot}"
# Package archives contain a top-level `ucrt64/` directory.
PREFIX="$SYSROOT/mingw64/ucrt64"
DIST="$ROOT/dist/alpine-launcher"
CACHE="$SYSROOT/cache"
TARGET="x86_64-pc-windows-gnu"
MIRROR="https://mirror.msys2.org/mingw/ucrt64"
SEEDS=(
    mingw-w64-ucrt-x86_64-gtk4
    mingw-w64-ucrt-x86_64-libadwaita
    mingw-w64-ucrt-x86_64-adwaita-icon-theme
)

command -v curl >/dev/null || { echo "нужен curl" >&2; exit 1; }
command -v zstd >/dev/null || { echo "нужен zstd" >&2; exit 1; }
command -v python3 >/dev/null || { echo "нужен python3" >&2; exit 1; }

mkdir -p "$PREFIX" "$CACHE" "$SYSROOT/db"

echo "== 1/4: индекс пакетов MSYS2 =="
curl -fsSL -o "$CACHE/repo.db" "$MIRROR/ucrt64.db"
rm -rf "$SYSROOT/db"
mkdir -p "$SYSROOT/db"
zstd -dc "$CACHE/repo.db" | tar -xf - -C "$SYSROOT/db"

echo "== 2/4: разрешаем зависимости =="
python3 - "$SYSROOT/db" "${SEEDS[@]}" > "$CACHE/packages.txt" <<'PY'
import os, re, sys

db, seeds = sys.argv[1], sys.argv[2:]
pkgs = {}
for entry in os.listdir(db):
    path = os.path.join(db, entry, "desc")
    if not os.path.isfile(path):
        continue
    text = open(path, encoding="utf-8", errors="ignore").read()

    def section(name):
        m = re.search(r"^%" + name + r"%\n(.*?)(?=^%|\Z)", text, re.M | re.S)
        return m.group(1).strip().splitlines() if m else []

    name = (section("NAME") or [entry])[0]
    pkgs[name] = {
        "file": (section("FILENAME") or [""])[0],
        "depends": section("DEPENDS"),
    }

alias = {"mingw-w64-ucrt-x86_64-libjpeg": "mingw-w64-ucrt-x86_64-libjpeg-turbo"}
seen, stack = set(), list(seeds)
while stack:
    name = stack.pop()
    name = alias.get(name, name)
    if name in seen:
        continue
    seen.add(name)
    package = pkgs.get(name)
    if not package:
        print(f"ВНИМАНИЕ: пакет не найден: {name}", file=sys.stderr)
        continue
    if package["file"]:
        print(package["file"])
    for dep in package["depends"]:
        dep_name = re.split(r"[<>=]", dep)[0].strip()
        if dep_name.startswith("mingw-w64-ucrt-x86_64-"):
            stack.append(alias.get(dep_name, dep_name))
PY
count=$(wc -l < "$CACHE/packages.txt")
echo "    пакетов: $count"

echo "== 3/4: скачиваем и распаковываем =="
cat "$CACHE/packages.txt" | xargs -P 2 -I{} bash -c '
    f="$1"
    if [ ! -f "$2/$f.done" ]; then
        curl -fsSL --retry 8 --retry-delay 2 -A pacman "$3/$f" \
            | tar --zstd -xf - -C "$4" --overwrite || exit 1
        touch "$2/$f.done"
    fi
' _ {} "$CACHE" "$MIRROR" "$PREFIX"

echo "== 4/4: кросскомпиляция и упаковка =="
rustup target add "$TARGET" 2>/dev/null || true
export PKG_CONFIG_ALLOW_CROSS=1
export PKG_CONFIG_SYSROOT_DIR="$SYSROOT/mingw64"
export PKG_CONFIG_LIBDIR="$PREFIX/lib/pkgconfig:$PREFIX/share/pkgconfig"
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
# system-deps forwards only `-lfoo`; give the linker the import-library dir.
# No console window for the GUI app; -L points at the Windows import libraries.
export RUSTFLAGS="${RUSTFLAGS:-} -L native=$PREFIX/lib -C link-arg=-Wl,--subsystem,windows"

# The tiny static helper is embedded into the Windows exe via include_bytes!.
rustup target add x86_64-unknown-linux-musl 2>/dev/null || true
RUSTFLAGS="" cargo build --release --target x86_64-unknown-linux-musl --no-default-features \
    --features rfb-bridge --bin alpine-launcher-rfb-bridge --manifest-path "$ROOT/Cargo.toml"
cp "$ROOT/target/x86_64-unknown-linux-musl/release/alpine-launcher-rfb-bridge" \
    "$ROOT/assets/alpine-launcher-rfb-bridge"

# Ensure sys-crate build scripts re-run pkg-config with the new environment.
cargo clean --target "$TARGET" --manifest-path "$ROOT/Cargo.toml"
cargo build --release --target "$TARGET" --manifest-path "$ROOT/Cargo.toml"

rm -rf "$DIST"
mkdir -p "$DIST/bin" "$DIST/share" "$DIST/lib"
cp "$ROOT/target/$TARGET/release/alpine-launcher.exe" "$DIST/bin/"
# Copy only the DLLs actually reachable from the exe (instead of all 155).
python3 - "$PREFIX/bin" "$DIST/bin/alpine-launcher.exe" "$DIST/bin" <<'PY'
import os, re, shutil, subprocess, sys

prefix, exe, dest = sys.argv[1:4]
files = {f.lower(): f for f in os.listdir(prefix) if f.lower().endswith(".dll")}
seen, stack = set(), [exe]
while stack:
    current = stack.pop()
    try:
        out = subprocess.check_output(
            ["x86_64-w64-mingw32-objdump", "-p", current],
            stderr=subprocess.DEVNULL, text=True,
        )
    except Exception:
        continue
    for name in re.findall(r"DLL Name:\s*(\S+)", out):
        key = name.lower()
        if key in files and key not in seen:
            seen.add(key)
            stack.append(os.path.join(prefix, files[key]))
for key in seen:
    shutil.copy2(os.path.join(prefix, files[key]), os.path.join(dest, files[key]))
print(f"    DLL: {len(seen)}")
PY
for dir in icons themes glib-2.0; do
    [ -d "$PREFIX/share/$dir" ] && cp -r "$PREFIX/share/$dir" "$DIST/share/"
done
[ -d "$PREFIX/lib/gdk-pixbuf-2.0" ] && cp -r "$PREFIX/lib/gdk-pixbuf-2.0" "$DIST/lib/"

# GTK's file dialog needs compiled GSettings. Prefer the Windows tool (via
# wine) so the format exactly matches the bundled GLib; fall back to native.
SCHEMAS="$DIST/share/glib-2.0/schemas"
if [ -d "$SCHEMAS" ] && [ ! -f "$SCHEMAS/gschemas.compiled" ]; then
    if command -v wine >/dev/null && [ -x "$PREFIX/bin/glib-compile-schemas.exe" ]; then
        WINEDEBUG=-all wine "$PREFIX/bin/glib-compile-schemas.exe" "$SCHEMAS" >/dev/null 2>&1 || true
    fi
    if [ ! -f "$SCHEMAS/gschemas.compiled" ] && command -v glib-compile-schemas >/dev/null; then
        glib-compile-schemas "$SCHEMAS"
    fi
fi

# One file to transfer; unpack it on Windows and run bin\alpine-launcher.exe.
python3 -c "import shutil; shutil.make_archive('$ROOT/dist/alpine-launcher','zip','$ROOT/dist','alpine-launcher')"

echo ""
echo "Готово: $DIST/bin/alpine-launcher.exe"
echo "Архив для переноса: $ROOT/dist/alpine-launcher.zip"
echo "На Windows: распаковать архив → bin\\alpine-launcher.exe"
