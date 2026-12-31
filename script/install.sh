#!/usr/bin/env sh
set -eu

# Downloads a Cheetah release from GitHub and unpacks it into ~/.local/.
# Optional: CHEETAH_VERSION=1.2.3 picks a release, CHEETAH_BUNDLE_PATH installs a local tarball.
# The ZED_ names of these variables still work for older instructions.

main() {
    platform="$(uname -s)"
    arch="$(uname -m)"
    channel="${CHEETAH_CHANNEL:-${ZED_CHANNEL:-stable}}"
    repo="achillis4/cheetah"
    version="${CHEETAH_VERSION:-${ZED_VERSION:-latest}}"
    bundle_path="${CHEETAH_BUNDLE_PATH:-${ZED_BUNDLE_PATH:-}}"
    if [ "$version" = "latest" ]; then
        download_base="https://github.com/$repo/releases/latest/download"
    else
        download_base="https://github.com/$repo/releases/download/v$version"
    fi
    # Use TMPDIR if available (for environments with non-standard temp directories)
    if [ -n "${TMPDIR:-}" ] && [ -d "${TMPDIR}" ]; then
        temp="$(mktemp -d "$TMPDIR/cheetah-XXXXXX")"
    else
        temp="$(mktemp -d "/tmp/cheetah-XXXXXX")"
    fi

    if [ "$platform" = "Darwin" ]; then
        platform="macos"
    elif [ "$platform" = "Linux" ]; then
        platform="linux"
    else
        echo "Unsupported platform $platform"
        exit 1
    fi

    case "$platform-$arch" in
        macos-arm64* | linux-arm64* | linux-aarch64)
            arch="aarch64"
            ;;
        macos-x86* | linux-x86*)
            arch="x86_64"
            ;;
        *)
            echo "Unsupported platform or architecture"
            exit 1
            ;;
    esac

    if command -v curl >/dev/null 2>&1; then
        curl () {
            command curl -fL "$@"
        }
    elif command -v wget >/dev/null 2>&1; then
        curl () {
            wget -O- "$@"
        }
    else
        echo "Could not find 'curl' or 'wget' in your path"
        exit 1
    fi

    "$platform" "$@"

    if [ "$(command -v cheetah)" = "$HOME/.local/bin/cheetah" ]; then
        echo "Cheetah has been installed. Run with 'cheetah'"
    else
        echo "To run Cheetah from your terminal, you must add ~/.local/bin to your PATH"
        echo "Run:"

        case "$SHELL" in
            *zsh)
                echo "   echo 'export PATH=\$HOME/.local/bin:\$PATH' >> ~/.zshrc"
                echo "   source ~/.zshrc"
                ;;
            *fish)
                echo "   fish_add_path -U $HOME/.local/bin"
                ;;
            *)
                echo "   echo 'export PATH=\$HOME/.local/bin:\$PATH' >> ~/.bashrc"
                echo "   source ~/.bashrc"
                ;;
        esac

        echo "To run Cheetah now, '~/.local/bin/cheetah'"
    fi
}

check_libraries() {
    if [ -f "$1" ] && command -v ldd >/dev/null 2>&1; then
        missing="$(ldd "$1" 2>/dev/null | sed -n 's/^[[:space:]]*\(.*\) => not found$/\1/p' | sort -u)"
        if [ -n "$missing" ]; then
            echo "Warning: your system is missing libraries that $2 needs:"
            echo "$missing" | sed 's/^/    /'
            echo "Install them with your package manager, or $2 will fail to start."
        fi
    fi
}

linux() {
    if [ -n "$bundle_path" ]; then
        cp "$bundle_path" "$temp/cheetah-linux-$arch.tar.gz"
    else
        echo "Downloading Cheetah version: $version"
        curl "$download_base/cheetah-linux-$arch.tar.gz" > "$temp/cheetah-linux-$arch.tar.gz"
    fi

    suffix=""
    if [ "$channel" != "stable" ]; then
        suffix="-$channel"
    fi

    appid=""
    case "$channel" in
      stable)
        appid="io.github.achillis4.Cheetah"
        ;;
      dev)
        appid="io.github.achillis4.Cheetah-Dev"
        ;;
      *)
        echo "Unknown release channel: ${channel}. Using stable app ID."
        appid="io.github.achillis4.Cheetah"
        ;;
    esac

    # Unpack
    rm -rf "$HOME/.local/cheetah$suffix.app"
    mkdir -p "$HOME/.local/cheetah$suffix.app"
    tar -xzf "$temp/cheetah-linux-$arch.tar.gz" -C "$HOME/.local/"

    libexec="$HOME/.local/cheetah$suffix.app/libexec"
    check_libraries "$libexec/cheetah-editor" "Cheetah"
    browser="$libexec/cheetah-chromium-host/cheetah-chromium-host"
    check_libraries "$browser" "Cheetah's browser"
    if [ -f "$browser" ] && ! sandbox_error="$("$browser" --check-sandbox 2>&1)"; then
        echo "Warning: Cheetah's browser won't start yet."
        echo "$sandbox_error" | sed 's/^Error: /    /'
    fi

    # Setup ~/.local directories
    mkdir -p "$HOME/.local/bin" "$HOME/.local/share/applications"

    # Link the binary
    ln -sf "$HOME/.local/cheetah$suffix.app/bin/cheetah" "$HOME/.local/bin/cheetah"

    # Copy .desktop file
    desktop_file_path="$HOME/.local/share/applications/${appid}.desktop"
    src_dir="$HOME/.local/cheetah$suffix.app/share/applications"
    cp "$src_dir/${appid}.desktop" "${desktop_file_path}"
    sed -i "s|Icon=cheetah|Icon=$HOME/.local/cheetah$suffix.app/share/icons/hicolor/512x512/apps/cheetah.png|g" "${desktop_file_path}"
    sed -i "s|Exec=cheetah|Exec=$HOME/.local/cheetah$suffix.app/bin/cheetah|g" "${desktop_file_path}"
}

macos() {
    echo "Downloading Cheetah version: $version"
    curl "$download_base/Cheetah-$arch.dmg" > "$temp/Cheetah-$arch.dmg"
    hdiutil attach -quiet "$temp/Cheetah-$arch.dmg" -mountpoint "$temp/mount"
    app="$(cd "$temp/mount/"; echo *.app)"
    echo "Installing $app"
    if [ -d "/Applications/$app" ]; then
        echo "Removing existing $app"
        rm -rf "/Applications/$app"
    fi
    ditto "$temp/mount/$app" "/Applications/$app"
    hdiutil detach -quiet "$temp/mount"

    mkdir -p "$HOME/.local/bin"
    # Link the binary
    ln -sf "/Applications/$app/Contents/MacOS/cli" "$HOME/.local/bin/cheetah"
}

main "$@"
