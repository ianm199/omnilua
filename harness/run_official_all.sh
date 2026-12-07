#!/usr/bin/env bash
# run_official_all.sh [--version 5.4] [--tests-dir DIR] [--skip a,b] [--jobs N]
#
# Runs a versioned official Lua test tree through the lua-rs binary and reports
# per-test PASS / FAIL / TIMEOUT plus a final summary line.

set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

usage() {
    echo "usage: $0 [--version 5.1|5.2|5.3|5.4|5.5] [--tests-dir DIR] [--skip a,b] [--jobs N]" >&2
}

normalize_version() {
    case "$1" in
        51) echo "5.1" ;;
        52) echo "5.2" ;;
        53) echo "5.3" ;;
        54) echo "5.4" ;;
        55) echo "5.5" ;;
        5.1|5.2|5.3|5.4|5.5) echo "$1" ;;
        *) echo "$1" ;;
    esac
}

default_tests_dir() {
    case "$1" in
        5.5) echo "$ROOT/reference/lua-5.5.0-tests" ;;
        5.4)
            if [ -d "$ROOT/reference/lua-c/testes" ]; then
                echo "$ROOT/reference/lua-c/testes"
            else
                echo "$ROOT/reference/lua-5.4.7-tests"
            fi
            ;;
        5.3) echo "$ROOT/reference/lua-5.3.6-tests" ;;
        5.2) echo "$ROOT/reference/extra-tests/lua-5.2.2-tests" ;;
        5.1) echo "$ROOT/reference/extra-tests/lua5.1-tests" ;;
        *) echo "$ROOT/reference/lua-5.4.7-tests" ;;
    esac
}

TEST_TIMEOUT_S=${TEST_TIMEOUT_S:-60}
BIN="${LUA_RS_BIN:-$ROOT/target/debug/omnilua}"
VERSION="${OMNILUA_VERSION:-5.4}"
TESTES_DIR=""
SKIP_LIST=""
JOBS="${LUA_RS_JOBS:-$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)}"

while [ $# -gt 0 ]; do
    case "$1" in
        --version)
            [ $# -ge 2 ] || { usage; exit 2; }
            VERSION="$2"
            shift 2
            ;;
        --tests-dir|--test-dir)
            [ $# -ge 2 ] || { usage; exit 2; }
            TESTES_DIR="$2"
            shift 2
            ;;
        --skip)
            [ $# -ge 2 ] || { usage; exit 2; }
            SKIP_LIST="$2"
            shift 2
            ;;
        --jobs|-j)
            [ $# -ge 2 ] || { usage; exit 2; }
            JOBS="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        --)
            shift
            break
            ;;
        -*)
            echo "[err] unknown option: $1" >&2
            usage
            exit 2
            ;;
        *)
            echo "[err] unexpected argument: $1" >&2
            usage
            exit 2
            ;;
    esac
done

VERSION="$(normalize_version "$VERSION")"
if [ -z "$TESTES_DIR" ]; then
    TESTES_DIR="$(default_tests_dir "$VERSION")"
fi

if [ ! -x "$BIN" ]; then
    echo "[err] lua-rs binary not built at $BIN" >&2
    exit 2
fi

if [ ! -d "$TESTES_DIR" ]; then
    echo "[err] tests dir not found: $TESTES_DIR" >&2
    exit 2
fi

TESTES_DIR="$(cd "$TESTES_DIR" && pwd)"

OUT_ROOT="${LUA_RS_OFFICIAL_OUT_DIR:-$ROOT/harness/impl/official}"
if [ "$VERSION" = "5.4" ]; then
    OUT_DIR="$OUT_ROOT"
else
    OUT_DIR="$OUT_ROOT/$VERSION"
