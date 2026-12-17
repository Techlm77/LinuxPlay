#!/usr/bin/env bash
# LinuxPlay distro test, guest side. Copied into a lab VM and run over SSH as
# the test user. Prints KEY=VALUE lines that run.py collects; anything else is
# log. Apps are started inside the logged-in graphical session.
#
#   install FILE       install LinuxPlay the way a user would: a Flatpak bundle
#                      (*.flatpak) or an AppImage (*.AppImage), next to this script
#   facts              what the build finds here: encoders, decoders, uinput
#   stream CAPTURE     host + client on this machine for 14 s (CAPTURE: test, x11, or
#                      portal, which waits STREAM_WAIT s for the share dialog to be
#                      answered and offers a virtual display)
#   window             open LinuxPlay's window (as the app menu would) for WINDOW_WAIT s
#   password           the engine's API as the window uses it: set a pairing password,
#                      share with approval on, pair a client by the password, deny it
#   input VIA          a full-screen probe window, then `linuxplay-host input-test`
#                      through the portal (VIA: libei, or dbus for the portal's own
#                      calls); the portal's dialog is answered from outside (run.py)
#   stop               end anything `stream` or `window` left running
set -u
APP=io.github.techlm77.LinuxPlay
DIR="$HOME/linuxplay-test"
PASSWORD="distro lab pairing password"
mkdir -p "$DIR"

kv() { printf '%s=%s\n' "$1" "$(printf '%s' "$2" | tr '\n' ' ' | sed 's/[[:space:]]*$//')"; }
have() { command -v "$1" >/dev/null 2>&1; }

# Borrow the graphical session's environment, so windows open on its screen.
import_session() {
    export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
    local env="" p
    have systemctl && env=$(systemctl --user show-environment 2>/dev/null)
    if ! printf '%s\n' "$env" | grep -qE '^(WAYLAND_DISPLAY|DISPLAY)='; then
        env=""
        for p in $(pgrep -u "$(id -u)"); do
            if tr '\0' '\n' < "/proc/$p/environ" 2>/dev/null | grep -qE '^(WAYLAND_DISPLAY|DISPLAY)='; then
                env=$(tr '\0' '\n' < "/proc/$p/environ" 2>/dev/null); break
            fi
        done
    fi
    [ -n "$env" ] || return 1
    while IFS= read -r e; do
        case "$e" in
            WAYLAND_DISPLAY=*|DISPLAY=*|DBUS_SESSION_BUS_ADDRESS=*|XDG_CURRENT_DESKTOP=*|XDG_SESSION_TYPE=*|XAUTHORITY=*|XDG_DATA_DIRS=*)
                export "${e?}" ;;
        esac
    done <<<"$env"
    export DBUS_SESSION_BUS_ADDRESS="${DBUS_SESSION_BUS_ADDRESS:-unix:path=$XDG_RUNTIME_DIR/bus}"
}

pkg_install() {
    if have apt-get; then sudo -n env DEBIAN_FRONTEND=noninteractive apt-get install -y "$@"
    elif have dnf; then sudo -n dnf install -y "$@"
    elif have zypper; then sudo -n zypper -n install "$@"
    elif have pacman; then sudo -n pacman -S --noconfirm --needed "$@"
    else return 1; fi
}

plain() { sed 's/\x1b\[[0-9;]*m//g'; }

# How LinuxPlay was installed decides how it is run.
KIND=$(cat "$DIR/kind" 2>/dev/null || echo flatpak)
AI="$HOME/Applications/LinuxPlay.AppImage"
client() {
    if [ "$KIND" = appimage ]; then "$AI" "$@"; else flatpak run "$APP" "$@"; fi
}
host() {
    if [ "$KIND" = appimage ]; then "$AI" host "$@"; else flatpak run --command=linuxplay-host "$APP" "$@"; fi
}
host_config() {
    if [ "$KIND" = appimage ]; then echo "$HOME/.config/linuxplay/host"; else echo "$HOME/.var/app/$APP/config/linuxplay/host"; fi
}
stop_all() {
    if [ "$KIND" = appimage ]; then pkill -x linuxplay-gui; pkill -x linuxplay-host; pkill -x linuxplay; else flatpak kill "$APP"; fi
} 2>/dev/null

