#!/usr/bin/env bash
# check_vm_hygiene.sh — deterministic VM codegen and GC pacing checks on the
# release binary. Runs without hardware PMU counters so results are repeatable
# on shared CI runners.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${LUA_RS_BIN:-$ROOT/target/release/omnilua}"
MAX_BYTES="${VM_EXECUTE_MAX_BYTES:-120000}"

if [ ! -x "$BIN" ]; then
    echo "[err] release binary not found at $BIN" >&2
    exit 2
fi

if command -v nm >/dev/null 2>&1; then
    exec_hex="$(nm -S --demangle "$BIN" | awk '!found && $4 == "lua_vm::vm::execute" { val = $2; found = 1 } END { print val }')"
    if [ -n "$exec_hex" ]; then
        exec_bytes=$((16#$exec_hex))
        echo "vm::execute size: ${exec_bytes} bytes (ceiling: ${MAX_BYTES} bytes)"
        if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
            printf '### VM hygiene\n- `lua_vm::vm::execute` size: **%d bytes** (ceiling: %d bytes)\n' \
                "$exec_bytes" "$MAX_BYTES" >> "$GITHUB_STEP_SUMMARY"
        fi
        if [ "$exec_bytes" -gt "$MAX_BYTES" ]; then
            echo "[fail] lua_vm::vm::execute (${exec_bytes} B) exceeded ceiling (${MAX_BYTES} B)" >&2
            echo "       Check for accidental inlining of allocation or slow paths into vm::execute." >&2
            exit 1
        fi
    else
        echo "[warn] lua_vm::vm::execute symbol not found (stripped binary?); skipping size check"
    fi
else
    echo "[warn] nm not available; skipping vm::execute size check"
fi

# Verify GC pacing keeps heap memory bounded across 50,000 short-lived tables
# in both incremental and generational modes.
"$BIN" -e '
for _, mode in ipairs({"incremental", "generational"}) do
  collectgarbage(mode)
  collectgarbage("collect")
  local base = collectgarbage("count")
  local peak = base
  for i = 1, 50000 do
    local t = { a = i, b = i + 1, c = i + 2 }
    if (i % 5000) == 0 then
      local cur = collectgarbage("count")
      if cur > peak then peak = cur end
    end
  end
  collectgarbage("collect")
  local after = collectgarbage("count")
  assert(peak < base + 32768, string.format("%s peak KB too high: %.1f (base %.1f)", mode, peak, base))
  assert(after < base + 512, string.format("%s retained KB too high: %.1f (base %.1f)", mode, after, base))
  print(string.format("gc-pacing (%s): base=%.1fKB peak=%.1fKB after=%.1fKB PASS", mode, base, peak, after))
end
'
