#!/bin/sh
# Install or upgrade the prebuilt cctx backend on Linux and WSL (x86_64, aarch64):
#   curl -fsSL https://github.com/dotnetpower/code-context/releases/latest/download/install-cctx.sh | sh
# CCTX_VERSION=v0.30.0 installs that release instead of the latest one.
set -eu

fail() {
    printf 'install-cctx: %s\n' "$*" >&2
    exit 1
}

# Everything runs from main, so a download that was cut off does nothing.
main() {
    source_help="build from source instead: https://github.com/dotnetpower/code-context#install"
    [ "$(uname -s)" = Linux ] || fail "prebuilt binaries are for Linux and WSL only; $source_help"
    case "$(uname -m)" in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) fail "no prebuilt binary for $(uname -m); $source_help" ;;
    esac
    for tool in curl tar sha256sum; do
        command -v "$tool" >/dev/null 2>&1 || fail "$tool is required"
    done

    releases="https://github.com/dotnetpower/code-context/releases"
    if [ -n "${CCTX_VERSION:-}" ]; then
        base="$releases/download/$CCTX_VERSION"
    else
        base="$releases/latest/download"
    fi
    base="${CCTX_DOWNLOAD_BASE:-$base}"
    archive="cctx-linux-$arch.tar.gz"
    bin="$HOME/.local/bin"

    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp" "$bin/cctx.next"' EXIT
    for file in "$archive" "$archive.sha256"; do
        curl -fsSL --retry 3 -o "$tmp/$file" "$base/$file" || fail "cannot download $base/$file"
    done
    (cd "$tmp" && sha256sum -c "$archive.sha256" >/dev/null) || fail "checksum mismatch for $archive"
    tar -xzf "$tmp/$archive" -C "$tmp" cctx

    mkdir -p "$bin"
    cp "$tmp/cctx" "$bin/cctx.next"
    chmod 0755 "$bin/cctx.next"
    # Try it before it replaces a working version.
    "$bin/cctx.next" --version >/dev/null 2>&1 \
        || fail "the binary does not run here (it needs glibc 2.28 or newer); $source_help"
    mv -f "$bin/cctx.next" "$bin/cctx"
    ln -sfn cctx "$bin/pctx"

    # A daemon from an earlier version keeps running the old code until it is restarted.
    if systemctl --user is-active --quiet code-context.service 2>/dev/null; then
        systemctl --user restart code-context.service
    elif command -v pkill >/dev/null 2>&1; then
        # Wait for it to exit: a request that reaches a closing daemon fails.
        waited=0
        while pkill -u "$(id -u)" -xf "$bin/cctx daemon" && [ "$waited" -lt 50 ]; do
            sleep 0.1
            waited=$((waited + 1))
        done
    fi
    printf 'Installed %s\n' "$bin/cctx"

    found="$(command -v cctx || true)"
    if [ -z "$found" ]; then
        printf 'Next: add %s to PATH, for example in ~/.profile, and restart Claude Code:\n' "$bin"
        # shellcheck disable=SC2016
        printf '  export PATH="$HOME/.local/bin:$PATH"\n'
    elif [ "$found" != "$bin/cctx" ]; then
        printf 'Warning: %s comes first on PATH and will be used instead.\n' "$found"
    fi
    if ! command -v rg >/dev/null 2>&1; then
        printf 'Next: install ripgrep; cctx cannot index without it (for example: sudo apt install ripgrep).\n'
    fi
}

main "$@"
