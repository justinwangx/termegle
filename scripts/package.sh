#!/bin/sh
# Package a native build and exercise both successful and failed upgrades.
set -eu
case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) asset=termegle-macos-arm64 ;;
    Darwin-x86_64) asset=termegle-macos-x86_64 ;;
    Linux-x86_64) asset=termegle-linux-x86_64 ;;
    Linux-aarch64) asset=termegle-linux-arm64 ;;
    *) exit 1 ;;
esac
if [ -n "${EXPECTED_ASSET:-}" ]; then test "$EXPECTED_ASSET" = "$asset"; fi
mkdir -p target/dist
work=$(mktemp -d "$PWD/target/package.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir "$work/dl"
cp target/release/termegle "$work/termegle"
if [ "$(uname -s)" = Darwin ]; then
    codesign --force --sign - "$work/termegle"
    codesign --verify "$work/termegle"
fi
cp "$work/termegle" "$work/dl/$asset"
tar -czf "target/dist/$asset.tar.gz" -C "$work" termegle
(cd "$work/dl" && shasum -a 256 "$asset" > "$asset.sha256")
export TERMEGLE_INSTALL_DIR="$work/bin" TERMEGLE_BASE_URL="file://$work"
sh web/install.sh
cmp "$work/termegle" "$work/bin/termegle"
cp "$work/dl/$asset" "$work/dl/$asset.sha256" target/dist/
echo corrupt >> "$work/dl/$asset"
if sh web/install.sh > "$work/error" 2>&1; then exit 1; fi
grep 'Checksum mismatch' "$work/error"
cmp "$work/termegle" "$work/bin/termegle"
