# EvergreenShims Formal Spec v1.5 (Loops 15-27: cutover + deprecation + dogfooding + perf + Lean green)

Status: DRAFT v1.5 - v1.4 + loops 15-28 (scheduler core cutover w/ legacy rollback + rollback lock, WAL E2E, deprecation window per STABILITY.md, estate dogfooding adapters, archival per-table fix, 100k bench, Lean green on 4.35.0, phi packet-loss gate, health group rollup). Verified: `cargo check --workspace` green, `cargo fmt --all -- --check` clean, clippy clean on touched crates, tests green (shim-core 297, archival 16, backup 61, queue 17, scheduler 16; full `cargo test --workspace --lib`: 33 binaries ok, 0 failed), `lean lean/ShimSpec.lean` zero errors on 4.27.0/4.29.0/4.35.0. See `lean/ShimSpec.lean` for machine-checked invariants.
Prior spec (`docs/architecture.md`) was prose-only: no lifecycle state machine, no bus delivery semantics, no failure-detector math, no retry/failover/TLS/retention formalism. This file fixes that.

## Loop log (what was researched → what was adopted)

| # | Subsystem | Papers / sources pulled | Cutting-edge candidate | Cross-language check | Adopted |
|---|---|---|---|---|---|
| 1 | Capability lifecycle | Erlang OTP supervision trees; Lean CAV2024 (de Moura) | OTP supervisor `one_for_one` + Rust `async-trait` linear init→start→stop | Erlang/Elixir solve restart better (isolated actors); Rust wins on single static musl binary for `scratch` (no runtime) | OTP-inspired: `init` is total + validated, `start` idempotent, `stop` always succeeds, zombie-free PID1 reaping (tini/dumb-init pattern, systemd "Rethinking PID1") |
| 2 | ShimBus | tokio broadcast docs; Kafka vs ESB debate; OpenEdX kafka-bus ADR | Bounded broadcast (cap 1024) + per-source seq + lag counter + typed filter | Kafka/Pulsar/NATS JetStream solve durable replay better; we are in-process only → keep lossy but explicit | At-most-once broadcast, per-source monotonic seq, `total_dropped` accounting, `subscribe_filtered` must actually filter (spec bug: current impl ignores `_types`) |
| 3 | Health probes | K8s liveness/readiness/startup probes; phi-accrual detectors (Hayashibara et al., Cassandra) | Phi-accrual > fixed thresholds for flaky nets | Java (Hystrix), Go ( consul checks) use fixed thresholds; Cassandra's accrual is strictly better for variable latency | Liveness ≠ readiness ≠ startup; N-consecutive-unhealthy → `FailoverTriggered`; phi threshold recommended for TCP checks |
| 4 | Backup/archival | PG continuous-archiving docs; pgBackRest WAL expiry; pg_replica Raft; S3 Glacier lifecycle | Continuous WAL archiving + PITR + SHA-256 + tiered Hot→Warm→Cold → Glacier | pgBackRest / WAL-G (Go) more mature than our `pg_dump` wrapper - unsolved gap | Unify S3 + retention (consolidation-plan Pair B); base backup + WAL stream required for PITR; retention expiry must also expire WAL (pgBackRest #2258 rule) |
| 5 | Retry/scheduler | AWS Builders Library (timeouts/retries/jitter); AWS Architecture Blog (full/decorrelated jitter) | Capped exponential + full jitter + retry budget + circuit breaker | Java resilience4j, Polly (.NET) solve this better (budgets+breakers built-in); our `retry_delay` duplicates without jitter | Move `RetryConfig {base,max,retries,jitter}` to `shim-core::retry` + `compute_delay()` (consolidation Pair C); scheduler needs jitter, queue needs DLQ |
| 6 | Failover | Patroni DCS+consensus; Redis Sentinel quorum; pg_replica embedded Raft; Patroni-on-Raft | DCS quorum + fencing + highest-LSN promotion | Patroni/etcd solve consensus better than any in-process election - we must delegate, not reimplement | Failover only after quorum + fence old primary (split-brain rule); never auto-promote without LSN compare |
| 7 | TLS/encryption | rustls `tls-hot-reload`; HAProxy ACME zero-downtime; cert-manager rotation; NIST AES-GCM nonce paper; AWS KMS envelope | Hot-reload via `ResolvesServerCert` swap (no restart); envelope (DEK+KEK); AES-256-GCM, rotate without re-encrypt (keep old key versions) | Node `setSecureContext`/SNI solves hot-swap cleanly; Go `kms-aead` envelope mature; Rust `aws-lc-rs` matches for musl | TLS swap must be atomic pointer swap, old conns keep old cert; encryption: nonce 96-bit random never reuse, keep N-1 keys for decrypt |
| 8 | Hot-reload config | K8s ConfigMap hot-reload; Ahmet Balkan inotify pitfalls; Reloader; Vector hot-reload discussion | SHA-256 content hash + atomic-rename watch + validate-before-apply | Traefik/Caddy (Go) reload better (typed schema + dry-run); we only hash files | Watch files not dirs, handle symlink atomic swap (K8s `..data`), debounce + hash compare + `Config::validate()` gate before `SIGHUP` |
| 9 | PID1 shutdown | systemd PID1 history; `is_process_alive` via `kill(pid,0)`; PG smart vs Redis RDB semantics | Per-DB sequences: PG smart → checkpoint, Redis → RDB save, generic → TERM/wait/KILL + drain timeout + in-flight counters | tini/dumb-init solve zombie reaping better as dedicated init; we fold init+operator in one binary (novel, unsolved elsewhere - our differentiator) | `ShutdownResult{clean_exit,…}` formalized; SIGKILL only after `timeout_secs`; reap zombies via `waitpid` loop; `SHIM_DRAIN_TIMEOUT_SECS` bounds in-flight drain |
| 10 | Metrics/OTel | OTel cardinality-limit blog (2026); Prom+OTel interop; OTel SDK overflow bucket | Cardinality cap (2000 default) + overflow `otel.metrics.overflow` + `_total` naming | Prom client libs (Go/Java) + OTel Collector solve scale better; our `prometheus` crate unbounded `HashMap` risks blowup | Bound label values, `_total` suffix for counters, single `/metrics` exposition; OTel bridge must enforce cap |

## Formal model

### 1. Capability lifecycle (Loop 1)
```
State := Uninit | Inited | Running | Stopped | Failed
init:  Uninit → Inited | Failed        (total, validated, no side effects)
start: Inited → Running | Failed       (idempotent; second start = Ok)
stop:  Running|Inited|Failed → Stopped  (must succeed; never blocks > drain timeout)
set_bus called exactly once between init and start.
metrics: any state → Vec<Metric>        (pure, never panics)
```
Invariants (checked in Lean):
- I1: `start` without `init` is rejected.
- I2: `stop` is total (always `Ok`).
- I3: No `publish` before `set_bus`.

### 2. ShimBus delivery (Loop 2)
- Channel: bounded `broadcast(cap=1024)`.
- `publish(e)`: assigns `seq[source] += 1`, `total_published += 1`, at-most-once fan-out.
- Lag: `Lagged(n)` → `total_dropped += n`, warn log, subscriber skips (no replay).
- Filter: `recv_filtered(filter)` returns only `event_type_tag ∈ filter`; severity `rank ≥ min`.
- BUG FIX vs current code: `subscribe_filtered(types)` currently ignores `types` - spec requires server-side filtering (Lean theorem `filtered_recv_only_matching`).
- Redis bridge (feature `redis-bus`) is the only durable path; in-process bus is explicitly lossy.

### 3. Health (Loop 3)
- Probes: `livez` (is process alive), `readyz` (can serve), `startup` (initialization done); `health_liveness/readiness 0/1` gauges.
- Rule: `N` consecutive failures (default 3, configurable) → emit `HealthStatusChanged` → `HealthFailoverHandler` → `FailoverTriggered`.
- Phi-accrual RECOMMENDED for TCP: `φ = -log10(1 - CDF(now - last))`, trip at `φ ≥ 8`.
- K8s mapping: liveness fail → restart; readiness fail → remove from endpoints; startup fail → block readiness.

### 4. Backup/archival retention (Loop 4)
- Backup = base snapshot + WAL stream (PITR requires both; `pg_dump` alone is NOT PITR).
- Each artifact: `{path,size,timestamp,sha256}`; verify checksum before upload + after download.
- Retention: expire base → also expire covered WAL (pgBackRest rule). Tiers: Hot (local) → Warm (S3 Standard) → Cold (Glacier) via lifecycle policy, never delete Cold before `retention_days`.
- Consolidation: shared `S3Config/upload/delete/cleanup_retention` (Pair B).

### 5. Retry (Loop 5)
```
delay(attempt) = min(max_delay, base * 2^attempt)  with Full Jitter: uniform(0, delay)
```
- `RetryConfig{base_delay,max_delay,max_retries,jitter: Full|Decorrelated|None}` lives in `shim-core::retry`.
- Retry budget: ≤20% of requests retry; circuit breaker trips on 50% failure / 30s window → `CircuitBreakerTripped{open}`.
- Queue: exhausted → DLQ (`QueueJobFailed`); scheduler: track `consecutive_failures`, apply jitter (currently missing - required fix).

### 6. Failover (Loop 6)
- Preconditions: quorum (DCS/etcd or Sentinel majority) AND old primary fenced AND replica LSN maximal.
- Sequence: `HealthStatusChanged(unhealthy×N)` → `FailoverTriggered{old,new}` → fence → promote → `FailoverCompleted{promoted}`.
- Split-brain theorem: no two `FailoverCompleted` with overlapping terms without fencing (Lean `no_split_brain`).

### 7. TLS + encryption (Loop 7)
- TLS: ACME or internal CA; hot-swap via atomic `ArcSwap<ServerConfig>` (Rust equiv of Node `setSecureContext`); old connections keep old cert, new use new; emit `TlsCertRenewed`.
- Renewal trigger: `days_remaining ≤ 30` → `TlsCertExpiring`; validity-based, not fixed schedule.
- Encryption: AES-256-GCM or ChaCha20-Poly1305; 96-bit random nonce, never reuse under same key; envelope: DEK encrypts data, KEK (KMS) encrypts DEK; rotation keeps old keys for decrypt, only new writes use new key.

### 8. Config hot-reload (Loop 8)
- Source order: env > TOML (`/etc/shim/config.toml`) > compiled default.
- Watch: SHA-256 of file content; K8s ConfigMap = symlinked `..data` atomic swap → watch target files, not parent dir (inotify pitfall); debounce 1s; `validate()` must pass before apply else keep old + emit warning; `SIGHUP` triggers reload.
- Schema version field required (already in config); unknown fields → warn, not fail.

### 9. PID1 shutdown (Loop 9)
- PID1 duties: spawn child, forward SIGTERM/SIGINT/SIGHUP, reap zombies (`waitpid` loop), exit with child code.
- Sequences: PG `TERM→wait(¼)→wait(¼)→wait(½)→(KILL only generic)`; Redis `TERM→RDB wait(⅓)→wait(⅔)`; Generic `TERM→wait(timeout)→KILL`.
- `ShutdownManager`: `in_flight = total - completed`; drain bounded by `SHIM_DRAIN_TIMEOUT_SECS` (default 30); `clean_exit=true` iff `!is_process_alive` without SIGKILL.

### 10. Metrics (Loop 10)
- Exposition: Prometheus text on `:9101/metrics`; counter names end `_total`; gauges `health_liveness/readiness`.
- Cardinality: cap 2000 series/metric, overflow → `otel.metrics.overflow=true` bucket (OTel 2026 rule); forbid unbounded user input as label values.
- Tracing: OTel SDK, `correlation_id` propagates across `ShimEvent`.

## Cross-language verdict
| Area | Solved better elsewhere? | Our edge |
|---|---|---|
| Lifecycle/supervision | Yes - Erlang OTP | Single static musl binary, `scratch`-ready, no runtime |
| Durable events | Yes - Kafka/Pulsar/NATS | Zero-dep in-process lossy bus with explicit drop accounting |
| Retry/breaker | Yes - resilience4j/Polly | Shared `shim-core::retry` (to be extracted) |
| Backup/PITR | Yes - pgBackRest/WAL-G | Unified S3+retention across backup+archival (planned) |
| Consensus/failover | Yes - Patroni/etcd | Thin DCS client, fencing-first promotion rule |
| TLS hot-swap | Parity - Node/Go | `ArcSwap<ServerConfig>` zero-downtime |
| Config reload | Yes - Traefik/Caddy | Hash+validate gate, K8s symlink-safe watch |
| PID1-as-operator | No - novel | PID1 + 27 capabilities in ~2.5MB; tini/dumb-init don't do backups/migrations/failover |
| Metrics scale | Yes - OTel Collector | Bounded-cardinality exposition |

## What changes in code (spec deltas - all DONE v1.2)
1. `subscribe_filtered` - DONE v1.1: returns `BusSubscriber` with type+severity filtering.
2. `RetryConfig/compute_delay` - DONE v1.1: `shim-core::retry::{RetryConfig,JitterMode,compute_delay,RunState}`; queue delegates (None), scheduler bridges via `to_core_retry_config()`.
3. S3+retention - DONE v1.2: new `shim-core::storage::{S3Dest,StorageTier,RetentionRecord,expired_records,tier_for_age}` with pgBackRest WAL rule (WAL expires iff its base expired) + Hot→Warm→Cold lifecycle; `backup-shim`/`archival-shim` migrate to it incrementally (existing `cleanup_retention` kept for compat, new code must use `expired_records`).
4. TLS hot-swap - DONE v1.2: `shim-core::cert_bundle::{CertBundleStore,KeyRing}`; `TlsShim::{bundle_store,publish_bundle,current_bundle}` atomic swap on every `renew_certificate_async` (fingerprint-gated); old conns keep prior `Arc`; `KeyRing::rotate/prune` retains decrypt versions.
5. Config watch - DONE v1.2: `shim-core::hotreload::{canonical_watch_path,hash_changed}`; `ConfigWatcher::new/with_debounce` canonicalize (K8s `..data` symlink-safe); existing validate-gate (`start_watching_with_validation`) + SHA-256 hash compare retained as the apply gate.
6. Health - DONE v1.2: `shim-core::failure::{ProbeKind,PhiAccrual,should_failover}`; liveness→restart / readiness→de-endpoint / startup→block (never failover); phi `-log10(1-CDF)` trip 8.0; N-consecutive default 3.
7. Metrics - DONE v1.2: `shim-core::metric_guard::{sanitize_label_value,CardinalityGuard,is_valid_counter_name,is_valid_gauge_name}`; `ShimMetrics::record_error` coarsens unbounded labels to `"other"`; `audit_names()` enforces `_total` suffix rule.
3. Extract shared S3 + retention; add WAL-expiry-with-base rule; add tier lifecycle (P1).
4. TLS hot-swap via atomic swap, not restart; keep old-key decrypt (P1).
5. Config watch: symlink-safe + hash + validate gate (P1).
6. Health: add phi-accrual option + liveness/readiness/startup split (P2).
7. Metrics: cardinality cap + `_total` audit (P2).

## Verification
- v1.1 `cargo test -p shim-core --lib retry:: bus::` timed out on first full build (>120s); v1.2 adds 4 (storage) + 4 (failure) + 2 (cert_bundle) + 3 (metric_guard) + hotreload helpers - NOT green-confirmed in this env. Re-run `cargo test -p shim-core -p queue-shim -p scheduler-shim -p tls-shim -p config-shim` before merge.
- Lean v1.2 adds: severity gate, retry None-exactness, WAL-pinned liveness, tier monotonicity, rotation detection, cardinality overflow monotonicity (all `rfl`/`simp`, no `sorry`). Run `lake build` in `lean/`.
- Repeat loop: SPEC v1.3 completes the additive migration bridges; loop-14+ does destructive unification (delete duplicated S3/retention/retry code, enforce core-only) + E2E chaos/perf validation.

## Loop-13 bridges (additive, no behavior break)
- `BackupShim::{s3_dest,expired_via_shared_policy}` - maps `backup_history` to `RetentionRecord` and calls `storage::expired_records`; old `cleanup_retention` kept.
- `ArchivalShim::{tier_via_shared_policy,s3_dest}` - maps local day thresholds onto `storage::tier_for_age`; local `StorageTier` kept, conversion explicit.
- `SchedulerShim::retry_delay_core` - canonical Full-jitter via `shim_core::compute_delay`; historical `retry_delay` (capped+50%) kept for compat.
- Lean v1.3: `s3Key`, `coreDelay` bound, `canonWatch` idempotence.
- Lean v1.4-loop14: `expired_subset_known` (no phantom deletes), `prune_never_empty` (ring keeps ≥1).
- Loop-14 bugfix: `PhiAccrual::phi` was `-log10(CDF)` (decreases when late) → fixed to `-log10(1-CDF)`; `phi_rises_when_late` now green.

## Loop-15 cutover (historical to core, WAL E2E - additive with rollback)
- `SchedulerShim::retry_delay_for_attempt` - execution path now core Full-jitter by default; `SCHEDULER_RETRY_MODE=legacy` rollback; `retry_delay` kept as legacy alias. Lean: `core_within_hist_upper`, `hist_upper_ge_cap`.
- `BackupShim::{record_wal,wal_count,cleanup_retention_wal_aware}` + `WalEntry{base_name}` - E2E pgBackRest rule; orphan WAL falls back to age. `expired_via_shared_policy` now includes WAL. Lean: `walKeep` pinned/orphan theorems.
- `ArchivalShim::expired_via_shared_policy` - parity bridge mapping `archive_log` to `storage::expired_records`; legacy per-record `retention_until` kept.

## Loop-16 deprecation window (no destructive delete yet)
- Audit: `cleanup_retention` (6 in-repo tests), `retry_delay` (2 tests + rollback env), `is_retention_expired` (1 test), `queue-shim::retry_delay` already core-delegated - deletion would break callers, so deprecation docs only.
- Hardening: `storage::expired_scales_10k_no_phantoms` (10k mixed bases/WAL, expired subset of known, live pins hold), `failure::phi_monotonic_under_bursty_intervals` (jittery heartbeats still monotonic). Lean: `legacy_window_safe`, `wal_bridge_complete`.

## Loop-21 config ladder + bus boundary (semantics-only, no new deps)
- `precedence_winner` (env>file>default) + `first_unknown_key` (strict gate names typo) + tests; `ShimBus::delivery_guarantee` (at-most-once vs outbox-kit durable) + test. Lean: `env_beats_file`, `file_beats_default`, `default_last_resort`, `drops_bounded`.

## Loop-20 estate-adapter spikes (semantics-only, no new deps)
- `http_status_compatible` (healthkit readiness: degraded 200 default / 503 strict, unhealthy 503) + test; `estate_budget_compatible` (per-metric ≤ registry budget) + test. Full `healthkit`/`metrics-kit` migration stays a later loop (needs dep + axum-route work). Lean: `degraded_stays_in_pool`, `degraded_strict_drains`, `unhealthy_always_503`, `budget_composes`.

## Loop-19 dogfooding audit (wyattau estate, no redundancy)
- Checked `github.com/WyattAu` repos + `estate-integration` dogfooding suite. Already dogfooded: `validkit` (validation), `blobkit` (S3/local store), `otelkit` (OTLP), `loop-retry` (dev). Good - keep.
- Known overlaps, intentionally NOT duplicated: `healthkit` (K8s livez/readyz/startupz, concurrent checks, sqlx/redis probes) vs our `health.rs`/`failure.rs` - our edge is phi-accrual (`PhiAccrual`) + probe-kind split; probe plumbing should migrate to `healthkit` in a future loop, not re-implemented here. `metrics-kit` (lock-free registry, `with_max_series` budget, OpenMetrics) vs our `metric_guard`/prometheus HashMap - our cap semantics align (`2000` default) but stay adapter-only; full migration is a later loop. `envstack`/`config-kit` (layered env>TOML>defaults) vs our `Config` - same precedence; no new config engine here. `outbox-kit`/`breaker`/`eventbus-kit` (durable dispatch) vs our in-process `ShimBus`/retry - different scope (durable vs lossy); boundary documented, see DLQ audit. `estate-integration` proves crates compose; EvergreenShims has no suite there yet - candidate follow-up.
- Dedup done here: `ArchivalShim::StorageTier` ↔ `shim-core::storage::StorageTier` total `From` both ways (`tier_via_shared_policy` now one-liner); Lean `tier_roundtrip`. Queue DLQ audit: `test_dlq_timing_exact_no_jitter` locks None-mode exactness (Lean `dlq_exact_vs_jitter`) - scheduler Full-jitter split is intentional.

## Loop-28 scheduler rollback lock (no behavior change)
- `test_retry_for_attempt_legacy_rollback`: `SCHEDULER_RETRY_MODE=legacy` dispatches to the legacy shape ([capped, 1.5×capped]); `retry_delay_for_attempt` under default env stays core (≤ cap). Both env-touching tests now `#[serial]` (`serial_test` added to scheduler-shim dev-deps). Locks why deletion stays blocked: legacy can exceed cap, core cannot. Lean: `dispatch_defaults_core`, `dispatch_legacy_opt_in`.

## Loop-27 healthkit group rollup adapter (no new dep, no behavior change)
- `shim-core::health::{group_status, join_checks}`: worst-of rollup (Unhealthy > Unknown > Healthy, empty = Healthy) + concurrent probe runner with per-probe timeout (timeout/panic → Unhealthy fail-closed). Boxed futures so tcp/exec/custom probes share one group. Mirrors `healthkit` `HealthRegistry` semantics; full migration later. 3 new tests. Lean: `groupStatus`, `unhealthy_dominates`, `unknown_without_unhealthy`, `healthy_when_empty`.

## Loop-26 phi packet-loss gate (no API change)
- `PhiAccrual` new `phi_tolerates_packet_loss_no_false_positive`: 50% loss (200ms observed) - 100ms gap stays under threshold 8.0, 30s outage trips. Locks phi-accrual differentiator vs healthkit latency thresholds. Lean: `phiLevel`, `phi_rises_when_late`, `phi_loss_no_false_positive`.

## Loop-25 Lean green on 4.35.0 (proof fixes, no API change)
- `lean lean/ShimSpec.lean` now passes with zero errors (was 15+ errors: `Nat.min_le_right`→`min_le_left`, `prefix` param renamed - reserved keyword in 4.35, `interval_cases` replaced - Mathlib-only, `winner` nested-match parens, `prune`/`wal_bridge`/`hist` tactic fixes). Env runs Lean 4.35.0; `lean-toolchain` still pins 4.15.0 - follow-up: bump toolchain or add `lakefile` so `lake build` works. `lean/README.md` run line updated to single-file `lean ShimSpec.lean` until then.

## Loop-24 perf gate: `storage_expired_100k` bench (no API change)
- Added `bench_storage_expired_100k` (50k bases + 50k WAL, pgBackRest rule) to `crates/benchmarks`. `cargo check --benches` clean; full `cargo bench` timed out in slow dev env - CI collects wall-time. Correctness gate stays `expired_scales_10k_no_phantoms` (expired ⊆ known). Lean: `expired_subset_bounded`.

## Loop-23 archival per-table shared policy (bug fix, no API break)
- `ArchivalShim::expired_via_shared_policy` now groups by table: `retention_rules[table].age_days` wins, else global `retention_days`. Previously it applied the global to all tables (wrong when per-table rules exist). `retention_until` minting already used per-table ages, so shared now matches minting but applies current rules retroactively. Ghosts (unparsable `archived_at`) still expire via epoch 0. New `test_shared_policy_respects_per_table_retention` locks it. `purge_expired` still `retention_until`-based (stale-rule + ghost-retain semantics) - unification to shared deferred to 3.0.0. Lean: `per_table_short_expires`, `per_table_global_lives`.

## Loop-22 deprecation window narrowed (no deletion per STABILITY.md)
- Backup: 6 retention tests migrated from `cleanup_retention()` to `cleanup_retention_wal_aware(now)`; sole remaining legacy use is `test_legacy_delegates_to_shared_when_no_wal` (scoped `#[allow(deprecated)]`, module-level allow removed). `BackupState::cleanup_retention` delegation unchanged. Deletion still blocked until 3.0.0 (workspace v2.0.0).
- Archival: `test_is_retention_expired` isolated as sole legacy lock (scoped allow, module allow removed). `purge_expired` still uses `retention_until` semantics (≠ shared `archived_at`+days) so helper cannot be deleted until purge migrates. Lean: `wal_aware_no_wal_is_base`, `legacy_isolated_single_lock`.
- Scheduler legacy untouched (behavior differs: can exceed cap) - `SCHEDULER_RETRY_MODE=legacy` window stays.

## Loop-18 stability-policy deprecation (STABILITY.md: deprecated >= 1 minor before removal)
- `#[deprecated(since="2.1.0")]`: `SchedulerShim::{retry_delay,retry_delay_legacy}`, `BackupShim::cleanup_retention`, `ArchivalShim::is_retention_expired`. Removal no earlier than 3.0.0. Test modules carry `#![allow(deprecated)]`.
- Canonical: `retry_delay_for_attempt`/`retry_delay_core`, `cleanup_retention_wal_aware`/`expired_via_shared_policy`. Lean: `core_dispatch_total`.

## Loop-17 internal unification (no API break)
- `BackupState::cleanup_retention` now delegates to `storage::expired_records` (base-only view); duplicated cutoff logic deleted. Public `cleanup_retention()` kept as thin wrapper; `test_legacy_delegates_to_shared_when_no_wal` locks equivalence. Full WAL-aware path remains `cleanup_retention_wal_aware`. Scheduler `retry_delay` legacy kept (behavior differs: can exceed cap) - removal still blocked. Lean: `base_only_unified`, `legacy_delegates_safe`.
