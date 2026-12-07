#!/usr/bin/env bash
# Build the Lua 5.5 reference twice: strict compat-off as lua-compat-off,
# then the stock compat-on binary as lua.

set -euo pipefail

SKIP_IF_PRESENT="${LUA55_SKIP_IF_PRESENT:-0}"
for arg in "$@"; do
    case "$arg" in
        --if-missing) SKIP_IF_PRESENT=1 ;;
        *) echo "[err] unknown arg: $arg" >&2; exit 2 ;;
    esac
done

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC="$ROOT/reference/lua-5.5.0/src"
CONF="$SRC/luaconf.h"
BACKUP="$SRC/luaconf.h.compat-backup"

if [ "$SKIP_IF_PRESENT" = "1" ] && [ -x "$SRC/lua" ] && [ -x "$SRC/lua-compat-off" ]; then
    echo "Lua 5.5 reference binaries already present; skipping rebuild"
    exit 0
fi

JOBS="${JOBS:-$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 2)}"

make_target() {
    if [ -n "${LUA_REF_TARGET:-}" ]; then
        echo "$LUA_REF_TARGET"
        return
    fi

    case "$(uname -s)" in
        Darwin) echo "macosx" ;;
        Linux) echo "linux" ;;
        *) echo "posix" ;;
    esac
}

[ -f "$CONF" ] || { echo "[err] missing $CONF" >&2; exit 2; }

restore_conf() {
    if [ -f "$BACKUP" ]; then
        mv "$BACKUP" "$CONF"
    fi
}
trap restore_conf EXIT

TARGET="$(make_target)"

make -C "$SRC" clean
cp "$CONF" "$BACKUP"
LC_ALL=C perl -0pi -e 's/\n#define LUA_COMPAT_GLOBAL\n/\n#undef LUA_COMPAT_GLOBAL\n/' "$CONF"

make -C "$SRC" -j"$JOBS" "$TARGET"
cp "$SRC/lua" "$SRC/lua-compat-off"

restore_conf
trap - EXIT

make -C "$SRC" clean
make -C "$SRC" -j"$JOBS" "$TARGET"
