#!/bin/sh
# wicket installer: download the latest GitHub release, verify its checksum,
# and install the binary into ~/.local/bin (or a prefix of your choice).
#
#   sh install.sh                 latest release into ~/.local/bin
#   sh install.sh --tag v0.3.0    pinned version
#   sh install.sh --prefix /opt/wicket
#   sh install.sh --system        /usr/local/bin (sudo only if needed)
#   sh install.sh --check         download + verify, no install
set -eu

REPO="theoparashkevov/wicket"
TAG=""
PREFIX=""
SYSTEM=0
CHECK=0

while [ $# -gt 0 ]; do
    case "$1" in
        --tag) TAG="${2:?--tag needs a value}"; shift 2 ;;
        --prefix) PREFIX="${2:?--prefix needs a value}"; shift 2 ;;
        --system) SYSTEM=1; shift ;;
        --check) CHECK=1; shift ;;
        -h|--help)
            sed -n '2,12p' "$0"
            exit 0 ;;
        *)
            echo "install.sh: unknown option $1" >&2
            exit 2 ;;
    esac
done

need() {
    command -v "$1" >/dev/null 2>&1 || {
        echo "install.sh: '$1' is required" >&2
        exit 1
    }
}
need curl
need tar

case "$(uname -s)" in
    Linux) OS=linux ;;
    Darwin) OS=darwin ;;
    *) echo "install.sh: unsupported OS $(uname -s)" >&2; exit 1 ;;
esac
case "$(uname -m)" in
    x86_64|amd64) ARCH=x86_64 ;;
    aarch64|arm64) ARCH=aarch64 ;;
    *) echo "install.sh: unsupported arch $(uname -m)" >&2; exit 1 ;;
esac
TARGET="$OS-$ARCH"

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        echo "install.sh: need sha256sum or shasum" >&2
        exit 1
    fi
}

if [ -z "$TAG" ]; then
    echo "install.sh: resolving latest release…"
    TAG=$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" |
        sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' |
        head -n 1)
fi
case "$TAG" in
    v[0-9]*.[0-9]*.[0-9]*) ;;
    *) echo "install.sh: could not resolve a release tag (got '$TAG')" >&2; exit 1 ;;
esac

ASSET="wicket-${TAG}-${TARGET}.tar.gz"
# WICKET_BASE exists for tests/mirrors; it always points at the release dir
BASE="${WICKET_BASE:-https://github.com/$REPO/releases/download/$TAG}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo "install.sh: $TAG for $TARGET"
curl -fsSL "$BASE/$ASSET" -o "$WORK/$ASSET"
EXPECTED=$(curl -fsSL "$BASE/$ASSET.sha256" | awk '{print $1}' | tr 'A-F' 'a-f')
ACTUAL=$(sha256_file "$WORK/$ASSET")
if [ "$EXPECTED" != "$ACTUAL" ]; then
    echo "install.sh: checksum mismatch for $ASSET" >&2
    exit 1
fi
echo "install.sh: checksum ok"

tar -xzf "$WORK/$ASSET" -C "$WORK"
BIN="$WORK/wicket-$TAG"
[ -f "$BIN" ] || {
    echo "install.sh: $BIN missing from archive" >&2
    exit 1
}
chmod +x "$BIN"

if [ "$CHECK" -eq 1 ]; then
    echo "install.sh: --check ok ($BIN)"
    exit 0
fi

if [ -z "$PREFIX" ]; then
    if [ "$SYSTEM" -eq 1 ]; then
        PREFIX=/usr/local/bin
    else
        PREFIX="$HOME/.local/bin"
    fi
fi
mkdir -p "$PREFIX"
cp "$BIN" "$PREFIX/wicket"
chmod +x "$PREFIX/wicket"
echo "install.sh: installed $PREFIX/wicket"

case ":$PATH:" in
    *":$PREFIX:"*) ;;
    *) echo "install.sh: note: add $PREFIX to your PATH to run 'wicket' directly" ;;
esac
