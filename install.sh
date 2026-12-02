#!/bin/sh
# Written by render-install.py in github.com/ChenezDigital/build-tools from build-tools.toml: change those, then
# run it again, rather than editing this file.
# gg installer for Linux and macOS (x86_64 / aarch64). For Windows see install.ps1.
#
#   curl -fsSL https://raw.githubusercontent.com/ChenezDigital/gg/main/install.sh | sh
#
# Environment variables:
#   GG_VERSION          release tag to install, e.g. v0.1.0 (default: latest)
#   GG_INSTALL_DIR      where to put the program (default: ~/.local/bin)
#   GG_REPO             GitHub repository to download from (default: ChenezDigital/gg)
#   GG_BASE_URL         download base URL; overrides GG_REPO/GG_VERSION (mirrors, testing)
#   GG_NO_DESKTOP_ENTRY set to 1 to skip the application-menu entry on Linux
#
# Installing again updates gg in place; gg also updates itself from the same releases.
set -eu

REPO="${GG_REPO:-ChenezDigital/gg}"
VERSION="${GG_VERSION:-latest}"
INSTALL_DIR="${GG_INSTALL_DIR:-$HOME/.local/bin}"

say() { printf '%s\n' "gg-install: $*"; }
die() { printf '%s\n' "gg-install: error: $*" >&2; exit 1; }
has() { command -v "$1" >/dev/null 2>&1; }

detect_target() {
    os=$(uname -s)
    arch=$(uname -m)
    case "$arch" in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) die "unsupported CPU architecture: $arch (supported: x86_64, aarch64)" ;;
    esac
    case "$os" in
        # glibc builds: a GUI program loads the system's display libraries.
        Linux) echo "$arch-unknown-linux-gnu" ;;
        Darwin)
            # A shell running under Rosetta reports x86_64 on Apple silicon; prefer the native build.
            if [ "$arch" = x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ]; then
                arch=aarch64
            fi
            echo "$arch-apple-darwin"
            ;;
        MINGW* | MSYS* | CYGWIN*)
            die "on Windows run this in PowerShell instead: irm https://raw.githubusercontent.com/$REPO/main/install.ps1 | iex" ;;
        *) die "unsupported OS: $os (supported: Linux, macOS; Windows via install.ps1)" ;;
    esac
}

download() {
    if has curl; then
        curl --proto '=https' --tlsv1.2 -fsSL "$1" -o "$2"
    elif has wget; then
        wget --https-only -qO "$2" "$1"
    else
        die "curl or wget is required"
    fi
}

# Some URLs used in testing are plain http on localhost; allow those explicitly.
download_any() {
    case "$1" in
        https://*) download "$1" "$2" ;;
        http://127.0.0.1* | http://localhost*)
            if has curl; then curl -fsSL "$1" -o "$2"; else wget -qO "$2" "$1"; fi ;;
        *) die "refusing non-HTTPS URL: $1" ;;
    esac
}

verify() {
    # $1 = directory containing the archive and its .sha256 file, $2 = checksum file name
    if has sha256sum; then
        (cd "$1" && sha256sum -c "$2" >/dev/null)
    elif has shasum; then
        (cd "$1" && shasum -a 256 -c "$2" >/dev/null)
    else
        die "sha256sum or shasum is required to verify the download"
    fi
}

# gg's icon in the user's icon theme (freedesktop.org hicolor), from the archive's icons/ folder: one PNG per
# size, and the SVG for any other. Prints the name the menu entry uses, or a stock icon when the archive has none.
install_icons() {
    src="$1/icons"
    if [ ! -f "$src/gg-256.png" ]; then
        echo application-x-executable
        return
    fi
    theme="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor"
    for size in 16 24 32 48 64 128 256 512; do
        [ -f "$src/gg-$size.png" ] || continue
        mkdir -p "$theme/${size}x${size}/apps"
        cp "$src/gg-$size.png" "$theme/${size}x${size}/apps/gg.png"
    done
    if [ -f "$src/gg.svg" ]; then
        mkdir -p "$theme/scalable/apps"
        cp "$src/gg.svg" "$theme/scalable/apps/gg.svg"
    fi
    # A newer folder time tells desktops to look at the theme again. No icon cache is written here: other apps'
    # icons in this folder would be missing from it.
    touch "$theme"
    echo gg
}

# An entry in the application menu (freedesktop.org), so gg starts like any other app. $2: its icon's name.
desktop_entry() {
    dir="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
    mkdir -p "$dir"
    cat > "$dir/gg.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=gg
GenericName=gg
Comment=Switch between Git accounts (commit identity + SSH key) and run git with the right one
Exec="$1" %U
Icon=$2
Terminal=false
Categories=Utility;
StartupWMClass=gg
EOF
    if has update-desktop-database; then
        update-desktop-database "$dir" >/dev/null 2>&1 || true
    fi
    say "added gg to the application menu ($dir/gg.desktop)"
}

main() {
    target=$(detect_target)
    if [ -n "${GG_BASE_URL:-}" ]; then
        base="$GG_BASE_URL"
    elif [ "$VERSION" = latest ]; then
        base="https://github.com/$REPO/releases/latest/download"
    else
        base="https://github.com/$REPO/releases/download/$VERSION"
    fi
    archive="gg-$target.tar.gz"

    tmp=$(mktemp -d 2>/dev/null || mktemp -d -t gg)
    trap 'rm -rf "$tmp"' EXIT INT TERM

    say "downloading $archive ($VERSION)"
    download_any "$base/$archive" "$tmp/$archive" || die "download failed: $base/$archive"
    download_any "$base/$archive.sha256" "$tmp/$archive.sha256" || die "checksum download failed"
    verify "$tmp" "$archive.sha256" || die "checksum mismatch for $archive"
    say "checksum verified"

    tar -xzf "$tmp/$archive" -C "$tmp"
    new="$tmp/gg-$target/gg"
    [ -f "$new" ] || die "$archive does not contain gg-$target/gg"
    mkdir -p "$INSTALL_DIR"
    dest="$INSTALL_DIR/gg"
    # Copied beside the old program and renamed over it: a running gg keeps its file, and the swap is atomic.
    staged="$INSTALL_DIR/.gg-install-$$"
    if ! { cp "$new" "$staged" && chmod 755 "$staged" && mv -f "$staged" "$dest"; }; then
        rm -f "$staged"
        die "could not install to $dest"
    fi
    say "installed $("$dest" --version) to $dest"

    if [ "$(uname -s)" = Linux ] && [ "${GG_NO_DESKTOP_ENTRY:-0}" = 0 ]; then
        desktop_entry "$dest" "$(install_icons "$tmp/gg-$target")"
    fi

    case ":$PATH:" in
        *":$INSTALL_DIR:"*) ;;
        *) say "note: $INSTALL_DIR is not on your PATH; to start gg from a terminal, add it in your shell profile:"
           say "  export PATH=\"$INSTALL_DIR:\$PATH\"" ;;
    esac
}

main "$@"
