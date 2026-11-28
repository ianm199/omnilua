# lua-rs Performance Model and Agent Handoff

This is the current "start here" document for performance agents. It connects
the high-level performance principles, benchmark tools, current evidence, known
gaps, and packet candidates into one operating model.

Read this alongside:

- `docs/PERF_PUSH_SPEC.md` for the active 2026-06 work plan (phases P0–P7).
- `docs/PERFORMANCE_PRINCIPLES.md` for the rules and packet discipline.
- `docs/MATCHING_C_PERFORMANCE.md` for the longer research journal.
- `harness/bench/README.md` for exact benchmark/profiler usage.
- `harness/rejected-experiments.jsonl` before forming any packet that touches
  a previously tried mechanism.

## Current Position

**2026-11-26** — stock matrix at `59f71189` (v0.7.2) on an AMD Ryzen 9
9950X (Zen 5, Linux). Artifact: `20261126T215333Z-59f71189-compare.tsv`
(not ledgered). The overall ratio is **1.84x** C Lua 5.4.7.

- The June snapshots below ran on an Apple M3 Max. Do not compare their
  ratios with this one directly.
- A same-machine A/B of the June binary against the tip
  (`20261126T220015Z-59f71189-bin-ab.tsv`) shows most of the move from 1.54x
  is the platform. Five rows did regress since June: string_ops +19%,
  metatable_index_chain +9%, call_return_shapes +8%, table_setfield_same +5%,
  method_calls +4%.
- The worst rows are table_seti_same 3.30x, metatable_index_chain 3.06x,
  table_setfield_same 2.86x and table_settable_string_key 2.74x. On Zen 5
  their extra cost is store-to-load forwarding stalls. See "Store-to-load
  forwarding stalls" below.

**2026-06-10 PM** — full stock + PGO matrices at `c1dfdc1` (artifacts
`20260610T143508Z-c1dfdc1-compare.tsv` stock,
`20260610T144112Z-c1dfdc1-compare.tsv` `variant=pgo`, both ledgered).
These INCLUDE the whole 06-09/10 packet wave: C-shaped stringtable,
coroutine pools, FORLOOP register window, full codegen parity
(unary folds, float-immediate compares, RK stores, NOT peephole), the
GC mark-buffer pool, and fat LTO (now the stock release profile).
Overall: **stock 1.54x, PGO 1.43x**:

| workload | stock | PGO | | workload | stock | PGO |
|---|---:|---:|---|---|---:|---:|
| method_calls | 1.80 | 2.14 | | varargs_spread | 1.68 | 1.63 |
| coroutine_pingpong | 2.02 | 2.12 | | call_return_shapes | 1.64 | 1.61 |
| global_settabup_same | 2.00 | 2.10 | | json_roundtrip | 1.84 | 1.50 |
| table_seti_same | 1.87 | 2.10 | | fibonacci | 1.64 | 1.47 |
| binarytrees | 2.17 | 2.05 | | string_format_mixed | 1.62 | 1.45 |
| table_setfield_same | 2.08 | 1.98 | | compare_immediates | 1.70 | 1.41 |
| concat_chain | 1.96 | 1.82 | | mandelbrot / _long | 1.47 | 1.41 |
| table_settable_string_key | 1.63 | 1.80 | | metatable_index_chain | 1.43 | 1.38 |
| gc_pressure | 1.98 | 1.78 | | loop_variants | 1.70 | 1.37 |
| bitwise_mixed | 1.85 | 1.73 | | string_ops | 1.46 | 1.26 |
| closure_ops | 1.69 | 1.69 | | string_ops_long | 1.28 | 1.11 |
| numeric_mixed | 1.83 | 1.65 | | sort_seeded | 1.52 | 1.02 |
| pcall_error | 1.77 | 1.63 | | table_hash_pressure | 0.93 | 0.82 |
| table_ops / _long | 0.43 | 0.42 | | | | |

Reading rules for this table:

- **Stock improved 1.65x -> 1.54x in one day** from the packet wave plus
  fat LTO; per-row examples vs the prior snapshot: method_calls
  2.35 -> 1.80, table_setfield 2.40 -> 2.08, mandelbrot 1.69 -> 1.47,
  call_return_shapes 2.11 -> 1.64. (Cross-snapshot stock drift caveat
  still applies to small deltas; these are large and packet-backed.)
