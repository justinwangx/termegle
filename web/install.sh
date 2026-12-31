#!/bin/sh
set -eu

# Keep installation inside a function so a truncated pipe cannot install a partial download.
install_termegle() {
    dir=${TERMEGLE_INSTALL_DIR:-"$HOME/.local/bin"}
    base=${TERMEGLE_BASE_URL:-https://termegle.com}
    os=$(uname -s)
    machine=$(uname -m)
    case "$os-$machine" in
        Darwin-arm64) asset=termegle-macos-arm64 ;;
        Darwin-x86_64) asset=termegle-macos-x86_64 ;;
        Linux-x86_64) asset=termegle-linux-x86_64 ;;
        Linux-aarch64|Linux-arm64) asset=termegle-linux-arm64 ;;
        *) echo "Unsupported platform: $os $machine" >&2; return 1 ;;
    esac
    if [ "$os" = Darwin ] && [ "$(sw_vers -productVersion | cut -d. -f1)" -lt 12 ]; then
        echo "Termegle requires macOS 12 or later." >&2
        return 1
    fi
    mkdir -p "$dir"
    work=$(mktemp -d "$dir/.termegle.XXXXXXXX")
    trap 'rm -rf "$work"' EXIT
    trap 'exit 1' HUP INT TERM
    echo "Downloading $asset..."
    curl -fsSL "$base/dl/$asset.sha256" -o "$work/checksum"
    expected=$(awk 'NR==1 {print $1}' "$work/checksum")
    curl -fsSL "$base/dl/$asset" -o "$work/termegle"
    if command -v sha256sum >/dev/null 2>&1; then
        actual=$(sha256sum < "$work/termegle" | awk '{print $1}')
    else
        actual=$(shasum -a 256 < "$work/termegle" | awk '{print $1}')
    fi
    if [ "${#expected}" -ne 64 ] || [ "$actual" != "$expected" ]; then
        echo "Checksum mismatch. Existing installation left untouched." >&2
        return 1
    fi
    chmod 755 "$work/termegle"
    if ! "$work/termegle" --version; then
        echo "This binary could not start. On Linux check glibc and libasound2." >&2
        return 1
    fi
    mv -f "$work/termegle" "$dir/termegle"
    echo "Installed $dir/termegle"
    if [ "$os" = Linux ] && ! command -v ffmpeg >/dev/null 2>&1; then
        echo "Install FFmpeg for webcam capture (Debian/Ubuntu: sudo apt install ffmpeg)."
        echo "Try without a camera: \"$dir/termegle\" --audio-only"
    fi
    case ":${PATH}:" in
        *":$dir:"*) echo "Run termegle to connect or termegle --local to preview." ;;
        *)
            linked=0
            if [ -z "${TERMEGLE_INSTALL_DIR:-}" ]; then
                for bindir in /opt/homebrew/bin /usr/local/bin; do
                    case ":${PATH}:" in
                        *":$bindir:"*)
                            if [ -w "$bindir" ] && ln -sf "$dir/termegle" "$bindir/termegle" 2>/dev/null; then
                                linked=1
                                break
                            fi
                            ;;
                    esac
                done
                if [ "$linked" -eq 0 ] && [ -n "${HOME:-}" ]; then
                    rc=""
                    case "${SHELL:-}" in
                        *zsh) rc="$HOME/.zshrc" ;;
                        *bash) rc="$HOME/.bashrc" ;;
                        *) [ "$os" = Darwin ] && rc="$HOME/.zshrc" || rc="$HOME/.profile" ;;
                    esac
                    if [ -n "$rc" ] && ! grep -qs '\.local/bin' "$rc" 2>/dev/null; then
                        printf '\nexport PATH="$HOME/.local/bin:$PATH"\n' >> "$rc" 2>/dev/null || true
                        echo "Added $dir to PATH in $rc (open a new terminal to run termegle directly)."
                    fi
                fi
            fi
            if [ "$linked" -eq 1 ]; then
                echo "Run termegle to connect or termegle --local to preview."
            else
                echo "Run \"$dir/termegle\" to connect."
            fi
            ;;
    esac
}
install_termegle
