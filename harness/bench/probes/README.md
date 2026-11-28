# Micro-probes

Each file loops over one construct, so per-iteration cycles, instructions and
`ls_bad_status2.stli_other` can be compared against reference C:

```
perf stat -r 3 -e cycles:u,instructions:u,ls_bad_status2.stli_other:u \
  target/release/omnilua harness/bench/probes/cc/type.lua
```

Divide by the loop count in the file. See "Hardware counters on Linux" in
`docs/MEASUREMENT_PROTOCOL.md`.

- `cc/` — 10M calls of one function: C functions (`type`, `rawlen`,
  `rawget`, `rawequal`, `select`, `math.abs`, `math.random`,
  `math.tointeger`) and an empty Lua function (`nop_lua`).
- `lv/` — loop shapes: numeric `for` (12M), `while`, `repeat`, `ipairs`
  (30.7M steps), indexed `for`, a Lua iterator, and a few C-call loops.
- `bt/` — table allocation for binarytrees (3M iterations): `{}`, one field,
  three fields, a chained field, and assignment into an existing table.
- `call_only.lua`, `loop_only.lua` — older call and loop baselines.