- **PGO's margin narrowed and is now MIXED per-row**: overall still -7%
  vs stock (1.54 -> 1.43), but it REGRESSES eight rows vs stock
  (method_calls 1.80 -> 2.14, table_seti 1.87 -> 2.10,
  coroutine_pingpong, global_settabup, table_settable_string_key...).
  Last night PGO beat stock on every row; the difference is fat LTO in
  the base (stock captured much of PGO's layout win) plus a training
  set that predates the codegen-parity packets. Follow-up: retrain the
  pinned training set and re-evaluate per-row; if the setter-row
  regressions persist, consider per-row variant selection or accept the
  overall win.
- **Stock cross-snapshot comparisons remain unreliable for small
  deltas** (layout drift, proven by recounts). Judge packets by gated
  interleaved A/Bs and recounts; judge releases by full-matrix runs
  like this one.
- RSS is DECOMPOSED (W2.3): allocation counts at parity with C; objects
  ~3x bigger. See "RSS decomposition" under Current Findings; the table
  representation diet (candidate 9) is the lever.

### Prior snapshot — re-baselined 2026-06-09 (P1.6)

**Re-baselined 2026-06-09** (P1.6): Apple M3 Max, commit `87ef21f`, the first
scorecard with enforced >=0.5 s samples, interleaved pairs, and repeat
calibration (artifact `20260609T203851Z-87ef21f-compare.tsv`, ledgered).
Overall wall ratio **1.51x**. Sorted by median pair ratio:

P6 expansion rows (artifact `20260609T205627Z-933d82e-compare.tsv`, same
host/method) are merged below and marked NEW — the previously unmeasured
paths hid the two tallest poles on the board:

| workload | wall ratio | median | note |
|---|---:|---:|---|
| concat_chain | 2.54 | 2.54 | NEW tallest pole: short multi-operand `..` chains |
| coroutine_pingpong | 2.53 | 2.53 | NEW: resume/yield switch cost |
| table_setfield_same | 2.35 | 2.37 | existing short-string SETFIELD |
| global_settabup_same | 2.33 | 2.33 | _ENV SETTABUP write path |
| method_calls | 2.06 | 2.27 | NEW: OP_SELF `obj:method()` dispatch |
| binarytrees | 2.05 | 2.15 | GC family; RSS 4.5x |
| gc_pressure | 2.04 | 2.02 | GC family |
| json_roundtrip | 2.02 | 2.00 | NEW: pure-Lua macro bench — the "real program" number |
| table_seti_same | 1.95 | 1.97 | integer SETI existing slot |
| string_format_mixed | 1.90 | 1.89 | NEW |
| pcall_error | 1.90 | 1.90 | NEW: throw/unwind; RSS 2.3x |
| call_return_shapes | 1.86 | 1.90 | frame setup / return re-entry |
| closure_ops | 1.85 | 1.91 | upvalues; RSS 5.1x |
| table_settable_string_key | 1.83 | 1.84 | |
| varargs_spread | 1.77 | 1.74 | NEW |
| numeric_mixed | 1.77 | 1.71 | |
| bitwise_mixed | 1.71 | 1.70 | |
| string_ops | 1.69 | 1.69 | old "1.00x" row was startup quantization |
| sort_seeded | 1.68 | 1.72 | NEW |
| loop_variants | 1.65 | 1.65 | |
| fibonacci | 1.58 | 1.62 | |
| mandelbrot / _long | 1.53 | 1.53 | |
| metatable_index_chain | 1.52 | 1.50 | NEW: `__index` chain reads healthier than feared |
| compare_immediates | 1.48 | 1.49 | improved by 2026-06-09 packets |
| string_ops_long | 1.47 | 1.46 | |
| table_field_index | 1.19 | 1.14 | |
| table_hash_pressure | 1.07 | 1.02 | at parity |
| table_ops_long | 0.43 | 0.43 | stdlib-divergence row, not VM parity |
| table_ops | — | — | livelock FIXED 2026-06-09 (missing key barrier, ltable.c:717 parity); row re-baselines next compare.sh run |
| startup_empty | — | — | absolute startup constant only; excluded from ratios/ledger |

All ratios above are STOCK builds. The measured PGO lever (see Build-config
experiments) sits on top: estimated overall ~1.51x -> ~1.34x once shipped.
Note the PGO training set predates the NEW rows — the ship packet must
retrain on the expanded matrix.

RSS is now a first-class problem: `binarytrees` 4.5x and `closure_ops` 5.1x
memory ratios are unexplained pending the allocation-parity probe (spec P2.6).

The pre-re-baseline framing below is retained for history; its absolute
numbers came from 50-70 ms samples and ephemeral Linux CI hardware:

As of `v0.0.32` / commit `169b868` on the Linux release runner, the largest
reference-Lua gaps are not broad "table performance" or broad "Rust is slow"
claims. They are specific bytecode and representation shapes:

| Workload | Linux release ratio | Main bottleneck class |
|---|---:|---|
| `table_seti_same` | 3.40x | `SETI` existing integer writes + loop/dispatch |
| `table_setfield_same` | 3.33x | `SETFIELD` existing short-string writes |
| `global_settabup_same` | 3.14x | `_ENV`/global `SETTABUP`, upvalue + table write |
| `table_settable_string_key` | 2.86x | `SETTABLE` string-key writes |
| `closure_ops` | 2.76x | closure calls + upvalue traffic |
| `call_return_shapes` | 2.72x | call frame setup + return re-entry |
| `gc_pressure` | 2.67x | allocation/collector cadence |
| `binarytrees` | 2.61x | allocation + GC + traversal |
| `fibonacci` | 2.40x | call/return + upvalues + dispatch |

Local Apple M3 Max telemetry after the release dashboard commit
`1dee1e5` showed the same shape but different absolute ratios:

- artifact: `harness/bench/results/20260609T163417Z-1dee1e5-bin-ab.tsv`
- `global_settabup_same`: 2.667x
- `table_setfield_same`: 2.333x
- `table_seti_same`: 2.200x
- `table_settable_string_key`: 2.000x
- `call_return_shapes`: 2.045x
- `binarytrees`: 2.093x
- `closure_ops`: 1.941x
- `numeric_mixed`: 1.808x
- `table_ops_long`: 0.430x, faster than reference in that aggregate shape

Important reading: aggregate table workloads are not the problem anymore.
Specific existing-key setter opcodes are.

### Measurement caveats on the table above (2026-06-09 audit)

- **The Linux column comes from ephemeral `ubuntu-latest` runners**
  (`release.yml`); hardware varies per release, so cross-release Linux
  trends conflate instance drift with code drift. Treat Linux CI ratios as
  smoke. The pinned Apple M3 Max host is the wall-clock trend instrument.
- **The top setter rows were measured on 0.05–0.07 s samples** at
  centisecond timer resolution with process startup included
  (`20260609T163417Z` artifact: `table_seti_same` C wall 0.05 s,
  `gc_pressure` 0.02 s). The tall-pole *ranking* is provisional until the
  re-baseline at enforced ≥0.5 s samples (PERF_PUSH_SPEC P1.3/P1.6).
- **`table_ops_long` at 0.430x is not a VM-parity number.** We appear to be
  2.3x faster than C there because stdlib shift loops diverge from C's
  per-element API layering (pending confirmation). Label it a stdlib row;
  do not average it with VM rows or let it mask VM regressions.

## Post-idiomatization gap decomposition — safety tax vs representation (2026-06-14)

> **Corrections (2026-11-26).** Three explanations in this section and the next
> are wrong. The measured ratios in the table still hold.
>
> - C Lua 5.4's `TValue` is 16 B: an 8 B `Value` union plus a `tt_` tag byte,
>   padded. C Lua does not NaN-box. `LuaValue` at 16 B already matches it, as
>   `MATCHING_C_PERFORMANCE.md` and `harness/bench/value-layout.sh` say.
>   So axis (C)'s "value representation" bullet does not explain the 2.3x.
> - `Gc<T>` is no longer an `Rc`. `LuaValue` became `Copy` on 2026-05-24, and
>   `Gc<T>` is a `Copy` `NonNull<GcBox<T>>` under the tracing GC. The
>   sequencing argument in the NaN-boxing section is moot.
> - The `method_calls` figure of 761 vs 6 mispredicts per M instructions comes
>   from cachegrind's `--branch-sim`, a 2-bit-counter model. On Zen 5 hardware
>   counters, branch misses are not a material part of any row's gap. The
>   computed-goto conclusion drawn from it is unsupported.
>
> The real-hardware attribution that replaces these explanations is in
> "Store-to-load forwarding stalls (2026-11-26)" below.

The most important model update since the 2026-06-02 "headline finding" in
`MATCHING_C_PERFORMANCE.md`. That finding called the gap a *Rust-idiom tax*,
"recoverable without `unsafe`," and listed bolded rows (clones-where-C-uses-
pointers, `RefCell`-on-hot-path, hot allocations, un-inlined accessors). **Those
rows have since been HARVESTED** by the #146–#185 perf sprints (e.g. pingpong
2.00→1.35×) and the Stage-2 idiomatization sweep (all 11 stdlib modules + lexer/
parser, PRs #192–#209) was measured **performance-neutral** — it deliberately
left the hot `vm::execute` loop alone. So the recoverable-without-`unsafe` idiom
tax is largely **paid down**; what remains is a different axis.

**Measured hot-path Ir ratios (ours / C, cachegrind `--branch-sim`, main
`15da0f09`):**

| workload | Ir ratio | total branch-mispredicts vs C | isolates |
|---|---:|---|---|
| `fibonacci` | **2.35×** | ≈ **equal** (1110 ×2.35 ≈ 2604) | value-shuffle + int arith |
| `mandelbrot_long` | **2.39×** | ≈ equal (lower density) | float compute |
| `method_calls` | **2.34×** | ≈ **280× MORE** (761 vs 6 /M-insn) | call dispatch |
| `binarytrees` | 2.00× | slightly more | alloc / GC |
| `string_ops` (counterpoint) | **0.97×** | — | idiomatic stdlib — *fewer* than C |

The **pure compute/dispatch/call hot path is ~2.3× C's instructions**; the ~1.5×
"overall" ratio is *diluted* by string/IO/alloc workloads where idiomatic code
matches or beats C (`string_ops` at 0.97× is the proof that idiomatic ≠ slow —
the surplus lives only in the tightest inner loops).

**The 2.3× decomposes along three independent axes:**

- **(A) C-port-shape / Rust-idiom tax** — the bolded 2026-06-02 rows. Recoverable
  without `unsafe`; **largely harvested**. The "perf stopping line" was reached
  here. Stage-2 idiomatization correctly left the hot loop alone (already tuned;
  the dispatch shape already ≈ idiomatic-fast Rust; and T5a showed touching it
  regresses CPI for zero gain).
- **(B) Safety tax** — bounds checks, `GcRef`/`Rc` refcount traffic, unwind glue.
  *Extra checks on the same 16 B value.* ~5–15 % of our Ir (ablation). Removable
  only by `unsafe` (strip checks), keeping the value layout. Predictable
  instructions.
- **(C) Representation + dispatch (the unsafe/nightly axis — the DOMINANT
  residual):**
  - *Value representation:* `LuaValue` is a ~16 B safe tagged enum; C's NaN-boxed
    `TValue` is 8 B. Every value the VM moves is 2× the bytes → roughly **doubles
    the value-movement instructions** on value-shuffle-heavy hot code. This is the
    bulk of `fibonacci`/`mandelbrot`'s 2.3×. Lever: **NaN-boxing** (re-encode the
    value into an 8 B `u64`) — pays in Ir *and* cache; `unsafe`, anti-idiomatic.
  - *Dispatch:* our `match`-over-opcodes is one indirect branch; C's computed-goto
    gives each opcode its own branch the predictor learns. Lever: **computed-goto**
    (nightly/`unsafe`) — pays in CPI/wall, ~invisible in Ir.

**The evidence that pins (B)/(C) over (A)** — the branch-mispredict density:

- `fibonacci`/`mandelbrot` run 2.3× the instructions but mispredict **≈ the same
  total** as C → the surplus is **predictable padding** (bounds checks that pass,
  refcount ops, 16 B value moves) = safety + representation, **not** branchy
  bad-C-port logic. If axis (A) dominated, we'd see *more* mispredicts, not equal.
- `method_calls` mispredicts ~**280×** more than C (761 vs 6 /M-insn) → the
  computed-goto dispatch gap (C), invisible in Ir, loud in CPI/wall.
- Corroboration: the wall ratios above (`method_calls` 1.80× *wall* vs 2.34× *Ir*)
  — wall **lower** than Ir confirms the extra instructions are cheap/predictable.

**Safety tax vs NaN-boxing — the distinction (two independent `unsafe` levers):**

- *Safety tax* = extra **checks** on the **same** 16 B value. Removing it deletes
  guard instructions, keeps the layout. Small (~instruction count).
