#!/bin/sh
# One-line install of rfscan on Linux with apt (Debian, Ubuntu, Raspberry Pi OS):
#
#   curl -fsSL https://rfscan.sq1kw.info/get.sh | sh
#   ... | sh -s -- --main      the development version (main) without asking
#
# It first asks whether to install the latest release or the development version and which
# SoapySDR modules (receiver drivers) to install, prints what it will install and waits for a
# confirmation; nothing is changed before. SDRplay is built from source when the SDRplay API is
# installed.
#
# The latest release on arm64 or amd64 with the C library of Debian 12 or newer: the Debian
# package of the release is downloaded, checked and installed with apt (/usr/bin/rfscan) together
# with the modules; an older installation from source (/usr/local) is removed.
# Otherwise (the development version, another architecture, an older system, a release without
# packages) rfscan is built from source: the missing build packages and the modules (apt) and Rust
# (rustup, into ~/.cargo) are installed, the sources are kept in /usr/local/src/rfscan (owned by
# the user who runs it, synchronized on every run), rfscan is built and installed with
# packaging/linux/install.sh and the build files are removed; an installed package is removed.
# At the end it asks whether to enable the systemd service rfscan@USER; an older rfscan.service is
# replaced by it. Run it again to update.

set -eu

REPO=https://github.com/b4sh/rfscan
API=https://api.github.com/repos/b4sh/rfscan
SRC=/usr/local/src/rfscan
RAW=https://raw.githubusercontent.com/b4sh/rfscan
# The service unit of an installation from source (install.sh --service) and of the package.
UNITS=/etc/systemd/system
SRC_UNIT=$UNITS/rfscan@.service
PKG_UNIT=/usr/lib/systemd/system/rfscan@.service
# The service of the versions before rfscan@.service and its template in their package.
OLD_UNIT=$UNITS/rfscan.service
OLD_TEMPLATE=/usr/share/rfscan/rfscan.service.in
# The program installed from source and from the package.
SRC_BIN=/usr/local/bin/rfscan
SRC_DOC=/usr/local/share/doc/rfscan
PKG_BIN=/usr/bin/rfscan
# The libraries the package needs (its Depends), for the summary only.
PKG_LIBS="libsoapysdr0.8 libasound2"
# The oldest C library the packages run with (Debian 12).
MIN_GLIBC=2.36
# The list of APT in install.sh without the module packages: the modules are chosen.
PACKAGES="build-essential pkg-config clang libclang-dev git libsoapysdr-dev libasound2-dev"
# SDRplay: the module is not in apt and is built from source when the SDRplay API is installed.
PLAY_REPO=https://github.com/pothosware/SoapySDRPlay3
PLAY_SRC=/usr/local/src/SoapySDRPlay3
PLAY_API=/usr/local/lib/libsdrplay_api.so
PLAY_MODULE=/usr/local/lib/SoapySDR/modules0.8/libsdrPlaySupport.so
# What the SDRplay module needs to be built when rfscan comes from the package.
PLAY_PACKAGES="build-essential cmake git libsoapysdr-dev"

die() {
    echo "error: $*" >&2
    exit 1
}

# The answers come from the terminal: the script's standard input is the pipe from curl.
ask() {
    printf '%s ' "$1" >/dev/tty
    answer=""
    read -r answer </dev/tty || answer=""
    case "$answer" in
        y | Y | yes | YES | Yes) return 0 ;;
        *) return 1 ;;
    esac
}

installed_pkg() {
    dpkg-query -W -f='${Status}\n' "$1" 2>/dev/null | grep -q 'install ok installed'
}

# The SoapySDR modules in apt, one "name|description" line each, without all (every module) and
# audio (a sound card, not a receiver). The packages independent of the SoapySDR ABI version.
list_modules() {
    apt-cache search --names-only '^soapysdr-module-' 2>/dev/null |
        sed -n 's/^soapysdr-module-\([^ ]*\) - \(.*\)$/\1|\2/p' |
        sed 's/ (default[^)]*)$//' | grep -v '^\(all\|audio\)|' | sort
}

# An installed module: its package of any SoapySDR ABI version.
installed_module() {
    dpkg-query -W -f='${Status}\n' "soapysdr*-module-$1" 2>/dev/null | grep -q 'install ok installed'
}