case "${1:-}" in
install)
    if [ "${2##*.}" = AppImage ]; then
        echo appimage > "$DIR/kind"
        mkdir -p "$HOME/Applications"
        install -m755 "$DIR/$2" "$AI"
        start=$(date +%s)
        # The AppImage mounts itself with FUSE 3's fusermount.
        if ! "$AI" --version > "$DIR/install.log" 2>&1; then
            if grep -qi fuse "$DIR/install.log"; then
                kv EXTRA_STEP "install FUSE 3 (the package that provides fusermount3)"
                pkg_install fuse3 >> "$DIR/install.log" 2>&1 || pkg_install fuse >> "$DIR/install.log" 2>&1
            fi
        fi
        kv INSTALL_SECONDS "$(( $(date +%s) - start ))"
        if "$AI" --version >> "$DIR/install.log" 2>&1; then
            kv INSTALL_OK yes; kv RUNTIME "AppImage $("$AI" --version 2>/dev/null)"
        else
            kv INSTALL_OK no; kv ERROR "$(tail -3 "$DIR/install.log")"; exit 1
        fi
        exit 0
    fi
    echo flatpak > "$DIR/kind"
    bundle="$DIR/$2"
    if ! have flatpak; then
        kv EXTRA_STEP "install Flatpak first"
        pkg_install flatpak > "$DIR/install.log" 2>&1 || { kv INSTALL_OK no; kv ERROR "could not install flatpak"; exit 1; }
    fi
    kv FLATPAK "$(flatpak --version)"
    start=$(date +%s)
    flatpak install --user -y --noninteractive "$bundle" >> "$DIR/install.log" 2>&1; rc=$?
    if [ $rc != 0 ]; then
        kv EXTRA_STEP "add Flathub first: flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo"
        flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo >> "$DIR/install.log" 2>&1
        flatpak install --user -y --noninteractive "$bundle" >> "$DIR/install.log" 2>&1; rc=$?
    fi
    # A bundle install sometimes finishes without the graphics drivers it said
    # it was installing (seen on Mint and Bazzite). The fix the README gives:
    # install them from Flathub.
    missing=""
    refs=$(flatpak list --all --columns=ref)
    printf '%s\n' "$refs" | grep -q '^org.freedesktop.Platform.GL.default/.*/26.08$' || missing="$missing org.freedesktop.Platform.GL.default//26.08"
    printf '%s\n' "$refs" | grep -q '^org.freedesktop.Platform.codecs-extra/' || missing="$missing org.freedesktop.Platform.codecs-extra//26.08-extra"
    if [ $rc = 0 ] && [ -n "$missing" ]; then
        kv EXTRA_STEP "parts missing after the install: flatpak install flathub$missing"
        flatpak install --user -y --noninteractive flathub $missing >> "$DIR/install.log" 2>&1; rc=$?
    fi
    kv INSTALL_SECONDS "$(( $(date +%s) - start ))"
    if [ $rc = 0 ] && flatpak info --user "$APP" >/dev/null 2>&1; then
        kv INSTALL_OK yes
        kv RUNTIME "$(flatpak info --user --show-runtime "$APP" 2>/dev/null)"
    else
        kv INSTALL_OK no; kv ERROR "$(tail -3 "$DIR/install.log")"; exit 1
    fi
    ;;
