#!/bin/sh
# Build a release archive: the binary, the desktop entry, the icon and the
# installer, laid out the way install.sh expects to find them.
#
#   ./packaging/package.sh                  # packages target/release/gravel
#   ./packaging/package.sh --bin PATH       # packages a particular build
#
# Output: dist/gravel-<version>-<target>.tar.gz, with the same tree unpacked
# beside it for inspection.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
repo=$(dirname "$here")
bin=""
while [ $# -gt 0 ]; do
    case "$1" in
        --bin) bin="${2:?--bin needs a path}"; shift 2 ;;
        -h|--help) sed -n '2,10p' "$0"; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done
[ -n "$bin" ] || bin="$repo/target/release/gravel"
if [ ! -x "$bin" ]; then
    echo "No binary at $bin. Build one with: cargo build --release --bin gravel" >&2
    exit 1
fi

version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$repo/Cargo.toml" | head -1)
target=$(uname -m)-$(uname -s | tr '[:upper:]' '[:lower:]')
name="gravel-${version:-0.0.0}-$target"
dist="$repo/dist"
stage="$dist/$name"

rm -rf "$stage"
mkdir -p "$stage/bin" "$stage/share/applications" "$stage/share/icons/hicolor/256x256/apps"
install -m 0755 "$bin" "$stage/bin/gravel"
install -m 0644 "$here/gravel.desktop" "$stage/share/applications/gravel.desktop"
install -m 0644 "$repo/assets/t3-code-icon.png" "$stage/share/icons/hicolor/256x256/apps/gravel.png"
install -m 0755 "$here/install.sh" "$stage/install.sh"
install -m 0644 "$here/README.md" "$stage/README.md"
mkdir -p "$dist"
tar -czf "$dist/$name.tar.gz" -C "$dist" "$name"
echo "Packaged $dist/$name.tar.gz"
echo "  $(du -h "$dist/$name.tar.gz" | cut -f1), binary $(du -h "$stage/bin/gravel" | cut -f1)"
