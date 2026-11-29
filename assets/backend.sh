#!/usr/bin/env bash
# Headless backend used by the Windows GUI inside WSL2.
# This script is embedded into the Windows executable and installed
# automatically on first launch. JSON events use stderr; stdout carries RFB.
set -uo pipefail

CDN="https://dl-cdn.alpinelinux.org/alpine/latest-stable"
PACKAGES="gcompat xvfb x11vnc socat twm bash dbus ttf-freefont"
RUNTIME_PACKAGES="dbus harfbuzz fribidi alsa-lib e2fsprogs-libs libstdc++ libgcc mesa-dri-gallium mesa-egl mesa-gl"
GLIBC_VERSION="2.44"
GLIBC_TAG="2.44-amd64-r1"

json_escape() {
    local s="$1"
    s=${s//\\/\\\\}
    s=${s//\"/\\\"}
    s=${s//$'\t'/\\t}
    s=${s//$'\r'/\\r}
    s=${s//$'\n'/\\n}
    printf '%s' "$s"
}

# Keep JSON events separate from the binary RFB stream on stdout.
emit() { printf '{"event":"%s","text":"%s"}\n' "$1" "$(json_escape "$2")" >&2; }
emit_progress() { printf '{"event":"progress","value":%s}\n' "$1" >&2; }
emit_event() { printf '{"event":"%s"}\n' "$1" >&2; }
fail() { emit error "$1"; exit 1; }

install_glibc() {
    local rootfs="$1"
    [ -x "$rootfs/usr/glibc-compat/lib/ld-linux-x86-64.so.2" ] && return 0

    emit status "Устанавливаем glibc для современных AppImage…"
    local cache="$HOME/.cache/alpine-launcher/glibc-$GLIBC_VERSION"
    [ -s "$cache/alpine-packaging-rsa.pub" ] && [ -s "$cache/glibc-$GLIBC_VERSION.apk" ] \
        && [ -s "$cache/glibc-bin-$GLIBC_VERSION.apk" ] \
        || fail "пакеты glibc не переданы в WSL; перезапустите лаунчер с доступом к интернету"
    mkdir -p "$rootfs/etc/apk/keys"
    cp "$cache/alpine-packaging-rsa.pub" "$rootfs/etc/apk/keys/alpine-packaging-rsa.pub"
    bwrap --bind "$rootfs" / --proc /proc --dev /dev --tmpfs /tmp \
        --dir /tmp/glibc-packages \
        --ro-bind "$cache" /tmp/glibc-packages \
        --ro-bind-try /etc/resolv.conf /etc/resolv.conf \
        --setenv PATH /usr/sbin:/usr/bin:/sbin:/bin --setenv HOME /root \
        /bin/sh -c "set -e; apk add --no-cache --force-overwrite \
          /tmp/glibc-packages/glibc-$GLIBC_VERSION.apk \
          /tmp/glibc-packages/glibc-bin-$GLIBC_VERSION.apk >/dev/null; \
          test -x /usr/glibc-compat/lib/ld-linux-x86-64.so.2" \
        || fail "не удалось установить glibc для AppImage"
    rm -rf "$cache"
}

ensure_runtime_packages() {
    local rootfs="$1"
    [ -f "$rootfs/.alpine-launcher-runtime-v2-ready" ] && return 0
    emit status "Устанавливаем D-Bus, библиотеки и программный OpenGL…"
    bwrap --bind "$rootfs" / --proc /proc --dev /dev --tmpfs /tmp \
        --ro-bind-try /etc/resolv.conf /etc/resolv.conf \
        --setenv PATH /usr/sbin:/usr/bin:/sbin:/bin --setenv HOME /root \
        /bin/sh -c "apk add --no-cache $RUNTIME_PACKAGES >/dev/null" \
        || fail "не удалось установить D-Bus и библиотеки AppImage"
    printf 'runtime packages installed\n' > "$rootfs/.alpine-launcher-runtime-v2-ready"
}

ensure_guest_identity() {
    local rootfs="$1"
    if ! awk -F: '$3 == 1000 { found=1 } END { exit !found }' "$rootfs/etc/passwd"; then
        printf 'launcher-user:x:1000:1000:Alpine Launcher:/home/user:/bin/sh\n' >> "$rootfs/etc/passwd"
    fi
    if ! awk -F: '$3 == 1000 { found=1 } END { exit !found }' "$rootfs/etc/group"; then
        printf 'launcher-user:x:1000:\n' >> "$rootfs/etc/group"
    fi
}

write_launch_script() {
    local rootfs="$1"
    cat > "$rootfs/launch.sh" <<'LAUNCH'
#!/bin/sh
mkdir -p /run/vnc /tmp /tmp/.X11-unix
chmod 1777 /tmp /tmp/.X11-unix
mkdir -p /run/user/1000
chmod 700 /run/user/1000
rm -f /run/vnc/vnc.sock
unset WAYLAND_DISPLAY XDG_SESSION_TYPE XDG_CURRENT_DESKTOP DBUS_SESSION_BUS_ADDRESS XDG_RUNTIME_DIR
export XDG_RUNTIME_DIR=/run/user/1000
export LIBGL_ALWAYS_SOFTWARE=1
export GALLIUM_DRIVER=llvmpipe
export MESA_LOADER_DRIVER_OVERRIDE=llvmpipe
export GDK_BACKEND=x11
export SDL_VIDEODRIVER=x11
export WINIT_X11_SCALE_FACTOR=1
export SLINT_BACKEND=winit-software
Xvfb :99 -screen 0 1280x800x24 -nolisten tcp >/tmp/xvfb.log 2>&1 &
xvfb_pid=$!
i=0
until [ -S /tmp/.X11-unix/X99 ]; do
    if ! kill -0 "$xvfb_pid" 2>/dev/null; then
        cat /tmp/xvfb.log >&2
        echo "Xvfb exited before creating its display socket" >&2
        exit 1
    fi
    i=$((i + 1))
    if [ "$i" -ge 100 ]; then
        cat /tmp/xvfb.log >&2
        echo "timed out waiting for Xvfb display socket" >&2
        exit 1
    fi
    sleep 0.1
done
twm --display :99 >/dev/null 2>&1 &
x11vnc -display :99 -rfbport 5900 -forever -nopw -quiet -noxdamage &
vnc_pid=$!
i=0
until socat -T1 -u OPEN:/dev/null TCP:127.0.0.1:5900 >/dev/null 2>&1; do
    if ! kill -0 "$vnc_pid" 2>/dev/null; then
        echo "x11vnc exited before opening TCP port 5900" >&2
        exit 1
    fi
    i=$((i + 1))
    if [ "$i" -ge 100 ]; then
        echo "timed out waiting for x11vnc on TCP port 5900" >&2
        exit 1
    fi
    sleep 0.1
done
socat 'UNIX-LISTEN:/run/vnc/vnc.sock,reuseaddr,fork' TCP:127.0.0.1:5900 &
socat_pid=$!
i=0
until [ -S /run/vnc/vnc.sock ]; do
    if ! kill -0 "$socat_pid" 2>/dev/null; then
        echo "socat exited before creating the VNC socket" >&2
        exit 1
    fi
    i=$((i + 1))
    if [ "$i" -ge 100 ]; then
        echo "timed out waiting for VNC Unix socket" >&2
        exit 1
    fi
    sleep 0.1
done
cd /opt/app/squashfs-root || exit 1
export APPDIR=/opt/app/squashfs-root
export APPIMAGE=/opt/app/appimage
exec dbus-run-session -- "$@"
LAUNCH
    chmod 755 "$rootfs/launch.sh"
}

provision() {
    local install_dir="$1"
    local rootfs="$install_dir/alpine-rootfs"
    if [ -f "$rootfs/.alpine-launcher-ready" ] && [ -x "$rootfs/bin/busybox" ]; then
        ensure_runtime_packages "$rootfs" || return 1
        install_glibc "$rootfs" || return 1
        ensure_guest_identity "$rootfs"
        write_launch_script "$rootfs"
        emit status "Alpine rootfs is already installed"
        return 0
    fi

    mkdir -p "$rootfs" || fail "cannot create $rootfs"
    emit status "Определяем версию Alpine…"
    local index version archive url
    index=$(curl -fsSL --max-time 30 "$CDN/releases/x86_64/" 2>/dev/null || true)
    version=$(printf '%s' "$index" | grep -o 'alpine-minirootfs-[0-9][0-9.]*-x86_64\.tar\.gz' \
        | sed -e 's/^alpine-minirootfs-//' -e 's/-x86_64\.tar\.gz$//' | sort -V | tail -n1)
    [ -n "$version" ] || version=3.20.3
    url="$CDN/releases/x86_64/alpine-minirootfs-$version-x86_64.tar.gz"
    archive="$install_dir/alpine-minirootfs.tar.gz"

    emit status "Загружаем Alpine minirootfs…"
    emit log "GET $url"
    emit_progress 0
    curl -fsSL --retry 3 --max-time 600 "$url" -o "$archive" || fail "не удалось скачать Alpine"
    emit_progress 1

    emit status "Распаковываем Alpine…"
    tar -xzf "$archive" -C "$rootfs" || fail "не удалось распаковать Alpine"
    rm -f "$archive"

    mkdir -p "$rootfs/etc/apk"
    printf '%s\n' "$CDN/main" "$CDN/community" > "$rootfs/etc/apk/repositories"

    emit status "Устанавливаем gcompat и X-сервер (apk)…"
    bwrap --bind "$rootfs" / --proc /proc --dev /dev --tmpfs /tmp \
        --ro-bind-try /etc/resolv.conf /etc/resolv.conf \
        --setenv PATH /usr/sbin:/usr/bin:/sbin:/bin --setenv HOME /root \
        /bin/sh -c "set -e; apk add --no-cache $PACKAGES >/dev/null" \
        || fail "apk install failed (are user namespaces enabled?)"

    ensure_runtime_packages "$rootfs" || return 1
    install_glibc "$rootfs" || return 1
    ensure_guest_identity "$rootfs"

    write_launch_script "$rootfs"
    printf 'provisioned by Alpine Launcher\n' > "$rootfs/.alpine-launcher-ready"
    emit status "Alpine готов"
    emit log "glibc + D-Bus + Xvfb + x11vnc + socat + twm installed"
}

prepare_app() {
    local install_dir="$1" id="$2" source="$3"
    local appdir="$install_dir/apps/$id"
    mkdir -p "$appdir/data" || fail "cannot create $appdir"
    local stamp target squash exec_file
    target="$appdir/appimage"
    squash="$appdir/squashfs-root"
    exec_file="$appdir/.exec-rel"
    stamp="$(stat -c '%s:%Y' "$source" 2>/dev/null || echo unknown)"

    if [ ! -f "$target" ] || [ "$(cat "$appdir/.stamp" 2>/dev/null || true)" != "$stamp" ]; then
        emit status "Копируем AppImage в WSL…"
        cp "$source" "$target" || fail "не удалось скопировать AppImage"
        chmod 755 "$target"
        printf '%s' "$stamp" > "$appdir/.stamp"
        rm -rf "$squash"
        rm -f "$exec_file"
    fi

    if [ ! -d "$squash" ]; then
        emit status "Распаковываем AppImage…"
        rm -rf "$squash"
        (cd "$appdir" && ./appimage --appimage-extract >/dev/null 2>&1) \
            || fail "не удалось распаковать AppImage"
    fi

    local rel
    rel=$(cat "$exec_file" 2>/dev/null || true)
    if [ -z "$rel" ]; then
        if [ -f "$squash/AppRun" ]; then
            rel="AppRun"
        else
            local desktop ExecLine
            desktop=$(find "$squash" -maxdepth 1 -name '*.desktop' -print -quit 2>/dev/null || true)
            if [ -n "$desktop" ]; then
                ExecLine=$(grep -m1 '^Exec=' "$desktop" 2>/dev/null || true)
                rel=$(printf '%s' "$ExecLine" | sed -e 's/^Exec=//' -e 's/^"//' \
                    -e 's/ .*//' -e 's/"$//' -e 's#^\./##')
            fi
        fi
        [ -n "$rel" ] || rel="AppRun"
        printf '%s' "$rel" > "$exec_file"
    fi
    printf '/opt/app/squashfs-root/%s' "$rel" > "$appdir/.guest-path"
}

run_session() {
    local install_dir="$1" id="$2" source="$3" vnc_port="$5" control_port="$6"
    shift 6

    provision "$install_dir" || return 1
    local rootfs="$install_dir/alpine-rootfs"
    local appdir="$install_dir/apps/$id"
    prepare_app "$install_dir" "$id" "$source" || return 1
    local guest_exec
    guest_exec=$(cat "$appdir/.guest-path")

    local bridge
    bridge=$(mktemp -d "${TMPDIR:-/tmp}/alpine-launcher-XXXXXXXX") || return 1
    local log="$bridge/app.log"
    local ctrl="$bridge/control"
    : > "$log"
    : > "$ctrl"

    local bwrap_args=(
        --unshare-all --die-with-parent --new-session
        --bind "$rootfs" /
        --proc /proc --dev /dev --tmpfs /tmp
        --bind "$bridge" /run/vnc
        --bind "$appdir" /opt/app
        --bind "$appdir/data" /home/user
        --hostname alpine-sandbox
        --setenv PATH /usr/sbin:/usr/bin:/sbin:/bin
        --setenv HOME /home/user
        --setenv USER user
        --setenv APPIMAGE /opt/app/appimage
        --setenv APPDIR /opt/app/squashfs-root
        --setenv DISPLAY :99
        --unsetenv WAYLAND_DISPLAY
        --unsetenv XDG_SESSION_TYPE
        --unsetenv XDG_CURRENT_DESKTOP
        --setenv QT_QPA_PLATFORM xcb
        /launch.sh "$guest_exec"
    )

    bwrap "${bwrap_args[@]}" "$@" > "$log" 2>&1 &
    local bpid=$!
    ( tail -f -n 0 "$log" 2>/dev/null | while IFS= read -r line; do emit log "$line"; done ) &
    local tail_pid=$!

    # Никаких TCP-портов: RFB идёт через stdin/stdout процесса wsl.exe.
    local bridge_bin
    bridge_bin="$(dirname "$0")/alpine-launcher-rfb-bridge"
    # Bash normally redirects stdin of background jobs from /dev/null. The
    # bridge must keep the wsl.exe pipe because Windows sends RFB input there.
    "$bridge_bin" "$bridge/vnc.sock" "$ctrl" <&0 &
    local bridge_pid=$!
    emit log "VNC-мост запущен через stdin/stdout (без TCP/localhost)"
    emit_event ready

    local stopped=0
    while kill -0 "$bpid" 2>/dev/null; do
        if grep -q 'stop' "$ctrl" 2>/dev/null; then stopped=1; break; fi
        sleep 0.2
    done

    if [ "$stopped" -eq 1 ]; then
        kill -TERM "-$bpid" 2>/dev/null || true
        kill -KILL "-$bpid" 2>/dev/null || true
        kill -KILL "$bpid" 2>/dev/null || true
    fi
    wait "$bpid" 2>/dev/null
    local code=$?
    [ "$stopped" -eq 1 ] && code=-1
    kill "$tail_pid" 2>/dev/null || true
    kill "$bridge_pid" 2>/dev/null || true
    rm -rf "$bridge"
    printf '{"event":"exited","code":%s}\n' "$code" >&2
}

command_name="${1:-}"
case "$command_name" in
    provision)
        provision "${2:?usage: provision <install-dir>}"
        ;;
    run)
        [ "$#" -ge 7 ] || fail "usage: run <dir> <id> <appimage> <exec-rel> <vnc-port> <control-port> [args...]"
        shift
        run_session "$@"
        ;;
    stop)
        ( exec 4<>"/dev/tcp/127.0.0.1/${2:?usage: stop <port>}" && printf 'stop\n' >&4 ) 2>/dev/null || true
        ;;
    *)
        fail "unknown backend command: $command_name"
        ;;
esac
