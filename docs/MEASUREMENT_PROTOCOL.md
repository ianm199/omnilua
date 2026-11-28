# Measurement protocol — how a perf claim becomes true here

A perf change without this protocol is **unverified**, the same way a behavior
change without the oracle is unverified. This document codifies the protocol
that ran the 2026-06-11 burndown (`docs/ISSUE_BURNDOWN_SPEC.md` — read its
verdict entries as worked examples). It exists because this rig (macOS/arm64,
Apple M3 Max) cannot attribute small wall-time deltas, and because subagents
will rationalize noise into wins unless the success bar is mechanical.

## The model: wall = instructions × CPI

Every win belongs to one of three classes, and each class has a different
arbiter. Classify the packet BEFORE measuring, because the classes read
opposite signatures as success:

| Win class | What moved | Signature | Arbiter |
|---|---|---|---|
| Instruction removal (fast paths, dead work) | fewer retired instructions | Ir DOWN on the target | `instr-count.sh` (deterministic callgrind) |
| CPI / branch (deleted mispredicting branches, layout) | same instructions, fewer stalls | Ir FLAT, wall down, Bcm down | `instr-count.sh --branch-sim` (Bc/Bcm) |
| Latency scaffolding (locks, allocator round-trips) | same instructions, less wait | Ir FLAT, wall down a lot | wall + a removed-work argument (enumerate the lock/alloc ops deleted) |

Worked examples from the burndown: T2-D was an instruction-removal hypothesis
killed by Ir going UP (+0.22%) — the assumed clone overhead didn't exist
(`GcRef`/`LuaValue` are `Copy`). T2-C2 was a branch win: targets −8.6%/−4.4%
wall with Ir exactly flat. T2-B2 was a latency win: pingpong −32% wall, Ir
−0.012% — four global hook-lock ops and 3-4 allocations per resume deleted.

## The wall protocol (when you must measure wall at all)

1. **Freeze the baseline**: build a release binary from origin/main BEFORE any
   edits, copy it out of `target/` (e.g. `/tmp/lua-rs-<packet>-base`), record
   its build sha. Same-source rebuilds are valid baselines (verified
   2026-06-11: frozen vs fresh-rebuilt baseline gave identical ratios).
2. **Interleave**: alternate base/candidate within each round, never
   back-to-back blocks. Sub-0.5s workloads run as 8-loop aggregates under
   `/usr/bin/time -p`. ≥4 rounds; judge the min-ratio.
3. **Quiet machine for final numbers.** Implementation agents may report
   provisional interleaved numbers under load; every number that enters a PR
   body or a spec checklist is re-measured quiet by the supervisor.
4. **Revert validation** for any surprising result: revert the change, rebuild
   from clean, confirm the ratio returns to ~1.0. This is what proved T2-C's
   regressions were real and not drift.

## Noise floors (this rig — re-derive if the host changes)

- Measurement floor: **±1%** (base-vs-base interleaved min-ratio spread).
- Code-layout floor: **±2-3%**, occasionally far worse — a call-free compute
  control once moved **12% wall** from a whole-crate layout shift (Ir +0.55%).
  Corollary: **any sub-5% wall claim needs a second axis** (Ir or Bcm), and a
  moving control invalidates per-target wall attribution for that build pair.
- Ir floor: ~single-digit counts per billion — effectively exact.
- PGO is worth ~0.1-0.2 of wall ratio overall (stock 1.58 / PGO 1.38 at
  v0.0.33). Never compare a stock number against a PGO number as if same-build.
- Trust `_long` workloads; sub-100ms rows are startup-dominated. The matrix's
  `repeat` column shows the auto-calibration.

## Rules that exist because they were violated once

- **Profiles are evidence about ONE commit.** A packet was specced (T2-B) off
  a profile predating a fix already on main, and came back wall-neutral.
  Check the profile's build sha against current main before speccing; if it
  doesn't match, re-profile.
- **Drop-if-neutral.** A neutral result is reported as neutral and the code is
  reverted — honest negatives are deliverables and get recorded in the spec's
  verdict ledger. Do not keep changes "because they should help."
- **Bench host is exclusive**: one measurement process at a time across all
  repos on this machine (see `../AGENT_COORDINATION_BOARD.md`). Parallel cert
  generation and parallel benches both fabricate regressions.
- **Verify binary identity on every A/B — sha256 both sides.** Two same-day
  near-misses (2026-07-13): the instr-count cache volume silently reused
  side A's binary for side B (cargo mtime fingerprinting vs fresh-checkout
  timestamps — would have fabricated a flat verdict; instr-count.sh now
  force-invalidates and stamps `rs_bin_sha256` into the TSV), and a manual
  RSS A/B resolved a relative binary path inside the B worktree and measured
  B-vs-B. Absolute paths, distinct hashes printed, or the numbers are void.
