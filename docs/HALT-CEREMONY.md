# The halt ceremony mode (`[halt_ceremony]`)

*Unreleased, opt-in, off by default. Written against the upstream halt ceremony (PR #129) as of its head
`7a8be9e`. Nothing in this mode has run against live nodes yet: see [what is not implemented or not
tested](#not-yet-implemented-or-not-tested).*

Without `[halt_ceremony]` the agent behaves exactly as before (and every existing test is unchanged). With it,
the agent cooperates with the upstream halt ceremony instead of running its own pause:

| | default ceremony | `[halt_ceremony]` |
|---|---|---|
| who pauses the producer | the agent, once the H snapshot lands | the producer's **voter** (upstream `xpr_cutover_voter`), at the agreed stop height **P > H** |
| what the agent waits for | quiescence after its own pause | head ≥ P, producer paused, head still for at least one producer turn (bounded by `pause_timeout_secs`) |
| emptiness audit | H+1 … paused head | the same range: H+1 … the actual paused head (not only P) |
| a failure after the freeze | abort: resume the producer, reopen writes, lift the lock (into a producing chain) | **strand with the lock held** (re-asserted while the agent runs); only the operator reopens, after stopping the voter |
| conversion | `xpr_import_check <log> <arena> <checkpoint> <sidecar>` | the same plus `--leap-snapshot <the H snapshot>` (the readiness drill too) |
| chain config | `migration_checkpoint`, `migration_manifest` | plus `migration_local_checkpoint_sha256` = this node's own checkpoint sha256 |
| voter | not involved | fed this node's own checkpoint sha256 and migration genesis (after VERIFIED) and blockchain id (after chain creation) |
| boot manifest | checkpoint manifest + the packed cut block | replaced, before ignition, by the manifest the upstream tools build with the halt pair |

The converter on the upstream halt ceremony branch refuses to write a checkpoint without `--leap-snapshot`, so its
tools work only in this mode; the default mode keeps today's invocation for the released tools.

Mode requirements (refused at config load otherwise): `mode = "producer"`, `freeze_strategy = "schedule_at_h"`,
`import_backend = "upstream"`, and no `derive_h_at_arm`.

## The upstream design, in brief

The producers sign twice with their block-signing keys. **Declaration**: before H, on-chain votes on the ceremony
contract over (source chain, H, the frozen schedule, the contract account); finalized at strictly more than 2/3 of
the frozen schedule (15 of 21). **Confirmation**: after the stop, each voter signs (declaration digest, H, P, the id
of block P, the id of block H, the checkpoint sha256, the successor id, the platform id). Every producer's voter
pauses its producer once the head reaches P, but only after the declaration finalized. Blocks H+1..P must be empty.
The target refuses to boot unless the checkpoint was converted with `--leap-snapshot`, the manifest carries the
declaration, the confirmation quorum and the source blocks H..P (each with its header state), and the chain config's
`migration_local_checkpoint_sha256` equals the genesis pin. P must satisfy P − H ≥ 2 × (head − LIB) + 12, or H is
not yet irreversible when every producer stops and the snapshot of H never finalizes; the gate accepts at most
4,096 post-H blocks.

## What the signed event carries

`coord.mjs event … --stop-height P --declaration-digest <64 hex> --schedule-version N` signs, next to H:

- `stop_height`: P. `await` checks P > H and P − H within `min_stop_window_blocks` and 4,096.
- `declaration_digest`: the digest the producers vote on. It binds the source chain id, H, the frozen schedule (names
  and keys, sorted) and the ceremony contract account, so a finalized declaration of another roster or contract has
  another digest. The voter computes it locally at start from its own config (`source_chain_id`, `height`, the
  `roster_file`, `contract`). To get it for the event: once the ceremony contract's `init` is on-chain, run the voter
  with the event's values, `xpr_cutover_voter --config <config> --preflight` (the line `freeze on-chain: declaration
  <digest> matches the recomputed digest`), or `--print-digest` while the vote is due (`"role": "declaration"`), and
  check that it equals the contract row's `declaration_digest`. So the event is signed after `init`.
- `schedule_version`: the frozen schedule's version the declaration names (the voter's `schedule_version`).

A `[halt_ceremony]` node refuses an event without any of them; a node without the section refuses an event that
carries them. `await` writes them into the derived config, and they are part of the authenticated mainnet event
record.

## Combined timeline (one producer)

| When | Who | What |
|---|---|---|
| before the event | chain ops | `init` on the ceremony contract (H, source chain, schedule version, schedule) |
| before the event | coordinator | takes the declaration digest as above; signs the event (H, P, digest, schedule version, …) |
| before the event | operator | `await` validates the event and writes the derived config |
| ARM | agent | re-checks P, the digest and the schedule version; schedules the snapshot at exactly H |
| after `init` … H − 1 | voters | declaration votes land; the contract finalizes at the quorum |
| H − `freeze_lead_blocks` | agent | **declaration check**: the contract's `ceremony` row must be FINALIZED and carry this H, this source chain, the signed schedule version and the signed digest; else ABORTED with nothing frozen. Then the admission lock and `on_freeze` (edge freeze), as today. From here on nothing reopens without the operator |
| before H | operator | `pulse-cutover halt-capture` running (started from `on_freeze`, detached) |
| H | chain | the cut block; H may carry transactions (they are in the snapshot) |
| LIB ≥ H | agent | picks up `snapshot-<id of H>.bin`, as today |
| head ≥ P | voter | pauses its producer (and keeps re-asserting the pause) |
| head ≥ P, paused, still | agent | adopts the voter's pause (journaled, never resumed by the agent); audits H+1 … paused head; SNAPSHOTTED |
| | agent | conversion with `--leap-snapshot`; VERIFIED (checkpoint sha256 journaled) |
| after VERIFIED | agent | **voter feed 1**: its own checkpoint sha256 and migration genesis path into the voter config; `voter_restart_cmd` |
| | agent | fleet gate (as today); chain creation (as today; the blockchain id is journaled) |
| after creation | agent | **voter feed 2**: its own blockchain id, as 64 hex, into the voter config as `confirmation.platform_chain_id`; `voter_restart_cmd` again (the voter reads its config only at start and refuses to sign without a platform id) |
| after creation | voter | signs its confirmation and writes it to its `confirmation.out_file` |
| | operators | collect every producer's confirmation into every producer's `confirmations_dir` (see below) |
| before ignition | agent | **manifest step**: complete capture, a quorum of confirmations of this node's ceremony, `manifest_cmds` in order; the result replaces the boot manifest; any failure halts here, before ignition |
| | agent | ignition, LIVE, as today |

### Declaration votes and the admission lock

The admission lock refuses every transaction, declaration votes included, from H − `freeze_lead_blocks` on. The
lock is an actor whitelist set to a name no account can have; an allowlist for the vote transactions would have to
whitelist the payer accounts, which would then admit any transaction they sign after H as well. So the agent does
**not** carve out an exception. It checks instead, right before the lock, that the declaration of exactly this
ceremony has already finalized, and refuses to freeze otherwise (ABORTED, nothing frozen, nothing paused). The voters
only pause after a finalized declaration, so freezing before it would leave a ceremony that cannot stop.
Operationally: `init` and the votes must happen well before H − `freeze_lead_blocks`.

### Every host must create or join the same chain

The confirmation binds the platform chain id. Each agent feeds its voter the blockchain id ITS OWN chain creation (or
join) journaled, never a peer's. If two hosts end up with different blockchain ids, their voters sign different
bodies and neither group may reach the quorum. The manifest step counts only confirmations that bind this node's own
id; at the deadline it halts and names the other ids it saw ("every host must create or join the SAME chain"). In a
rehearsal where one host runs `create_chain_cmd`, the others' `create_chain_cmd` must print that same
`BLOCKCHAIN_ID=` (for example by looking the chain up instead of creating one).

## Configuration

| Key | Default | Meaning |
|---|---|---|
| `stop_height` | 0 | the agreed stop height P; written by `await` from the signed event; `run` refuses 0 |
| `declaration_digest` | unset | from the signed event; `run` refuses none |
| `schedule_version` | unset | from the signed event; `run` refuses none when `ceremony_contract` is set |
| `min_stop_window_blocks` | 12 | P − H must be at least this (and at most 4,096); set it to 2 × measured (head − LIB) + 12 |
| `pause_timeout_secs` | 1800 | after the H snapshot lands: how long to wait for head ≥ P with the producer paused and the head still; then STRANDED (lock held) |
| `quiescence_min_ms` | 6000 | the paused head must stay still at least this long (one producer turn: 12 blocks × 500 ms) as well as `quiescence_polls` polls; the poll count is raised to cover it. Below 6000 is a production-profile problem |
| `ceremony_contract` | unset | the ceremony contract account; enables the declaration check before the lock (unset: a production-profile problem) |
| `capture_dir` | required | where `halt-capture` writes `block-<n>.json` and `block-<n>.state.json` for H..P |
| `voter_config` | unset | the voter's JSON config; the agent writes `confirmation.checkpoint_sha256`, `confirmation.migration_genesis` and `confirmation.platform_chain_id` (unset: by hand; a production-profile problem) |
| `voter_restart_cmd` | unset | restarts the voter after each write (needs `voter_config`) |
| `confirmations_dir` | required | file drop of the confirmations: a directory of single-signature files, or one merged file |
| `committee_size` | 21 | the size of the frozen schedule the declaration names; quorum = signed × 3 > size × 2 |
| `confirmations_timeout_secs` | 1800 | after chain creation: how long to wait for a quorum before halting |
| `successor_id_cmd` | unset | prints the successor chain id from this node's genesis: `/opt/pulsevm/bin/xpr_halt_ceremony chain-id --genesis {genesis}` (last 64-hex line). Unset: that one field is not checked by the agent, the journal says so, and only `xpr_verify_manifest --genesis` checks it (a production-profile problem) |
| `manifest_cmds` | `[]` | the manifest commands, in order (empty: a production-profile problem) |

`committee_size` must be the size of the declared (frozen) schedule, not the number of hosts. Quorums: 1 → 1, 2 → 2,
3 → 3, 4 → 3, 5 → 4, 7 → 5, 21 → 15. A rehearsal with a 4-producer schedule uses `committee_size = 4` and needs 3
confirmations; a single-producer rehearsal needs its one.

### `manifest_cmds` placeholders

| Placeholder | Value |
|---|---|
| `{checkpoint_manifest}` | `<work_dir>/checkpoint-<H>.bin.manifest.json` (the converter's manifest; the input of the attach tool) |
| `{checkpoint}` | `<work_dir>/checkpoint-<H>.bin` |
| `{manifest_out}` | `<work_dir>/boot-<H>.halt.manifest.json`: the commands must leave the finished manifest here |
| `{genesis}`, `{chain_config}` | the migration genesis and chain config the agent built |
| `{block_h}`, `{halt_state}` | `<capture_dir>/block-<H>.json`, `<capture_dir>/block-<H>.state.json` |
| `{post_pairs}` | `--post-block <block-n.json> --post-state <block-n.state.json>` for every n in H+1..P, in order (shell-quoted) |
| `{confirmation}` | `<work_dir>/halt-confirmation-<H>.json`: the merged confirmations |
| `{fragment}` | `<work_dir>/halt-fragment-<H>.json` (the contract-vote scan's output) |
| `{sidecar}` | the export's `deferred-transactions.json` |
| `{h}`, `{p}`, `{source_rpc}`, `{contract}`, `{capture_dir}` | H, P, `source.rpc_url`, `ceremony_contract`, `capture_dir` |
| `{blockchain_id}` | the Metal blockchain id `create_chain_cmd` printed |

The upstream order (its rehearsal harness): `xpr_scan_contract_votes` (the on-chain declaration votes into a
fragment, and with `--declare-out` the declaration file), `xpr_attach_source_block <checkpoint manifest> <block H>
<out> --declaration … --confirmation … --max-declaration-lag K --max-confirmation-lag J --contract-ceremony
<fragment> --schedule-version <v> --halt-state <H state> --post-block … --post-state … --deferred-sidecar …`, then
`xpr_verify_manifest <out> <checkpoint> --genesis <genesis> --platform-chain-id <id> --deferred-sidecar …`.
`examples/ceremony.toml` has a template set. The lags are recorded in the manifest and enforced at restore against
the recorded inclusion heights: **K** = how many blocks before H a declaration vote may land (at least H minus the
block of `init`; the upstream rehearsal uses 30 on a small rig), **J** = how many blocks after H a recorded
confirmation inclusion may land (at least P − H plus the blocks chain creation and signing take; the upstream
rehearsal uses 120 + (P − H)). With the file drop the confirmation inclusion is unrecorded, so J is recorded but has
nothing to bound.

### What the manifest step checks

1. The capture of H..P is complete (every pair, each header state for its block, H+1..P linked and empty), its block
   H is this ceremony's cut block, and its block P is still the chain's block P (`halt-capture` keeps watching until P
   is irreversible, and re-fetches a block a micro-fork replaced).
2. Confirmations, collected tolerantly from `confirmations_dir` and polled until `confirmations_timeout_secs`. Every
   expectation is this node's own, never taken from the files: H, P, block H id, block P id (capture), checkpoint
   sha256 (VERIFIED), declaration digest (signed event), platform chain id (its own blockchain id, as hex), and the
   successor id (`successor_id_cmd`; when unset the journal records that it is left to the verify command). The
   expectations are journaled (`halt_confirmation_expect`). Files are grouped by their unsigned body; only bodies that
   match count; a producer or key counts once (the first file in name order). Ignored files (malformed, another
   ceremony with the differences listed, a duplicate, another matching body in a smaller group) are journaled once
   each (`halt_confirmation_ignored`) and never veto the rest. Files that cannot be read or parsed yet are retried on
   the next poll. It proceeds as soon as the matching group reaches the quorum; it halts only at the deadline.
3. Each of `manifest_cmds` exits 0 (run without the hook deadline: the verify step restores the checkpoint).
4. The result is JSON, holds no private key, and its `checkpoint_sha256` is this node's own.

The result is journaled (`halt_manifest_built`, sha256) before it is installed over `boot-<H>.manifest.json`;
`halt_manifest_installed` then carries it as the new `boot_manifest_sha256`, which a resumed run's pre-ignition
check accepts. A resumed run whose boot manifest already is that file does not rebuild it.

### The confirmation drop convention

- Every voter writes its confirmation to its own `confirmation.out_file`, typically the same path on every host
  (`/var/lib/cutover/confirmation.json` in the upstream example). So the files must be renamed when collected:
  each becomes `<producer>.json` in the drop.
- Write into a drop directory under a temporary name that does not end in `.json` or that starts with `.`, then
  rename it to `<producer>.json` in the same directory (a rename is atomic). For example:
  `scp /var/lib/cutover/confirmation.json collector:/var/lib/pulse-cutover/halt-confirmations/.bpa.json.part &&
  ssh collector mv /var/lib/pulse-cutover/halt-confirmations/.bpa.json.part
  /var/lib/pulse-cutover/halt-confirmations/bpa.json`.
- Every producer's agent runs its own manifest step, so every producer host needs the whole set in its own
  `confirmations_dir`: the collector redistributes the files the same way (temporary name, then rename).
- A file written in place anyway is read as "not readable yet" while incomplete and retried.

## A small multi-host rehearsal with the file drop, step by step

Example: four producer hosts `bpa`..`bpd` on a test chain whose schedule is those four producers (so
`committee_size = 4`, quorum 3), one coordinator, one collector host for the confirmations (any of them).

Before the event, on every producer host:

1. Install the agent, the upstream release with the voter, and the upstream tools (`xpr_import_check`,
   `xpr_scan_contract_votes`, `xpr_attach_source_block`, `xpr_verify_manifest`, `xpr_halt_ceremony`) at the paths
   the templates name. Run `pulse-cutover doctor`.
2. Measure the finality lag (head − LIB from `get_info`, several samples) and agree P − H ≥ 2 × lag + 12 with the
   other operators; set `min_stop_window_blocks` to that bound.
3. Configure the voter (upstream `tools/xpr-cutover-voter/config.example.json`): `nodeos_url`, `producer`, `contract`,
   `source_chain_id`, `height` = H, `pause_height` = P, `schedule_version`, `roster_file` (the frozen schedule, the
   same file on every host), the key files (mode 600), `stop_producer.at_pause = true` and `producer_api_url`,
   `confirmation.out_file`. Leave `confirmation.checkpoint_sha256`, `migration_genesis` and `platform_chain_id`
   unset: the agent writes them. Install its systemd unit; note the unit name for `voter_restart_cmd`.
4. Add `[halt_ceremony]` to the ceremony config: `ceremony_contract`, `capture_dir`, `voter_config` (the voter's
   JSON file), `voter_restart_cmd`, `confirmations_dir`, `committee_size = 4`, `successor_id_cmd`,
   `manifest_cmds` (adapt the example; fill K, J, the declaration window and the schedule version), and
   `min_stop_window_blocks`. Leave `stop_height`, `declaration_digest` and `schedule_version` to `await`.
5. Make `on_freeze` also start the capture, detached:
   `setsid pulse-cutover halt-capture --config <derived config> >/var/log/halt-capture.log 2>&1 &`.
6. Make sure every host's `create_chain_cmd` yields the same `BLOCKCHAIN_ID` (one host creates; the others look it up).

The event:

7. Chain ops runs `init` on the ceremony contract. Every host runs the voter's `--preflight` until it prints GO.
8. The coordinator takes the declaration digest (above), then signs:
   `coord.mjs event … --h H --stop-height P --declaration-digest <digest> --schedule-version <v> --roster bpa,bpb,bpc,bpd --quorum 3 …`.
9. Every host: `pulse-cutover await` with the base config; it accepts the event and writes the derived config. Start
   the voter (`systemctl start <voter unit>`); it votes.
10. The coordinator arms (`coord.mjs arm …`). Every agent ARMs; at H − lead it checks the declaration and freezes.

From the freeze on, nothing on a producer host is done by hand except steps 12–13:

11. Watch `pulse-cutover status` on each host: FROZEN → SNAPSHOTTED (after the voter's pause at P) → VERIFIED.
    `halt-capture` exits 0 once P is irreversible; `halt-capture --check` shows the capture is complete.
12. After chain creation each agent writes its own platform id into its voter and restarts it; each voter writes its
    confirmation to `confirmation.out_file`. Each operator copies that file to the collector as `<producer>.json`
    (temporary name, then rename).
13. The collector checks the set (`pulse-cutover halt-confirmations --config <its derived config>`: count, ignored
    files, skipped checks) and copies every file into every producer host's `confirmations_dir` (temporary name, then
    rename).
14. Each agent sees the quorum, runs the manifest commands, installs the manifest and ignites; LIVE as usual.

If it stops: see the abort path below; the dead round's H is never reused.

## Abort path

Once the freeze started (the admission lock or the edge freeze), every failure before chain creation ends STRANDED
with the lock and the edge freeze HELD, whatever the cause: the declaration window, the pause timeout (no voter pause
at P), the snapshot timeout, the source unreachable past `rpc_retry_secs`, a signed abort between H and P, a
transaction in H+1 … paused head, a failed conversion, voter feed or fleet gate. The agent never resumes the producer
and never lifts the lock or reopens writes on its own, because the voter is still armed: a reopened producer would
take transactions until the voter pauses it at P, into the window that must be empty. While it runs, the agent
re-asserts the lock on every poll (a nodeos restart drops it). A producer found unpaused after P (a nodeos restart
clears the voter's pause) is re-locked and given `pause_timeout_secs` for the voter to re-pause it, not treated as a
reason to abort.

| Where | What the agent does | What the operator does |
|---|---|---|
| declaration not finalized (or another digest, chain, H or schedule version) at the freeze | ABORTED before anything is frozen or locked | a new event, with `init` and the votes earlier |
| any failure after the freeze, before chain creation | STRANDED, lock and edge freeze held and re-asserted | (1) stop the voter (`systemctl stop <voter unit>`) and confirm it is stopped; (2) stop the agent (`cutover.sh abort`, or SIGTERM: it stops at a safe point; `cutover.sh abort`'s plain rollback then refuses, exit 3); (3) `pulse-cutover rollback --config … --force-stranded --i-understand` resumes the producer, restores its whitelist and reopens writes (journaled) |
| capture incomplete or stale, no confirmation quorum, a manifest command fails (after chain creation) | HALTED; ignition never started | fix the cause, `unhalt`, re-run (the voter feeds and chain creation are not repeated), or decide fleet-wide to abandon the round |

A plain `pulse-cutover rollback` of a halt ceremony past its freeze refuses and changes nothing; this is the guard
that stands in for the coordinated resume guard (no `[coordination]` is required by this mode). A dead round is never
retried with the same H (upstream `docs/xpr-cutover-operations.md`, "Abort and resume").

## Chain ids

- **The agent pins** `ceremony.target_chain_id`, from the signed event, unchanged by this mode: after ignition the
  target's `getInfo` chain_id must equal it, or the ceremony halts; without a pin the existing rules apply (the
  source id, or a rehearsal override).
- **The upstream ceremony binds** (a) the source chain id, in the declaration; (b) the successor id
  (`new_chain_id`), the hash of the migration genesis fields including the checkpoint sha256, whether or not the
  genesis carries a pinned `chain_id`; and (c) the platform id (`platform_chain_id`), the MetalGo blockchain id. On
  this upstream branch transaction signatures are checked against the platform id, which exists only once the chain
  is created; the voter's confirmation needs it, so confirmations can only be signed after chain creation.
- The agent checks (a) at the declaration check, (b) through `successor_id_cmd` (or leaves it to the verify command,
  journaled), and (c) against its own journaled blockchain id converted to hex (the voter accepts hex or CB58 and
  binds hex). It adds no mapping between the event's `target_chain_id` and these ids; whether a pinned
  `target_chain_id` can equal what the target reports on this branch is not established here.
- **Pre-publishing the final id is still open upstream**: [UPSTREAM-ASKS.md](UPSTREAM-ASKS.md) U-1 (a genesis-set
  id, plus a MetalGo launcher change to register a fixed id).

## Not yet implemented or not tested

Not implemented:

- a network coordinator source for confirmations (the voter's `coordinator_url` endpoints `/cutover/params` and
  `/cutover/confirmations`); `halt::ConfirmationSource` is the extension point. Today: file drop only, with the
  collection and redistribution done by the operators;
- `join` in this mode (a joining node would need its own voter feeds and manifest step; treat as unsupported);
- the capture started by the agent itself (it is a separate process the operator starts before H);
- verifying confirmation signatures in the agent (the upstream attach and verify tools do it);
- obtaining the declaration digest without running a voter (no standalone tool computes it from a roster file
  without a key).

Verified only by unit and integration tests with mock nodes and shell fakes (`src/halt.rs` tests,
`tests/halt_ceremony.rs`, `src/coord.rs`, `control/test/halt.test.mjs`); never run against:

- a real voter (its config reload on restart, its `--preflight` / `--print-digest` output), ceremony contract, nodeos
  5.0.3 producer API or `get_block_header_state` answers;
- the real upstream tools: `xpr_import_check --leap-snapshot`, `xpr_halt_ceremony chain-id`, the attach tool's input
  manifest and output shape with the lags, `xpr_verify_manifest` on a real bundle;
- a booting target with `migration_local_checkpoint_sha256` and the halt manifest;
- several hosts agreeing on one blockchain id through their `create_chain_cmd`;
- the STRANDED hold under a real `cutover.sh abort` (signal, wait, the refused plain rollback, the forced one);
- the timing on mainnet scale: P − H against the real finality lag, the capture keeping up with block production, the
  conversion and confirmation windows, the quiescence of one producer turn against 21 producers' pause latency;
- multi-producer behaviour (overshoot past P across 21 producers, the fleet gate with voter pauses);
- the model checker (`tests/model.rs`) does not cover this mode.
