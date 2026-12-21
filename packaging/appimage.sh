#!/bin/sh
# Build dist/CryptPad_Mount-<version>-x86_64.AppImage
#
# Built with cargo-zigbuild against an older glibc, so the AppImage also runs
# on older distros. Needs zig and cargo-zigbuild (`cargo install
# cargo-zigbuild`); downloads appimagetool the first time.
set -eu
cd "$(dirname "$0")/.."

APP_ID="io.github.think_ly.cryptpad_mount"
GLIBC="2.31"
TARGET="x86_64-unknown-linux-gnu"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
WORK="target/appimage"
APPDIR="$WORK/AppDir"
TOOL="$WORK/appimagetool-x86_64.AppImage"
OUT="dist/CryptPad_Mount-$VERSION-x86_64.AppImage"

# Leave no paths of the build machine in the program
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME=~ --remap-path-prefix=$PWD=."
cargo zigbuild --release --locked --target "$TARGET.$GLIBC" --target-dir "$WORK/build"
BIN="$WORK/build/$TARGET/release/cryptpad-mount"

rm -rf "$APPDIR"
mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/share/applications" \
    "$APPDIR/usr/share/icons/hicolor/scalable/apps" "$APPDIR/usr/share/metainfo"
install -m 755 "$BIN" "$APPDIR/usr/bin/cryptpad-mount"
install -m 644 "packaging/$APP_ID.desktop" "$APPDIR/usr/share/applications/"
install -m 644 "packaging/$APP_ID.metainfo.xml" "$APPDIR/usr/share/metainfo/"
install -m 644 "assets/$APP_ID.svg" "$APPDIR/usr/share/icons/hicolor/scalable/apps/"
ln -s "usr/share/applications/$APP_ID.desktop" "$APPDIR/$APP_ID.desktop"
ln -s "usr/share/icons/hicolor/scalable/apps/$APP_ID.svg" "$APPDIR/$APP_ID.svg"
ln -s "$APP_ID.svg" "$APPDIR/.DirIcon"
# A script, not a link: the process must be called cryptpad-mount, which is
# how the app finds its other running copies
cat > "$APPDIR/AppRun" <<'EOF'
#!/bin/sh
exec "$(dirname "$(readlink -f "$0")")/usr/bin/cryptpad-mount" "$@"
EOF
chmod 755 "$APPDIR/AppRun"

if [ ! -x "$TOOL" ]; then
    curl -fL -o "$TOOL.part" \
        https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage
    chmod 755 "$TOOL.part"
    mv "$TOOL.part" "$TOOL"
fi
mkdir -p dist
ARCH=x86_64 "$TOOL" --no-appstream "$APPDIR" "$OUT"
echo "Built $OUT"