# Asks which modules to install. Sets modules (names) and sdrplay (0/1).
choose_modules() {
    mods="$(list_modules)"
    [ -n "$mods" ] || die "no SoapySDR modules (soapysdr-module-*) in apt: run sudo apt-get update and try again"
    count="$(printf '%s\n' "$mods" | wc -l)"
    play=$((count + 1))
    echo "SoapySDR modules (receiver drivers):"
    i=0
    printf '%s\n' "$mods" | while IFS='|' read -r name desc; do
        i=$((i + 1))
        mark=""
        ! installed_module "$name" || mark=" [installed]"
        [ "$name" != rtlsdr ] || mark="$mark [default]"
        printf '  %2d) %-10s %s%s\n' "$i" "$name" "$desc" "$mark"
    done
    mark=""
    [ ! -e "$PLAY_MODULE" ] || mark=" [installed]"
    [ -e "$PLAY_API" ] || mark="$mark [needs the SDRplay API first: https://www.sdrplay.com/api/]"
    printf '  %2d) %-10s %s%s\n' "$play" sdrplay "SDRplay RSP devices (SoapySDRPlay3, built from source)" "$mark"
    while :; do
        printf 'Modules to install (numbers separated by spaces, none, Enter: rtlsdr): ' >/dev/tty
        answer=""
        read -r answer </dev/tty || answer=""
        modules=""
        sdrplay=0
        ok=1
        if [ -z "$answer" ]; then
            if printf '%s\n' "$mods" | grep -q '^rtlsdr|'; then
                modules=rtlsdr
                break
            fi
            echo "rtlsdr is not in apt: choose by number" >/dev/tty
            continue
        fi
        for w in $answer; do
            case "$w" in
                none) [ "$answer" = none ] || ok=0 ;;
                *[!0-9]*) ok=0 ;;
                *)
                    if [ "$w" -ge 1 ] && [ "$w" -le "$count" ]; then
                        name="$(printf '%s\n' "$mods" | sed -n "${w}p" | cut -d'|' -f1)"
                        case " $modules " in
                            *" $name "*) ;;
                            *) modules="${modules:+$modules }$name" ;;
                        esac
                    elif [ "$w" -eq "$play" ]; then
                        if [ -e "$PLAY_API" ]; then
                            sdrplay=1
                        else
                            echo "SDRplay needs the SDRplay API ($PLAY_API): install it from" >/dev/tty
                            echo "https://www.sdrplay.com/api/ first (see DOC.md, SDRplay on Linux)" >/dev/tty
                            ok=0
                        fi
                    else
                        ok=0
                    fi
                    ;;
            esac
        done
        [ "$ok" -eq 0 ] || break
        echo "answer with numbers from 1 to $play separated by spaces, none, or Enter" >/dev/tty
    done
}

# The short commit of main, through git or, without git, the GitHub API.
main_commit() {
    if command -v git >/dev/null 2>&1; then
        git ls-remote "$REPO" refs/heads/main | cut -c1-7
    else
        curl -fsSL "$API/commits/main" | sed -n 's/^  "sha": *"\([0-9a-f]\{7\}\).*/\1/p' | head -n 1
    fi
}

# Asks whether to install the latest release (tag) or the development version (sets use_main).
choose_version() {
    commit="$(main_commit)" || commit=""
    echo "Version to install:"
    echo "  1) $tag (the latest release) [default]"
    echo "  2) the development version (main${commit:+, $commit}): the newest changes, may be unfinished"
    while :; do
        printf 'Version (1 or 2, Enter: 1): ' >/dev/tty
        answer=""
        read -r answer </dev/tty || answer=""
        case "$answer" in
            "" | 1) return ;;
            2) use_main=1; return ;;
            *) echo "answer 1, 2 or Enter" >/dev/tty ;;
        esac
    done
}

# The latest release tag (vX.Y.Z), through git or, without git, the GitHub API.
latest_tag() {
    if command -v git >/dev/null 2>&1; then
        git ls-remote --tags --refs "$REPO" 'v*' | sed -n 's|.*refs/tags/\(v[0-9][0-9.]*\)$|\1|p' |
            sort -t. -k1.2,1n -k2,2n -k3,3n | tail -n 1
    else
        curl -fsSL "$API/releases/latest" | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1
    fi
}

# A clone of the given repository (a directory that may be updated or removed).
is_clone() {
    [ -d "$1/.git" ] && grep -qsE "url = (https://github\.com/|git@github\.com:)$2(\.git)?/?\$" "$1/.git/config"
}

