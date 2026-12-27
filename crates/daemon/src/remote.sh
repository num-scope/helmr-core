# Run by the remote POSIX shell. Only the install path consumes stdin before bridge.
set -eu
version=$1
case "${HOME:-}" in /*) ;; *) exit 51 ;; esac
dir="$HOME/.local/share/helmr/core/$version"
managed="$dir/helmr-core"
platform() {
    case "$(uname -s):$(uname -m)" in
        Linux:x86_64|Linux:amd64) echo x86_64-unknown-linux-musl ;;
        Linux:aarch64|Linux:arm64) echo aarch64-unknown-linux-musl ;;
        Darwin:x86_64) echo x86_64-apple-darwin ;;
        Darwin:arm64|Darwin:aarch64) echo aarch64-apple-darwin ;;
        *) echo unsupported ;;
    esac
}

if [ "$#" = 3 ]; then
    # Recheck the destination on the upload connection. Never replace an existing file.
    [ "$(platform)" = "$2" ] || exit 52
    umask 077
    mkdir -p "$dir" || exit 53
    [ ! -L "$dir" ] && [ ! -L "$managed" ] && [ ! -e "$managed" ] || exit 54
    tmp=$(mktemp "$dir/.upload.XXXXXX") || exit 53
    trap 'rm -f "$tmp"' EXIT
    trap 'exit 1' HUP INT TERM
    cat > "$tmp" || exit 53
    if command -v sha256sum >/dev/null 2>&1; then
        digest=$(sha256sum < "$tmp") || exit 55
    elif command -v shasum >/dev/null 2>&1; then
        digest=$(shasum -a 256 < "$tmp") || exit 55
    else
        exit 55
    fi
    [ "${digest%% *}" = "$3" ] || exit 56
    chmod 700 "$tmp" || exit 53
    [ "$("$tmp" --version 2>/dev/null)" = "$version" ] || exit 57
    ln "$tmp" "$managed" || exit 54
    exit 0
fi

# Reuse an existing daemon without interrupting its sessions. Probe and startup
# must not read the bridge's protocol stream or mix output into it.
reason=missing
bin=
for candidate in "$managed" "$(command -v helmr-core || :)" "$HOME/.local/bin/helmr-core" /usr/local/bin/helmr-core /opt/homebrew/bin/helmr-core; do
    case "$candidate" in /*) ;; *) continue ;; esac
    [ -f "$candidate" ] && [ -x "$candidate" ] || continue
    if "$candidate" status </dev/null >/dev/null 2>&1; then
        bin=$candidate
        break
    fi
    if [ "$("$candidate" --version </dev/null 2>/dev/null || :)" = "$version" ]; then
        bin=$candidate
        if ! "$bin" daemon --detach </dev/null >/dev/null 2>&1; then
            "$bin" status </dev/null >/dev/null 2>&1 || exit 58
        fi
        break
    fi
    reason=incompatible
done
if [ -z "$bin" ]; then
    [ ! -e "$managed" ] && [ ! -L "$managed" ] || exit 57
    echo "HELMR/1 $reason $(platform)"
    exit 0
fi
echo "HELMR/1 ready"
exec "$bin" bridge