- *NaN-boxing* = a **smaller encoding** of the value (8 B vs 16 B). Removing the
  gap re-encodes the value, halving memory traffic. Large (~memory bandwidth /
  cache; mostly wall + CPI, which Ir under-counts).
- Analogy: safety tax = a guard checking your ticket at each gate (same car, extra
  work per gate); NaN-boxing = a car half the size, so twice as many fit per lane
  (same gates, less traffic).

**Verdict:** idiomatization is **exhausted as a perf lever** — axis (A) is
harvested and the hot loop's C-shape coincides with idiomatic-fast Rust. The
remaining big levers are all the `unsafe`/nightly axis: **NaN-boxing** the value
representation (the single biggest; pays in Ir + cache), **computed-goto**
dispatch (pays in CPI/wall), and the **GC pacer** rewrite. None are
idiomatization. Reproduce: `bash harness/bench/instr-count.sh --workloads
fibonacci,mandelbrot_long,method_calls --branch-sim`.

## NaN-boxing — `unsafe` scoping and sequencing (2026-06-14)

> **Correction (2026-11-26).** C's `TValue` is 16 B, so NaN-boxing would make
> omnilua's values smaller than C's. `Gc<T>`
> is no longer an `Rc`, so the `Rc` refcount burden below no longer applies.
> Keep this section for the `unsafe` scoping only.