# The C library version is at least MIN_GLIBC.
glibc_ok() {
    v="$(getconf GNU_LIBC_VERSION 2>/dev/null | sed -n 's/^glibc \([0-9]*\.[0-9]*\).*/\1/p')"
    [ -n "$v" ] || return 1
    [ "$(printf '%s\n%s\n' "$MIN_GLIBC" "$v" | sort -t. -k1,1n -k2,2n | head -n 1)" = "$MIN_GLIBC" ]
}

# The assets of a release, one "url size" line each (the GitHub API, without jq).
release_assets() {
    curl -fsSL "$API/releases/tags/$1" | tr ',' '\n' | awk '
        /"size":/ { s = $0; gsub(/[^0-9]/, "", s) }
        /"browser_download_url":/ {
            u = $0
            sub(/.*"browser_download_url":[ ]*"/, "", u)
            sub(/".*/, "", u)
            print u, s
        }'
}

# Chooses the package of the release for this system. Sets deb_url, deb_size, deb_name and
# deb_version, or leaves deb_url empty and sets pkg_reason.
find_package() {
    deb_url=""
    arch="$(dpkg --print-architecture 2>/dev/null)" || arch=""
    case "$arch" in
        arm64 | amd64) ;;
        *)
            pkg_reason="no package for ${arch:-this architecture}"
            return
            ;;
    esac
    if ! glibc_ok; then
        pkg_reason="the C library is older than $MIN_GLIBC (Debian 12)"
        return
    fi
    assets="$(release_assets "$tag")" || assets=""
    line="$(printf '%s\n' "$assets" | grep "/rfscan_[^/]*_${arch}\.deb " | head -n 1)" || line=""
    if [ -z "$line" ] || ! printf '%s\n' "$assets" | grep -qF "${line%% *}.sha256 "; then
        pkg_reason="the release $tag has no package for $arch"
        return
    fi
    deb_url="${line%% *}"
    deb_size="${line##* }"
    deb_name="${deb_url##*/}"
    deb_version="${deb_name#rfscan_}"
    deb_version="${deb_version%_"$arch".deb}"
}

# The service unit files that name the given program: the drop-ins and the units, without the
# units that are replaced.
units_with() {
    for f in "$OLD_UNIT" "$OLD_UNIT".d/*.conf "$UNITS"/rfscan@*.service "$UNITS"/rfscan@*.service.d/*.conf; do
        if [ "$has_unit" -eq 1 ] && { [ "$f" = "$OLD_UNIT" ] || [ "$f" = "$SRC_UNIT" ]; }; then
            continue
        fi
        if [ -f "$f" ] && grep -qs "$1\([[:space:]]\|\$\)" "$f"; then
            printf '%s ' "$f"
        fi
    done
}

# The packages apt would install for the arguments (a simulation, no root needed).
apt_pulls() {
    # shellcheck disable=SC2086 # a list of package names
    apt-get -s install --no-install-recommends $1 2>/dev/null | sed -n 's/^Inst \([^ ]*\).*/\1/p' | paste -sd ' ' -
}

# The users whose rfscan@USER service is enabled.
enabled_users() {
    for link in "$UNITS"/*.wants/rfscan@?*.service; do
        [ -L "$link" ] || continue
        link="${link##*/rfscan@}"
        echo "${link%.service}"
    done | sort -u | paste -sd ' ' -
}

# The chosen version has the unit rfscan@.service.
version_has_unit() {
    [ "$use_main" -eq 1 ] ||
        curl -fsSL -o /dev/null "$RAW/$tag/packaging/linux/rfscan@.service" 2>/dev/null
}

# Installs the unit file $1 changed by the sed expression $2 as SRC_UNIT.
write_unit() {
    tmp_unit="$(mktemp)"
    sed "$2" "$1" >"$tmp_unit"
    sudo install -Dm644 "$tmp_unit" "$SRC_UNIT"
    rm -f "$tmp_unit"
    sudo systemctl daemon-reload
}

# Replaces rfscan.service with rfscan@$old_user: the drop-ins move with it.
migrate_service() {
    sudo systemctl disable --now rfscan.service || true
    sudo rm -f "$OLD_UNIT"
    if [ -d "$OLD_UNIT.d" ]; then
        if [ -e "$UNITS/rfscan@$old_user.service.d" ]; then
            echo "note: $UNITS/rfscan@$old_user.service.d exists, $OLD_UNIT.d is left as it is (not used any more)"
        else
            sudo mv "$OLD_UNIT.d" "$UNITS/rfscan@$old_user.service.d"
        fi
    fi
    sudo systemctl daemon-reload
    echo "replaced the service rfscan with rfscan@$old_user"
}

