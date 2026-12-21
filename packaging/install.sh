#!/bin/sh
# Install Gravel for the current user: the binary, the icon, the desktop entry
# and the gravel:// / t3code:// URL schemes, so a link clicked anywhere reaches
# the app.
#
# Works from an unpacked release archive and from the repository checkout:
#
#   ./install.sh                 # the binary beside this script, or a local build
#   ./install.sh --bin PATH      # install a particular build
#   ./install.sh --prefix DIR    # default: ~/.local
#
# Everything else follows $XDG_DATA_HOME (default ~/.local/share) and
# $XDG_CONFIG_HOME (default ~/.config), which is what a desktop session reads.
set -eu

prefix="${PREFIX:-$HOME/.local}"
bin=""
while [ $# -gt 0 ]; do
    case "$1" in
        --bin) bin="${2:?--bin needs a path}"; shift 2 ;;
        --prefix) prefix="${2:?--prefix needs a path}"; shift 2 ;;
        -h|--help) sed -n '2,16p' "$0"; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done

here=$(cd "$(dirname "$0")" && pwd)
repo=$(dirname "$here")

# The archive layout keeps everything under share/; the checkout keeps the
# entry and the icon in the repository.
desktop="$here/share/applications/gravel.desktop"
icon="$here/share/icons/hicolor/256x256/apps/gravel.png"
if [ ! -f "$desktop" ]; then desktop="$here/gravel.desktop"; fi
if [ ! -f "$icon" ]; then icon="$repo/assets/t3-code-icon.png"; fi

if [ -z "$bin" ]; then
    for candidate in "$here/bin/gravel" "$repo/target/release/gravel" "$repo/target/dev-fast/dev-fast/gravel"; do
        if [ -x "$candidate" ]; then bin="$candidate"; break; fi
    done
fi
if [ -z "$bin" ] || [ ! -x "$bin" ]; then
    echo "No gravel binary found. Build one (cargo build --release --bin gravel) or pass --bin PATH." >&2
    exit 1
fi
if [ ! -f "$desktop" ] || [ ! -f "$icon" ]; then
    echo "This install.sh needs gravel.desktop and the icon beside it (or a repository checkout)." >&2
    exit 1
fi

data="${XDG_DATA_HOME:-$HOME/.local/share}"
config="${XDG_CONFIG_HOME:-$HOME/.config}"
apps="$data/applications"
icons="$data/icons/hicolor/256x256/apps"

# The client talks to a server. A packaged archive carries both binaries; the
# client's managed local server is spawned from a sibling of this executable,
# so the server has to land in the same directory or a fresh install has
# nothing to talk to.
server=""
for candidate in "$here/bin/workbench" "$(dirname "$bin")/workbench" "$repo/target/release/workbench" "$repo/target/dev-fast/dev-fast/workbench"; do
    if [ -x "$candidate" ]; then server="$candidate"; break; fi
done

mkdir -p "$prefix/bin" "$apps" "$icons" "$config"
install -m 0755 "$bin" "$prefix/bin/gravel"
if [ -n "$server" ]; then
    install -m 0755 "$server" "$prefix/bin/workbench"
else
    echo "Note: no workbench server binary found beside the client. The app starts its" >&2
    echo "own server with --managed-local and will not connect until one is on PATH" >&2
    echo "or passed with --server-bin; build it with cargo build --release --bin workbench." >&2
fi
install -m 0644 "$desktop" "$apps/gravel.desktop"
install -m 0644 "$icon" "$icons/gravel.png"

# The scheme has to point at the entry, and the entry has to be on the session's
# search path; both are plain files under the user's data directory.
if command -v xdg-mime >/dev/null 2>&1; then
    xdg-mime default gravel.desktop x-scheme-handler/gravel || true
    xdg-mime default gravel.desktop x-scheme-handler/t3code || true
else
    mimeapps="$config/mimeapps.list"
    touch "$mimeapps"
    if ! grep -q '^\[Default Applications\]' "$mimeapps"; then
        printf '\n[Default Applications]\n' >> "$mimeapps"
    fi
    for scheme in x-scheme-handler/gravel x-scheme-handler/t3code; do
        if grep -q "^$scheme=" "$mimeapps"; then
            sed -i "s|^$scheme=.*|$scheme=gravel.desktop|" "$mimeapps"
        else
            sed -i "/^\[Default Applications\]/a $scheme=gravel.desktop" "$mimeapps"
        fi
    done
fi
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$apps" >/dev/null 2>&1 || true
fi

echo "Installed:"
echo "  binary   $prefix/bin/gravel
  server   ${server:-none (see the note above)}"
echo "  entry    $apps/gravel.desktop"
echo "  icon     $icons/gravel.png"
echo "  schemes  gravel:// and t3code:// -> gravel.desktop"
case ":$PATH:" in
    *":$prefix/bin:"*) ;;
    *) echo "Note: $prefix/bin is not on PATH; the desktop entry calls 'gravel' by name." ;;
esac
