# Changelog

Release notes per tag. Earlier releases are described in their tag messages and in
[docs/EVIDENCE.md](docs/EVIDENCE.md).

## Unreleased

**Edge: per-method native routes.** PulseVM PR #129 registers every `/v1/chain/<method>` as its own route and no
longer serves `/v1/chain?route=…`; through the old form every native call was a 404 (found on the rehearsal box). The
edge now asks the exact path first and falls back to the query form on a 404, keeping whichever answers, so one build
works against v1.0.0 and against PR #129 heads. The JSON-RPC "block not found" code 3100002 (PR #129) is mapped like
the old 404, so `get_raw_block` and the block polyfills keep answering a nodeos-shaped 400 `unknown_block_exception`.

**Halt ceremony mode** (`[halt_ceremony]`, opt-in, off by default; docs/HALT-CEREMONY.md). Cooperation with the
upstream halt ceremony (PulseVM PR #129). Without the section nothing changes. With it (producer mode,
`schedule_at_h`, upstream backend):

- The agreed stop height P travels in the signed event (`coord.mjs event --stop-height P`, `stop_height`), next to H.
  `await` checks P > H and P − H within `min_stop_window_blocks` and 4,096, refuses an event without P on a
  `[halt_ceremony]` node and an event with P on a node without one, writes P into the derived config and binds it into
  the authenticated mainnet event record. ARM re-checks P against the journal's H.
- Right before the freeze the ceremony contract's declaration for H must be finalized (`ceremony_contract`): the
  admission lock refuses every transaction, the remaining declaration votes included, so the freeze is refused
  (nothing frozen) instead.
- The agent no longer pauses the producer: after the H snapshot lands it keeps the admission lock and the edge freeze
  and waits, bounded by `pause_timeout_secs`, until the head is at or past P, the producer reports paused (its voter
  paused it) and the head is still; that pause is adopted, never resumed by the agent. The emptiness audit covers H+1
  up to the actual paused head.
