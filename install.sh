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
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --retry 3 -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$2" "$1"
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

"$INSTALL_DIR/pcms" --version || true

case ":$PATH:" in
    *":$INSTALL_DIR:"*) ;;
    *)
        echo
        echo "Note: $INSTALL_DIR is not on your PATH."
        echo "Add it with:  export PATH=\"$INSTALL_DIR:\$PATH\""
        ;;
esac