fi
TSV="$OUT_DIR/run_all.tsv"
RES_DIR="$OUT_DIR/.res"
WORK_ROOT="$OUT_DIR/.work"
mkdir -p "$OUT_DIR" "$RES_DIR" "$WORK_ROOT"
rm -rf "${RES_DIR:?}"/* "${WORK_ROOT:?}"/*
: > "$TSV"

cleanup_work() {
    rm -rf "$WORK_ROOT" "$RES_DIR" 2>/dev/null || true
}
trap cleanup_work EXIT

PREAMBLE_EXPR="_soft=true; _port=true; _nomsg=true; _U=false; arg=arg or {}; _G=_G or _ENV; if _VERSION==nil then _VERSION=\"Lua $VERSION\" end"

export LUA_PATH="$TESTES_DIR/?.lua;$TESTES_DIR/?/init.lua;./?.lua;./?/init.lua"
export LUA_RS_VERBOSE=1
export OMNILUA_VERSION="$VERSION"

is_skipped() {
    [ -n "$SKIP_LIST" ] && case ",$SKIP_LIST," in
        *,"$1",*) return 0 ;;
    esac
    return 1
}

run_one_test() {
    local test_file="$1"
    local base
    base=$(basename "$test_file" .lua)

    local wrap="$OUT_DIR/$base.wrap.lua"
    local outfile="$OUT_DIR/$base.out"
    local resfile="$RES_DIR/$base.tsv"
    {
        printf '%s\n' "$PREAMBLE_EXPR"
        printf 'dofile([[%s]])\n' "$test_file"
    } > "$wrap"

    local run_cwd
    case "$base" in
        all)
            run_cwd="$TESTES_DIR"
            ;;
        *)
            run_cwd="$WORK_ROOT/$base"
            mkdir -p "$run_cwd"
            ;;
    esac

    local rc=0
    if command -v gtimeout >/dev/null 2>&1; then
        ( cd "$run_cwd" && gtimeout --signal=KILL "$TEST_TIMEOUT_S" "$BIN" "$wrap" > "$outfile" 2>&1 )
        rc=$?
    elif command -v timeout >/dev/null 2>&1; then
        ( cd "$run_cwd" && timeout --signal=KILL "$TEST_TIMEOUT_S" "$BIN" "$wrap" > "$outfile" 2>&1 )
        rc=$?
    else
        ( cd "$run_cwd" && "$BIN" "$wrap" > "$outfile" 2>&1 ) &
        local pid=$!
        ( sleep "$TEST_TIMEOUT_S" && kill -9 "$pid" 2>/dev/null ) &
        local wpid=$!
        wait "$pid" 2>/dev/null
        rc=$?
        kill "$wpid" 2>/dev/null
        wait "$wpid" 2>/dev/null || true
    fi

    if [ "$rc" = "137" ] || [ "$rc" = "124" ]; then
        printf '%s\tTIMEOUT\t-\n' "$base" > "$resfile"
        return 0
    fi

    if [ "$rc" = "0" ] \
        && ! grep -qE "not yet implemented|panicked at|^\[err\]|pcall_k failed" "$outfile"; then
        printf '%s\tPASS\t-\n' "$base" > "$resfile"
    else
        local msg
        msg=$(grep -E "pcall_k failed|panicked at|not yet implemented|^\[err\]|stack overflow|assertion failed|syntax error|attempt to " "$outfile" | head -1)
        if [ -z "$msg" ]; then
            msg=$(awk 'NF { print; exit }' "$outfile")
        fi
        msg=$(printf '%s' "$msg" | sed -E "s#$ROOT/##g; s#.*target/debug/omnilua: #omnilua: #" | tr '\t\r\n' '   ' | cut -c1-140)
        printf '%s\tFAIL\t%s\n' "$base" "$msg" > "$resfile"
    fi
}

declare -a TESTS=()
for test_file in "$TESTES_DIR"/*.lua; do
    [ -e "$test_file" ] || continue
    base=$(basename "$test_file" .lua)
    case "$base" in _*) continue ;; esac
    if is_skipped "$base"; then
        continue
    fi
    TESTS+=("$test_file")
done

if [ "${JOBS:-1}" -le 1 ]; then
    for test_file in "${TESTS[@]}"; do
        run_one_test "$test_file"
    done
else
    active=0
    for test_file in "${TESTS[@]}"; do
        run_one_test "$test_file" &
        active=$((active + 1))
        if [ "$active" -ge "$JOBS" ]; then
            wait -n 2>/dev/null || wait
            active=$((active - 1))
        fi
    done
    wait
fi

pass=0; fail=0; timeout=0
declare -a FAILED=()

for test_file in "${TESTS[@]}"; do
    base=$(basename "$test_file" .lua)
    resfile="$RES_DIR/$base.tsv"
    if [ ! -f "$resfile" ]; then
        fail=$((fail + 1))
        FAILED+=("$base")
        printf "  %-20s FAIL  missing result\n" "$base"
        printf '%s\tFAIL\tmissing result\n' "$base" >> "$TSV"
        continue
    fi
    IFS=$'\t' read -r _name status msg < "$resfile"
    printf '%s\t%s\t%s\n' "$base" "$status" "$msg" >> "$TSV"
    case "$status" in
        PASS)
            pass=$((pass + 1))
            printf "  %-20s PASS\n" "$base"
            ;;
        TIMEOUT)
            timeout=$((timeout + 1))
            FAILED+=("$base")
            printf "  %-20s TIMEOUT (%ds)\n" "$base" "$TEST_TIMEOUT_S"
            ;;
        *)
            fail=$((fail + 1))
            FAILED+=("$base")
            printf "  %-20s FAIL  %s\n" "$base" "$msg"
            ;;
    esac
done

total=$((pass+fail+timeout))
if [ "$total" -gt 0 ]; then
    pass_pct=$(( pass*100/total ))
else
    pass_pct=0
fi

echo ""
echo "=========================================="
printf "  Version: %s\n" "$VERSION"
printf "  Total:   %3d official tests\n" "$total"
printf "  Pass:    %3d  (%3d%%)\n" "$pass" "$pass_pct"
printf "  Fail:    %3d\n" "$fail"
printf "  Timeout: %3d\n" "$timeout"
echo "  TSV:     $TSV"
echo "=========================================="

if [ "$total" -eq 0 ] || [ "$fail" -gt 0 ] || [ "$timeout" -gt 0 ]; then
    exit 1
fi
exit 0
