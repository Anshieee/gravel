#!/bin/sh
set -eu

if [ "$#" -lt 2 ] || [ "$#" -gt 3 ]; then
    echo "Usage: $0 <appimage|deb|dmg|nsis> <output directory> [directory with built binaries]" >&2
    exit 2
fi

format=$1
mkdir -p -- "$2"
output=$(CDPATH='' cd -- "$2" && pwd)
root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
resources="$root/scripts/desktop"
version=$(sed -n 's/^version = "\([0-9][0-9.]*\)".*/\1/p' "$root/Cargo.toml" | head -n 1)
host=$(uname -s)
arch=$(uname -m)

fail() {
    echo "$*" >&2
    exit 1
}

require() {
    command -v "$1" >/dev/null 2>&1 || fail "Required packaging tool was not found: $1"
}

case "$format" in
    appimage)
        [ "$host" = Linux ] || fail "AppImage packaging needs Linux"
        appimagetool=${APPIMAGETOOL:-appimagetool}
        require "$appimagetool"
        require file
        ;;
    deb)
        [ "$host" = Linux ] || fail "Debian packaging needs Linux"
        require dpkg-deb
        ;;
    dmg)
        [ "$host" = Darwin ] || fail "Disk image packaging needs macOS with hdiutil, sips and iconutil"
        require hdiutil
        require sips
        require iconutil
        ;;
    nsis)
        require makensis
        case "$host" in
            MINGW*|MSYS*|CYGWIN*) ;;
            *) [ "$#" = 3 ] || fail "Pass a directory containing Windows binaries to package from this host" ;;
        esac
        ;;
    *) fail "Unknown desktop package format: $format" ;;
esac

if [ "$#" = 3 ]; then
    binaries=$(CDPATH='' cd -- "$3" && pwd)
else
    binaries="${CARGO_TARGET_DIR:-"$root/target"}/release"
    cargo build --manifest-path "$root/Cargo.toml" --locked --release --features desktop \
        --bin workbench --bin workbench-desktop
fi

stage=$(mktemp -d "${TMPDIR:-/tmp}/workbench-package.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM

install_linux() {
    mkdir -p "$1/usr/bin" "$1/usr/share/applications" "$1/usr/share/icons/hicolor/32x32/apps" "$1/usr/share/doc/workbench"
    install -m 755 "$binaries/workbench" "$binaries/workbench-desktop" "$1/usr/bin/"
    install -m 644 "$resources/workbench.desktop" "$1/usr/share/applications/"
    install -m 644 "$root/assets/t3-code-icon.png" "$1/usr/share/icons/hicolor/32x32/apps/workbench.png"
    install -m 644 "$root/assets/t3-brand-LICENSE.txt" "$1/usr/share/doc/workbench/copyright"
}

case "$format" in
    appimage)
        package="$stage/Workbench.AppDir"
        install_linux "$package"
        install -m 755 "$resources/AppRun" "$package/"
        ln -s usr/share/applications/workbench.desktop "$package/workbench.desktop"
        ln -s usr/share/icons/hicolor/32x32/apps/workbench.png "$package/workbench.png"
        ln -s workbench.png "$package/.DirIcon"
        artifact="$output/Workbench-$version-$arch.AppImage"
        set -- "$package" "$stage/Workbench.AppImage"
        if [ -n "${APPIMAGE_RUNTIME:-}" ]; then
            set -- --runtime-file "$APPIMAGE_RUNTIME" "$@"
        fi
        ARCH="$arch" APPIMAGE_EXTRACT_AND_RUN=1 "$appimagetool" "$@"
        mv -- "$stage/Workbench.AppImage" "$artifact"
        ;;
    deb)
        package="$stage/deb"
        install_linux "$package"
        mkdir -p "$package/DEBIAN"
        deb_arch=$(dpkg --print-architecture)
        cat > "$package/DEBIAN/control" <<CONTROL
Package: workbench
Version: $version
Architecture: $deb_arch
Maintainer: Workbench
Section: devel
Priority: optional
Depends: libc6, libgcc-s1, libgl1, libegl1, libx11-6, libxkbcommon0, libxkbcommon-x11-0
Description: Local workspace for coding agents
 Desktop client and workspace server for the Workbench Rust rebuild.
CONTROL
        artifact="$output/workbench_${version}_$deb_arch.deb"
        dpkg-deb -Zgzip --root-owner-group --build "$package" "$stage/workbench.deb"
        mv -- "$stage/workbench.deb" "$artifact"
        ;;
    dmg)
        package="$stage/image/T3 Code.app/Contents"
        mkdir -p "$package/MacOS" "$package/Resources" "$stage/Workbench.iconset"
        install -m 755 "$binaries/workbench" "$binaries/workbench-desktop" "$package/MacOS/"
        cat > "$package/MacOS/WorkbenchLauncher" <<'LAUNCHER'
#!/bin/sh
set -eu
app_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
export WORKBENCH_MANAGED_LOCAL_SERVER=${WORKBENCH_MANAGED_LOCAL_SERVER:-true}
exec "$app_dir/workbench-desktop" "$@"
LAUNCHER
        chmod 755 "$package/MacOS/WorkbenchLauncher"
        install -m 644 "$root/assets/t3-brand-LICENSE.txt" "$package/Resources/"
        sed "s/WORKBENCH_VERSION/$version/g" "$resources/Info.plist" > "$package/Info.plist"
        for size in 16 32 128 256 512; do
            retina=$((2 * size))
            sips -z "$size" "$size" "$root/assets/t3-code-icon.png" \
                --out "$stage/Workbench.iconset/icon_${size}x$size.png" >/dev/null
            sips -z "$retina" "$retina" "$root/assets/t3-code-icon.png" \
                --out "$stage/Workbench.iconset/icon_${size}x${size}@2x.png" >/dev/null
        done
        iconutil -c icns -o "$package/Resources/Workbench.icns" "$stage/Workbench.iconset"
        ln -s /Applications "$stage/image/Applications"
        artifact="$output/Workbench-$version-$arch.dmg"
        hdiutil create -volname "T3 Code" -srcfolder "$stage/image" -format UDZO "$stage/Workbench.dmg"
        mv -- "$stage/Workbench.dmg" "$artifact"
        ;;
    nsis)
        install -m 755 "$binaries/workbench.exe" "$binaries/workbench-desktop.exe" "$stage/"
        install -m 644 "$root/assets/t3-brand-LICENSE.txt" "$stage/"
        sed "s/WORKBENCH_VERSION/$version/g" "$resources/workbench.nsi" > "$stage/workbench.nsi"
        (cd "$stage" && makensis workbench.nsi)
        artifact="$output/Workbench-$version-Setup.exe"
        mv -- "$stage/Workbench-Setup.exe" "$artifact"
        ;;
esac

printf '%s\n' "$artifact"