facts)
    import_session || kv WARNING "no graphical session found"
    kv HELP_CLIENT "$(client connect --help 2>&1 | grep -c -- '--fullscreen\|--game-mouse\|--display')"
    kv HELP_HOST "$(host --help 2>&1 | grep -c 'account\|invite\|sessions')"
    kv ENCODERS "$(host encoders 2>/dev/null | awk '{print $1}' | tr '\n' ' ')"
    if [ "$KIND" = appimage ]; then
        (cd "$DIR" && rm -rf squashfs-root && "$AI" --appimage-extract usr/lib/gstreamer-1.0/libgstximagesrc.so >/dev/null 2>&1)
        kv X11_CAPTURE "$([ -e "$DIR/squashfs-root/usr/lib/gstreamer-1.0/libgstximagesrc.so" ] && echo yes || echo no)"
        rm -rf "$DIR/squashfs-root"
    else
        kv X11_CAPTURE "$(flatpak run --command=gst-inspect-1.0 "$APP" --exists ximagesrc 2>/dev/null && echo yes || echo no)"
    fi
    # Virtual gamepads need write access to /dev/uinput, outside the sandbox too.
    if [ -w /dev/uinput ]; then kv UINPUT writable; elif [ -e /dev/uinput ]; then kv UINPUT "not writable ($(stat -c '%U:%G %a' /dev/uinput))"; else kv UINPUT missing; fi
    ;;
stream)
    capture="${2:-test}"
    import_session || { kv ERROR "no graphical session"; exit 1; }
    kv SESSION_TYPE "${XDG_SESSION_TYPE:-unknown}"
    conf=$(host_config)
    mkdir -p "$conf"; ( umask 077; printf '%s\n' "$PASSWORD" > "$conf/password" )
    stop_all
    extra=(); [ "$capture" = test ] && extra=(--test-size 1280x720 --test-pattern bars)
    [ "$capture" = portal ] && extra=(--virtual-display)
    if [ "$KIND" = appimage ]; then
        run_host=("$AI" host); run_client=("$AI")
    else
        run_host=(flatpak run --command=linuxplay-host "$APP"); run_client=(flatpak run --env=LINUXPLAY_PIN="$PASSWORD" "$APP")
    fi
    RUST_LOG=info nohup "${run_host[@]}" --listen loopback --capture "$capture" \
        --unattended --no-audio "${extra[@]}" > "$DIR/host-$capture.log" 2>&1 &
    sleep 4
    LINUXPLAY_PIN="$PASSWORD" RUST_LOG=info,linuxplay_client::viewer::stream=debug nohup "${run_client[@]}" \
        127.0.0.1 --display 0 --stats > "$DIR/client-$capture.log" 2>&1 &
    sleep "${STREAM_WAIT:-14}"
    kv SCREENSHOT_NOW yes
    sleep 3
    stop_all
    sleep 1
    hostlog=$(plain < "$DIR/host-$capture.log"); clientlog=$(plain < "$DIR/client-$capture.log")
    kv VIDEO_DRIVER "$(printf '%s\n' "$clientlog" | sed -n 's/.*video driver: //p' | head -1)"
    kv HOST_STREAM "$(printf '%s\n' "$hostlog" | sed -n 's/.*server[a-z:]*: streaming display \(.*\)/\1/p' | tail -1)"
    kv STATS "$(printf '%s\n' "$clientlog" | sed -n 's/.*viewer::stream: //p' | tail -1 | sed 's/ | peaks.*//')"
    kv STATS_LINES "$(printf '%s\n' "$clientlog" | grep -c 'viewer::stream: ')"
    kv CLIENT_PROBLEMS "$(printf '%s\n' "$clientlog" | grep -E ' WARN | ERROR |panicked' | cut -c29-220 | head -4 | tr '\n' ';')"
    kv HOST_PROBLEMS "$(printf '%s\n' "$hostlog" | grep -E ' WARN | ERROR |panicked' | grep -v 'unattended access is on\|close_notify' | cut -c29-220 | head -4 | tr '\n' ';')"
    ;;
