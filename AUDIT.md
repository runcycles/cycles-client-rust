# Protocol Conformance Audit — Rust Client

## 2027-01-02 — Audit exception for a development-only dependency, and no `uuid` 1.27+ proposals

**Problem.** Cargo Audit fails on `main` and on every pull request that changes `Cargo.toml`, `Cargo.lock` or the audit workflow, because of RUSTSEC-2026-0733: `eventsource-stream` 0.2.3 panics when a stream starts with a UTF-8 byte order mark. The advisory lists no fixed version. Separately, Dependabot keeps proposing `uuid` versions that need Rust 1.89, which cannot pass while this crate supports Rust 1.88 (pull request #135).

**Change.** The audit command ignores that one advisory; other vulnerabilities and unmaintained, unsound or yanked dependencies still fail the check. `eventsource-stream` comes only from the dev-dependency `async-openai`, which the `async_openai_completion` example uses, so users of `runcycles` do not get it through this crate. Dependabot ignores `uuid` 1.27.0 and later, matching the limit in `Cargo.toml`. The ignore can also hide a Dependabot security update for `uuid`, but the weekly Cargo Audit run still reports advisories for the locked version.

**Verification.** `cargo tree -i eventsource-stream -e normal` finds no path to the crate, and with dev-dependencies included the only path is through `async-openai`. No source, dependency or lockfile change.

## 2026-12-10 — `with_cycles` settlement failures get their own error (0.5.0, breaking)

**Problem.** `with_cycles` propagated `guard.commit(...)` errors with `?`. A commit rejected with `409 BUDGET_EXCEEDED` or `OVERDRAFT_LIMIT_EXCEEDED` maps to `Error::BudgetExceeded`, the same variant as a `DENY` on the reservation, and transport, 5xx and deserialization errors are likewise identical before and after the closure. A caller could not tell from the error whether the guarded work had run, so documented fallback and retry patterns needed a caller-side "the closure started" flag, and code without one could pay twice (fallback after paid work) or hide spend. The Python `@cycles` decorator and TypeScript `withCycles` handle commit request failures (HTTP and transport) internally and do not raise them to the caller, so they have no such ambiguity; they do propagate failures in settlement setup, such as a failed journal write, after the work succeeded.

**Fix.** After the closure returns `Ok`, a commit error is wrapped in the new `Error::SettlementFailed { reservation_id, commit_error: Box<Error> }`; every other `with_cycles` error is now known to come from before or inside the closure. `is_retryable()` is `false` (retrying `with_cycles` re-runs the work; the commit error inside may itself be retryable with its original key), `retry_after()` delegates to `commit_error`, `error_code()`/`status()`/`request_id()`/`is_budget_exceeded()` return nothing for the wrapper so a helper check can't mistake it for a denial, and `settlement_error()` returns `commit_error`. Like `CommitPending` and `CommitRecoveryFailed`, the inner error is shown in the message and is not a `std::error::Error::source()`. `requires_durable_replay` classifies the variant by its source (the commit path never produces it). `CycleGuard::commit` and journaling are unchanged, and the wrapper only re-labels their result: the inner error is `CommitPending` when the settlement is queued for replay, and the raw commit error otherwise (for example a terminal rejection such as `409 BUDGET_EXCEEDED`, or any failure with journaling off). Only `CommitPending` confirms queuing; the docs leave journal state unspecified for other errors. Adding a variant to the public enum and changing what `with_cycles` returns is breaking, so this needs a minor release.

**Verification.** New tests: a commit `409 BUDGET_EXCEEDED` after the closure returns `SettlementFailed` (reservation ID, `BudgetExceeded` inside, outer `is_budget_exceeded()` false, not retryable, no release sent, `Display` names the reservation, no `source()`); a `503` commit with journaling off is `SettlementFailed` with a retryable source, a non-retryable wrapper and `retry_after()` from `Retry-After`; with journaling on, `SettlementFailed` wraps `CommitPending`; with journaling on, a `409 BUDGET_EXCEEDED` commit is `SettlementFailed` wrapping `BudgetExceeded` and leaves no journal record; `settlement_error()` on other variants; and the replay classification arm. `cargo fmt`, `cargo clippy --all-targets --all-features -- -D warnings` clean; all tests pass.

## 2026-12-10 — Keep the budget error code (0.4.0, breaking)

**Problem.** The runtime spec's `ErrorCode` distinguishes `BUDGET_EXCEEDED`, `OVERDRAFT_LIMIT_EXCEEDED` and `DEBT_OUTSTANDING` on `409`. `Error::from_response` mapped all three to `Error::BudgetExceeded`, which had no code field, and `error_code()` answered `BudgetExceeded` for the variant. Callers could not tell an exhausted budget from an exceeded overdraft limit or outstanding debt, which need different remedies, and the 0.3.5 replay discard log recorded `BUDGET_EXCEEDED` for all three (noted as a limitation in the entry below). The Python client keeps the code (`OverdraftLimitExceededError`, `DebtOutstandingError`).

**Fix.** `Error::BudgetExceeded` gains `code: ErrorCode`, set from the response's `error` on `409`. For a `DENY` decision on `reserve`, `code` is the `reason_code` when it parses to `OverdraftLimitExceeded` or `DebtOutstanding`, otherwise `BudgetExceeded` (unchanged for other reasons, such as `BUDGET_FROZEN`). A `DENY` whose `reason_code` is outside the spec's known `DecisionReasonCode` values (v0.1.25 base plus the v0.1.26 runtime extension) is logged at `WARN` in the shared reservation-create path (`reserve`, `create_reservation`, `create_reservation_with_metadata`, dry runs included) and in `decide`, with the raw response returned unchanged, as the spec's extensibility rule requires ("log them and map to generic DENY handling"); before this change it was not logged. `error_code()` returns the field. New `is_overdraft_limit_exceeded()` and `is_debt_outstanding()` check `error_code()`, so they also answer for an `Error::Api` carrying the code. `is_budget_exceeded()`, `is_retryable()`, `status()` and durable-replay classification are unchanged. Adding a field to a public variant is a breaking change, so this needs a minor release.

**Verification.** New tests: a `409` for each of the three codes yields `Error::BudgetExceeded` with the matching `code`, `error_code()` and helpers; `reserve` maps `DENY` reason codes (the three budget codes, `BUDGET_FROZEN`, an unknown reason, and none) to the expected code with `status()` `None`; the helpers on the variant and on `Error::Api`; unit tests that every known reason maps to the right code without a warning, that a non-DENY response is not logged, and that an unknown reason warns with its `reason_code` and endpoint; and restart replay of a commit rejected with `409 OVERDRAFT_LIMIT_EXCEEDED` logs `error_code="OVERDRAFT_LIMIT_EXCEEDED"` (this test fails against the previous source). `cargo fmt`, `cargo clippy --all-targets --all-features -- -D warnings` clean; 275 tests pass.

## 2026-12-09 — Log settlements discarded by journal replay (0.3.5)

**Problem.** `replay_pending_record` and `replay_event` map a non-retryable error that does not require durable replay to `ReplayOutcome::Terminal`, and the record is discarded. Neither arm logged anything, so a journaled expired-commit fallback rejected during startup or `flush_pending_commits` replay (for example `409 BUDGET_FROZEN`, or `404 NOT_FOUND` after the budget was deleted) disappeared without a trace, and the flush count included it with real settlements. The live `ReservationGuard::commit` path logs a rejected fallback event at `ERROR`, as the Python, TypeScript and Java engines do on replay (they log an ordinary terminal commit rejection at `WARN`). Found by the docs review of the monitoring guide's fallback-failure row.

**Fix.** Both terminal arms call `log_replay_rejection`, which logs at `ERROR` with `reservation_id`, `settlement` (`commit` or `event fallback`), `status` (number), `error_code` (the protocol spelling, such as `NOT_FOUND`), `request_id` and the error. Absent values are omitted rather than logged as `None`. The message does not claim the spend is lost: a commit replay can get `409 RESERVATION_FINALIZED` because the reservation was already settled under another key, so it asks the operator to check whether the spend was recorded. Commit rejections log at `ERROR` too, because replay discards them without a caller to return the error to. The discard decision and the `flush_pending_commits` return value (terminal outcomes, counted even if deleting the file fails) are unchanged. Limitation: a `409` with `BUDGET_EXCEEDED`, `OVERDRAFT_LIMIT_EXCEEDED` or `DEBT_OUTSTANDING` is classified as `Error::BudgetExceeded`, whose `error_code()` reports `BudgetExceeded` for all three, so the logged `error_code` is `BUDGET_EXCEEDED` for all three; the logged `request_id` identifies the server-side record. Preserving the original code would mean adding a field to that public variant, which is out of scope for a patch release.

**Verification.** New `tests/replay_logging_test.rs` runs real restart replay against `wiremock` on a current-thread runtime with a captured `tracing-subscriber` (new dev-dependency): a fallback event rejected with `404 NOT_FOUND` and a commit rejected with `400 INVALID_REQUEST` each log exactly one `ERROR`, and the tests assert every field (`reservation_id`, `settlement`, `status`, `error_code`, `request_id`, `error`) by name and value; a commit retained after `401` logs no discard. Downgrading the log to `WARN` fails both rejection tests. The retained-record test waits until replay persists the 401's `Retry-After` as `not_before_ms` before checking that no discard was logged. `cargo fmt --check` and `cargo clippy --all-targets --all-features -- -D warnings` are clean; 269 tests pass.

## 2026-12-09 — Fallback events send an explicit overage policy (0.3.4)

**Problem.** `ReservationGuard::event_fallback_request` set `overage_policy: None`, relying on the spec default `ALLOW_IF_AVAILABLE` ("never rejects"). cycles-protocol runtime 0.1.25.19 removed that schema default: an omitted policy now inherits the deepest budget's `commit_overage_policy`, then the tenant's `default_commit_overage_policy`. cycles-server 0.1.25.64 implements it, so against an inherited `REJECT` with insufficient funds the fallback event returned `409 BUDGET_EXCEEDED` and spend that had already happened went unrecorded.

**Fix.** New fallback requests set `Some(CommitOveragePolicy::AllowIfAvailable)`, matching cycles-spring-ai-starter 0.4.1 and the Python (0.5.4) and TypeScript (0.4.4) clients. Journal replay sends the stored `event_fallback_body`, so records written by 0.3.3 or earlier keep their original payload and idempotent replays still match.

**Verification.** `recovery_test.rs` asserts `"overage_policy": "ALLOW_IF_AVAILABLE"` on the wire. `journal_test.rs::expired_commit_persists_event_mode_before_restart_replay` asserts the journaled body carries the policy, rewrites the record without it (the 0.3.3 shape), and asserts the restart replay sends exactly the stored body. `cargo fmt --check` and `cargo clippy --all-targets --all-features -- -D warnings` are clean; 266 tests pass.

**Dependency.** `serde`, `serde_core` and `serde_derive` 1.0.229 were yanked upstream, failing the `cargo audit -D warnings` job; the lockfile moves to 1.0.230. No `Cargo.toml` change.

## 2026-12-08 — `with_cycles` falls back to client subject defaults (0.3.3)

**Problem.** `with_cycles` used `config.subject.unwrap_or_default()`, so it never read the client's `tenant`, `workspace`, `app`, `workflow`, `agent` or `toolset` defaults (builder or `CYCLES_*` env). Without an explicit `.subject(...)` on every call the subject was empty and `validate_subject` rejected the reserve. Python's `@cycles` and TypeScript's `withCycles` fill each unset field from the client config. Found by the docs-vs-implementation review (finding C7): the docs' Rust samples omitted `.subject(...)` and failed.

**Change.** `subject_with_client_defaults` merges field by field: a non-empty value on the call wins, otherwise the client default, otherwise unset. Empty strings count as unset, as in Python (`if not val`); TypeScript differs here (`resolved ?? default` keeps an explicit `""` and then omits it), so an explicit empty field with a client default sends the default in Rust and Python but nothing in TypeScript. `dimensions` passes through; the client has no default for it. Validation still runs in `reserve`, so a call with neither a subject nor client defaults still fails before any request is sent. `CyclesClient::reserve` (the guard-producing API) and `create_reservation` (the raw request) are unchanged; they send the subject they are given. Before the fix the failure was local: `reserve` validated the empty subject and returned `Error::Validation` without a request.

**Tests.** `tests/lifecycle_test.rs` compares the complete wire `subject`: a call without a subject sends all six client defaults, each with a distinct value; an explicit workspace wins, an empty agent falls back to the client's agent, the missing tenant is filled and dimensions pass through; an empty client default (`app`) is omitted entirely; no subject and no defaults returns `Error::Validation` with no request sent. Full suite green, clippy (`-D warnings`) and fmt clean, tarpaulin 95.87% (lifecycle.rs 60/60). Version 0.3.3.

**Dependencies.** The PR's `cargo audit --deny warnings` job failed on advisories published since main last passed: `serde_json` 1.0.154 (RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659; fixed in 1.0.157) and a yanked `pin-project-lite` 0.2.17 (via `tracing`). The lockfile moves to `serde_json` 1.0.157 and `pin-project-lite` 0.2.19; `Cargo.toml` constraints are unchanged. The full suite (266 tests) passes on the 1.88 MSRV toolchain.

## 2026-11-23 — Dependency review

PR #116 updates the Scorecard action to its verified upstream v2.6.0 commit (`23f22cd`). The Rust 1.88 CI job for PR #117 rejected `uuid` 1.29.3 because it requires Rust 1.89. The SDK keeps its existing `uuid` constraint and locked version 1.26.1.

The same PR's security audit identified `url` 2.5.8 in the existing dependency tree. The lockfile updates `url` to 2.5.9, the patched version for [RUSTSEC-2026-0592](https://rustsec.org/advisories/RUSTSEC-2026-0592.html), and `form_urlencoded` to 1.2.3. Cargo 1.88 resolved the updated lockfile.

## 2026-11-16 — Rust 1.88 compatibility and QUIC security maintenance (PR #115)

Retains UUID 1.26.1 and bounds its dependency range below 1.27: upstream UUID
1.27 through 1.29.2 require Rust 1.89, while this SDK declares and tests Rust
1.88. The proposed UUID update is therefore replaced with a compatible
dependency maintenance change rather than raising the supported minimum.

Updates locked quinn-proto to 0.11.19 and quinn-udp to 0.5.16, the patched
versions for RUSTSEC-2026-0523, RUSTSEC-2026-0524, and RUSTSEC-2026-0538.
Both patched releases declare Rust 1.85 support. Application source and
authoritative YAML contracts are unchanged. Stable and Rust 1.88 tests,
durable recovery conformance, cargo audit, and the existing 95% coverage
gate must pass before merge.

## 2026-11-11 - Dependabot dependency review

PR #113 updates the async-openai development/example dependency from 0.42.2 to 0.43.0. Updates locked Hyper from 1.8.1 to 1.12.0 and want from 0.3.1 to 0.3.2 to remove unmaintained pin-utils (RUSTSEC-2026-0441), which blocked cargo audit --deny warnings. Also updates locked rustix from 1.1.4 to 1.1.6, the patched release for RUSTSEC-2026-0486 (unsound zero-length extended-attribute buffer handling), identified by the refreshed audit database. Cargo also normalizes Windows dependency edges without changing their package versions. Hyper 1.12.0 declares Rust 1.63 minimum; the client retains Rust 1.88. Stable/MSRV tests, example compilation, durable recovery conformance, coverage, and the unchanged strict audit must pass before merge.

Includes current main. Application source and authoritative YAML contracts are unchanged. Existing test, coverage (at least 95% lines), conformance, and security gates remain enabled and must pass before merge.

## 2026-10-30 — Dependabot Tokio and lockfile security review

PR #110 updates Tokio from 1.53.3 to 1.54.1. The client retains its declared
Rust 1.88 minimum (Tokio 1.54 requires Rust 1.85). The lockfile also updates
ctutils to 0.4.4, rustls-webpki to 0.103.16, webpki-root-certs to 1.0.10,
and webpki-roots to 1.0.10, addressing RUSTSEC-2026-0385, -0382, -0383,
and -0381 respectively, which blocked the original PR's cargo audit.

Runtime source and authoritative YAML protocol contracts are unchanged.
Rust stable/MSRV tests, durable recovery conformance, cargo audit, and the
existing 95% coverage gate must pass on this updated commit before merge.

## 2026-10-19 — Dependabot dependency review

Consolidates the following reviewed updates on current main:

- PR #104: fix(deps): bump proptest from 1.11.0 to 1.12.0
- PR #106: fix(deps): bump github/codeql-action/upload-sarif from 4.38.3 to 4.39.0
- PR #107: fix(deps): bump ossf/scorecard-action from 2.4.4 to 2.5.0

Workflow actions remain pinned to verified upstream commit SHAs. Existing supported runtime versions, application code, and YAML protocol contracts are preserved. Existing lint, build, test, coverage, conformance, and applicable security checks must pass on the combined commit before merge; coverage requirements are not lowered.

Also updates locked quinn-proto to 0.11.18 and rustls to 0.23.46 to resolve the nine RustSec findings in the dependency PR audit (RUSTSEC-2026-0338 through 0342 and 0346 through 0349). UUID PR #103 is declined because UUID 1.28.0 requires Rust 1.89; this client retains its declared Rust 1.88 minimum and UUID 1.26.1.


## 2026-10-14 — Dependency maintenance

Dependabot PR #100 updates the SHA-pinned CodeQL SARIF uploader to 4.38.3 and includes current main. SDK source and protocol fixtures are unchanged. UUID 1.27.0 PR #99 is declined because it requires Rust 1.89 while this client declares and tests Rust 1.88. Both supported Rust toolchain checks and durable recovery conformance must pass before merge; coverage gates remain enabled.

## 2026-09-24 — Dependency maintenance

Consolidates Dependabot PRs #92 and #91: the async-openai development
dependency moves from 0.41.3 to 0.42.0 and the SHA-pinned CodeQL uploader
moves to 4.38.0. Updates the locked rustls release to at least 0.23.45 to
resolve RUSTSEC-2026-0285, which blocked the dependency PR security audit.
Reference: https://rustsec.org/advisories/RUSTSEC-2026-0285.html

Runtime implementation, public APIs, protocol fixtures, and the Rust 1.88 MSRV remain
unchanged. Added regression coverage for client debug credential redaction,
error diagnostic/source preservation, malformed successful GET/POST bodies,
status/retry metadata on non-JSON gateway errors, and rejection of non-object
JSON in successful reserve/extend/commit/event responses. Additional cases
reject malformed nested amounts/caps/balances/evidence and preserve legacy
journal records on migration collisions while verifying migration/discard.
The previous 94.16% line-coverage baseline fell below the repository requirement;
`tarpaulin.toml` now enforces a 95% minimum without excluding source files.
Stable/MSRV tests, durable recovery conformance, coverage, and cargo audit
remain required validation for the consolidated update.

- **Date:** 2026-09-01 (dependency maintenance — `uuid` 1.24.1 → 1.26.0;
  transitive `h2` 0.4.13 → 0.4.16 resolves RUSTSEC-2026-0258, and
  `chacha20` 0.10.1 → 0.10.2 replaces the yanked release. No source or
  protocol behavior changes.),

- **Date:** 2026-07-30 (no runtime change — durable recovery CI now emits and
  uploads the profile 0.3 machine-readable evidence report even on failure,
  and the README links its recovery-conformance badge to the public SDK
  matrix. The report binds all 12 scenarios and exact native tests to the SDK
  commit, protocol commit, catalog digest, and Actions run.),

- **Date:** 2026-07-28 (v0.3.2 — durable pending-commit journal aligned with
  the cross-SDK recovery profile. Actual spend is atomically journaled before
  the first commit request; retry/auth/ambiguous outcomes survive restart;
  expired commits switch durably to event mode; 429 floors persist as absolute
  times; tenant identity survives key rotation; corrupt records quarantine;
  concurrent replay is same-key safe. Async and blocking clients expose
  bounded flush. Settlement records are removed only for schema-valid HTTP 200
  commits or HTTP 201 events; other 2xx outcomes remain ambiguous.
  `Error::CommitPending` prevents unresolved durable outcomes from
  masquerading as safe-to-compensate terminal errors. All 250 unit,
  integration, and doc tests pass (12 live tests ignored); tarpaulin line
  coverage is 95.06%, including restart replay, event-mode replay, and
  rate-limit persistence.),

- **Date:** 2026-07-17 (v0.2.7 — commit-retry wiring fix: `CommitRetryEngine` (`src/retry.rs`) existed with complete backoff logic but carried `#[allow(dead_code)]` and was never instantiated outside its own unit tests, so the documented `retry_*` config knobs (builder methods, `CYCLES_RETRY_*` env vars, README) were silent no-ops — and a transient commit failure permanently leaked the reservation until server-side TTL expiry, because `guard.commit()` sets `finalized = true` and consumes the guard before the network call, so `Drop` performs no best-effort release and the caller cannot retry. `ReservationGuard::commit` now retries retryable failures (transport errors, 5xx, error codes the protocol classifies transient per `Error::is_retryable`, incl. the `Unknown` forward-compat arm) **inline** with exponential backoff — the fire-and-forget design originally sketched in the dead code was rejected in adversarial review because it (a) let the retry window outlive the cancelled heartbeat and die on `RESERVATION_EXPIRED`, (b) broke the "commit `Err` is final" invariant, enabling double-charge via caller compensation racing a late background commit, and (c) silently lost pending retries on runtime shutdown (detached `tokio::spawn`). Inline semantics restore all three properties: the heartbeat now stays alive until the commit outcome is final (cancelled after, with `Drop` as backstop), `Ok`/`Err` from `commit()` is definitive, and no detached task exists. Retries reuse the original `CommitRequest` — same idempotency key — so a commit that already landed server-side cannot double-charge. Both `#[allow(dead_code)]` attributes removed; `CyclesClientBuilder` gained the three missing retry setters (`retry_initial_delay`, `retry_multiplier`, `retry_max_delay`). `tests/retry_test.rs` — previously titled "Tests for CommitRetryEngine" while never exercising the engine — rewritten as four end-to-end reserve→commit wiremock tests (retry-until-success with idempotency-key-reuse and upper-bound `.expect` assertions, exhaustion, non-retryable-final, retry-disabled-final); shared reserve-mock scaffolding extracted to `tests/common/mod.rs` (also used by `guard_test.rs`). README documents the retry semantics. Coverage 96.12%. Follow-up same day: `Cargo.lock` `quinn-proto` 0.11.14 → 0.11.16 for RUSTSEC-2026-0185 (remote memory exhaustion; flagged by the scheduled cargo-audit run of 2026-07-13) and `anyhow` 1.0.102 → 1.0.103 for RUSTSEC-2026-0190 (`Error::downcast_mut()` unsoundness; the CI gate runs `cargo audit --deny warnings`, so unsound-warnings fail too). Both transitive dependencies.), 2026-07-10 (v0.2.7 — `TENANT_CLOSED` error-code support per runtime spec v0.1.25.13 (`cycles-protocol-v0.yaml`, runcycles/cycles-protocol#125): `ErrorCode::TenantClosed` variant with serde string mapping `"TENANT_CLOSED"`, plus `Error::is_tenant_closed()` helper mirroring `is_budget_exceeded()`. Purely additive — previously the code hit the `#[serde(other)] Unknown` forward-compat arm, which deserialized cleanly but reported the 409 as retryable via `ErrorCode::Unknown.is_retryable()`; now typed and non-retryable. The 409→`Error::BudgetExceeded` classification is intentionally unchanged (TENANT_CLOSED is tenant-state, not budget-family; it surfaces as `Error::Api`). Serde roundtrip + `Error` helper + wiremock regression tests added. Also `LIMIT_EXCEEDED` per runtime spec v0.1.25.12 (revision 2026-07-04, HTTP 429 rate limiting on the public evidence/JWKS endpoints, `Retry-After` / `X-RateLimit-Reset` headers): `ErrorCode::LimitExceeded` variant added in spec declaration order (`TenantClosed` relocated after it to mirror the spec exactly), classified retryable by `ErrorCode::is_retryable()` — 429 is transient; `Error::is_retryable()` inherits this via the code arm, preserving the prior `Unknown → retryable` fallback semantics, now typed. Enum-only, matching the `BudgetFrozen`/`BudgetClosed` sibling pattern (no `Error` helper, no 409-classification change). Serde roundtrip + retryability + wiremock 429 tests added.), 2026-07-04 (v0.2.7 — `reserve()` no longer panics on additive `Decision` values (fleet audit, #56 item 1): an unknown decision deserializes to `Decision::Unknown` via `#[serde(other)]`, bypassed `is_denied()`, and hit `.expect("reservation_id must be present…")`. Unknown/additive decisions now return `Error::Validation` regardless of `reservation_id` presence — `reserve()` gates on positive `Decision::is_allowed()`, not merely non-denial (review follow-up on the first cut, which still built a guard when an id happened to be present). Wiremock regression test added; full suite green. Remaining audit findings tracked in #56.), 2026-05-22 (v0.2.6 — `expires_*` / `finalized_*` ISO-8601 window-filter fields added to `ListReservationsParams` plus optional `finalized_at_ms` field added to `ReservationSummary` per `cycles-protocol-v0.yaml` revision 2026-05-22 (runcycles/cycles-protocol#98); closes the Rust-client side of runcycles/cycles-server#162. Four new `Option<String>` fields on the params struct (`expires_from`, `expires_to`, `finalized_from`, `finalized_to`), one new `Option<u64>` field on the response struct (`finalized_at_ms`, with `#[serde(default)]` for back-compat with pre-v0.1.25.21 servers). Wire-format regression tests + finalized_at_ms deserialization tests added. 134 tests pass; clippy + doc-tests clean.), 2026-05-21 (v0.2.5 — `from` / `to` ISO-8601 window-filter fields added to `ListReservationsParams` per `cycles-protocol-v0.yaml` revision 2026-05-21; closes the Rust-client side of runcycles/cycles-server#159. Both `Option<String>`, both inclusive bounds on `created_at_ms`, both serialize via `#[serde(rename = "...")]` to land on the wire under the spec-mandated names. Pure additive struct change — callers using `Default::default()` or struct-update syntax stay compile-clean. Wire-format regression test added using wiremock's `query_param` matcher. 134 tests pass; clippy + doc-tests clean.), 2026-04-10 (protocol conformance), 2026-04-19 (supply-chain coverage — cargo-audit workflow added), 2026-05-08 (crates.io metadata refresh — description and keywords broadened to cover spend / risk / audit, no behavioral changes)
- **Spec:** `cycles-protocol-v0.yaml` v0.1.25 (OpenAPI 3.1.0)
- **Client:** Rust 1.88+ (MSRV), reqwest 0.12, serde 1, tokio 1, bon 3
- **Cross-reference:** [cycles-server AUDIT.md](https://github.com/runcycles/cycles-server/blob/main/AUDIT.md)
- **Supply-chain coverage:** `.github/workflows/cargo-audit.yml` runs `cargo audit` against rustsec/advisory-db on PRs touching `Cargo.lock` / `Cargo.toml`, on push to `main`, and weekly (Monday 06:00 UTC). Fills the gap left by CodeQL default-setup, which has no Rust analyzer.

---

## 2026-07-28 — durable settlement replay (v0.3.2)

The Rust SDK now claims the durable recovery profile rather than its prior
inline-only model. `src/journal.rs` implements the fleet's version-1 record
shape and PBKDF2 partition fingerprint. `ReservationGuard::commit` writes the
record before its first request, persists `Retry-After` before sleeping,
switches to event mode before expired-reservation fallback, and returns
`CommitPending` only when the unresolved outcome is durably queued. Replay is
automatic inside Tokio and explicitly drainable with a bounded timeout; the
blocking client owns a replay worker without blocking construction. Tests
cover cross-language fingerprint pins, atomic record/load/discard, corrupt
quarantine, restart replay under API-key rotation, event-mode replay, 429
timing, and strict schema-valid settlement success predicates.

## 2026-07-27/28 — heartbeat extend-drift fix: `remaining_ttl_ms` normative scheduling + grant-ledger fallback (v0.3.1)

Final self-review correction: the strict success predicate is uniform in both
server-authoritative and fieldless fallback scheduling. Only a complete,
schema-valid HTTP 200 create/extend response succeeds; malformed or non-200
2xx responses remain ambiguous and recover with the same key. The create
deadline covers the whole attempt, one same-key create recovery is allowed,
post-receipt setup time is deducted, and reliable pre-field RTT samples stay
in the safety budget. This supersedes older any-2xx wording below.
The final suite passes 217 unit/integration tests plus 8 doctests (12 live
tests ignored); tarpaulin line coverage is 95.17%.

P1 liveness, fleet-wide (same bug in all four SDKs). The spec's `extend_by_ms`
is relative to the reservation's *current* `expires_at_ms`, not request time,
but `src/heartbeat.rs` extended by `ttl_ms` on every `ttl/2` beat — drifting
the expiry outward `ttl/2` per beat (kill the process and the reserved budget
stays locked until the drifted expiry, up to ~6×ttl at default
`max_extensions`) and burning extensions twice as fast as needed. First cut
(alternate-beat cadence) was replaced after adversarial self-review found
confirmed liveness regressions: single-failure retry at zero lead; guaranteed
lapse for spec-legal ttl in (1000, 2000) under the 1 s interval floor;
sleep-after-await beat slip; non-`ACTIVE` 2xx treated as failure (every-beat
drift against any newer server); permanent failures retried forever; fresh
idempotency key per retry risking double-extend after a lost response. The
second cut (lead-estimate) derived an "effective TTL" from
`clamp(expires_at_ms − Date, 1000, requested)` and let it drive the whole
scheduler; spec review round 3 rejected the HTTP `Date` header as a
correctness input — RFC 9110 `Date` is a whole-second best-effort
*origination* timestamp replaceable by intermediaries, and in cycles-server
`expires_at_ms` comes from Redis `TIME` while `Date` comes from the HTTP
layer (not the same clock), so the difference is no lease measurement and the
1000 ms upward clamp fabricated lease. Spec review round 4 then removed
lease estimation from scheduling entirely: any *bounded* first-beat delay
can outlive a small capped lease, so the **first extend fires immediately**
(costs one extension, provably beats an arbitrarily small grant, and primes
the ledger with a real sample; `ApiResponse::date_ms`/`httpdate` stay as
general response utilities the heartbeat no longer consumes). Round 4 also
found that under a server-side **maximum-LEAD clamp** (extend re-stamps
`expires_at ≈ now + L`) successive `expires_at_ms` differences measure
*elapsed time, not lease* — grant-derived cadence is self-referential there
and collapses to the 500 ms floor, burning `max_extensions` in seconds.
Spec review round 5 (user-approved) then proved regime detection from
`(grant, elapsed)` samples **undecidable in general** — real per-extend
grants in the sticky window `[0.75·min(ttl/2, 30 s), 0.9·ttl)` track the
held cadence closely enough to stay classified lead-clamp while the lease
erodes to a lapse (ttl 24 s, +10 s grants → held 12 s → ratio 10/12 inside
the band forever, −2 s per cycle) — so the protocol gained a
server-authoritative field (spec PR #148): **`remaining_ttl_ms`** on both
`ReservationCreateResponse` and `ExtendResponse` (int64 ≥ 0, remaining
lifetime at response evaluation, same clock snapshot as `expires_at_ms`,
optional in the client models for back-compat). The final spec-alignment
pass conformed the client to the settled HEARTBEAT GUIDANCE (spec PR #148
head `dd60c27`). When present, scheduling is **normative**: only a
schema-valid HTTP 200 counts as success (other/malformed 2xx = ambiguous →
same-key transient recovery; new `extend_reservation_strict`);
`lead_floor = max(0, remaining − rtt)` (rtt = the individual attempt's
monotonic send→receive elapsed — replays recompute `remaining_ttl_ms`
server-side, so no earlier attempt's timing is ever substituted),
`attempt_budget = max(request_timeout_budget, 1 s, 2·max_rtt)` (the
enforced reqwest per-attempt bound `connect_timeout + read_timeout`;
unknown/unbounded → infinity → delay 0), `safety_margin = max(1 s,
2·max_rtt)`, `retry_reserve = 2·attempt_budget + safety_margin`,
`next_delay = max(0, lead_floor − retry_reserve)` after receipt —
recomputed from every field-carrying response, never from accumulated
expiry differences; overflow-safe saturating ms, budgets/margins rounded
up, leads/delays rounded down (`ceil_ms`); the `lead_min` skip check is
bypassed while the ledger keeps running for seamless fallback if the field
disappears. Zero-delay guard: one immediate fresh-key extension after a
zero-delay success, stop + warn on the second in a row (lease shorter than
the retry-safety budget). Recovery (timeout/conn/5xx/429/ambiguous 2xx):
`retry_window = lead_estimate − attempt_budget − safety_margin` (signed);
negative → stop and surface; else same-key retry after
`min(30 s, lead_estimate/4, window)`; 429 retries after exactly
`Retry-After` (delta-seconds × 1000, checked) only when it fits the window,
else stop; repeated recovery recomputes lead/window from the same last
schema-valid response after every failure with a progress guard (window
must decrease); any other 4xx stops without key rotation. A field-carrying
create derives the first beat from the same formula instead of the
immediate prime (no wasted extension under max-lead clamping). The
grant-ledger heuristic below is retained verbatim as the fallback for
servers without the field.
**Grant-ledger fallback (v2.3)** design: correctness rests on
`lead_min = grants_sum − elapsed` (signed, starts 0), a rigorous lower bound
built only from same-frame arithmetic — each grant is the difference of
successive server-frame `expires_at_ms` values (reserve's threaded from the
guard, then each extend response's), elapsed is client-monotonic to the
beat's intended instant. Skip iff a grant sample exists and
`lead_min ≥ 1.5·last_grant`; else extend by the **requested** `ttl_ms`.
Per-beat delays replace the fixed interval: first beat immediate, then
`clamp(grant/2, 500 ms, requested/2)` (clamped grants speed it up) — unless
`is_lead_clamp_grant` classifies the grant as a clock reading (non-positive,
or `< 0.9·requested` while within `[0.75, 1.25]×` elapsed-since-last-
success), which holds the cadence at `min(requested/2, 30 s)` and warns once
per heartbeat; the same held cadence paces retries before any grant sample,
so a failed immediate beat cannot hot-loop. Transient failures retry with
the same idempotency key (replay dedupe); beats schedule from intended
instants and realign to now after stalls (`MissedTickBehavior::Skip`
equivalent, hand-rolled for variable delays). Any 2xx counts as applied
(`expires_at_ms` authoritative, warn on odd status); permanent codes
(`RESERVATION_EXPIRED`/`RESERVATION_FINALIZED`/`MAX_EXTENSIONS_EXCEEDED`/
`TENANT_CLOSED`/`NOT_FOUND` or HTTP 410/404) stop the heartbeat.
Cancellation unchanged. Twenty-four wiremock tests with dynamic expiry
responders — fallback: immediate first beat + extend@0/1000/2000,
skip@3000, extend@4000; capped grant keeping `extend_by_ms` at the request
while the immediate beat discovers the cap; 503 on the immediate beat →
single held-cadence retry with the same key; permanent stops; small-ttl
liveness; per-extend grant clamp still tightening to grant/2; lead-clamp
echo responder holding cadence instead of collapsing; zero-grant immediate
prime holding cadence; unknown-status 200 as applied; non-conformant
reserve without expires_at_ms still heartbeating on the requested-amount
grant fallback — normative (small enforced timeout → minimal reserve
3000 ms): no prime + `lead_floor − retry_reserve` first beat with the
`lead_min` skip bypassed; zero-delay guard (sub-reserve lease → one
immediate fresh-key extension → stop + warn) and its single-dip recovery
twin (one zero-delay success → one fresh immediate extension → healthy
lease resumes the schedule); field-carrying max-lead clamp at
~cap − reserve with no collapse; field disappearing mid-flight → heuristic
resuming at grant/2; 503, ambiguous 200 (non-schema body), and ambiguous
204 (non-200 2xx) recovering same-key inside the window then resuming
normatively with a fresh key; persistent 500 retrying same-key until the
recomputed window goes negative, then stopping for good; 429 in-window
`Retry-After: 0` retried after exactly that (same key) vs. 429 exceeding
the window stopping without an early retry; 400 stopping with no retry and
no key rotation. Extracted pure scheduling functions unit-tested (30 s
held-cadence cap, lead-clamp band boundaries, the spec's worked examples
60 000/10 000/1 500 → 37 000 and 30 s timeout → 0, budget/margin floors,
unbounded-budget infinity, signed windows, `min(30 s, lead/4, window)`,
`ceil_ms` rounding, the recovery progress guard, field-mode
recoverable/stop classification) in `src/heartbeat.rs`; `remaining_ttl_ms` wire-format serde tests in
`tests/models_test.rs`; `Date`-parsing unit tests in `src/response.rs`.
Coverage 95.05%; tests, clippy `-D warnings`, fmt green.

## 2026-07-27 — v0.3.0 self-review hardening

Adversarial review of the fallback PR: bodyless 429s retry by status alone
(honoring `Retry-After`, now clamped to 1 hour per fleet decision D2); an
HTTP 410 with a mangled body still triggers event recovery (new
`Error::status()`); the heartbeat is cancelled before recovery runs; a
non-`APPLIED` fallback-event status is recovery *failure*; the wire string
`"RECOVERED_VIA_EVENT"` deserializes to `Unknown` so a server cannot fabricate
a recovery; `BudgetExceeded` is retryable only from a real 429 (new `status`
field). Coverage 95.28%; tests, clippy `-D warnings`, fmt green.

## 2026-07-27 — expired-commit event fallback + Retry-After (v0.3.0)

A commit records spend that already happened, so `guard.commit()` no longer
drops it when the reservation expired before the commit landed: the spend is
recovered as a `POST /v1/events` direct-debit reusing the commit's
idempotency key (exactly-once across the event namespace), with
`recovered_reservation_id` / `recovery_reason` metadata markers and no
overage policy (server default `ALLOW_IF_AVAILABLE`); surfaced as
`CommitStatus::RecoveredViaEvent` + `CommitResponse::recovered_via_event`
(additive on `#[non_exhaustive]` types). A failed fallback returns the new
`Error::CommitRecoveryFailed` carrying both the expired-commit error and the
event error. `RESERVATION_FINALIZED` intentionally does not trigger recovery.
Error responses now parse the `Retry-After` header (previously dropped) and
the retry loop waits at least the server's delay on 429 `LIMIT_EXCEEDED`,
consumed once per response. Added `Error::is_auth_error()`; 401/403 stay
truthfully non-retryable. Seven wiremock e2e tests (`tests/recovery_test.rs`)
plus unit coverage in `src/retry.rs`, `tests/error_test.rs`, and the enum
serde suite; full test suite, clippy `-D warnings`, and fmt all green.

## 2026-07-27 — workflow dependency maintenance

Dependabot PRs #71 and #72 update the full-SHA workflow pins for
`actions/checkout` from 7.0.0 to 7.0.1 and OSSF Scorecard from 2.4.3 to 2.4.4.
The checkout patch hardens ref normalization and command argument handling;
Scorecard now carries 5.5.0 and no longer fails the whole action when result
publication fails. Client source, Cargo manifests and lockfile, the published
crate, public types, and protocol behavior are unchanged. Rust stable and MSRV
1.88 tests, cargo audit, CodeQL, and the remaining repository checks passed on
the reviewed heads.

## Summary

| Category                      | Pass  | Issues |
|-------------------------------|-------|--------|
| Endpoints & HTTP Methods      | 9/9   | 0      |
| Request Schemas               | 6/6   | 0      |
| Response Schemas              | 10/10 | 0      |
| Nested Object Schemas         | 7/7   | 0      |
| Enum Values                   | 5/5   | 0      |
| Auth Headers                  | 1/1   | 0      |
| Idempotency                   | 1/1   | 0      |
| Subject Validation            | 1/1   | 0      |
| Response Headers              | 4/4   | 0      |
| Constraint Validation         | 4/4   | 0      |
| Lifecycle Orchestration       | 1/1   | 0      |
| Forward Compatibility         | 1/1   | 0      |

**Client is protocol-conformant.** All endpoints, schemas, enums, headers, and validation constraints match the OpenAPI spec (baseline conformance audit against v0.1.24; additive revisions through v0.1.25.13 / runcycles/cycles-protocol#125 tracked in the dated entries above). Verified against a live server (Java 21 + Redis 7).

---

## Audit Scope

Compared the Rust client implementation against `cycles-protocol-v0.yaml`:
- All 9 endpoints (paths, HTTP methods, request/response schemas)
- All 6 request types and 10 response types (field names, types, required/optional)
- All 7 nested object schemas (Subject, Action, Amount, Caps, Metrics, Balance, ErrorResponse)
- All 5 enum types with exact values
- Auth header (`X-Cycles-API-Key`) and idempotency header (`X-Idempotency-Key`)
- Subject validation (anyOf constraint: at least one standard field)
- Response header capture (`X-Request-Id`, `X-RateLimit-Remaining`, `X-RateLimit-Reset`, `X-Cycles-Tenant`)
- Client-side constraint validation (TTL, grace period, extend_by, non-negative amounts)
- Lifecycle orchestration (reserve → heartbeat → commit/release with RAII guard)
- Forward compatibility (unknown enum values, unknown response fields)

---

## PASS — Correctly Implemented

### Endpoints

| Spec Endpoint                              | Client Method                     | HTTP   | Status |
|--------------------------------------------|-----------------------------------|--------|--------|
| `POST /v1/reservations`                    | `create_reservation()`            | POST   | PASS   |
| `POST /v1/reservations/{id}/commit`        | `commit_reservation()`            | POST   | PASS   |
| `POST /v1/reservations/{id}/release`       | `release_reservation()`           | POST   | PASS   |
| `POST /v1/reservations/{id}/extend`        | `extend_reservation()`            | POST   | PASS   |
| `POST /v1/decide`                          | `decide()`                        | POST   | PASS   |
| `POST /v1/events`                          | `create_event()`                  | POST   | PASS   |
| `GET  /v1/reservations`                    | `list_reservations()`             | GET    | PASS   |
| `GET  /v1/reservations/{id}`               | `get_reservation()`               | GET    | PASS   |
| `GET  /v1/balances`                        | `get_balances()`                  | GET    | PASS   |

All 9 endpoints implemented. Paths match spec exactly. High-level `reserve()` method wraps `create_reservation()` with guard lifecycle.

### Request Schemas

| Spec Schema                  | Rust Type                      | Required Fields                                    | Status |
|------------------------------|--------------------------------|----------------------------------------------------|--------|
| `ReservationCreateRequest`   | `ReservationCreateRequest`     | `idempotency_key`, `subject`, `action`, `estimate` | PASS   |
| `CommitRequest`              | `CommitRequest`                | `idempotency_key`, `actual`                        | PASS   |
| `ReleaseRequest`             | `ReleaseRequest`               | `idempotency_key`                                  | PASS   |
| `ReservationExtendRequest`   | `ExtendRequest`                | `idempotency_key`, `extend_by_ms`                  | PASS   |
| `DecisionRequest`            | `DecisionRequest`              | `idempotency_key`, `subject`, `action`, `estimate` | PASS   |
| `EventCreateRequest`         | `EventCreateRequest`           | `idempotency_key`, `subject`, `action`, `actual`   | PASS   |

All request JSON keys are `snake_case` matching the spec wire format. Rust's native `snake_case` convention means serde serializes directly — no manual mapper code needed (unlike the TypeScript client's 380-line `mappers.ts`).

Optional fields use `#[serde(skip_serializing_if = "Option::is_none")]` to omit `null` values. `dry_run` uses `skip_serializing_if = "is_false"` to omit `false`.

`idempotency_key` is auto-generated (UUID v4) via `bon::Builder` defaults or `::new()` constructors. Always sent in both the request body and the `X-Idempotency-Key` header.

### Response Schemas

| Spec Schema                   | Rust Type                      | JSON Keys Verified | Status |
|-------------------------------|--------------------------------|--------------------|--------|
| `ReservationCreateResponse`   | `ReservationCreateResponse`    | Yes                | PASS   |
| `CommitResponse`              | `CommitResponse`               | Yes                | PASS   |
| `ReleaseResponse`             | `ReleaseResponse`              | Yes                | PASS   |
| `ReservationExtendResponse`   | `ExtendResponse`               | Yes                | PASS   |
| `DecisionResponse`            | `DecisionResponse`             | Yes                | PASS   |
| `EventCreateResponse`         | `EventCreateResponse`          | Yes                | PASS   |
| `ReservationDetail`           | `ReservationDetail`            | Yes                | PASS   |
| `ReservationSummary`          | `ReservationSummary`           | Yes                | PASS   |
| `ReservationListResponse`     | `ReservationListResponse`      | Yes                | PASS   |
| `BalanceResponse`             | `BalanceResponse`              | Yes                | PASS   |

All response structs use `#[non_exhaustive]` — new fields from future server versions are silently ignored during deserialization. Required fields are non-optional; optional fields use `#[serde(default)]`.

### Nested Object Schemas

| Spec Schema       | Rust Type       | Fields                                                     | Status |
|-------------------|-----------------|------------------------------------------------------------|--------|
| `Subject`         | `Subject`       | `tenant`, `workspace`, `app`, `workflow`, `agent`, `toolset`, `dimensions` | PASS |
| `Action`          | `Action`        | `kind`, `name`, `tags`                                     | PASS   |
| `Amount`          | `Amount`        | `unit`, `amount`                                           | PASS   |
| `SignedAmount`    | `SignedAmount`  | `unit`, `amount`                                           | PASS   |
| `Caps`            | `Caps`          | `max_tokens`, `max_steps_remaining`, `tool_allowlist`, `tool_denylist`, `cooldown_ms` | PASS |
| `StandardMetrics` | `CyclesMetrics` | `tokens_input`, `tokens_output`, `latency_ms`, `model_version`, `custom` | PASS |
| `Balance`         | `Balance`       | `scope`, `scope_path`, `remaining`, `reserved`, `spent`, `allocated`, `debt`, `overdraft_limit`, `is_over_limit` | PASS |
| `ErrorResponse`   | `ErrorResponse` | `error`, `message`, `request_id`, `details`                | PASS   |

### Enum Values

| Spec Enum              | Rust Type              | Values                                                                                          | Status |
|------------------------|------------------------|-------------------------------------------------------------------------------------------------|--------|
| `DecisionEnum`         | `Decision`             | `ALLOW`, `ALLOW_WITH_CAPS`, `DENY` + `Unknown` fallback                                        | PASS   |
| `UnitEnum`             | `Unit`                 | `USD_MICROCENTS`, `TOKENS`, `CREDITS`, `RISK_POINTS` + `Unknown` fallback                       | PASS   |
| `CommitOveragePolicy`  | `CommitOveragePolicy`  | `REJECT`, `ALLOW_IF_AVAILABLE`, `ALLOW_WITH_OVERDRAFT`                                          | PASS   |
| `ReservationStatus`    | `ReservationStatus`    | `ACTIVE`, `COMMITTED`, `RELEASED`, `EXPIRED` + `Unknown` fallback                               | PASS   |
| `ErrorCode`            | `ErrorCode`            | All 17 spec values (through v0.1.25.13) + `Unknown` fallback                                     | PASS   |

All enums use `#[serde(rename_all = "SCREAMING_SNAKE_CASE")]` for wire format and `#[non_exhaustive]` + `#[serde(other)]` on an `Unknown` variant for forward compatibility. Unknown server values deserialize successfully instead of failing.

ErrorCode values match spec exactly: `INVALID_REQUEST`, `UNAUTHORIZED`, `FORBIDDEN`, `NOT_FOUND`, `BUDGET_EXCEEDED`, `BUDGET_FROZEN`, `BUDGET_CLOSED`, `RESERVATION_EXPIRED`, `RESERVATION_FINALIZED`, `IDEMPOTENCY_MISMATCH`, `UNIT_MISMATCH`, `OVERDRAFT_LIMIT_EXCEEDED`, `DEBT_OUTSTANDING`, `MAX_EXTENSIONS_EXCEEDED`, `LIMIT_EXCEEDED` (added in spec v0.1.25.12, revision 2026-07-04), `TENANT_CLOSED` (added in spec v0.1.25.13, runcycles/cycles-protocol#125), `INTERNAL_ERROR`.

### Auth & Idempotency

- **`X-Cycles-API-Key`**: Set on every request (POST and GET). Configured via `CyclesClientBuilder::new(api_key, base_url)`. Location: `src/client.rs:297-300` (POST), `src/client.rs:341` (GET).
- **`X-Idempotency-Key`**: Extracted from request body's `idempotency_key` field and sent as header on all POST requests. Location: `src/client.rs:302-305`. Matches spec: "If both header and body idempotency_key are provided, they MUST match."

### Subject Validation

Spec requires `anyOf: [{required: [tenant]}, {required: [workspace]}, ...]` — at least one standard field must be set. Implemented in `src/validation.rs:8-14` via `Subject::has_field()`. Validated before sending in `reserve()` (`src/client.rs:131`). Returns `Error::Validation` if violated.

### Response Header Capture

| Header                  | Captured In               | Location             | Status |
|-------------------------|---------------------------|----------------------|--------|
| `X-Request-Id`          | `ApiResponse.request_id`  | `src/response.rs:41` | PASS   |
| `X-RateLimit-Remaining` | `ApiResponse.rate_limit_remaining` | `src/response.rs:42` | PASS |
| `X-RateLimit-Reset`     | `ApiResponse.rate_limit_reset`     | `src/response.rs:43` | PASS |
| `X-Cycles-Tenant`       | `ApiResponse.cycles_tenant`        | `src/response.rs:44` | PASS |

Available via `_with_metadata()` variants of client methods (e.g., `create_reservation_with_metadata()`).

### Client-Side Constraint Validation

| Constraint              | Spec Bounds              | Validated In              | Status |
|-------------------------|--------------------------|---------------------------|--------|
| `ttl_ms`                | 1000–86400000            | `src/validation.rs:18-24` | PASS   |
| `grace_period_ms`       | 0–60000                  | `src/validation.rs:27-35` | PASS   |
| `extend_by_ms`          | 1–86400000               | `src/validation.rs:38-45` | PASS   |
| `estimate.amount`       | >= 0 (non-negative)      | `src/validation.rs:48-55` | PASS   |

### Lifecycle Orchestration

The `ReservationGuard` RAII type (`src/guard.rs`) implements the reserve → execute → commit/release lifecycle:

1. **Reserve**: `CyclesClient::reserve()` validates input, calls `POST /v1/reservations`, returns `ReservationGuard` on ALLOW/ALLOW_WITH_CAPS, returns `Error::BudgetExceeded` on DENY.
2. **Heartbeat**: Background `tokio::spawn` task extends TTL at `ttl_ms / 2` intervals via `POST /v1/reservations/{id}/extend`. Uses `CancellationToken` for clean shutdown.
3. **Commit**: `guard.commit(self)` consumes the guard (compile-time double-commit prevention) and calls `POST /v1/reservations/{id}/commit`. On a retryable failure (transport error, 5xx, or a transient error code per `Error::is_retryable`) with `retry_enabled`, the commit is retried inline with exponential backoff (`CommitRetryEngine`, `src/retry.rs`), reusing the original request and idempotency key; the heartbeat keeps extending the TTL until the outcome is final, and the returned `Ok`/`Err` is definitive — no background commit activity survives the call.
4. **Release**: `guard.release(self)` consumes the guard, cancels heartbeat, calls `POST /v1/reservations/{id}/release`.
5. **Drop safety**: If guard is dropped without commit/release, `Drop` impl cancels heartbeat and spawns best-effort release via `tokio::runtime::Handle::try_current()`.

### Forward Compatibility

- All response enums use `#[serde(other)]` → Unknown variant for unrecognized values
- All response structs use `#[non_exhaustive]` → new server fields silently ignored
- Tests verify: `"ALLOW_WITH_WARNINGS"` deserializes as `Decision::Unknown`, `"RATE_LIMITED"` as `ErrorCode::Unknown`, `"PENDING"` as `ReservationStatus::Unknown`

---

## Issues Found & Resolved (0.2.3)

1. **Misleading 404 on unit mismatch (issue [#8](https://github.com/runcycles/cycles-client-rust/issues/8))** — The spec defines `Balance` as *"Ledger state for a single **(scope, unit)** balance"* (`cycles-protocol-v0.yaml` line 667), so a single scope may hold multiple budgets keyed by unit. The reference server's `reserve.lua` implements this by keying budgets as `"budget:" .. scope .. ":" .. estimate_unit`. When a reservation targets a scope that has an active budget in a different unit (e.g. stored in `USD_MICROCENTS`, reserved in `TOKENS`), `reserve.lua` finds no matching key, returns `BUDGET_NOT_FOUND`, and the Java layer maps that to `HTTP 404 NOT_FOUND "Budget not found for provided scope: <scope>"`. The raw message reads like a scope-lookup miss, which led users to believe the scope didn't exist.

   Note this surfaces two underlying spec issues on the **server** side (out of scope for the client, to be filed separately against `cycles-server`):
   - The spec for `POST /v1/reservations` (lines 1187–1200) documents responses `200, 400, 401, 403, 409, 500` only — **no 404 is documented**, yet the server returns one here.
   - The spec requires "Unit mismatch on commit ... or event (actual.unit not supported for the target scope) MUST return HTTP 400 with error=UNIT_MISMATCH" (line 56). The analogous rule for *reserve* is under-specified, and the server uses 404 `NOT_FOUND` instead of 400 `UNIT_MISMATCH`.

   The **client** handles the server's out-of-spec response defensively and adds diagnostic context. **Fix:** `create_reservation`, `create_reservation_with_metadata`, `decide`, and `create_event` now post-process errors through `enrich_budget_not_found`, which detects the exact 404 marker and rewrites the `Error::Api.message` field to include the unit that was sent plus a one-line explanation of the `(scope, unit)` indexing invariant. All other `Error::Api` fields (`status`, `code`, `request_id`, `retry_after`, `details`) are preserved unchanged, so error classification, retry logic, request-id correlation, and downstream pattern matching behave identically. `Amount`, `WithCyclesConfig::new`, the `with_cycles_usage` example, and README Quick Start were updated to document the `(scope, unit)` invariant with reference to spec line 667.

## Issues Found & Resolved (0.2.2)

1. **`BlockingCyclesClient::builder()` returned async builder** — `BlockingCyclesClient::builder()` returned `CyclesClientBuilder` whose `build()` produces `CyclesClient` (async), silently giving the wrong client type. **Fix:** removed `BlockingCyclesClient::builder()`; added `CyclesClientBuilder::build_blocking()` (feature-gated behind `blocking`) that returns `Result<BlockingCyclesClient, Error>`.

2. **Missing `Amount::risk_points()` constructor** — `RISK_POINTS` is a first-class unit in the protocol but lacked the convenience constructor that `usd_microcents()`, `tokens()`, and `credits()` all had. **Fix:** added `Amount::risk_points(amount: i64)`.

3. **`SignedAmount` missing all convenience constructors** — `Amount` had four constructors but `SignedAmount` had none, forcing manual struct construction. **Fix:** added `usd_microcents()`, `tokens()`, `credits()`, `risk_points()` to `SignedAmount`.

4. **`BlockingCyclesClient` missing `config()` and `_with_metadata` variant** — async client exposed `config()` and `create_reservation_with_metadata()` but blocking client did not. **Fix:** added both methods.

### Prior Audit (0.2.0–0.2.1)

None. All endpoints, schemas, enums, headers, and validation constraints matched the OpenAPI spec as of the v0.1.24 baseline audit (kept current through the additive revisions tracked in the dated entries at the top of this file).

---

## Test Coverage

Measured with `cargo tarpaulin --skip-clean --out Stdout --ignore-tests -- --skip live` on 2026-07-17.

| Module               | Covered / Total | Coverage |
|----------------------|-----------------|----------|
| `config.rs`          | 81 / 81         | 100%     |
| `error.rs`           | 33 / 33         | 100%     |
| `lifecycle.rs`       | 47 / 47         | 100%     |
| `models/common.rs`   | 26 / 26         | 100%     |
| `models/enums.rs`    | 7 / 7           | 100%     |
| `models/ids.rs`      | 14 / 14         | 100%     |
| `models/request.rs`  | 13 / 13         | 100%     |
| `response.rs`        | 24 / 24         | 100%     |
| `validation.rs`      | 26 / 26         | 100%     |
| `guard.rs`           | 51 / 52         | 98.08%   |
| `client.rs`          | 137 / 143       | 95.80%   |
| `retry.rs`           | 31 / 39         | 79.49%   |
| `heartbeat.rs`       | 6 / 11          | 54.55%   |
| **Overall**          | **496 / 516**   | **96.12%** |

Uncovered lines are concentrated in `heartbeat.rs` background-task wiring and, in `retry.rs`, the interiors of `tracing::debug!`/`warn!` macros (disabled at runtime without a subscriber); all logic branches of the retry loop (success, non-retryable stop, exhaustion, disabled) are exercised.

157 total tests (137 running + 12 live-server ignored + 8 doc-tests): 43 lib unit + 38 wiremock client integration + 18 wire format compliance + 13 error + 10 config + 5 lifecycle + 4 guard lifecycle + 2 response + 4 retry end-to-end. The 0.2.3 release added 5 unit tests (`client::tests::enrich_budget_not_found_*`) and 4 wiremock integration tests (`create_reservation_404_*`, `decide_404_*`, `create_event_404_*`) for the issue #8 fix. The 2026-07-17 commit-retry wiring fix replaced the single non-exercising retry test with 4 end-to-end guard-path retry tests and moved the shared reserve-mock scaffold to `tests/common/mod.rs`.

---

## Verdict

The Rust client (`runcycles` crate) is fully conformant with the Cycles Budget Authority API (baseline audit v0.1.24; kept current through the additive spec revisions — most recently v0.1.25.13, runcycles/cycles-protocol#125 — tracked in the dated entries at the top of this file). All 9 endpoints, 6 request schemas, 10 response schemas, 7 nested object types, and 5 enum types match the OpenAPI specification exactly. Wire format serialization uses serde's native snake_case, eliminating the manual mapper layer needed in other clients. Forward compatibility is ensured via `#[non_exhaustive]` structs and `#[serde(other)]` enum fallbacks. The RAII guard pattern provides compile-time lifecycle safety not achievable in other client languages. No protocol violations found.
