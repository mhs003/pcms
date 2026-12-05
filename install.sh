#!/bin/sh
# Install pcms and pcms-gui from the latest GitHub release into the
# user's own bin directory (no sudo, no system changes).
#
# Overrides:
#   PCMS_INSTALL_DIR   install directory (default: ~/.local/bin)
#   PCMS_VERSION       release version to install (default: latest)
set -eu

REPO="mhs003/pcms"
INSTALL_DIR="${PCMS_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${PCMS_VERSION:-latest}"

case "$(uname -s)" in
    Linux) os="linux" ;;
    Darwin) os="macos" ;;
    *)
        echo "error: unsupported operating system: $(uname -s)" >&2
        exit 1
        ;;
esac

case "$(uname -m)" in
    x86_64 | amd64) arch="x86_64" ;;
    aarch64 | arm64) arch="aarch64" ;;
    *)
        echo "error: unsupported architecture: $(uname -m)" >&2
        exit 1
        ;;
esac

if [ "$os" = "macos" ] && [ "$arch" != "aarch64" ]; then
    echo "error: no macOS $arch release build is published" >&2
    exit 1
fi

suffix="$os-$arch"
if [ "$VERSION" = "latest" ]; then
    base_url="https://github.com/$REPO/releases/latest/download"
else
    base_url="https://github.com/$REPO/releases/download/v${VERSION#v}"
fi

download() {
    # Animated progress bar while downloading: curl's --progress-bar.
    # NOTE: `-s` (silent) must NOT be passed: it suppresses the bar
    # even with --progress-bar, so the flag is `-fSL`, not `-fsSL`.
    # wget's forced bar meter is the equivalent on that path.
    if command -v curl >/dev/null 2>&1; then
        curl -fSL --retry 3 --progress-bar -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget --progress=bar:force -O "$2" "$1"
    else
        echo "error: curl or wget is required" >&2
        exit 1
    fi
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        echo "error: sha256sum or shasum is required" >&2
        exit 1
    fi
}

tmp_dir="$(mktemp -d)"
trap 'rm -rf "$tmp_dir"' EXIT INT TERM

mkdir -p "$INSTALL_DIR"

for name in pcms pcms-gui; do
    asset="$name-$suffix"
    echo "Downloading $asset ($VERSION)..."
    download "$base_url/$asset" "$tmp_dir/$asset"
    download "$base_url/$asset.sha256" "$tmp_dir/$asset.sha256"

    expected="$(awk '{print $1}' "$tmp_dir/$asset.sha256")"
    actual="$(sha256_of "$tmp_dir/$asset")"
    if [ "$expected" != "$actual" ]; then
        echo "error: checksum mismatch for $asset" >&2
        echo "  expected: $expected" >&2
        echo "  actual:   $actual" >&2
        exit 1
    fi

    # Replace via a temporary file in the same directory so a running
    # pcms binary is never truncated in place.
    staged="$INSTALL_DIR/.$name.tmp.$$"
    cp "$tmp_dir/$asset" "$staged"
    chmod 0755 "$staged"
    mv -f "$staged" "$INSTALL_DIR/$name"
    echo "Installed $INSTALL_DIR/$name"
done

# On Linux, also install a desktop entry so the manager shows up in
# application launchers. Idempotent (overwrites), respects
# PCMS_INSTALL_DIR and XDG_DATA_HOME. A failure here only warns:
# the binaries above are already installed.
install_desktop_entry() {
    data_home="${XDG_DATA_HOME:-$HOME/.local/share}"
    apps_dir="$data_home/applications"
    desktop_file="$apps_dir/power-control-manager.desktop"
    # Desktop-entry Exec quoting: double-quote the path, escaping
    # backslash, quote, dollar and backtick inside it.
    exec_path="$(printf %s "$INSTALL_DIR/pcms-gui" | sed 's/\\/\\\\/g; s/"/\\"/g; s/\$/\\$/g; s/`/\\`/g')" || return 1
    mkdir -p "$apps_dir" || return 1
    staged="$apps_dir/.power-control-manager.desktop.tmp.$$"
    {
        printf '%s\n' '[Desktop Entry]'
        printf '%s\n' 'Type=Application'
        printf '%s\n' 'Name=Power Control Manager'
        printf '%s\n' 'Comment=Graphical manager for pcms'
        printf 'Exec="%s"\n' "$exec_path"
        printf '%s\n' 'Terminal=false'
        printf '%s\n' 'Categories=Utility;'
    } > "$staged" || { rm -f "$staged"; return 1; }
    mv -f "$staged" "$desktop_file" || { rm -f "$staged"; return 1; }
    echo "Installed $desktop_file"
}

if [ "$os" = "linux" ]; then
    if ! install_desktop_entry; then
        echo "warning: could not create the Power Control Manager desktop entry" >&2
    fi
fi

"$INSTALL_DIR/pcms" --version || true

case ":$PATH:" in
    *":$INSTALL_DIR:"*) ;;
    *)
        echo
        echo "Note: $INSTALL_DIR is not on your PATH."
        echo "Add it with:  export PATH=\"$INSTALL_DIR:\$PATH\""
        ;;
esac
