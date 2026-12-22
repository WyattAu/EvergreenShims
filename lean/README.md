# Lean proofs for SPEC.md

Scaffold from 10-loop research synthesis (SPEC v1.0).

## Run

```bash
# Single-file spec (no lakefile yet):
lean lean/ShimSpec.lean  # must print nothing (zero errors)
# Verified green on Lean 4.27.0, 4.29.0, and 4.35.0 (no Mathlib, no sorry).
# lean-toolchain still pins 4.15.0 (not installed here - unverified on 4.15).
# TODO: bump the pin to a verified version and/or `lake init` so `lake build`
# works in CI.
```

## What's proved

- Lifecycle I1–I3 (`no_start_without_init`, `stop_total_*`, `start_idempotent_safe`)
- Bus seq monotonic, `filtered_recv_only_matching`, `empty_filter_delivers_all`
- Retry `retry_delay_bounded`, jitter bound
- Failover fencing validity
- Shutdown `shutdown_kill_last`, `no_premature_kill`
- Health N-consecutive `failover_fires_at_threshold`

## Loop protocol (repeat per user request)

1. Pull papers for next subsystem → analyze → pick cutting-edge.
2. Cross-language check (solved better elsewhere? novel?).
3. Update `docs/SPEC.md` + add Lean defs/theorems here.
4. `lake build` must pass; `cargo test --workspace` must stay green.
5. Bump SPEC version, repeat (target: 10 loops done in v1.0, continue to v1.1+).
