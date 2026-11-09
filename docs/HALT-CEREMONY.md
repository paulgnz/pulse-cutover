# The halt ceremony mode (`[halt_ceremony]`)

*Unreleased, opt-in, off by default. Written against the upstream halt ceremony (PR #129) as of its head
`7a8be9e`. Nothing in this mode has run against live nodes yet: see [what is not implemented or not
tested](#not-yet-implemented-or-not-tested).*

Without `[halt_ceremony]` the agent behaves exactly as before (and every existing test is unchanged). With it,
the agent cooperates with the upstream halt ceremony instead of running its own pause:

| | default ceremony | `[halt_ceremony]` |
|---|---|---|
| who pauses the producer | the agent, once the H snapshot lands | the producer's **voter** (upstream `xpr_cutover_voter`), at the agreed stop height **P > H** |
| what the agent waits for | quiescence after its own pause | head ≥ P, producer paused, head still (bounded by `pause_timeout_secs`) |
| emptiness audit | H+1 … paused head | the same range: H+1 … the actual paused head (not only P) |
| conversion | `xpr_import_check <log> <arena> <checkpoint> <sidecar>` | the same plus `--leap-snapshot <the H snapshot>` (the readiness drill too) |
| chain config | `migration_checkpoint`, `migration_manifest` | plus `migration_local_checkpoint_sha256` = this node's own checkpoint sha256 |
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

## Combined timeline (one producer)

| When | Who | What |
|---|---|---|
| before the event | coordinator | `coord.mjs event --h H --stop-height P …` signs P next to H (`stop_height` in the event) |
| before the event | operator | `await` validates P (P > H, P − H within `min_stop_window_blocks` and 4,096), writes `[halt_ceremony] stop_height` into the derived config; an event without P is refused by a `[halt_ceremony]` node, an event with P by a node without the section |
| ARM | agent | re-checks P against the journal's H; schedules the snapshot at exactly H |
| H − K … | voters | declaration votes land; the contract finalizes at the quorum |
| H − `freeze_lead_blocks` | agent | **declaration check**: the contract's `ceremony` row must show H finalized, else ABORTED with nothing frozen; then the admission lock and `on_freeze` (edge freeze), as today |
| before H | operator | `pulse-cutover halt-capture` running (e.g. started from `on_freeze`, detached) |
| H | chain | the cut block; H may carry transactions (they are in the snapshot) |
| LIB ≥ H | agent | picks up `snapshot-<id of H>.bin`, as today |
| head ≥ P | voter | pauses its producer (and keeps re-asserting the pause) |
| head ≥ P, paused, still | agent | adopts the voter's pause (journaled, never resumed by the agent); audits H+1 … paused head; SNAPSHOTTED |
| | agent | conversion with `--leap-snapshot`; VERIFIED (checkpoint sha256 journaled) |
| after VERIFIED | agent | **voter feed**: writes its own checkpoint sha256 and migration genesis path into the voter config, runs `voter_restart_cmd` |
| | agent | fleet gate (as today), chain creation (as today: the platform id becomes known) |
| after creation | voters + operator | each voter signs its confirmation once it has the platform id; the files are dropped into `confirmations_dir` |
| before ignition | agent | **manifest step**: complete capture, a quorum of confirmations of this node's ceremony, `manifest_cmds` in order; the result replaces the boot manifest; any failure halts here, before ignition |
| | agent | ignition, LIVE, as today |

### Declaration votes and the admission lock

The admission lock refuses every transaction, declaration votes included, from H − `freeze_lead_blocks` on. The
lock is an actor whitelist set to a name no account can have; an allowlist for the vote transactions would have to
whitelist the payer accounts, which would then admit any transaction they sign after H as well. So the agent does
**not** carve out an exception. It checks instead, right before the lock, that the declaration has already
finalized on the ceremony contract (`ceremony_contract`), and refuses to freeze otherwise (ABORTED, nothing frozen,
nothing paused). The voters only pause after a finalized declaration, so freezing before it would leave a ceremony
that cannot stop. Operationally: the declaration window (H − K) must open well before H − `freeze_lead_blocks`.

## Configuration

| Key | Default | Meaning |
|---|---|---|
| `stop_height` | 0 | the agreed stop height P; written by `await` from the signed event; `run` refuses 0 |
| `min_stop_window_blocks` | 12 | P − H must be at least this (and at most 4,096); set it to 2 × measured (head − LIB) + 12 |
| `pause_timeout_secs` | 1800 | after the H snapshot lands: how long to wait for head ≥ P with the producer paused and the head still; then ABORT |
| `ceremony_contract` | unset | the ceremony contract account; enables the declaration check before the lock (unset: a production-profile problem) |
| `capture_dir` | required | where `halt-capture` writes `block-<n>.json` and `block-<n>.state.json` for H..P |
| `voter_config` | unset | the voter's JSON config; the agent writes `confirmation.checkpoint_sha256` and `confirmation.migration_genesis` (unset: by hand; a production-profile problem) |
| `voter_restart_cmd` | unset | restarts the voter after that write (needs `voter_config`) |
| `confirmations_dir` | required | file drop of the confirmations (a directory of single-signature files, or one merged file) |
| `committee_size` | 21 | the frozen schedule's size; quorum = signed × 3 > size × 2 |
| `confirmations_timeout_secs` | 1800 | after chain creation: how long to wait for a quorum before halting |
| `manifest_cmds` | `[]` | the manifest commands, in order (empty: a production-profile problem) |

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
fragment), `xpr_attach_source_block <checkpoint manifest> <block H> <out> --declaration … --confirmation …
--contract-ceremony <fragment> --schedule-version <v> --halt-state <H state> --post-block … --post-state … …
--deferred-sidecar …`, then `xpr_verify_manifest <out> <checkpoint> --genesis <genesis> --platform-chain-id <id>
--deferred-sidecar …`. The declaration window bounds, the declaration file and the schedule version are event
facts the operator puts into the templates; `examples/ceremony.toml` has a template set.

The manifest step requires, in order: a complete capture whose block H is this ceremony's cut block; a quorum of
confirmations that all confirm this node's H, P, block H id, block P id (from the capture) and checkpoint sha256;
each command exiting 0 (run without the hook deadline: the verify step restores the checkpoint); and a JSON result
whose `checkpoint_sha256` is this node's own. The result is journaled (`halt_manifest_built`, sha256) before it is
installed over `boot-<H>.manifest.json`; `halt_manifest_installed` then carries it as the new
`boot_manifest_sha256`, which a resumed run's pre-ignition check accepts. A resumed run whose boot manifest already
is that file does not rebuild it.

## Operator steps on each producer

1. Install the upstream release with the voter, and the upstream tools (`xpr_import_check`, `xpr_scan_contract_votes`,
   `xpr_attach_source_block`, `xpr_verify_manifest`) at the paths the templates name.
2. Configure the voter (upstream `tools/xpr-cutover-voter/`): keys, `height` = H, `pause_height` = P,
   `stop_producer.at_pause = true` with the local `producer_api_url`, `confirmation.out_file` into a directory you
   will copy from, `confirmation.platform_chain_id` once known. Leave `confirmation.checkpoint_sha256` and
   `migration_genesis` to the agent. Run `--preflight` until it prints GO.
3. Add `[halt_ceremony]` to the ceremony config (P comes from the signed event), with `voter_config` pointing at the
   voter's file and `voter_restart_cmd` restarting it.
4. Arm as usual (`await`). From `on_freeze` (or by hand before H), start the capture detached:
   `setsid pulse-cutover halt-capture --config <derived config> >/var/log/halt-capture.log 2>&1 &`.
5. After chain creation, collect the confirmations: copy every producer's confirmation file into `confirmations_dir`
   (or merge first: `pulse-cutover halt-confirmations --config … --out merged.json` refuses duplicates and prints
   the count against the quorum). The agent waits up to `confirmations_timeout_secs`.
6. Watch `status` as usual; the halt-specific journal records are `halt_declaration_check`,
   `halt_awaiting_voter_pause`, `halt_voter_pause`, `halt_voter_fed`, `halt_capture`, `halt_confirmations`,
   `halt_manifest_cmd`, `halt_manifest_built` and `halt_manifest_installed`.

Never pause or resume the producer by hand while the ceremony runs (AGENTS.md rule 5): the voter re-pauses it on its
next poll anyway.

## Abort path

| Where | What the agent does | What the operator does |
|---|---|---|
| declaration not finalized at the freeze | ABORTED before anything is frozen or locked | new event, earlier declaration window |
| no pause at P within `pause_timeout_secs`, producer **producing** | ABORTED: the admission lock is lifted (original whitelist restored) and `on_abort` reopens the edge, only into a producing chain (read fresh) | find out why the voter did not pause; new event |
| no quiescence, or a transaction in H+1 … paused head, producer **paused by its voter** | STRANDED: the voter's pause is never resumed by the agent, writes and the lock stay closed | stop the voter (`systemctl stop`; otherwise it re-pauses), then `pulse-cutover rollback --config … --force-stranded --i-understand` resumes the producer, restores the whitelist and reopens writes (journaled) |
| conversion, voter feed or fleet gate fails (before chain creation) | as above: ABORTED or STRANDED depending on whether the producer is paused | as above |
| capture incomplete, no confirmation quorum, unusable confirmations, a manifest command fails (after chain creation) | HALTED; ignition never started | fix the cause, `unhalt`, re-run (the voter feed and chain creation are not repeated), or decide fleet-wide to abandon the round |

A dead round is never retried with the same H (upstream `docs/xpr-cutover-operations.md`, "Abort and resume").

## Chain ids

- **The agent pins** `ceremony.target_chain_id`, from the signed event, unchanged by this mode: after ignition the
  target's `getInfo` chain_id must equal it, or the ceremony halts; without a pin the existing rules apply (the
  source id, or a rehearsal override).