# Enables and starts the service of the package for this user (as install.sh --service).
enable_service() {
    # A package from before rfscan@.service: the unit is made from its template.
    [ -e "$PKG_UNIT" ] || write_unit "$OLD_TEMPLATE" "s|@USER@|%i|g; s|@BIN@|$PKG_BIN|g"
    sudo systemctl enable "rfscan@$user.service"
    sudo systemctl restart "rfscan@$user.service"
    conf="$HOME/.config/rfscan/rfscan.conf"
    echo
    echo "enabled and started the service rfscan@$user"
    echo "  log and the web GUI link:  journalctl -u rfscan@$user -f"
    echo "  stop / start / restart:    sudo systemctl stop|start|restart rfscan@$user"
    echo "  settings:                  $conf (restart the service after a change)"
    if ! grep -qs '^[[:space:]]*web-gui[[:space:]]*=' "$conf"; then
        echo "note: the web GUI listens on 127.0.0.1:7373 only (this computer). For a phone in the home"
        echo "network add to $conf:"
        echo
        echo '  web-gui = "0.0.0.0:7373"'
        echo
        echo "and run: sudo systemctl restart rfscan@$user"
    fi
}

# RTL-SDR: the kernel's DVB-T driver takes the receiver (install.sh prints the same note; the
# package path does not run it). Only a note with the commands, no system settings are changed.
dvb_note() {
    dvb=dvb_usb_rtl28xxu
    if grep -qsE "^[[:space:]]*(blacklist[[:space:]]+${dvb}|install[[:space:]]+${dvb}[[:space:]]+/bin/(false|true))" \
        /etc/modprobe.d/*.conf /usr/lib/modprobe.d/*.conf /lib/modprobe.d/*.conf; then
        return
    fi
    if ! grep -qs "^$dvb " /proc/modules && ! PATH="$PATH:/sbin:/usr/sbin" modinfo "$dvb" >/dev/null 2>&1; then
        return
    fi
    echo
    echo "note for RTL-SDR receivers: the kernel's DVB-T driver ($dvb) is not blocked."
    echo "It takes the receiver when it is plugged in, and after a few runs the stream may stop."
    echo "Block it once: unplug the receiver, run"
    echo
    printf "  printf 'blacklist %s\\\\nblacklist rtl2832_sdr\\\\nblacklist rtl2832\\\\n' | sudo tee /etc/modprobe.d/blacklist-rtlsdr.conf\n" "$dvb"
    echo "  sudo modprobe -r $dvb rtl2832_sdr rtl2832"
    echo
    echo "and plug it in again (see DOC.md, Installation)."
}

# Rewrites the program path in the service unit files listed in $1 and reloads systemd.
retarget_units() {
    # shellcheck disable=SC2086 # a list of file names
    sudo sed -i "s#$2\([[:space:]]\|\$\)#$3\1#g" $1
    sudo systemctl daemon-reload
}

main() {
    use_main=0
    for arg in "$@"; do
        case "$arg" in
            --main) use_main=1 ;;
            -h | --help)
                echo "usage: get.sh [--main]   (--main: the development version, without asking)"
                exit 0
                ;;
            *) die "unknown option: $arg (only --main)" ;;
        esac
    done

    # Read-only checks.
    [ "$(uname -s)" = Linux ] || die "this installer is for Linux"
    [ "$(id -u)" -ne 0 ] || die "run it as a normal user, not as root (it asks for sudo where needed)"
    (: </dev/tty) 2>/dev/null || die "no terminal to ask in: run the command in a terminal"
    command -v apt-get >/dev/null 2>&1 && command -v dpkg-query >/dev/null 2>&1 ||
        die "apt-get not found: only Debian, Ubuntu and Raspberry Pi OS are supported. On other systems install SoapySDR, ALSA, clang, pkg-config, git and Rust, clone $REPO and run packaging/linux/install.sh"
    command -v sudo >/dev/null 2>&1 || die "sudo not found"
    user="$(id -un)"
    group="$(id -gn)"

    if [ "$use_main" -eq 0 ]; then
        tag="$(latest_tag)" || tag=""
        [ -n "$tag" ] || die "cannot find the latest release of $REPO (no network?)"
        choose_version
        echo
    fi
    choose_modules
    echo
    # An installed SDRplay module is not built again (as the installed apt modules).
    play_present=0
    if [ "$sdrplay" -eq 1 ] && [ -e "$PLAY_MODULE" ]; then
        sdrplay=0
        play_present=1
    fi

    # The package or the sources.
    pkg=0
    pkg_reason="the development version"
    if [ "$use_main" -eq 0 ]; then
        find_package
        [ -z "$deb_url" ] || pkg=1
    fi
    pkg_installed=""
    if installed_pkg rfscan; then
        pkg_installed="$(dpkg-query -W -f='${Version}' rfscan)"
    fi

    new_modules=""
    for m in $modules; do
        installed_module "$m" || new_modules="$new_modules soapysdr-module-$m"
    done
    missing=""
    if [ "$pkg" -eq 1 ]; then
        build_packages=""
        [ "$sdrplay" -eq 0 ] || build_packages="$PLAY_PACKAGES"
    else
        build_packages="$PACKAGES"
        [ "$sdrplay" -eq 0 ] || build_packages="$build_packages cmake"
    fi
    for p in $build_packages; do
        installed_pkg "$p" || missing="$missing $p"
    done
    missing="$missing$new_modules"
    missing="${missing# }"

    installed=""
    if command -v rfscan >/dev/null 2>&1; then
        installed="$(rfscan --version 2>/dev/null | head -n 1)" || installed=""
    fi

    if [ "$use_main" -eq 1 ]; then
        ref=origin/main
        target_name="the development version (main)"
    else
        ref="$tag"
        target_name="$tag"
    fi

    # The service. services: the enabled ones as they are called after the installation; migrate:
    # rfscan.service is replaced with rfscan@$old_user (only by a version that has that unit).
    has_unit=0
    ! version_has_unit || has_unit=1
    service_state=none
    services=""
    migrate=0
    old_user=""
    if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
        service_state=absent
        [ ! -e "$SRC_UNIT" ] || service_state=disabled
        for u in $(enabled_users); do
            services="$services rfscan@$u"
        done
        if [ -e "$OLD_UNIT" ]; then
            service_state=disabled
            old_name=rfscan
            if [ "$has_unit" -eq 1 ]; then
                migrate=1
                old_user="$(sed -n 's/^User=//p' "$OLD_UNIT" | head -n 1)"
                [ -n "$old_user" ] || old_user="$user"
                old_name="rfscan@$old_user"
            fi
            if systemctl is-enabled --quiet rfscan.service 2>/dev/null; then
                case "$services " in
                    *" $old_name "*) ;;
                    *) services="$services $old_name" ;;
                esac
            fi
        fi
        services="${services# }"
        [ -z "$services" ] || service_state=enabled
    fi
    # The unit file in /etc: removed when the package has its own, written when the service runs
    # rfscan built from source.
    drop_unit=0
    new_unit=0
    if [ "$service_state" != none ] && [ "$has_unit" -eq 1 ]; then
        if [ "$pkg" -eq 1 ]; then
            [ ! -e "$SRC_UNIT" ] || drop_unit=1
        elif [ "$service_state" != absent ] && ! grep -qs "^ExecStart=$SRC_BIN " "$SRC_UNIT"; then
            new_unit=1
        fi
    fi

    if [ "$pkg" -eq 1 ]; then
        # The package path.
        same=0
        [ "$pkg_installed" != "$deb_version" ] || same=1
        pulls=""
        if [ "$same" -eq 0 ]; then
            pulls="$(apt_pulls "$PKG_LIBS $missing")" || pulls=""
        elif [ -n "$missing" ]; then
            pulls="$(apt_pulls "$missing")" || pulls=""
        fi
        old_files=""
        old_src=""
        if [ -e "$SRC_BIN" ]; then
            for f in "$SRC_BIN" "$SRC_DOC"; do
                [ ! -e "$f" ] || old_files="$old_files $f"
            done
            if [ -e "$SRC" ]; then
                if is_clone "$SRC" b4sh/rfscan; then
                    old_files="$old_files $SRC"
                else
                    old_src="$SRC"
                fi
            fi
        fi
        old_files="${old_files# }"
        old_units="$(units_with "$SRC_BIN")"

        echo "rfscan installer: $tag from $REPO (Debian package)"
        [ -z "$installed" ] || echo "installed now: $installed"
        echo
        echo "This will:"
        if [ "$same" -eq 1 ]; then
            echo "  - rfscan $deb_version from the package: already installed, not installed again"
        else
            echo "  - download $deb_name ($(awk "BEGIN { printf \"%.1f\", $deb_size / 1048576 }") MB) from the release $tag,"
            echo "    check its SHA-256 and install it (sudo apt-get install): $PKG_BIN"
        fi
        if [ -n "$missing" ] || [ "$same" -eq 0 ]; then
            if [ -n "$pulls" ]; then
                echo "  - system packages apt installs with it: $pulls"
            elif [ "$same" -eq 0 ]; then
                echo "  - system packages apt installs with it: none (all present)"
            else
                echo "  - install system packages (sudo apt-get install): $missing"
            fi
        fi
    else
        # The source path.
        missing_rust=1
        if command -v cargo >/dev/null 2>&1 || [ -x "$HOME/.cargo/bin/cargo" ]; then
            missing_rust=0
        fi
        src_state=new
        src_version=""
        chown_src=0
        if [ -e "$SRC" ]; then
            if is_clone "$SRC" b4sh/rfscan; then
                src_state=update
                src_version="$(git -c safe.directory="$SRC" -C "$SRC" describe --tags --always 2>/dev/null)" ||
                    src_version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$SRC/Cargo.toml" 2>/dev/null | head -n 1)"
                [ "$(stat -c %U "$SRC")" = "$user" ] || chown_src=1
            else
                die "$SRC exists and is not a clone of $REPO: move it away and run the installer again"
            fi
        fi
        pkg_units=""
        [ -z "$pkg_installed" ] || pkg_units="$(units_with "$PKG_BIN")"

        echo "rfscan installer: $target_name from $REPO"
        [ -z "$installed" ] || echo "installed now: $installed"
        echo "building from source: $pkg_reason"
        echo
        echo "This will:"
        if [ -n "$missing" ]; then
            echo "  - install system packages (sudo apt-get install): $missing"
        else
            echo "  - system packages: all present"
        fi
    fi

    play_state=new
    chown_play=0
    if [ "$sdrplay" -eq 1 ] && [ -e "$PLAY_SRC" ]; then
        if is_clone "$PLAY_SRC" pothosware/SoapySDRPlay3; then
            play_state=update
            [ "$(stat -c %U "$PLAY_SRC")" = "$user" ] || chown_play=1
        else
            die "$PLAY_SRC exists and is not a clone of $PLAY_REPO: move it away and run the installer again"
        fi
    fi

    if [ -n "$modules" ]; then
        echo "  - SoapySDR modules: $modules${new_modules:+ (apt:$new_modules)}"
    else
        echo "  - SoapySDR modules from apt: none chosen"
    fi
    if [ "$sdrplay" -eq 1 ]; then
        if [ "$play_state" = new ]; then
            echo "  - clone SoapySDRPlay3 into $PLAY_SRC (created with sudo, owned by $user),"
        else
            echo "  - update SoapySDRPlay3 in $PLAY_SRC (local changes in it are discarded),"
        fi
        [ "$chown_play" -eq 0 ] || echo "    give it to $user (sudo chown -R; now owned by $(stat -c %U "$PLAY_SRC")),"
        echo "    build the SDRplay module and install it to $(dirname "$PLAY_MODULE") (sudo)"
    fi
    [ "$play_present" -eq 0 ] || echo "  - SDRplay module: already installed ($PLAY_MODULE), not built again"

    if [ "$pkg" -eq 1 ]; then
        if [ -n "$old_files" ]; then
            echo "  - remove the installation from source (sudo): $old_files"
        fi
        [ -z "$old_src" ] || echo "  - leave $old_src as it is (not a clone of $REPO)"
        if [ -n "$old_units" ]; then
            echo "  - change the service to run $PKG_BIN instead of $SRC_BIN: $old_units"
        fi
    else
        if [ "$missing_rust" -eq 1 ]; then
            echo "  - install Rust with rustup into $HOME/.cargo (minimal profile; rustup adds"
            echo "    $HOME/.cargo/bin to PATH in your shell profile)"
        else
            echo "  - Rust: present"
        fi
        if [ "$src_state" = new ]; then
            echo "  - clone the sources into $SRC (created with sudo, owned by $user)"
        else
            echo "  - update the sources in $SRC from ${src_version:-an unknown version} to $target_name"
            echo "    (local changes in it are discarded)"
        fi
        [ "$chown_src" -eq 0 ] || echo "  - give $SRC to $user (sudo chown -R; now owned by $(stat -c %U "$SRC"))"
        echo "  - build rfscan as $user (about 7-8 minutes on a Raspberry Pi 4) and install"
        echo "    $SRC_BIN and $SRC_DOC (sudo)"
        if [ -n "$pkg_installed" ]; then
            echo "  - remove the rfscan package $pkg_installed (sudo apt-get remove rfscan) after the build"
            [ -z "$pkg_units" ] || echo "  - change the service to run $SRC_BIN instead of $PKG_BIN: $pkg_units"
        fi
        echo "  - remove the build files afterwards (cargo clean)"
    fi
    [ "$drop_unit" -eq 0 ] || echo "  - remove the service unit $SRC_UNIT (the package has its own)"
    [ "$new_unit" -eq 0 ] || echo "  - install the service unit $SRC_UNIT (runs $SRC_BIN)"
    if [ "$migrate" -eq 1 ]; then
        echo "  - replace the systemd service rfscan ($OLD_UNIT) with rfscan@$old_user:"
        echo "    the same user, settings and overrides (systemctl edit)"
    fi
    case "$service_state" in
        enabled) echo "  - restart the enabled systemd service with the new version: $services" ;;
        absent) echo "  - at the end ask whether to enable the systemd service rfscan@$user" ;;
        disabled) echo "  - not enable the systemd service: it is installed but not enabled now" ;;
        *) ;;
    esac
    echo "sudo asks for your password when needed."
    echo
    if ! ask "Continue? [y/N]"; then
        echo "nothing was changed"
        exit 0
    fi

    # Dependencies and, on the package path, the package.
    if [ "$pkg" -eq 1 ] && [ "$same" -eq 0 ]; then
        tmp="$(mktemp -d)"
        trap 'rm -rf "$tmp"' EXIT
        # Readable by apt's download user, which otherwise prints a warning for a local package.
        chmod 755 "$tmp"
        curl -fL --proto '=https' --tlsv1.2 -o "$tmp/$deb_name" "$deb_url"
        curl -fsSL --proto '=https' --tlsv1.2 -o "$tmp/$deb_name.sha256" "$deb_url.sha256"
        (cd "$tmp" && sha256sum -c "$deb_name.sha256") || die "the SHA-256 of $deb_name does not match: nothing was installed"
        chmod 644 "$tmp/$deb_name"
        sudo apt-get update
        # Without the recommended packages: libsoapysdr recommends every SoapySDR module.
        # shellcheck disable=SC2086 # a list of package names
        sudo apt-get install -y --no-install-recommends "$tmp/$deb_name" $missing
        rm -rf "$tmp"
        trap - EXIT
    elif [ -n "$missing" ]; then
        sudo apt-get update
        # shellcheck disable=SC2086 # a list of package names
        sudo apt-get install -y --no-install-recommends $missing
    fi
    if [ "$pkg" -eq 0 ] && [ "$missing_rust" -eq 1 ]; then
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
    fi
    case ":$PATH:" in
        *":$HOME/.cargo/bin:"*) ;;
        *) [ ! -d "$HOME/.cargo/bin" ] || PATH="$HOME/.cargo/bin:$PATH" ;;
    esac
    export PATH

    # SDRplay module.
    if [ "$sdrplay" -eq 1 ]; then
        if [ "$play_state" = new ]; then
            sudo mkdir -p "$PLAY_SRC"
            sudo chown "$user:$group" "$PLAY_SRC"
            git clone "$PLAY_REPO" "$PLAY_SRC"
        elif [ "$chown_play" -eq 1 ]; then
            sudo chown -R "$user:$group" "$PLAY_SRC"
        fi
        git -C "$PLAY_SRC" fetch --force origin
        git -C "$PLAY_SRC" remote set-head origin --auto >/dev/null
        git -C "$PLAY_SRC" checkout --quiet --force --detach origin/HEAD
        git -C "$PLAY_SRC" clean -fdxq
        cmake -S "$PLAY_SRC" -B "$PLAY_SRC/build"
        cmake --build "$PLAY_SRC/build" -j "$(nproc)"
        sudo cmake --install "$PLAY_SRC/build"
        sudo ldconfig
        # sudo: the install leaves a root-owned install_manifest.txt in it.
        sudo rm -rf "$PLAY_SRC/build"
        echo "installed the SDRplay module $PLAY_MODULE ($(git -C "$PLAY_SRC" describe --tags --always))"
    fi

    if [ "$pkg" -eq 1 ]; then
        # The installation from source, after the package is in place.
        if [ -n "$old_files" ]; then
            # shellcheck disable=SC2086 # a list of paths
            sudo rm -rf $old_files
            echo "removed the installation from source: $old_files"
        fi
        if [ -n "$old_units" ]; then
            retarget_units "$old_units" "$SRC_BIN" "$PKG_BIN"
            echo "the service now runs $PKG_BIN"
        fi
        bin="$PKG_BIN"
    else
        # Sources.
        if [ "$src_state" = new ]; then
            sudo mkdir -p "$SRC"
            sudo chown "$user:$group" "$SRC"
            git clone "$REPO" "$SRC"
        elif [ "$chown_src" -eq 1 ]; then
            sudo chown -R "$user:$group" "$SRC"
        fi
        git -C "$SRC" fetch --tags --force origin
        git -C "$SRC" checkout --quiet --force --detach "$ref"
        git -C "$SRC" clean -fdxq
        echo "sources: $SRC at $(git -C "$SRC" describe --tags --always)"

        # Build and install (the files go to /usr/local whatever PREFIX the environment has).
        if [ -n "$pkg_installed" ]; then
            # The package is removed only once the build has succeeded.
            (cd "$SRC" && cargo build --release --locked)
            sudo apt-get remove -y rfscan
            [ -z "$pkg_units" ] || retarget_units "$pkg_units" "$PKG_BIN" "$SRC_BIN"
            PREFIX=/usr/local "$SRC/packaging/linux/install.sh" --no-build
        else
            PREFIX=/usr/local "$SRC/packaging/linux/install.sh"
        fi
        bin="$SRC_BIN"
    fi

    # The service.
    if [ "$drop_unit" -eq 1 ]; then
        sudo rm -f "$SRC_UNIT"
        sudo systemctl daemon-reload
    fi
    if [ "$new_unit" -eq 1 ]; then
        write_unit "$SRC/packaging/linux/rfscan@.service" "s|^ExecStart=$PKG_BIN |ExecStart=$SRC_BIN |"
    fi
    [ "$migrate" -eq 0 ] || migrate_service
    case "$service_state" in
        enabled)
            for s in $services; do
                # Enabled again: the removal of the package disables it, and the unit file may have
                # moved between /etc and the package.
                sudo systemctl reenable "$s.service"
                sudo systemctl restart "$s.service"
                echo "restarted the service $s (log: journalctl -u $s -f)"
            done
            ;;
        disabled)
            name="rfscan@${old_user:-$user}"
            [ ! -e "$OLD_UNIT" ] || name=rfscan
            echo
            echo "the systemd service is installed but not enabled; left so."
            echo "To start it now and at boot: sudo systemctl enable --now $name"
            ;;
        absent)
            echo
            if ask "Enable the systemd service rfscan@$user (starts rfscan now and at boot)? [y/N]"; then
                if [ "$pkg" -eq 1 ]; then
                    enable_service
                else
                    PREFIX=/usr/local "$SRC/packaging/linux/install.sh" --no-build --service
                fi
            elif [ "$pkg" -eq 1 ] && [ -e "$PKG_UNIT" ]; then
                cat <<EOF
The service was not enabled. To enable it later (rfscan then runs as $user at boot,
with the settings of ~/.config/rfscan/rfscan.conf):

  sudo systemctl enable --now rfscan@$user

See https://github.com/b4sh/rfscan/blob/main/DOC.md#running-rfscan-as-a-server
EOF
            elif [ "$pkg" -eq 1 ]; then
                cat <<EOF
The service was not installed. To install it later (rfscan then runs as $user at boot,
with the settings of ~/.config/rfscan/rfscan.conf), run the same command again: the installed
version is not installed again, and answer y to this question.

See https://github.com/b4sh/rfscan/blob/main/DOC.md#running-rfscan-as-a-server
EOF
            else
                cat <<EOF
The service was not installed. To install it later (rfscan then runs as $user at boot,
with the settings of ~/.config/rfscan/rfscan.conf):

  $SRC/packaging/linux/install.sh --no-build --service

See https://github.com/b4sh/rfscan/blob/main/DOC.md#running-rfscan-as-a-server
EOF
            fi
            ;;
        *) ;;
    esac

    if [ "$pkg" -eq 1 ]; then
        dvb_note
    else
        # The build files stay only when something above failed.
        (cd "$SRC" && cargo clean --quiet)
        echo "removed the build files ($SRC/target)"
    fi
    echo
    echo "done: $("$bin" --version)"
}

# The whole script is read before anything runs (curl | sh).
main "$@"