- **A headline compares like-for-like workload sets.** The site's 1.37×
  (June) averaged tracked workloads that later left the release bench, and a
  regenerated headline at 0.7.6 would have read 1.24×. On the nine workloads
  still measured it was 1.56× in June and 1.38× at 0.7.6. `history.py` now
  averages only workloads measured at the newest commit (#346).
- **`compare_bins.sh`'s self-guard matches an agent's wrapper shell**, whose
  command line contains the script name. Check `pgrep -af compare_bins` shows
  nothing else, then set `BENCH_IGNORE_RUNNING=1`.
- **The wasm gate is part of the ladder**: `cargo check -p lua-vm --target
  wasm32-unknown-unknown` before any PR — size/layout assertions are 64-bit
  claims unless gated (`#[cfg(target_pointer_width = "64")]`), and this broke
  main's CI once (fixed in PR #153).


## The Ir arbiter's blind spot: CPI / code layout (added 2026-06-13)

Deterministic instruction count (Ir) is the arbiter for instruction-removal and
the cross-check for branch wins — but it is BLIND to CPI/code-layout effects.
A change can reduce Ir yet run SLOWER because it reshuffled codegen (i-cache,
branch alignment, type-dispatch layout). This bit us: the T5a `LuaValue`
discriminant reorder cut Ir on arithmetic rows ~2.7% but regressed their WALL
~10-15% (reverted). RULE: any change that alters codegen LAYOUT — enum-variant
reorders, struct field order, `repr`, anything that moves the discriminant or
shifts hot-path branch targets — REQUIRES a cold-machine wall A/B, not just Ir.
Ir-down is necessary but NOT sufficient for these. Pure logic changes that don't
move layout can still trust Ir.

The DUAL is equally true and just as load-bearing (added 2026-07-15, UpVal shrink
#298): an Ir-UP change can be a clean WIN when it is a data-layout shrink. The
UpVal representation shrink (`GcBox<UpVal>` 56→48, crossing the libmalloc 64→48
size class) cost **+1.9% Ir** yet was **wall-FLAT** (best-of-7 cold A/B) and
**−16.7% RSS** — the extra instructions were fully absorbed by CPI (a smaller,
better-packed object → fewer cache stalls). RULE: for a layout **shrink**, the
arbiter is **wall + RSS, not Ir**; a small Ir regression is NOT a veto — it is
expected CPI-absorbed noise, and you confirm the absorption with a cold wall A/B.
Do not let the Ir arbiter kill a wall-flat, RSS-down size-class-crossing shrink.
(Symmetric to the T5a rule above: Ir cannot bless a layout change on its own, and
it cannot condemn one either — wall settles both directions.)

## Hardware counters on Linux (Zen 5, added 2026-11-28)

What the 0.7.3–0.7.6 store-forwarding, C-call and binarytrees passes learned
with `perf` on a Ryzen 9 9950X:

- **Build with line tables.** `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only
  cargo build --release` gives `perf report --sort sym,srcline` and
  `perf annotate` without changing codegen.
- **Counters.** `cycles:u`, `instructions:u` and `ls_bad_status2.stli_other:u`
  (store-to-load forwarding failures; Intel's is `ld_blocks.store_forward`).
  Run reference C in the same command loop and compare per-iteration numbers.
- **Under load, trust counts, not time.** Instruction and failure counts held
  steady at load averages of 20–60; cycles and wall did not. Take wall only
  with load under ~4, and use `perf stat -r` minima for cycles.
- **Sampled shares are time, not instructions.** Samples skid by tens of
  instructions and pile onto the instruction after a long stall, even for
  `instructions:u`. A function's sampled share therefore overstates the
  instructions it retires. Exact per-function instructions need callgrind
  (`instr-count.sh`); IBS would give precise addresses but needs
  system-wide `perf` (`perf_event_paranoid` ≤ 0).
- **Find stalls by width, then confirm by experiment.** Disassemble the hot
  region and look for a wide load of a location just written with narrower
  stores. On Zen 5 a 16-byte load from two 8-byte stores fails, and so does an
  8-byte load from a 4-byte store; two 8-byte loads forward from one 16-byte
  store. Then change one site and re-count; several obvious-looking sites
  this month were wrong.
- **Micro-probes beat profiles for attribution.** A 10M-iteration loop around
  one construct, in variants (`f(t)` for several C functions; `{}`,
  `{value=i}`, `{left=i,right=i,value=i}`), measured per iteration against C,
  isolates a cost the profile smears. The probes used are kept under
  `harness/bench/probes/` when they become regression rows.
- **Small deltas in `vm::execute` are layout noise.** Unrelated edits move the
  dispatch loop by about ±10 instructions per iteration. Per-call deltas
  below that are not evidence. Forwarding-failure counts can be bimodal run to
  run (method_calls read 3M or 15–18M on both binaries), so compare
  distributions, not single runs.

## Tool index

- `harness/bench/instr-count.sh` — deterministic Ir (callgrind, container);
  `--branch-sim` adds Bc/Bcm (the CPI arbiter).
- `harness/bench/compare.sh --runs 5` — the ratio matrix vs reference C;
  ledger rows are committed at milestones.
- `harness/bench/heap-diff.sh` — alloc-count / bytes-per-block delta between
  two commits for one workload (RSS packets).
- `cargo run -p lua-vm --example value_layout` / `value-layout.sh` — struct
  byte sizes vs C's (`table-bytes.sh` for per-shape heap detail).
- `harness/bench/profile-hotspots.sh` + `vm-execute-attribution.py` — sampled
  hotspots and per-opcode-region attribution inside `vm::execute` (see script
  header for the agent-harness caveat/fallback).
- `harness/canaries/gc/run_canaries.sh`, `LUA_RS_GC_QUARANTINE=1`,
  `harness/asan-stress.sh` — the correctness battery; required whenever a perf
  change touches GC, barriers, stack rooting, or sweep paths.

## When to stop

The project parity threshold is wall ≤ 1.5×; the matrix crossed it on
2026-06-11 (overall 1.47 stock). Past that line, tail-row wall work competes
against RSS work and strategic work and usually loses — get the safety-tax
ablation number (`docs/archive/PERF_SPRINT_2_GOAL.md` §T4) before sponsoring any
further wall packet, because it bounds what the remaining tail can ever yield.