- **The upstream ceremony binds** (a) the source chain id, in the declaration; (b) the successor id
  (`new_chain_id`), the hash of the migration genesis fields including the checkpoint sha256, whether or not the
  genesis carries a pinned `chain_id`; and (c) the platform id (`platform_chain_id`), the MetalGo blockchain id. On
  this upstream branch transaction signatures are checked against the platform id, which exists only once the chain
  is created; the voter's confirmation needs it, so confirmations can only be signed after chain creation.
- This mode adds no mapping between those ids. The merge requires every confirmation to carry the same successor
  and platform id; the upstream verify command checks the platform id (`--platform-chain-id {blockchain_id}`) and
  the successor id against the genesis. Whether a pinned `target_chain_id` can equal what the target reports on
  this branch is not established here.
- **Pre-publishing the final id is still open upstream**: [UPSTREAM-ASKS.md](UPSTREAM-ASKS.md) U-1 (a genesis-set
  id, plus a MetalGo launcher change to register a fixed id).

## Not yet implemented or not tested

Not implemented:

- a network coordinator source for confirmations (the voter's `coordinator_url` endpoints `/cutover/params` and
  `/cutover/confirmations`); `halt::ConfirmationSource` is the extension point. Today: file drop only;
- feeding the platform id to the voter (the operator or a coordinator sets `confirmation.platform_chain_id`);
- `join` in this mode (a joining node would need its own manifest step; untested, treat as unsupported);
- the capture started by the agent itself (it is a separate process the operator starts before H);
- verifying confirmation signatures in the agent (the upstream attach and verify tools do it).

Verified only by unit and integration tests with mock nodes and shell fakes (`src/halt.rs` tests,
`tests/halt_ceremony.rs`, `src/coord.rs`, `control/test/halt.test.mjs`); never run against:

- a real voter, ceremony contract, nodeos 5.0.3 producer API or `get_block_header_state` answers;
- the real upstream tools: the exact `xpr_import_check --leap-snapshot` behaviour, the attach tool's input manifest
  and output shape, `xpr_verify_manifest` on a real bundle;
- a booting target with `migration_local_checkpoint_sha256` and the halt manifest;
- the timing on mainnet scale: P − H against the real finality lag, the capture keeping up with block production,
  the conversion and confirmation windows;
- multi-producer behaviour (overshoot past P across 21 producers, the fleet gate with voter pauses).