window)
    import_session || { kv ERROR "no graphical session"; exit 1; }
    stop_all
    sleep 1
    nohup "$(if [ "$KIND" = appimage ]; then echo "$AI"; else echo flatpak; fi)" \
        $([ "$KIND" = appimage ] || echo run "$APP") > "$DIR/window.log" 2>&1 &
    sleep "${WINDOW_WAIT:-10}"
    kv WINDOW "$(pgrep -x linuxplay-gui >/dev/null && echo open || echo closed)"
    kv ENGINE "$(pgrep -f 'linuxplay service' >/dev/null && echo running || echo 'not running')"
    kv WINDOW_PROBLEMS "$(plain < "$DIR/window.log" | grep -E 'CRITICAL|ERROR|panicked|cannot|Failed' | grep -v -e 'accessibility bus' -e 'Gdk-WARNING.*Vulkan' | cut -c1-200 | head -4 | tr '\n' ';')"
    ;;
password)
    import_session || { kv ERROR "no graphical session"; exit 1; }
    stop_all
    # Start as strangers: no password, nothing trusted on either side.
    conf=$(host_config); mkdir -p "$conf"; rm -f "$conf/password" "$conf/trusted.toml" "$(dirname "$conf")/client/known_hosts.toml"
    ip=$(ip -4 route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p')
    [ -n "$ip" ] || ip=$(hostname -I 2>/dev/null | awk '{print $1}')
    kv ADDRESS "$ip"
    # Engine, API calls and client in one sandbox: the API socket is the
    # sandbox's own, as it is for the window.
    inner='
        linuxplay service > "$D/engine.log" 2>&1 &
        engine=$!
        for i in $(seq 50); do linuxplay api state > /dev/null 2>&1 && break; sleep 0.2; done
        linuxplay api host.set_password "{\"password\":\"too short\"}" > "$D/pw-short.out" 2>&1; echo "SHORT_RC=$?"
        linuxplay api host.set_password "{\"password\":\"$PW\"}" > "$D/pw-set.out" 2>&1; echo "SET_RC=$?"
        linuxplay api host.start "{\"unattended\":false,\"audio\":false}" > "$D/start.out" 2>&1; echo "START_RC=$?"
        LINUXPLAY_PIN="$PW" RUST_LOG=info linuxplay connect "$IP" --display 0 > "$D/client-password.log" 2>&1 &
        client=$!
        id=""
        for i in $(seq 100); do
            linuxplay api state > "$D/state.json" 2>/dev/null
            id=$(grep -A3 "\"waiting\": \[" "$D/state.json" | sed -n "s/.*\"id\": \([0-9]*\).*/\1/p" | head -1)
            [ -n "$id" ] && break
            sleep 0.2
        done
        echo "WAITING_ID=$id"
        grep -q "\"pins\": \[\]" "$D/state.json" && echo "PIN_SHOWN=no" || echo "PIN_SHOWN=yes"
        grep -q "\"pairing_password\": true" "$D/state.json" && echo "STATE_PASSWORD=yes" || echo "STATE_PASSWORD=no"
        [ -n "$id" ] && linuxplay api host.decide "{\"id\":$id,\"decision\":\"deny\"}" > /dev/null 2>&1
        sleep 2
        linuxplay api host.stop > /dev/null 2>&1
        # The sandbox stays open while anything in it runs.
        kill "$client" "$engine" 2> /dev/null
        wait
    '
    if [ "$KIND" = appimage ]; then
        out=$(D="$DIR" PW="$PASSWORD" IP="$ip" PATH="$DIR/bin:$PATH" bash -c "mkdir -p \"\$D/bin\"; ln -sf \"$AI\" \"\$D/bin/linuxplay\"; $inner" 2>&1)
    else
        out=$(flatpak run --filesystem="$DIR" --command=bash --env=D="$DIR" --env=PW="$PASSWORD" --env=IP="$ip" "$APP" -c "$inner" 2>&1)
    fi
    stop_all
    printf '%s\n' "$out" | grep -E '^[A-Z_]+=' 
    kv SHORT_REFUSED "$(grep -q 'at least 12' "$DIR/pw-short.out" && echo yes || echo no)"
    kv FILE_MODE "$(stat -c %a "$conf/password" 2>/dev/null || echo missing)"
    englog=$(plain < "$DIR/engine.log")
    kv PAIRED "$(printf '%s\n' "$englog" | grep -q 'paired with' && echo yes || echo no)"
    kv ENGINE_PROBLEMS "$(printf '%s\n' "$englog" | grep -E ' WARN | ERROR |panicked' | grep -v 'declined\|close_notify\|portal' | cut -c29-220 | head -4 | tr '\n' ';')"
    ;;
input)
    via="${2:-libei}"
    import_session || { kv ERROR "no graphical session"; exit 1; }
    kv SESSION_TYPE "${XDG_SESSION_TYPE:-unknown}"
    stop_all
    # KDE asks nothing of an app it has authorized for remote desktop.
    have flatpak && flatpak permission-set kde-authorized remote-desktop "$APP" yes > /dev/null 2>&1
    if [ "$KIND" = appimage ]; then
        probe=("$AI" probe-input); tester=(env "LINUXPLAY_NO_LIBEI=$([ "$via" = dbus ] && echo 1 || echo 0)" "$AI" host input-test)
    else
        probe=(flatpak run --command=linuxplay "$APP" probe-input)
        tester=(flatpak run "--env=LINUXPLAY_NO_LIBEI=$([ "$via" = dbus ] && echo 1 || echo 0)" --command=linuxplay-host "$APP" input-test)
    fi
    nohup "${probe[@]}" --seconds "${INPUT_WAIT:-80}" > "$DIR/probe-$via.log" 2>&1 &
    sleep 4
    # Waits for the portal's dialog, then sends 3 notches down and 3 up.
    RUST_LOG=info timeout "${INPUT_WAIT:-80}" "${tester[@]}" > "$DIR/input-$via.log" 2>&1
    kv INPUT_RC $?
    sleep 1
    stop_all
    sleep 1
    plog=$(plain < "$DIR/probe-$via.log"); hlog=$(plain < "$DIR/input-$via.log")
    kv PROBE_DRIVER "$(printf '%s\n' "$plog" | sed -n 's/^probe: \([a-z0-9]*\) window.*/\1/p' | head -1)"
    kv INPUT_SENT "$(printf '%s\n' "$hlog" | sed -n 's/.*INPUT_TEST_SENT //p' | tail -1)"
    kv INPUT_PATH_LOG "$(printf '%s\n' "$hlog" | grep -o 'input through [a-zA-Z -]*' | head -1)"
    kv WHEEL_EVENTS "$(printf '%s\n' "$plog" | grep -c '^wheel ')"
    # SDL counts scrolling up as positive y; the test scrolls down first.
    kv WHEEL_DOWN "$(printf '%s\n' "$plog" | awk '/^wheel /{for(i=1;i<=NF;i++) if($i ~ /^y=/){v=substr($i,3)+0; if(v<0) s-=v}} END{printf "%.3f", s+0}')"
    kv WHEEL_UP "$(printf '%s\n' "$plog" | awk '/^wheel /{for(i=1;i<=NF;i++) if($i ~ /^y=/){v=substr($i,3)+0; if(v>0) s+=v}} END{printf "%.3f", s+0}')"
    # The test types a, Shift+a, Shift+1: "aA!" on a US layout, "aA\"" on a UK one.
    kv TYPED "$(printf '%s\n' "$plog" | sed -n 's/^text "\(.*\)"$/\1/p' | tr -d '\n')"
    # zbus warns about portal objects it can't cache; that is harmless.
    kv INPUT_PROBLEMS "$(printf '%s\n' "$hlog" | grep -E ' WARN | ERROR |panicked|Error' | grep -v 'properties cache' | cut -c1-220 | head -4 | tr '\n' ';')"
    ;;
stop)
    stop_all; kv STOPPED yes
    ;;
*)
    echo "usage: $0 install BUNDLE | facts | stream test|x11|portal | window | password | input libei|dbus | stop"; exit 2
    ;;
esac