- The upstream import (and the readiness drill's) gets `--leap-snapshot <the H snapshot>`: the halt ceremony branch's
  converter refuses a checkpoint without it. Without the mode the argument vector is unchanged.
- The chain config carries `migration_local_checkpoint_sha256` = this node's own checkpoint sha256.
- After VERIFIED the agent writes its own checkpoint sha256 and migration genesis path into the voter's config
  (`voter_config`) and runs `voter_restart_cmd`, journaled, skipped when already done; never from a coordinator.
- After chain creation and before ignition: the capture of H..P must be complete, a quorum of file-drop confirmations
  (`confirmations_dir`, `committee_size`) must confirm this node's ceremony, and `manifest_cmds` run in order; any
  failure halts before ignition. The result is journaled, then replaces the boot manifest, and its sha256 becomes the
  journaled `boot_manifest_sha256`.
- New commands: `pulse-cutover halt-capture` (blocks and header states H..P while still reversible; resumable;
  `--check`) and `pulse-cutover halt-confirmations` (merge, list ignored files and skipped checks, count against the
  quorum).
- From review: the event also signs the `declaration_digest` and `schedule_version`, and the declaration check compares
  the contract row's digest, source chain, H and schedule version, not only `finalized`. Past the freeze every failure
  before chain creation STRANDS with the lock and edge freeze held (re-asserted while the agent runs); a plain
  `rollback` refuses until the operator stops the voter and passes `--force-stranded --i-understand`; a producer found
  unpaused after P is re-locked and left to its voter. After chain creation the agent writes its own blockchain id (hex)
  into the voter as `confirmation.platform_chain_id` and restarts it. Confirmations are collected tolerantly (grouped
  by body, unreadable files retried, ignored files journaled, duplicates counted once) against expectations that are
  all this node's own (declaration digest, platform id, and the successor id via `successor_id_cmd`); a quorum of
  another platform id is named at the deadline. `halt-capture` keeps watching until P is irreversible and the manifest
  step re-checks block P. The voter's pause must hold for one producer turn (`quiescence_min_ms`, default 6000 ms).
- From a second review: the arming record binds the halt mode and its parameters, and a config that disagrees is
  refused on `run`, `rollback` and `join`; the agent never resumes the producer in this mode except on the operator's
  forced rollback, which now resumes and unlocks even without `on_abort`; STRANDED and HALTED both keep re-asserting
  the lock until the agent is stopped, and the confirmation wait and manifest commands keep the seal; every abort
  stops the voter first (`voter_stop_cmd`, `voter_stopped_cmd`); the voter config keeps its owner and group, and each
  restart is verified (`voter_check_cmd`, or `voter_manual_restart`); confirmation signatures are verified against the
  frozen schedule in H's header state over the upstream confirmation digest (`--print-digests` cross-check), so a bad
  file cannot veto a valid quorum; `successor_id_cmd` is required; `halt-capture` completes on a stable P with the
  producer paused, reconciles every captured block, and accepts the base config; quiescence defaults to one schedule
  round; `join` is refused; examples for the voter config, roster, unit and check script; `cutover.sh abort` prints
  the halt-mode steps.
- From a third review: a stop request during a manifest command cancels it and lands before ignition with the lock
  held (a stop point now precedes ignition); every rollback that proceeds stops the voter first; every command and
  wait after the freeze goes through one seal-keeping path; journals armed before the binding are refused with a halt
  config unless `--adopt-halt-binding`; after the second voter feed the agent waits for the voter's signed
  `out_file` (the pinned upstream voter cannot verify a pause on Leap 5.0.3 and never signs: documented as a known
  upstream blocker, not worked around); `declaration_window_blocks` (K) and `confirmation_lag_blocks` (J) and new
  placeholders make the example templates edit-free, and unknown or unfilled placeholders are refused; the check
  script is timezone-independent and checks genesis readability and the known defect; `cutover.sh abort` names both
  force flags after chain creation; docs: a provisioning checklist, the `init` procedure, coordination setup and
  untested starting values.
- From a fourth review: a rollback journals its intent (`rollback_requested`) before it stops the voter, so a crash
  after the stop replays as a pending rollback (`run` refuses; the intent can no longer be cancelled); a failed
  `voter_stop_cmd` or `voter_stopped_cmd` blocks the operator rollback with nothing else changed (the lock stays held,
  never `rollback_done`) and tells the operator to stop the voter by hand, and records the agent's own pre-freeze abort
  as an incomplete rollback; after the second voter feed the voter's `out_file` must match every field of this node's
  journaled expectations (H, P, both block ids, declaration digest, successor id, platform id, checkpoint;
  `halt_voter_signature_expect`) and carry a signature of the voter's own producer that verifies against the frozen
  schedule, so a stale file or one without a signature is refused; the stop height is validated before P − H is
  computed (H = 120, P = 119 with `confirmation_lag_blocks` set panicked in debug builds), P must fit a u32,
  `committee_size` is bounded to 1..=1024, and the declaration window is never clamped.
- The agent's own emptiness audit reads the head after the voter's pause is confirmed and quiescent and covers H+1
  through that head; its block ids are journaled (`halt_window_audit`) and compared again after the conversion and
  before VERIFIED: if the head or any id changed (a block that arrived late, a reorg above P that keeps P's id) the
  range is audited again (`halt_window_changed`), and a transaction there strands with the lock held.
- Adopts the upstream halt ceremony at b0663ba (was 7a8be9e): the signed event carries the published schedule hash
  (`coord.mjs event --schedule-sha256`, `schedule_sha256`, upstream `pack_schedule_hash`, printed by
  `xpr_snapshot_schedule`), required with P and bound into the authenticated event record; `await` (before accepting),
  ARM and the step right before the freeze check that the node's live active schedule still hashes to it with nothing
  pending or proposed, and abort with nothing frozen otherwise; the import gets `--schedule-sha256` next to
  `--leap-snapshot` (halt mode only; the drill uses the signed value or, before the event, the hash of the live
  schedule); the migration genesis carries `migration_schedule_sha256`, and `successor_id_cmd` runs only once the
  genesis carries both pins. Docs: the upstream commit, `init` requiring the contract's own authority,
  `--print-digest` after finalization, the recovery when the schedule changes after publication, and the known upstream
  defects (the voter's paused check on Leap 5.0.3 at three sites; its window scan's head read and missing rescan after a
  reorg above P). A journal armed by an earlier build of this mode has another halt binding and is refused.
- From a fifth review: the emptiness audit is a walk of one hash-linked branch from a head whose id is read before
  and after the walk (`halt_window_audit` now holds every id, the head id and LIB), and every later guard (before
  VERIFIED, chain creation, the manifest step and ignition, and every seal-keeping wait tick) compares the head ID and
  LIB instead of the height: a same-height replacement above LIB is audited again from the fork point, a transaction
  there strands (halts after chain creation) with the lock held, a replaced block P is refused, and the manifest step
  requires the captured P to be the audited one; every voter stop (operator rollback, automatic abort, strand) goes
  through one function that journals the rollback or strand decision first; a `run` on a journal with a pending
  rollback past the freeze re-asserts and holds the lock instead of returning; `await` re-checks an accepted event's
  schedule pin on every poll and withdraws the acceptance when it no longer holds; schedule entries must be exactly
  the `block_signing_authority_v0` shape (other tags or shapes are refused, not hashed as v0); ARM and the step right
  before the freeze refuse when P − H does not cover twice the live finality lag plus 12 (the upstream voter's rule);
  `halt-capture` has its own `capture_poll_ms` (default 100, at most 400) and an immediate catch-up pass, so a
  single-producer chain (LIB one block behind) is captured. Docs: the producer-key check's `eosio/producers`
  prerequisite, the scan tool's Host header, `confirmations_dir` on a single host, the voter's `refusing: ceremony
  already finalized` at committee size 1, and an untested single-host dry-run table.
- From a sixth review: block P's audited id is remembered for good (a head below P, or a branch with another P, is
  refused instead of accepted as a branch without P); the audit walk and the branch guard read through the agent's
  bounded source retry and refuse only after it (a transient failure no longer strands), honour stop requests between
  blocks and are bounded in time; the branch guard and the lock re-assertion run after ignition until `on_live`, and a
  transaction or a replaced P there HALTS before `on_live` naming the operator's choice; the stop-window check uses the
  largest head − LIB sampled from ARM to the freeze over at least `lag_window_ms` (default one schedule round) plus
  `lag_margin_blocks` (default 2), and ARM is refused when less than that window remains; re-audits journal only the
  delta, and a source still producing past the audited head is refused after `pause_timeout_secs`; `await` retries the
  schedule read and reports an unreadable schedule apart from a changed one (keeping an accepted event accepted); the
  legacy `block_signing_key` schedule form and unknown authority fields are refused; a block answer without its
  transactions list and merkle root is never counted as empty.
- From a seventh review (liveness): after ignition a HALT names its old-chain cause (a transaction, a replaced block P,
  an unreadable node), and `unhalt --accept-source-finding --i-understand` journals the operator's acceptance of exactly
  that finding, after which `run` goes LIVE with the lock still held on the old chain (any other finding halts again);
  the live gate and the sustain window leave the source side's time out of the target's clock, and each source read has
  its own bound (after ignition at most a quarter of `live_max_gap_secs`); production past the pause is measured as
  continuous episodes, journaled, closed once the producer is paused and the head still for a quiescence window, and
  kept across a restart; a head below P (a resync) is waited for up to `pause_timeout_secs`, and the first audit must
  reach P; LIB going backwards is refused; an unreadable source is waited for up to `rpc_retry_secs` before it is
  refused, and read errors are labelled for what they were; `await`, event validation and the ARM check share one ARM
  lead (freeze lead + lag window + 2 blocks), the freeze accepts a sampled span 2 blocks short, and the lag samples are
  journaled so a restart keeps them; `lag_window_ms` and `lag_margin_blocks` are validated (0 is rehearsal only) and
  bound, and the halt mode requires the admission lock; an empty block's `transaction_mroot` must be exactly 64 zeros;
  the authority tags 0, 1 and `block_signing_authority_v0` are accepted (as the upstream voter does). Docs: margin-aware
  stop-window numbers, the single-host dry-run values with two pre-run curl checks, and the 21-producer arithmetic.
- From the first single-host, one-producer dry run (Leap 5.0.3, schedule version 0, reached LIVE): the 19-table
  compare gate (both modes) no longer strands a source with an empty table. `xpr_19_table_compare` prints no line for a
  table absent from both sides, so a chain with no secondary-index rows or no permission link could never reach
  VERIFIED. A required table without a line is now accepted only when the compare printed its closing line (`…
  comparison passed`, or `… FAILED` on the rehearsal-allowlist path) and this run's checkpoint manifest counts 0 source
  rows for it (`import_summary`); it is journaled under `empty_on_both_sides`. A table the source has rows for, a
  missing count or closing line, `protocol_state` and the two sidecar tables are still refused, naming the table and
  the reason; outputs with every line are handled as before. Docs: a third known upstream defect (the halt converter's
  `eosio/eosio/migsrcsched` rows make `contract_table` and `contract_row` mismatch on every halt checkpoint, so a
  halt-mode run cannot pass the unmodified upstream compare; the rehearsal allowlist cannot verify that difference
  exactly and does not offer it), what the dry run observed (the paused, schedule and empty-block shapes, the
  head-only header state and the 100 ms capture, the schedule hash and confirmation digest matching upstream's, one
  block of overshoot audited, the forced abort after the pause) and what remains untested.
  `examples/pulse-cutover-await.service`: `SuccessExitStatus=6`, so a stopped unit is no longer left `failed`.
- Not implemented: a network coordinator source for confirmations, `join` in this mode. Not run against live nodes or
  the real upstream tools yet.

## v0.5.0-rc.33 (2026-10-21)

From the rc.32 fleet review and the 7-box gate runs g1–g5.

**All-producers gate** (`producer_gate` in the signed event, `coord.mjs event --producer-gate yes`; docs/DESIGN.md §2b,
RISK-REGISTER A-24)

- The coordinator derives the required set from the source's `get_producer_schedule` (active ∪ pending ∪ proposed) plus
  `--standby` names, maps each to the roster member that runs its agent (`--cover` for rehearsals only), and binds the
  set, the schedules, the event id, H and `min_agent_version` into the signed event (`producer_gate_sha256`;
  `control/coordlib.mjs` computes the same canonical text, checked by a shared vector).
- `await` refuses a malformed or mismatched gate, members not on the roster, or a `min_agent_version` newer than itself.
- ARM refuses when the admission lock is off, the agent is too old, or the live schedule is not the bound one (active
  or pending changed, or any active/pending/proposed name is outside the set).
- Right before the freeze the agent re-checks the schedule, refuses **any** proposed schedule (the cut state would
  carry it in `global_property` and the import drops it: fleet run g3b failed at the state compare after freezing), and
  needs a fresh (≤ 45 s) relay report from every required member: ARMED or FROZEN for this event under this gate, at
  least `min_agent_version`, `admission_lock` and `admission_lock_probe` green. A check that ends at or past H aborts.
  Otherwise it aborts with nothing frozen, naming the producers.
- Mission control refuses the arm (HTTP 409, `arm_refused`) until the gate is ready, and `coord.mjs arm` reads
  `/api/status` and refuses to sign before relaying. The board shows the gate (`fleet.producer_gate`).
- Mainnet requires the gate (each scheduled name runs its own agent; no cover map).
- Limits: the relay is unsigned and each producer's report is self-declared; the burn-off audit remains the backstop.

**New target chain_id**

- `target_chain_id` is pinned in the signed event; on mainnet the agent refuses a target equal to the source id.
  ATOMICITY, PROCESS, README, EXCHANGES and DESIGN §2c rewritten for a new chain_id.

**Fleet runs (7 boxes):** g1 gated happy path to LIVE (46 producers gated, identical state root, 0 transactions after
H); g2a producer without an agent and g5 lock-off member refused at the arm; g2b agent stopped after the arm, g4 stale
beacon and g3a schedule change outside the set aborted every agent before the freeze; g3b led to the proposed-schedule
refusal above.

## v0.5.0-rc.32 (2026-10-16)

From the 8-BP rehearsal (fleet-step3, runs s1, s1b, s1c) and its review.

**Agent**

- **Producer admission lock** (`ceremony.admission_lock`, default on; turning it off fails the production profile in
  producer mode). At the freeze the agent journals the producer's actor whitelist and sets it to `pulse.frozen1`, a
  name no account can have, through `/v1/producer/set_whitelist_blacklist`. The producer then drops every queued
  transaction whatever its expiry, refuses new ones at its API and never relays them; deferred transactions stay
  scheduled. Run s1 aborted all 8 BPs because 3 transfers queued before the freeze landed at H+25. The original list is
  restored when a rollback reopens writes. The lock is re-read on every poll tick from the lock to the pause and re-applied
  within one tick (a nodeos restart drops it: `admission_lock_lost`, with the height), again right before the pause, and re-read before the burn-off audit; ARM refuses a producer API without
  `get_whitelist_blacklist`. The burn-off audit stays the backstop and names the producer of each offending block.
  Residuals: producers not running the lock, actions with an empty authorization set, and senders in
  `sender-bypass-whiteblacklist` (docs/DESIGN.md §2a, RISK-REGISTER A-22).
- Source RPCs from the freeze to the pause and through the snapshot wait, the pause itself and the producer-paused
  reads around it, retry transient errors (connection refused
  or reset, timeout, HTTP 5xx) with backoff for `source.rpc_retry_secs` (default 180 s, at most half of
  `snapshot_timeout_secs`), journaled as `source_rpc_retry` / `source_rpc_recovered`. Past the bound the ceremony takes
  the abort path instead of exiting; the lock is never lifted while the source cannot be read, and a strand re-applies
  it. A resumed agent in
  FROZEN re-checks the lock first. Fleet run r3: a 1.8 s nodeos restart killed the agent in FROZEN.
- From the pause until chain creation (quiescence, verification, VERIFIED, the fleet gate) every tick checks that the
  source is still paused and locked and re-pauses / re-locks it at once (`source_unpaused`, `admission_lock_lost`,
  with the height); the burn-off re-check re-applies the lock. A head past the pause head still refuses creation.
  Fleet run r3b: a restart 234 ms after the pause left bp3 producing 14 blocks unpaused and unlocked.
- `await` resumes the ceremony it started when it is restarted with that ceremony unfinished (ARMED through VERIFIED, or
  STRANDED; journaled `await_resume`); before, its own "ran" tombstone made a restarted `await` idle. It forwards
  SIGTERM / SIGINT to the running ceremony and waits for its safe stop.
- `examples/pulse-cutover-await.service`: `Restart=on-failure`, `KillMode=mixed`, `TimeoutStopSec=900`, designed exits
  not restarted.
- One retry deadline per poll tick (`source.rpc_retry_secs`), so several retried calls in one tick cannot overrun the
  quiescence, snapshot and fleet deadlines; the fleet gate checks a signed abort before its seal check. HTTP 500 with a
  nodeos exception body is not retried. A STRANDED re-run or operator-rollback strand re-applies the lock. The upstream
  tools' poll re-pauses with the same episode bookkeeping as the agent's own pause.
- Operator docs: a SPLIT stays after `coord.mjs complete` while the old chain keeps advancing, until the next event.
- `coordination.fleet_timeout_secs` defaults to 900 s (was 300). Run s1b aborted at 300 s while the slowest box was
  still verifying, 5.5 min behind the fastest. A warning (on config load, journaled at ARM) fires when the timeout is
  under 1.5 x this producer's drill-measured conversion time.
- The beacon reports an `admission_lock` setup check.
- `rust-version = "1.89"` is declared (`Option::is_none_or` needs 1.82; the journal lock's `File::try_lock` already needs 1.89).

**Mission control**

- The relay records durably, per event, the first time the fleet went forward (LIVE / STALLED, or a quorum of fresh
  past-creation reports). A later signed abort is refused 409 on that record even after the reports go stale or the
  relay restarts (run s1c relayed one with an ALARM). `--after-creation yes` still relays it explicitly.
- "ALARM QUORUM UNREACHABLE" is in `fleet.alarms` (was `fleet.warnings`), is not raised once every member aborted, and a
  relayed signed abort resolves it. Scripts that read it from `fleet.warnings` must read `fleet.alarms`.

**Tests**: `tests/admission.rs` (mempool and expiry harness), model invariant I8, `control/test/rc32.test.mjs`.