The decomposition above names NaN-boxing the value representation as the single
biggest remaining hot-path lever (`LuaValue` 16 B → 8 B halves the per-value
memory traffic that dominates `fibonacci`/`mandelbrot`'s 2.3×). This is the
feasibility scope for it. **Headline: the *amount* of `unsafe` is small; the
*stakes* of it are the highest in the codebase.**

**Codebase facts that shape it** (`crates/lua-types/src/{value,closure,gc}.rs`):

- `LuaValue` is 10 variants: 3 immediates (`Nil`/`Bool`/`Int`/`Float`), 4
  single-`GcRef` (`Str`/`Table`/`UserData`/`Thread`), `LightUserData(*mut
  c_void)`, and `Function(LuaClosure)`. `LuaClosure` itself reduces to
  `{Lua(GcRef), C(GcRef), LightC(fn-ptr)}` — **every non-immediate variant is one
  pointer-width thing**, so they all fit a NaN payload; no fat variant forces a
  re-box.
- `GcRef<T>(Gc<T>)` and **`Gc<T>` is currently a thin newtype around `Rc<T>`**.
  This matters (see sequencing).
- The **entire core is `unsafe = 0`** (`harness/unsafe-budgets.toml`:
  lua-types/lex/parse/code/vm/stdlib all 0; only `lua-rs-runtime` = 5, all
  Miri-verified). The all-zero core is the port's headline.

**The `unsafe` surface is small + encapsulable** — one `NanBox(u64)` module with
a safe public API, ~**8–15 `unsafe` blocks** (a budget bump like `lua-types 0→~10`,
`lua-vm 0→~3`), not a sprinkle:

- the float half is **free** — `f64::{to_bits,from_bits}` are safe;
- packing a pointer: `Rc::into_raw` is **safe**; the `unsafe` is the reverse
  trip + ownership — `Rc::from_raw`, a deref-to-borrow that doesn't consume the
  refcount, `Drop` (decode → drop the owned `Rc`), `Clone` (decode → bump → re-
  encode), and the GC `Trace` impl (decode every boxed value to mark it);
- tag space: ~8 pointer-bearing variants but the 4 `GcRef<T: Trace>` collapse to
  **one "GC pointer" tag** (the heap object's header discriminates the concrete
  type at decode time), so it fits the ~3–4 tag bits a quiet-NaN payload affords.

**Why the small count understates the cost — three real burdens:**

1. **It breaks the all-zero core** — puts `unsafe` into the *value type* and the
   *hot loop*, the most load-bearing places and the exact property the project
   advertises. A philosophy decision, not just a budget line.
2. **GC-integration correctness is the real risk** — every boxed value must be
   decodable by the tracer; one wrong/missed decode is a use-after-free. The
   #189/#140 rooting bugs show how subtle value-lifetime correctness already is
   *without* an opaque encoding; NaN-boxing adds a layer the GC must see through.
3. **Miri/provenance + multi-target tax** — int↔pointer round-trips fight strict
   provenance (`expose_provenance`/`with_exposed_provenance`, permissive-
   provenance Miri runs), and **wasm32** has 32-bit pointers, so its NaN-encoding
   differs from native 64-bit — two encodings to maintain and validate to the
   project's Miri bar.

**Sequencing — the most important takeaway:** because `Gc<T>` is **currently
`Rc`**, a `NanBox` would have to hand-manage refcounts in `Drop`/`Clone` (the
leak/double-free-prone part). But the live frontier is the **generational tracing
GC** (issues #104/#113; the `gc/generational-wip`, `issue-93-gc-current` branches),
which moves `GcRef` to a traced `NonNull`. With a *tracing* GC, NaN-boxing is much
cleaner: the value no longer *owns* the pointer (the collector does), so
`NanBox::Drop` has no refcount work — it just needs to be **traceable**. So
**NaN-box after the GC rewrite settles, coupled to it — not bolted onto today's
`Rc`** (the harder version of the same work).

**No safe shortcut:** sub-16 B is unsafe-or-nothing — an `f64` has no spare
bit-patterns except NaN, so niche optimization can't shrink a tag+float+pointer
union below 16 B; the R2 diet already extracted the safe minimum (24→16 B). The
8 B requires the NaN trick, which requires the `unsafe`.

## Store-to-load forwarding stalls (2026-11-26)

Measured on a Ryzen 9 9950X (Zen 5) at `59f71189`, with `perf stat` hardware
counters. The stall counter is `ls_bad_status2.stli_other`; forwarding hits are
`ls_stlf`.

### Where the gap is on real hardware

- Instructions are 2.2–2.3x C on every interpreter-bound row. This matches the
  cachegrind Ir ratios above.
- On call and compute rows (fibonacci, method_calls, mandelbrot), omnilua's
  CPI is at or below C's. Those rows' wall ratio is their instruction ratio.
- On table and metatable rows, CPI is 1.3–1.8x C's. The extra cycles are
  store-forwarding failures:

| workload | C `stli_other` | omnilua `stli_other` |
|---|---:|---:|
| table_seti_same | 1.2K | 28.6M |
| table_setfield_same | 267K | 73.9M |
| method_calls | 1.2M | 36.5M |
| fibonacci | 60M | 271M |
| mandelbrot | about equal | about equal |

- Branch misses are not a material part of any row's gap on this machine.

### Mechanism

1. The VM writes a number into a stack slot, for example
   `window[3].val = LuaValue::Int(new_idx)` in `FORLOOP`. LLVM emits this as
   two 8-byte stores: the tag word, then the payload.
2. A following opcode reads that slot as a whole value, for example `SETI`
   through `state.get_at()`. LLVM emits the copy as one 16-byte SSE load
   (`movups`).
3. x86 cores cannot forward two narrower in-flight stores into one wider load.
   The load waits until both stores retire.
4. C never hits this. Its `setobj` copies `value_` (8 B) and `tt_` (1 B) as
   separate fields, so every load matches the width of the store that wrote
   it.

A standalone Rust benchmark of the same write-then-copy pattern confirms the
mechanism. Writing the value with one 16-byte store cut forwarding failures
from 400M to 1.9K and cycles by 6x.

### What was tried

Safe Rust cannot express the fix. Each of these was measured and dropped:

- `-C llvm-args=-x86-sfb-inspection-limit=400`, which widens LLVM's own
  store-forwarding-block avoidance pass. No change in the counter.
- A tag-first read (match the tag, then copy the payload), a layout where every
  payload is a plain 8-byte integer, and a two-field struct copied field by
  field. LLVM merged each back into one 16-byte load.

The working write is an `unsafe` helper that stores the tag and payload with
one `_mm_storeu_si128`. It needs the workspace `unsafe_code` lint relaxed from
`forbid` to `deny`, and an `unsafe` budget for `lua-types`. Three variants were
A/B'd against the tip with `compare_bins.sh`:

| variant | sites | result |
|---|---|---|
| A | all 11 direct `Int`/`Float` slot writes in `vm.rs` | cycles: table_seti_same −26%, table_setfield_same −19%, fibonacci +15% |
| B | the three `FORLOOP` writes | wall (7 pairs): table_seti_same 0.78, table_setfield_same 0.82, table_settable_string_key 0.91, metatable_index_chain 0.94, compare_immediates 0.95, pcall_error 0.93; json_roundtrip 1.04, table_ops_long 1.04; loop_variants median 1.14 and cycles +24% |
| C | the visible loop variable only (`window[3]`) | erratic: table_setfield_same +29%, table_ops_long −19% |

Variant B took table_seti_same's failures from 20.9M to 0.5M. Its A/B is
`20261126T222317Z-59f71189-bin-ab.tsv`.

### Why none of the variants ships

The VM reads a slot two ways. Whole-value copies use one 16-byte load. Typed
reads (`as_int`, match arms on `Int`) load the tag and the payload as separate
8-byte loads. Changing one writer's width moves the penalty to whichever
readers use the other width. Variant B fixed the setter rows and slowed
loop_variants. Variant C moved the penalty around unpredictably.

The guess that loop_variants' narrow reads forward poorly from a 16-byte store
was refuted. In the standalone benchmark, two 8-byte loads after one 16-byte
store forward cleanly (314K failures over 200M copies).

### The fix: split loads

C's shape works. `LuaValue::load` copies a value as two 8-byte loads in one
inline-asm block, which LLVM cannot merge. Two 8-byte loads forward from
either store shape: the tag-and-payload stores of a fresh value, or the one
16-byte store of a whole copy. It is used in `get_at`, `MOVE`, `SETUPVAL`,
`RETURN1` and the generic-for copies. It is the one `unsafe` block in
`lua-types`; Miri builds a plain copy.

Standalone benchmark, 200M write-then-copy iterations:

| writer | reader | failures | cycles |
|---|---|---:|---:|
| two 8 B stores | one 16 B load (today) | 417M | 3.44G |
| two 8 B stores | two 8 B loads, asm | 96K | 1.05G |
| one 16 B store | two 8 B loads | 314K | 0.98G |

A safe `std::hint::black_box` on the payload also blocks the merge. In the VM
it cost 15% more instructions and a net cycle loss, because it spills the
value and clobbers memory.

Interleaved A/B against `59f71189`, 9 pairs, median wall ratio (machine under
load): table_seti_same 0.66, table_setfield_same 0.75, compare_immediates
0.83, loop_variants 0.84, table_settable_string_key 0.87,
metatable_index_chain 0.88, table_field_index 0.93. Four rows that read
1.03–1.09 were inconclusive or improved at 15 pairs. The same change makes
`get_i_value` (`ipairs`, `lua_geti`) read the array slot directly when the
table has no metatable; that is part of loop_variants' gain.

A second pass split three more copies: hash-node value reads in `LuaTable`
(`get_str_value`, the generic hash lookup, `slot_value`), the `t` and `tm`
copies in `finish_get`, and the result push in `get_i_value`. Interleaved
A/B against v0.7.3, 15 pairs: metatable_index_chain 0.77, method_calls 0.85.
table_seti_same reads 1.04; its extra stalls are spread thin, the largest at
a `RefCell` borrow-flag update.

Do not split array-part reads. Splitting `get_int_value` and the array arm of
`slot_value` raised table_ops_long's forwarding failures from 20M to 1.97G
and doubled its wall time. Array elements are moved by bulk shifts
(`table.insert`, `table.remove`), whose wide stores cannot forward into an
8-byte load of either word. Hash-node values are written one at a time, so
their split reads forward.

Each new copy site follows the same rule: copy a stack slot or hash-node
value with `.load()`, and leave array-part reads as plain copies. Check the
stall counter on table_ops_long and sort_seeded after any change in
`table.rs`.

Reproduce the counters with:

```bash
perf stat -e cycles,instructions,ls_bad_status2.stli_other,ls_stlf \
  target/release/omnilua harness/bench/workloads/table_seti_same.lua
```

These are AMD event names. Intel exposes the same failure as
`ld_blocks.store_forward`. Apple Silicon is untested.

### Remaining forwarding failures after 0.7.4 (2026-11-27)

All of loop_variants' leftover failures come from its ipairs loop, at about
six per iteration. C 5.4.7 fails slightly more often on the same loop: 231M
to omnilua's 182M on a 30.7M-iteration probe. So the ipairs gap to C is
instruction count. omnilua retires 18.6G instructions to C's 9.7G and spends
3.0G cycles to C's 1.9G.

Failures per call on a 10M-call loop at 0.7.4, with C 5.4.7 in brackets:

| Callee | omnilua | C |
|---|---|---|
| empty Lua function | 3.2 | 4.0 |
| `rawlen(t)` | 4.7 | |
| `rawget(t, 2)` | 1.7 | |
| `type(t)` | 10.9 | 2.1 |

`type` was the outlier. It copied the name into a `Vec` and re-interned it
on every call. It now goes through `LuaState::intern_static_str`, a
`luaS_new`-style cache in `GlobalState.strcache` keyed on the `'static`
slice's address. That brings it to 3.5 failures and 83 cycles per call,
down from 138 (C: 60).

Event samples skid by tens of instructions on Zen 5, so `perf annotate`
lands near the stalled load rather than on it. IBS would give exact
addresses, but it needs system-wide sampling (`perf_event_paranoid` <= 0).

### The remaining gap is dispatch-loop instruction count

A numeric for loop with two arithmetic opcodes retires 207 instructions per
iteration, against C's 92. Its cycle ratio is about 2.0x, at IPC 7.2 to C's
6.5. Bounds-checked slice indexing makes up about a third of the retired
instructions, and the opcode match another 12%. `execute` keeps `pc`,
`base`, `trap` and the address of `state.stack` in stack spill slots. Every
handler reloads them, and every register access is two dependent loads plus
a length check.

Removing the bounds checks alone does not help. `get_unchecked` in
`get_at`, `set_at` and the ADD operand reads raised cycles 1.4% on the
numeric loop and 8% on an empty Lua call. The register allocator spilled
more (`unchecked-stack-access-dispatch` in
`harness/rejected-experiments.jsonl`). Closing this gap means keeping the
frame state in registers across the loop, the way C's `luaV_execute` holds
`pc`, `base` and `k` in locals. That is the "Raw pointer stack access" and
"Cached frame and upvalue pointers" work in `MATCHING_C_PERFORMANCE.md`,
done as one change.

The dispatch head itself is 23 instructions per opcode on that loop, against
about 7 in C. Five reload spilled loop state (`state`, `trap`, `pc`, and the
bytecode slice's pointer and length), two are register moves, two range-check
the opcode (`opcode()` maps 86-127 to `ExtraArg`), and one extracts the
opcode a second time. x86-64 has six callee-saved registers. C's loop carries
about seven values and its `pc` is a pointer, so nothing needs a length. Ours
carries about ten, and LLVM spills the excess at the loop header. Branch
hints and unchecked accesses only reshuffled the spills
(`cold-trace-hook-dispatch`, `unchecked-fetch-plus-unchecked-stack`).

Holding the bytecode as a local slice was the one dispatch change that helped
everywhere: 3-5 instructions per opcode. The structural fix is a load-time
bytecode verifier (jump targets, constant indices, register operands under
`maxstacksize`), then raw `pc`, `k` and register-base pointers refreshed after
anything that can grow the stack, with `ci` read from `state`.

### C function calls and stdlib bodies (2026-11-27)

`OP_CALL` only had a fast path for Lua closures. Every C function went
through the `#[cold]` `precall_slow`, which bounds-checked `call_info` five
times per call. Stdlib bodies paid more than the call itself. Argument reads
went through an out-of-line `index_to_value`, and `value_at` pushed and then
popped. `rawlen` walked integer keys from 1 instead of calling the border
search. Every `ipairs(t)` scanned the whole C-function registry, and
`lua_geti` built a boxed key for `table_get_with_tm`. All of these now take
direct paths.

### binarytrees is a GC problem (2026-11-28, #347)

binarytrees runs at 1.9x C's cycles and 1.8x its instructions on Zen 5, and
about 38% of omnilua's instructions are garbage collection: roughly 1,500 per
table allocated. C's whole marker is about 260M instructions on the same run.
The marker deduplicates every reached object through an identity `HashSet`
(`Marker::visited`), where C tests the colour bit. Every full cycle walks all
headers to reset colours, where C flips the current white. Allocation and the
young sweep cost about 630 and 360 instructions per table. Small-table probes
show the per-table gap directly: `{left=i,right=i,value=i}` costs 1,038 cycles
per iteration against C's 299, and C pays nothing for the second and third
field. The interpreter loop and table code are a minor share. Split-loading
the key in `new_key`, page faults, `NEWTABLE` sizing and the GC mode were all
checked and ruled out.

## Mental Model

**Decomposition (P2.1 rig, 2026-06-09, the most important measured fact in
this document):** `wall_ratio = Ir_ratio x CPI_ratio`, and the first
per-iteration instruction budgets show the C gap is almost pure INSTRUCTION
COUNT — our cycles-per-instruction is *better* than C's:

| workload | C Ir/iter | rs Ir/iter | Ir ratio | wall ratio | CPI factor |
|---|---:|---:|---:|---:|---:|
| concat_chain | 2,965 | 7,350 (was 8,100 pre-stringtable) | 2.48 | ~1.98 est | |
| table_seti_same | 61 | 157 | 2.57 | 1.95 | 0.76 |
| fibonacci | (totals) | | 2.32 | 1.58 | 0.68 |
| string_format_mixed | 12,286 | 20,336 | 1.66 | 1.90 | 1.14 |

Consequences: (a) we are not memory/branch-bound on these rows — we simply
execute ~2.3-2.7x more instructions, which is the recoverable-work bucket,
not a safety tax; (b) Apple-class IPC hides a third of the bloat, weaker CI
cores hide less — that is the whole Linux-vs-M3 ratio mystery; (c) packets
should now be stated as "remove ~N instructions/iteration" and verified by
recount (`instr-count.sh`). C does the entire `t[1] = i` loop iteration in
61 instructions; our extra 96 have names. (`string_format_mixed` is the
counterexample: better Ir ratio, worse CPI — formatting is the one row that
is genuinely stall-bound.)

**Differential probe budgets (2026-06-10, `harness/bench/probes/`):**
subtracting `loop_only` from a workload isolates per-opcode cost. Findings:

| component | C Ir/iter | rs Ir/iter | ratio |
|---|---:|---:|---:|
| bare FORLOOP tick | 24 | 61 (75 pre-window) | 2.54 |
| SETI on top | +37 | +82 | 2.2 |
| SETFIELD on top | +53 | +118 | 2.2 |
| CALL+RETURN+ADD on top | +191 | +425 | 2.2 |

The opcode surplus is UNIFORM (~2.2x) across families — there is no single
rotten opcode; the cost is spread across dispatch preamble, bounds checks,
borrow flags, and helper boundaries. The dispatch tick itself was the worst
outlier (3.12x) until the FORLOOP register window (`661ee2a`); its remaining
~37-instruction surplus over C needs per-function attribution (callgrind on
a >8GB-VM box) to cut further.

Two budget-reading caveats, both learned the hard way: (1) **C-side budgets
on STRING-KEY rows carry ±10% per-run noise** — C's hash seed is
per-process (address/time), so its collision chains differ per run; our
seed is fixed. Only int-key/loop/call C budgets are exact. (2) Micro-edits
inside the giant dispatch match can shift codegen of UNRELATED arms by a
few Ir (the rejected `setter-arm-direct-operand-reads` experiment) —
always recount the probe, never assume.

The remaining gap is mostly interpreter overhead, not a single algorithmic
failure. Use these buckets when classifying profiles:

- **Dispatch and trap checks.** `vm::execute` source-line attribution often
  shows `DISPATCH_FETCH`, `UNKNOWN_INLINED`, and hook/trap-adjacent lines. Treat
  broad dispatch edits as high risk because small code-layout changes can move
  unrelated workloads. Structural note: C's `trap` serves two masters — hooks
  *and* stack-reallocation pointer revalidation (`lvm.c:1139` "stack
  reallocation or hooks?", `ldo.c:193`). The Rust stack is index-based, so the
  realloc half does not apply here; some per-`CallInfo` trap reads exist only
  as C-pointer-machinery mimicry. Trap packets should ask "which re-reads
  serve a purpose we actually have" before guarding individual sites.
- **Call frame setup and return re-entry.** Recursive and closure-heavy
  workloads show time in `OP_CALL`, `FRAME_SETUP`, `OP_RETURN1`, and the ret
  label that restores the previous `CallInfo`.
- **Upvalue access.** `_ENV` globals and closure workloads pay `upvalue_get`
  costs. The current implementation already has a same-thread open-upvalue fast
  path; remaining cost is still visible in profiles.
- **Existing-key table writes.** The newest table setter workloads are
  measuring repeated writes to already-present keys. These should avoid generic
  insertion/rehash and metamethod work when the VM has already proved a plain
  table/no-metatable path.
- **Representation and borrow boundaries.** Look for `RefCell` borrows, helper
  calls that C-Lua expresses as macros, and type-erased helpers where the VM
  already knows the concrete type. Note `LuaValue` and `GcRef` are `Copy`
  (16-byte memcpys, no refcount) — copies are essentially free; the cost is
  borrow-flag traffic and miss-path value round-trips, not clones.
- **GC and allocation.** Use GC counters and allocation-oriented profiles before
  assuming a VM opcode is the bottleneck in allocation-heavy workloads.

## Tooling Map

Use the cheapest tool that answers the question. Do not run multiple
performance agents on the same host.

| Question | Tool | Output |
|---|---|---|
| Is correctness still valid? | `cargo test ...`, `make conformance`, `make conformance-55` | test/conformance output |
| How does current lua-rs compare to C-Lua? | `bash harness/bench/compare.sh` | `harness/bench/results/*-compare.{tsv,json}`, ledger rows |
| Did one local packet improve vs a saved lua-rs binary? | `bash harness/bench/compare_bins.sh --a /tmp/base --b target/release/lua-rs` | `harness/bench/results/*-bin-ab.{tsv,json}` |
| Is a short workload too noisy? | `compare_bins.sh --repeat-each N` | longer per-sample wall time |
| What host profilers are available? | `bash harness/bench/profile-inventory.sh` | inventory text |
| Where is wall time inside `vm::execute`? | `bash harness/bench/profile-hotspots.sh workload seconds` | `harness/bench/profiles/*/summary.txt`, `vm-execute.txt` |
| Which opcodes execute most often? | `bash harness/bench/opcode-profile.sh workload` | `harness/bench/profiles/opcode-profile/*/opcodes.tsv` |
| Is GC cadence the problem? | `bash harness/bench/gc-profile.sh workload` | `gc.tsv`, `gc-delta.tsv`, `gc-rates.tsv` |
| Is layout itself a limit? | `bash harness/bench/value-layout.sh` | value/frame/object size rows |
| Where do allocations come from? | `cargo build --release -p lua-cli --features dhat-heap`, run workload | dhat heap profile (counts/bytes/stacks) |
| Is the allocator a factor? | A/B a `--features fast-alloc` (mimalloc) build via `compare_bins.sh` | bin-ab artifacts |
| Is a small wall delta real work or layout luck? | `bash harness/bench/instr-count.sh --workloads w1,w2` | deterministic Ir + per-iteration budgets (`results/*-instr*.tsv`) |
| What does one opcode cost in isolation? | instr-count over `harness/bench/probes/` pairs (e.g. `loop_only` vs a setter row) | differential Ir/iter for both binaries |
| Did codegen diverge from luac? | `make bytecode-parity` | per-workload mnemonic diff vs `luac -l -l`; allowlist only shrinks |
| Is the PGO build still healthy? | `make perf-pgo` | conformance-gated, variant=pgo ledger rows |
| Did complexity regress? | `make scaling` / `harness/bench/scaling-check.py` | scaling report |
| What changed over commits? | `python3 harness/bench/history.py` | `harness/bench/history/index.html` |

Notes:

- `compare.sh` writes ledger rows and should be used for publishable
  reference-C history.
- `compare_bins.sh` is preferred for local packet validation because it does
  not mutate the ledger.
- Rebuild a normal release binary after `opcode-profile.sh`; that runner uses
  an instrumented build.
- When `vm-execute.txt` is missing useful source-line attribution, rebuild with:

```bash
CARGO_PROFILE_RELEASE_DEBUG=true \
RUSTFLAGS="-C force-frame-pointers=yes" \
  cargo build --release -p lua-cli
```

## Evidence Vocabulary

Agents should use these labels when reporting:

- **Measured fact:** a concrete number from a TSV/JSON/profile artifact.
- **Repeated signal:** the same ratio or profile shape across multiple runs.
- **Hypothesis:** an explanation tied to source anchors and profile artifacts.
- **Packet candidate:** a bounded change with correctness and benchmark gates.
- **Rejected experiment:** a tested idea that did not pass the gate.
- **Risk:** semantic, GC, hook, metatable, unsafe, or benchmark-integrity risk.

Do not present a hypothesis as a measured fact.

## Current Findings

### Landed packets, 2026-06-09/10 wave (each gated + recount-arbitrated)

| packet | commit | result |
|---|---|---|
| GC key write barrier (CORRECTNESS) | `b5e65fb` | missing ltable.c:717 parity let the generational GC free live interned keys → livelock + silent-wrong-lookup risk; fixed, ~1-2% cost on insert rows (work C also pays) |
| tbc_delta deletion (P3) | `3ec9433` | stack slots 24 -> 16 B; 15/21 rows improved, call_return -9-11% |
| trap-guard adjudication (P0.1) | `2f236de` | narrowed hookmask guard kept (-2-5% dispatch rows); broad variant stays rejected |
| coroutine snapshot pools | `04cd144` | per-resume Vec alloc/free x2 removed; pingpong -12-16%; fibonacci blip PROVEN displacement (+296 of 82.3e9 Ir) |
| C-shaped stringtable | `534f5bb` | one-hash intern, zero-alloc hit, O(dead) GC removal; concat -22%, format -15%, hash-pressure -13%, string_ops -11% |
| FORLOOP register window | `661ee2a` | six bounds checks -> one; loop tick 75 -> 61 Ir, baked into every loop row |
| PGO shipped (P4.1) | `967b801` | release CI publishes conformance-gated, variant-labeled PGO ratios; median -11%, and it erases layout-displacement noise |
| bytecode-parity gate (P2.3) | `f20bdfb` | 31 rows EXACT opcode parity vs luac; 19 baselined divergences in 4 classes (see candidates) |

### RSS decomposition (W2.3, 2026-06-10): object size, not churn

Method: dhat-heap build (`--features dhat-heap`) vs a counting `l_alloc`
patched into a /tmp copy of the reference (never `reference/` itself).
Result table (total = lifetime allocation traffic):

| workload | allocs C / rs | bytes-per-block C / rs | peak C / rs |
|---|---|---|---|
| binarytrees | 6.31M / 6.32M (parity) | 58 / 185 (3.2x) | 15.3M / 43.8M (2.9x) |
| closure_ops | 200k / 301k (1.5x) | 50 / 166 (3.3x) | 10.1M / 31.4M (3.1x) |
| gc_pressure | 600k / 618k (parity) | 51 / 222 (4.4x) | 27K / 97K (3.6x) |

The "we allocate too often" hypothesis is dead: counts match C almost
exactly (binarytrees structurally two blocks per table on both sides).
The whole RSS gap is REPRESENTATION SIZE: a table object allocation
averages 176 B vs C's ~56 B `Table`, and the hash-part vector 99 B vs
C's right-sized node array. dhat per-callsite attribution
(`new_table_with_sizes` 555 MB, `set_node_vector` 314 MB of 1.17 GB
binarytrees traffic) plus two pure-churn offenders now fixed: the GC
mark phase allocated a fresh visited-set + gray-queue per cycle (396
buffers, 249 MB — pooled on the Heap, churn -23%), and
`sweep_young_range` temporaries (~15 MB, still open, same pooling
pattern). Remaining lever: the table representation diet (candidate 9).

### Table/global setters (HISTORICAL — pre-stringtable/window; kept for the method)

Artifacts:

- `harness/bench/profiles/20260609T163726Z-1dee1e5-global_settabup_same_x100/vm-execute.txt`
- `harness/bench/profiles/20260609T163740Z-1dee1e5-table_setfield_same_x100/vm-execute.txt`
- `harness/bench/profiles/20260609T163757Z-1dee1e5-table_seti_same_x100/vm-execute.txt`

Measured shape:

- `global_settabup_same`: about 52% of samples in `OP_SETTABUP`, about 18% in
  `OP_FORLOOP`, about 16% in dispatch fetch. Top visible lines include
  `tbl.raw_set_short_str`, `state.upvalue_get`, barrier checks, and key/table
  checks.
- `table_setfield_same`: about half the samples are in `OP_SETFIELD`; the top
  line is again `tbl.raw_set_short_str`.
- `table_seti_same`: less short-string work; more direct integer/array update
  plus loop/dispatch overhead.

Interpretation:

- The issue is not "LuaTable is globally slow." It is repeated existing-key
  setter bytecode paying too much helper and representation overhead.
- `_ENV` writes add upvalue access on top of the table write cost.
- `SETI` needs its own packet; short-string hash optimizations do not explain
  the integer case.

### Calls, returns, upvalues

Artifacts:

- `harness/bench/profiles/20260609T164558Z-1dee1e5-fibonacci_x3/vm-execute.txt`
- `harness/bench/profiles/20260609T164607Z-1dee1e5-numeric_mixed_x20/vm-execute.txt`

Measured shape:

- `fibonacci`: `DISPATCH_FETCH`, `OP_CALL`, `FRAME_SETUP`, `OP_RETURN1`,
  `OP_GETUPVAL`, `OP_ADDI`, `OP_ADD`, `OP_LTI`, and return re-entry all show up.
- `numeric_mixed`: dispatch fetch, unknown inlined VM work, `FORLOOP`, `ADDI`,
  and `MULK` dominate.

Interpretation:

- Call/return and upvalue costs are still concrete, profile-visible targets.
- Numeric-loop work is sensitive to dispatch-loop layout. Treat broad branch
  edits skeptically and validate them against `numeric_mixed`.

### Build-config experiments (PERF_PUSH_SPEC P4)

**PGO (P4.1, 2026-06-09): the largest single lever measured to date.**
`harness/bench/build-pgo.sh` (pinned training set: full workload matrix +
calls/nextvar/strings/closure from the official suite). Full-matrix A/B vs
stock at 10 interleaved pairs (artifact
`20260609T204715Z-3f4088e-bin-ab.tsv`): 17/20 improved, median ~ -11%,
nearly all rows 10/10 pairs. `numeric_mixed` 0.768, `fibonacci` 0.786,
`loop_variants` 0.824, `gc_pressure` 0.874, `binarytrees` 0.879, setter
rows 0.89-0.91, `call_return_shapes` 0.907. Estimated vs-C overall moves
~1.51x -> ~1.34x.

Two model consequences:

1. **Layout displacement confirmed.** The P3 `numeric_mixed` +2-3% blip is
   not just erased but inverted to -23%. Sub-3% single-row verdicts on
   non-PGO binaries are layout luck; the gate tolerance policy is the right
   default until instruction counts arbitrate.
2. **One real trade:** `table_ops_long` +13.6% (0/10 pairs) — the profile
   deprioritizes its stdlib shift loops. That row is stdlib-divergence
   class where we are 2.3x FASTER than C, so it stays ~2.1x ahead even
   after the loss. Acceptable for shipping; revisit if the row class ever
   approaches parity from above.

Ship status: SHIPPED 2026-06-10 (`967b801`) — release CI runs
`make perf-pgo` (conformance-gated, `variant=pgo` ledger rows; the
dashboard trend stays stock-only).

**mimalloc / `--features fast-alloc` (P4.3, 2026-06-10): measured, not
shipped.** A/B vs stock at 10 interleaved pairs: big wins on
allocation-heavy rows — `concat_chain` 0.77, `table_hash_pressure` 0.82,
`gc_pressure` 0.85, `string_ops_long` 0.85, `json_roundtrip` 0.94 — and
RSS drops of 21-43% everywhere it matters (`json` 0.57, `gc_pressure`
0.64, `string_ops_long` 0.59, `binarytrees` 0.78), which bites directly
into the W2.3 RSS-parity problem. Costs: `binarytrees` wall +4.8-5.1%
(10/10 pairs, real) and `fibonacci` +1-3% borderline. Verdict: a real
lever with one real trade; do NOT flip the default from this sample.
Next step if pursued: full matrix + PGO-on-mimalloc interplay, and check
whether the binarytrees regression survives PGO.

**fat LTO (P4.2, 2026-06-10): SHIPPED (`d6df7b4`).** A/B vs thin at 10
interleaved pairs, zero regressions: call_return_shapes -12%,
binarytrees / mandelbrot_long / table_seti_same / json_roundtrip /
string_ops_long -4-5%, fibonacci/gc_pressure flat; official suite 44/44
against the fat binary. No losing row, so unlike mimalloc it ships
immediately; the release profile is now `lto = "fat"` and PGO layers on
top of it.

**panic-abort CLI (P4.4, 2026-06-10): REJECTED** (registry
`panic-abort-cli-build`). pcall is Result-based and `catch_unwind` lives
only in lua-rs-runtime (not linked by the CLI), so semantics hold
(44/44) — but there is no unwind tax to reclaim on hot paths, and the
abort personality regressed `table_seti_same` +17% (0/10 pairs).

## Rejected Or Inconclusive Experiments

Machine-readable registry: **`harness/rejected-experiments.jsonl`** — one JSON
object per line with `{id, date, mechanism, files, symbols,
workloads_regressed, evidence, reason, retry_conditions}`. A packet brief that
re-touches a registered mechanism must cite its `id` and state what is
different this time. New rejections append to the registry.

These are useful because they define the edges of the search space:

- **Hash-node `Cell<LuaValue>` values.** This allowed existing short-string
  hash updates through a shared table borrow and improved some setters, but it
  regressed `table_field_index` read-side performance. Do not reintroduce it
  as a broad table representation change without stronger evidence.
- **Broad hook/trap guarding across branch/test opcodes.** This improved some
  table setter rows, but a repeated run regressed `numeric_mixed` by about 11%
  and `compare_immediates` by about 2%. Broad dispatch-shape edits are not
  safe by intuition alone. *Resolution 2026-06-09:* the **narrowed** variant
  (2 FORLOOP sites + `finish_order_imm_jump` only) was adjudicated under the
  P0.1 protocol and **kept** — it improved `compare_immediates` ~5%,
  `global_settabup_same` ~3-4%, `numeric_mixed` ~2%, `binarytrees` ~3% in two
  interleaved-pair rounds; the bundled `code: &[Instruction]` fetch change
  measured neutral on the opcodes it touches (its apparent
  `global_settabup_same` blip was layout displacement — that workload never
  executes the changed code). One round-1 `binarytrees` "regression" was
  traced to the stop hook building/smoking mid-bench; the P7.4 marker now
  prevents that class of contamination.
- **Arithmetic direct-K rewrites.** Earlier local arithmetic rewrites regressed
  numeric/fibonacci/bitwise neighbors and were reverted. Keep arithmetic work
  profile-led and per-opcode.

## Packet Candidates

Each candidate needs correctness first, then a targeted A/B, then at least one
profile that shows the expected source bucket shrinking — and since the P2.1
rig exists, a recount showing the predicted Ir delta.

**Status 2026-06-10:** candidate 0 APPLIED; candidate 1's intern-churn half
is superseded by the stringtable (`534f5bb`) — its remaining substance is
the RefCell/helper-boundary diet, now quantified (SETI op = 82 Ir vs C 37).
Candidates 2-5 stand, with budgets attached. New candidates, evidence in
hand:

### 6. Codegen divergence packets (bytecode-parity allowlist, task 11)

Four classes from `make bytecode-parity`, hottest first: (a) C emits
LEI/LTI immediate compares where we emit LOADF+LE — mandelbrot's INNER
LOOP pays the extra op; (b) unfolded negative constants (LOADI+UNM for
`-1`, every descending for-step — cold); (c) extra constant
materialization (json_roundtrip carries 29 divergent ops — mine the diff);
(d) RETURN/RETURN0/RETURN1 selection differs from luac in closing returns
— **needs a correctness look** (the specializations differ in
vararg/close handling) before any perf work. Gate: allowlist counts drop,
parity stays green, conformance, targeted A/B.

### 7. Dispatch-preamble attribution

The loop tick still carries ~37 Ir over C with a near-minimal FORLOOP body.
opcode() decode is already a bounds-checked cast (vm.rs:50). The remaining
surplus needs per-function counts: callgrind on a machine whose docker VM
exceeds 8GB (it OOMs locally), or finer probes. Do NOT hand-guess here —
the rejected direct-operand-reads experiment shows micro-edits in the
dispatch match move unrelated arms.

### 8. RSS / allocation parity (spec W2.3) — DECOMPOSED 2026-06-10

Done: see "RSS decomposition" finding. The answer is object size, and the
follow-on packet is candidate 9. The mark-buffer pool landed; the
`sweep_young` scratch buffers (next_revisit Vec + IdentityHashSet,
~15 MB/run churn) are a small remaining pooling packet.

### 9-pre. DONE 2026-06-10: GcHeader diet (first slice of the diet)

Header 64 -> 40 bytes on every heap object — but from the COLD side
only: `type_name` (16 B, diagnostics-only) became a `Trace` trait
method; the three cold bool flags share one byte; pacer `size` is u32.
Color and age KEEP dedicated bytes: the first attempt packed them
C-`marked`-style and cost +4.2% Ir on gc_pressure (mask/RMW in the
mark/sweep loops; callgrind-localized; registry
`gcheader-pack-hot-fields`). `GcBox<LuaString>` 88 -> 64 (-27%),
`GcBox<LuaTable>` 168 -> 144; `table-bytes.sh` shows every shape -32 B.
Shipping-config (PGO) A/B: binarytrees/closure_ops/gc_pressure/
string_ops_long all IMPROVED with RSS -9..-15%; table_seti_same +1.8%
regressed-minor (tracked: ~+1-4 Ir/iter cross-crate inlining coupling);
fibonacci +3.1% wall on FLAT Ir (recounted twice) = data-placement
luck, waived per the displacement protocol.

### 10. Allocation-token side table (found via table-bytes residue)

Every `Heap::allocate` inserts (identity, token) into
`allocation_tokens: IdentityHashMap<usize>` — the ~50 B/object residue
the per-shape tool shows above the box size, plus a hashmap insert on
EVERY allocation (wall cost on alloc-heavy rows). It exists so weak
handles can validate targets across address reuse WITHOUT dereferencing
possibly-freed memory — moving the token into the header breaks the
freed-but-not-reused case (reading a freed header is UB), so any diet
here must rethink the weak-registry validation flow first. High value,
needs design.

### 9. Table representation diet (from the W2.3 decomposition)

A table allocation averages 176 B vs C's 56 B `Table` struct, and the
hash-part vector 99 B vs C's right-sized power-of-2 node array. Both
feed RSS ratios of 2.9-3.6x at alloc-count parity. Inventory the bytes:
GcBox header, RefCell/Cell flags, separate array/hash Vec headers
(ptr+cap+len x2), node layout vs C's 24 B `Node`. High-risk,
high-reward; any layout change must keep `value-layout.sh` and the GC
canaries green and re-run the full A/B matrix.

### 0. Delete the dead `StackValue.tbc_delta` field — APPLIED 2026-06-09

Outcome: `StackValue` 24 -> 16 bytes (C slot parity). 15/21 workloads
improved — `call_return_shapes` -9-11%, `table_seti_same` -8.5%,
`global_settabup_same` -7-8%, `compare_immediates` -8%, matrix total -3.6%
(artifact `20260609T193931Z-2b482e7-bin-ab.tsv`). Correctness: 30/30 lib
tests, GC canaries, 44/44 official. Known cost, confirmed twice:
`numeric_mixed` +2-3.7% (layout displacement signature; recovery owned by
the PGO packet P4.1, arbitration by instruction counts P2.1). The
repeated-`dofile` `table_ops` livelock found during this gate is
pre-existing and tracked separately.

Original hypothesis (2026-06-09 audit): `StackValue.tbc_delta`
(`crates/lua-vm/src/state.rs:414-417`) is write-only — the only
non-constructor reference is a `= 0` write at `state.rs:2517`; the real
to-be-closed mechanism is `LuaState.tbclist: Vec<StackIdx>`
(`state.rs:2021`, `func.rs:293`). The field pads every stack slot to 24
bytes where C's is 16. Removing it cuts a third of the bytes on every stack
copy, grow, and scan, with zero semantic change. `StackValue` does not leak
outside `lua-vm`.

Source anchors:

- `crates/lua-vm/src/state.rs` `StackValue`, the 4 constructor sites, `:2517`

Gate:

```bash
cargo test -p lua-vm -p lua-types --lib
make conformance
./harness/canaries/gc/run_canaries.sh
bash harness/bench/compare_bins.sh --a /tmp/lua-rs-base --b target/release/lua-rs --gate
```

Watch `call_return_shapes`, `fibonacci`, `closure_ops`, and the setter rows.
Risk: low; if the official suite or canaries disagree, the field was not dead
and this entry gets corrected rather than worked around.

### 1. Existing short-string table setter fast path

Hypothesis: `SETFIELD`, `SETTABLE` string-key, and `_ENV` `SETTABUP` can avoid
some helper/boundary overhead on already-present short-string keys while
preserving barriers and metamethod semantics.

Source anchors:

- `crates/lua-vm/src/vm.rs` `OP_SETTABUP`, `OP_SETTABLE`, `OP_SETFIELD`
- `crates/lua-vm/src/state.rs` `LuaTableRefExt::raw_set_short_str`
- `crates/lua-types/src/table.rs` `try_update_short_str`

Gate:

```bash
cargo test -p lua-types -p lua-vm --lib
bash harness/bench/compare_bins.sh \
  --a /tmp/lua-rs-v0032-base \
  --b target/release/lua-rs \
  --runs 10 \
  --repeat-each 5 \
  --workloads global_settabup_same,table_setfield_same,table_settable_string_key,table_field_index
```

Risk: read-side table regressions, skipped GC barrier, skipped metamethod path.

### 2. `SETI` integer existing-key path

Hypothesis: `SETI` is not helped by short-string work; it needs a narrower
integer/array update audit and loop interaction check.

Source anchors:

- `crates/lua-vm/src/vm.rs` `OP_SETI`, `OP_FORLOOP`
- `crates/lua-types/src/table.rs` `try_update_int`, `try_raw_set_int_fast`

Gate:

```bash
bash harness/bench/compare_bins.sh \
  --a /tmp/lua-rs-v0032-base \
  --b target/release/lua-rs \
  --runs 10 \
  --repeat-each 5 \
  --workloads table_seti_same,numeric_mixed,loop_variants
```

Risk: array growth/accounting, nil delete semantics, code-layout regressions in
numeric loops.

### 3. Call/return frame re-entry

Hypothesis: `call_return_shapes` and `fibonacci` still pay avoidable frame
setup and return re-entry work after `RETURN0`/`RETURN1`.

Source anchors:

- `crates/lua-vm/src/vm.rs` `OP_CALL`, `OP_RETURN0`, `OP_RETURN1`, ret label
- `crates/lua-vm/src/do_.rs` `precall`, `poscall`, `prep_call_info`
- `crates/lua-vm/src/state.rs` `CallInfo` accessors

Gate:

```bash
bash harness/bench/compare_bins.sh \
  --a /tmp/lua-rs-v0032-base \
  --b target/release/lua-rs \
  --runs 7 \
  --workloads call_return_shapes,fibonacci,closure_ops
```

Risk: hooks, yields, tail calls, close/TBC return paths.

### 4. Upvalue traffic

Hypothesis: closure/global workloads still pay too much upvalue lookup work in
same-thread open-upvalue cases.

Source anchors:

- `crates/lua-vm/src/vm.rs` `OP_GETUPVAL`, `OP_SETUPVAL`, `OP_SETTABUP`
- `crates/lua-vm/src/state.rs` `upvalue_get`, `upvalue_set`
- `crates/lua-types/src/upvalue.rs`

Gate:

```bash
bash harness/bench/compare_bins.sh \
  --a /tmp/lua-rs-v0032-base \
  --b target/release/lua-rs \
  --runs 7 \
  --workloads closure_ops,fibonacci,global_settabup_same
```

Risk: coroutine-owned open upvalues, cross-thread mirrors, GC barriers on
closed upvalues.

### 5. Tooling packet: benchmark runner coherence

Hypothesis: performance work is harder to parallelize because `runners.toml`
only models official correctness runners; benchmark/profile runners are
documented shell commands but not typed runner entries.

Scope:

- Add typed runner entries for the bench matrix, direct binary A/B, hotspot
  profile, opcode profile, GC profile, scaling, and history rebuild.
- Add resource locks: `benchmark-host`, `bench-results`, `profiler`,
  `opcode-profile-build`.
- Keep generated `results/` and `profiles/` ignored unless explicitly promoted.

Gate:

```bash
python3 ../port-harness/loop/check-completion.py --project . --json
python3 ../port-harness/loop/parallel-plan.py --project . --selector manual --json
```

Risk: runner metadata drifting from the actual shell harness.

## Agent Workflow

For a new performance agent:

1. Recover state.

```bash
pwd
git status --short --branch
git log --oneline -8
ls -lt harness/bench/results | head
ls -lt harness/bench/profiles | head
```

2. Confirm there is no active benchmark runner.

```bash
pgrep -fl 'compare_bins|compare.sh|profile-hotspots|target/release/lua-rs'
```

3. Build a release binary and save a base before editing.

```bash
cargo build --release -p lua-cli
cp target/release/lua-rs /tmp/lua-rs-base
```

4. Choose one packet. Do not mix table representation, dispatch, call/return,
   and GC changes in one packet. Check `harness/rejected-experiments.jsonl`
   first; retrying a registered mechanism requires citing its id and what is
   different this time.

5. Run correctness first, then targeted A/B. Use `--repeat-each` for subsecond
   workloads.

6. If the A/B passes, run the matching profile and verify the predicted bucket
   moved. If the A/B shows a boundary verdict (any `regressed`/
   `regressed-minor` on a row the change does not execute), arbitrate by
   recount: `instr-count.sh` on that row before and after. Flat Ir + wall
   rise = layout displacement, waived with the numbers in the commit;
   rising Ir = real, the gate stands. Never argue a waiver without the
   recount — two 2026-06-09 precedents (fibonacci +4e-7% Ir at wall 1.030;
   the direct-reads rejection) define the protocol. Conversely, recount the
   target probe BEFORE paying for an A/B: a candidate whose Ir does not
   drop is dead on arrival.

   Marker protocol: hold `harness/.perf-experiment` (touch it yourself)
   whenever the tree is dirty across a turn/session boundary — the runners
   are ownership-aware and will not delete a marker they did not create.

7. Run final validation.

```bash
cargo fmt --check
git diff --check
cargo test -p lua-types -p lua-vm --lib
make conformance
```

8. Report measured facts, repeated signals, hypotheses, rejected experiments,
   risks, and exact artifact paths. Avoid conclusions based on one short run.

## Documentation Gaps To Keep Closing

- The current `harness/work-packets.jsonl` contains valuable older perf
  packets, but some are stale after recent landed work. New packet entries
  should reference current `v0.0.32` artifacts.
- `harness/runners.toml` does not yet model benchmark/profile runners.
- Allocation-stack profiling exists but is unscripted: `lua-cli` already has
  `--features dhat-heap` (dhat global allocator) and `--features fast-alloc`
  (mimalloc) wired (`crates/lua-cli/src/main.rs:1436-1447`). `alloc-profile.sh`
  and the C-side counting-allocator probe are specced in
  `PERF_PUSH_SPEC.md` P2.6.
- Backfill remains future work for "when did this regress?" questions across
  older commits.
- Generated profile and result artifacts are ignored, so durable reports must
  cite exact local paths or promote selected summaries into committed docs.


## Safety-tax ablation (sprint-2 T4, 2026-06-11) — the "when to stop" number

Measured on the never-merged branch `ablation/unchecked-stack` (pushed for
reproducibility; two cargo features: `perf-ablation-unchecked-stack` = stack
accessors unchecked, `perf-ablation-unchecked-table` = table fast-path RefCell
+ node/array bounds unchecked). All four build configs validated not-wrong-code
(oracle 165, official calls/nextvar, canaries) before measuring. Evidence TSVs:
`harness/bench/results/20260611T*-t4-*.tsv`.

Ir delta vs default build (deterministic cachegrind), and the Ir ratio vs C
that REMAINS after full ablation:

| row | axis A (stack) | axis B (table) | A+B | Ir ratio before → after |
|---|---:|---:|---:|---|
| table_setfield_same | −7.7% | −7.7% | −9.8% | 2.38 → 2.14 |
| table_seti_same | −9.7% | −10.4% | −12.3% | 2.52 → 2.21 |
| global_settabup_same | −6.4% | −8.5% | −14.3% | 2.45 → 1.88 |
| table_settable_string_key | −8.5% | −10.1% | −10.6% | 2.14 → 1.91 |
| call_return_shapes | −11.9% | −2.1% | −9.0% | 2.39 → 2.18 |
| method_calls | −10.0% | −9.1% | −15.5% | 2.43 → 2.06 |
| fibonacci | −8.7% | −2.1% | −5.7% | 2.54 → 2.39 |
| binarytrees | −4.0% | −2.8% | −4.9% | 2.18 → 2.07 |

Branch-sim cross-check (base Bc/write reproduces the T2 ledger to the digit):
full ablation removes 4–6 of the ~21 extra conditional branches per setter
write vs C (−16..−19% of total Bc; method_calls −19.8%). Bcm ≈ 0 before AND
after — every one of these branches predicts perfectly.

Wall (quiet interleaved A/B, base vs A+B): **neutral to NEGATIVE** —
table_seti_same +23%, fibonacci +10% SLOWER ablated, method_calls −6.5%.
Perfectly-predicted checks are near-free on a wide out-of-order core; removing
them mostly perturbs code layout.

### Conclusions (decision-grade)

1. The nameable safety tax (bounds checks + RefCell guards) is **5–15.5% of
   retired instructions** and **~0% of reliable wall time** on this hardware.
   There is no meaningful unsafe-shaped wall win available. The unsafe budget
   stays where it is.
2. After deleting ALL of it, every row still executes **≥1.9× C's
   instructions**. The dominant residual is representation/idiom: 16-byte
   tagged-enum values vs C's union+tag (multi-compare `is_collectable` vs one
   bit test), `Result` plumbing vs longjmp, enum-discriminant dispatch. Closing
   that is a representation redesign (e.g. NaN-boxing), not a packet.
3. Tail-row wall packets therefore have a measured, low ceiling; the parity
   threshold (≤1.5×, met at 1.47 overall) stands as the stopping line. Future
   perf effort goes to RSS (the #113 ladder, where T1/T3b delivered −8–12%
   peak-live) or to deliberate representation decisions — not to more
   hot-path grinding.
