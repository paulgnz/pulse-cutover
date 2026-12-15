# The halt ceremony mode (`[halt_ceremony]`)

*Unreleased, opt-in, off by default. Written against the upstream halt ceremony (PR #129) as of its head
`b0663ba` (earlier drafts of this mode followed `7a8be9e`). Upstream tools, plugin, node and voter must all be built
from that one commit. One single-host, one-producer dry run on a Leap 5.0.3 rehearsal chain (schedule version 0) has
reached LIVE with real tools, with local workarounds for the upstream defects below; nothing else has run against live
nodes: see [what is observed, not implemented or not tested](#not-yet-implemented-or-not-tested).*

## Known upstream defects

All three are upstream defects; this repo documents them and does not work around them in the voter or the compare.

**(a) The upstream voter cannot confirm a pause on Leap 5.0.3.** It reads `/v1/producer/paused` as a JSON object
(`state.get("paused")`), but Leap 5.0.3 answers with the bare boolean `true` (observed on the one-producer dry run). Three sites in
`crates/pulsevm_core/examples/xpr_cutover_voter.rs` at `b0663ba` do this:

- the pause confirmation, `pause_producer` (~2066–2078). The voter pauses its producer (the `pause` call succeeds),
  then cannot verify it and logs, on every poll and forever (~2148, ~2256):

      [cutover-voter <time>] producer pause failed, retrying: producer pause unverified: true

  and never signs its confirmation, while the process stays alive (so "the unit is running" says nothing);
- `--print-digest` after finalization (~1895–1906), with `stop_producer.at_pause` and a `producer_api_url`: it ends
  with `nothing to sign: the local producer is not paused` although the producer is paused;
- `--preflight` (~1749–1763): the check passes but prints `PREFLIGHT ok: producer api reachable: paused=null`, which
  says nothing about the pause.

What this agent does about it: after the second voter feed it waits up to `voter_check_timeout_secs` for the voter's
`confirmation.out_file` to hold this node's own signed confirmation (every field, and a signature of its producer that
verifies), and HALTS (lock held) with a message naming this defect if it does not appear;
`examples/halt-voter-check.sh --phase platform` fails when that log line appears. Until upstream fixes it, no voter on
Leap 5.0.3 can sign, and no halt ceremony can complete.

**(b) The voter's window scan.** Before it signs, the voter checks that H+1 through `max(P, head)` are empty (~2343–2373;
it logs `H+1..<head> (P=<P>) verified empty on the local node`). The head it uses was read at the top of that poll,
before the pause the same poll may make, so a block that lands between that read and the pause is not covered by that
scan; and the scan is keyed to P's settled id, so a reorg above P that keeps P's id is not scanned again. What this
agent does instead, for its own audit (which the upstream voter does not replace): only after the voter's pause is
confirmed and the head has been still for one schedule round, it reads the head (number and id) and walks ONE branch
from it down to the cut block, each block's id being the `previous` of the block above (the head's own id at the top,
the cut block's id below H+1), every block empty; the head id is read again after the walk and a changed head
restarts it. A block answer without its `transactions` list and a `transaction_mroot` of exactly 64 zero hex digits is
never counted as empty. The first audit itself must reach P (a head at or above P and P's id known), or the round
strands. Each read has its own bounded retry (`source.rpc_retry_secs`; after ignition at most a quarter of
`target.live_max_gap_secs`), and a failed read is labelled for what it was (an error answer, not retried, or no answer
after retrying); a stop request lands between blocks (with the lock held), and the whole walk is bounded (5 minutes, or
`rpc_retry_secs` if longer). The branch is journaled once in full (`halt_window_audit`: every id, P's id, the head id,
LIB). A block id commits to every block below it, so from then on every guard compares the head ID and LIB, not the
height: before VERIFIED, before chain creation, before the manifest step, before ignition, on every seal-keeping wait
tick, and after ignition on every live-gate and sustain tick until `on_live`. On every call:

- **LIB going backwards** is refused (a correct node never regresses LIB; this agent knows no legitimate case);
- a **head below P** (a node resyncing from its peers after a crash) is waited for with the lock held, up to
  `pause_timeout_secs`; it is refused if it does not come back, or comes back with another block P;
- a source that **cannot be read** is waited for until it has been unreadable for `source.rpc_retry_secs`, then refused;
- **continuous production past the pause** opens an episode (`halt_production_episode`, journaled, so a restarted agent
  keeps it); it closes (`halt_production_closed`) once the producer reports paused and the head has been still for one
  quiescence window, and is refused once one episode has lasted `pause_timeout_secs`. Brief episodes (a nodeos restart
  the voter re-pauses within seconds) never add up;
- any other difference (a block that arrived late, a same-height replacement above LIB) re-walks from the head down to
  the fork point and journals only the delta (`halt_window_changed`, then a `halt_window_audit` with `fork` and
  `ids_above_fork`); a transaction there, or a block P other than the audited one, is refused.

Decision points wait out the pending cases (`halt_branch_pending`); seal-keeping ticks never block on them. A refusal
strands the ceremony (HALTS it after chain creation) with the lock held. The source side's time is not the target's:
the live gate and the sustain window leave it out of their clocks, so a slow or restarting source is never read as a
stalled target. After ignition the HALT names its cause: a transaction on the old chain (blocks, ids, counts), a
replaced block P (its new id), or an old-chain node that cannot be read. For exactly those three, the operator may
accept the finding after a fleet-wide decision: `pulse-cutover unhalt --config <file> --accept-source-finding
--i-understand` journals the finding (`halt_source_finding_accepted`), and the next `run` goes on to LIVE with the lock
still held on the old chain; any OTHER finding HALTS again. Without that decision the run keeps HALTING; the other exit
is the fleet-wide forced path. Keep the source nodeos running, paused and reachable until LIVE (`post_ignite` must not
stop or repoint it). The manifest step also requires the captured block P to be the audited branch's, so the capture,
the confirmations and the audit describe one branch.

**(c) The upstream compare does not expect the source-schedule rows the halt converter adds.** At `b0663ba`,
`xpr_import_check` writes a checkpoint in this mode only with `--leap-snapshot`, and with it writes the source schedule
into the checkpoint as contract rows under code `eosio`, scope `eosio`, table `migsrcsched` (one header row plus one
row per producer; `crates/pulsevm_database/src/source_schedule.rs`). `xpr_19_table_compare` compares the checkpoint
with the SHiP log, which has no such rows, so `contract_table` (one extra table on the Arena side) and `contract_row`
(one plus the number of producers extra rows) differ on EVERY halt-ceremony checkpoint. The agent refuses, correctly:
the round STRANDS (lock held) at the conversion with the reason `upstream verification failed`, the journal's
`upstream_19_table_compare` record has `"result": "MISMATCH"` and `"failing_tables": ["contract_table",
"contract_row"]`, and the error reads (the one-producer dry run's counts: 3 vs 4 tables, 3 vs 5 rows):

    xpr_19_table_compare FAILED — the nodeos SHiP snapshot and the Arena re-serialization disagree (verification
    failure): `'…/xpr_19_table_compare' …` exited exit status: 1: table contract_table: nodeos=Some(TableReport {
    rows: 3, sha256: "…" }) arena=Some(TableReport { rows: 4, sha256: "…" }) …  table contract_row: nodeos=Some(
    TableReport { rows: 3, … }) arena=Some(TableReport { rows: 5, … }) … 21-table nodeos/Arena comparison FAILED
    table account: rows=… (the matching tables' lines follow)

With `upstream.rehearsal_allow_compare_mismatch` set (for example to `["global_property"]`), the part after
`(verification failure)` is ` (not on the rehearsal allowlist, or not the known difference: contract_table,
contract_row)`. **Until upstream fixes its compare, a halt-mode run cannot pass the compare gate with the unmodified
upstream tool.**

The rehearsal allowlist cannot express this difference safely, so it is not offered (`contract_table` and
`contract_row` are refused in `rehearsal_allow_compare_mismatch` at config load, as every table without a known
signature is). Accepting it safely would need proof that the Arena side is exactly the SHiP rows plus the
`migsrcsched` table and its rows, and nothing the agent has can show that: the compare prints per-table row counts,
a hash of each side's whole row set and at most three first differing rows by sorted position (96-byte previews), and
one inserted row shifts every later position, so the printed rows say nothing about the rest; the counts (+1 table,
+1 + producers rows) would also match a lost real row offset by other extra rows; the importer reports no list of the
rows it added; and the agent has no reader of its own for the SHiP log or the Arena checkpoint to recompute either
hash. (The `global_property` and `contract_index_double` signatures are accepted because their whole difference is
visible in the output: a fixed byte pattern in the only row, or a table entirely absent on one side.) The one-producer
dry run continued with a compare build that removes exactly those rows, bound to the sidecar's source block, before
comparing: a rehearsal workaround, not upstream's verification, and not evidence for a real cut.

## The mode

Without `[halt_ceremony]` the agent behaves exactly as before (and every existing test is unchanged). With it,
the agent cooperates with the upstream halt ceremony instead of running its own pause:

| | default ceremony | `[halt_ceremony]` |
|---|---|---|
| who pauses the producer | the agent, once the H snapshot lands | the producer's **voter** (upstream `xpr_cutover_voter`), at the agreed stop height **P > H** |
| what the agent waits for | quiescence after its own pause | head ≥ P, producer paused, head still for one full schedule round (bounded by `pause_timeout_secs`) |
| emptiness audit | H+1 … paused head | H+1 … the head read after the voter's pause is confirmed and quiescent (not only P), re-checked before VERIFIED |
| any abort | — | the voter is stopped first (`voter_stop_cmd`) |
| a failure after the freeze | abort: resume the producer, reopen writes, lift the lock (into a producing chain) | **STRANDED (before chain creation) or HALTED (after) with the lock held**, re-asserted while the agent runs; only the operator reopens, after stopping the voter |
| conversion | `xpr_import_check <log> <arena> <checkpoint> <sidecar>` | the same plus `--leap-snapshot <the H snapshot> --schedule-sha256 <published hash>` (the readiness drill too) |
| schedule | not involved | the published schedule hash from the signed event; the node's live schedule is checked against it at `await`, at ARM and right before the freeze |
| migration genesis | `migration_checkpoint_sha256` | plus `migration_schedule_sha256` = the published schedule hash |
| chain config | `migration_checkpoint`, `migration_manifest` | plus `migration_local_checkpoint_sha256` = this node's own checkpoint sha256 (no other new key upstream) |
| voter | not involved | fed this node's own checkpoint sha256 and migration genesis (after VERIFIED) and blockchain id (after chain creation) |
| boot manifest | checkpoint manifest + the packed cut block | replaced, before ignition, by the manifest the upstream tools build with the halt pair |

The converter on the upstream halt ceremony branch refuses to write a checkpoint without `--leap-snapshot`, and (since
`b0663ba`) refuses `--leap-snapshot` without `--schedule-sha256` (`xpr_import_check.rs` ~45–53, ~208–221), so its tools
work only in this mode; the default mode keeps today's invocation for the released tools.

Mode requirements (refused at config load otherwise): `mode = "producer"`, `freeze_strategy = "schedule_at_h"`,
`import_backend = "upstream"`, `admission_lock = true` (the lock is what this mode holds), no `derive_h_at_arm`, and
`successor_id_cmd`. The arming record of the journal binds
the mode and its parameters (P, digest, schedule version, contract, committee size): any later `run`, `rollback` or
`join` with a config whose `[halt_ceremony]` differs, or is missing, is refused before anything is done. `join` is
refused in this mode.

## The upstream design, in brief

The producers sign twice with their block-signing keys. **Declaration**: before H, on-chain votes on the ceremony
contract over (source chain, H, the frozen schedule, the contract account); finalized at strictly more than 2/3 of
the frozen schedule (15 of 21). **Confirmation**: after the stop, each voter signs (declaration digest, H, P, the id
of block P, the id of block H, the checkpoint sha256, the successor id, the platform id). Every producer's voter
pauses its producer once the head reaches P, but only after the declaration finalized. Blocks H+1..P must be empty.
The target refuses to boot unless the checkpoint was converted with `--leap-snapshot`, the manifest carries the
declaration, the confirmation quorum and the source blocks H..P (each with its header state), and the chain config's
`migration_local_checkpoint_sha256` equals the genesis pin. Since `b0663ba` the committee is authenticated by the
**published schedule hash**: a hash of the source's active schedule that anyone can read from any node ahead of the
ceremony, pinned in the migration genesis as `migration_schedule_sha256`; the converter, the restore gate, the
offline verifier and every voter compare the committee they hold against it, and a migration genesis without it is
refused. P must satisfy P − H ≥ 2 × (head − LIB) + 12, or H is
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
- `schedule_sha256`: the published schedule hash, upstream `pack_schedule_hash` (`source_schedule.rs`): sha256 of the
  version (u32 little endian), the member count (varuint32), then per producer in schedule order its name (u64 little
  endian), the authority tag 0, threshold 1 (u32 little endian), key count 1 (varuint32), key tag 0 (K1), the 33-byte
  compressed key and weight 1 (u16 little endian). Take it from a current snapshot of the source with
  `xpr_snapshot_schedule <snapshot>`: the line `schedule sha256 (publish this and pin it in the migration genesis):
  <hex>` (it refuses a snapshot with a staged pending schedule: `a schedule change is staged at H ...`). Publish it
  ahead; every host then pins the same value before H.

A `[halt_ceremony]` node refuses an event without any of them; a node without the section refuses an event that
carries them. `await` writes them into the derived config, and they are part of the authenticated mainnet event
record. `await` also refuses (and re-checks on every poll) an event whose `schedule_sha256` the node's live active
schedule (`get_producer_schedule`) does not hash to, or while a schedule change is pending or proposed. Each read is
tried up to three times; a schedule that cannot be read is reported as such (`could not read the source's schedule`),
never as a change: it refuses a new event, and leaves an accepted one accepted (ARM and the freeze re-read it and
refuse while it cannot be read). Only a schedule read and found different withdraws an acceptance.

Schedule shape: only the forms of the v0 block-signing authority are accepted (`"authority": [0 | 1 |
"block_signing_authority_v0", {"threshold": 1, "keys": [{"key", "weight": 1}]}]`; the upstream voter accepts the numeric
tags 0 and 1, its comment saying Leap 4 prints 0 and Leap 5 prints 1; all three hash identically, as upstream packs tag
0), with no other field in the authority object or the key entry. **Confirm the form your node prints with one curl
before any run** (see the single-host dry run). The pre-2.0 `block_signing_key` form is refused: Leap 5.0.3 prints `authority` in
both `get_producer_schedule` and `get_block_header_state`, and accepting another form would let a schedule pass that
the published hash was never computed over.

**Cross-checking the schedule hash.** The agent computes the same hash from `get_producer_schedule` (`active`; single
K1 key, threshold 1, weight 1 per producer, as upstream requires) and checks it against the event at `await`, at ARM
and right before the freeze; on a mismatch its refusal names the hash it computed and the version. To cross-check by
hand on a host: take a current snapshot of your own node and run upstream `xpr_snapshot_schedule <snapshot>`; its
`schedule sha256` line must equal the event's `schedule_sha256` (and the value in the derived config's
`[halt_ceremony] schedule_sha256`). The agent's implementation is checked in its tests against a vector computed
independently of this code; it has not yet been compared with `xpr_snapshot_schedule` output from a real snapshot.

**If the schedule changes after the hash was published** (a producer rotates its key, a vote changes the active
schedule, a change is proposed): the pin no longer holds and every host refuses before anything is frozen (`await`
rejects the event; an armed agent aborts at ARM or right before the freeze with `the source's active schedule is not
the published one the signed event pins; nothing was frozen`). Recovery: wait until no change is pending or proposed,
publish the new schedule's hash (`xpr_snapshot_schedule` on a fresh snapshot), push a new `init` on a fresh ceremony
contract account (the declaration names the schedule; a changed schedule is another declaration digest), let the
declaration finalize, and sign a new event with a new H, the new `schedule_sha256`, digest and schedule version. Each
agent builds the new migration genesis with the new pin itself; nothing from the dead round is reused.

## Combined timeline (one producer)

| When | Who | What |
|---|---|---|
| before the event | chain ops | `init` on the ceremony contract (H, source chain, schedule version, schedule) |
| before the event | chain ops | publishes the schedule hash (`xpr_snapshot_schedule` on a current snapshot) |
| before the event | coordinator | takes the declaration digest as above; signs the event (H, P, digest, schedule version, schedule hash, …) |
| before the event | operator | `await` validates the event, checks the node's live schedule against the published hash and writes the derived config |
| ARM | agent | re-checks P, the digest, the schedule version and the live schedule against the published hash; schedules the snapshot at exactly H |
| after `init` … H − 1 | voters | declaration votes land; the contract finalizes at the quorum |
| H − `freeze_lead_blocks` | agent | **schedule check** (the live active schedule still hashes to the published pin, nothing pending or proposed; else ABORTED with nothing frozen), then the **declaration check**: the contract's `ceremony` row must be FINALIZED and carry this H, this source chain, the signed schedule version and the signed digest; else ABORTED with nothing frozen. Then the admission lock and `on_freeze` (edge freeze), as today. From here on nothing reopens without the operator |
| H − `freeze_lead_blocks` | agent | `on_freeze` also starts `pulse-cutover halt-capture` (detached, from the base config) |
| H | chain | the cut block; H may carry transactions (they are in the snapshot) |
| LIB ≥ H | agent | picks up `snapshot-<id of H>.bin`, as today |
| head ≥ P | voter | pauses its producer (and keeps re-asserting the pause) |
| head ≥ P, paused, still for one schedule round | agent | adopts the voter's pause (journaled, never resumed by the agent); reads the head again and audits H+1 … that head (`halt_window_audit`); SNAPSHOTTED |
| | agent | conversion with `--leap-snapshot` and `--schedule-sha256`; the genesis pins the checkpoint and the schedule hash; the head and every id in H+1..head are re-read (audited again if changed); VERIFIED (checkpoint sha256 journaled) |
| after VERIFIED | agent | **voter feed 1**: its own checkpoint sha256 and migration genesis path into the voter config (since `b0663ba` the voter refuses to sign without both, and signs only a genesis whose checkpoint pin is its own and whose schedule pin its node's live schedule hashes to; it has no new config field); `voter_restart_cmd`; `voter_check_cmd` until it passes |
| | agent | fleet gate (as today); chain creation (as today; the blockchain id is journaled) |
| after creation | agent | **voter feed 2**: its own blockchain id, as 64 hex, into the voter config as `confirmation.platform_chain_id`; `voter_restart_cmd` and `voter_check_cmd` again (the voter reads its config only at start and refuses to sign without a platform id) |
| after creation | voter | checks the genesis (its own checkpoint, the schedule pin against its node's live schedule), signs its confirmation and writes it to its `confirmation.out_file` |
| after creation | agent | waits for that file to hold this node's own confirmation: every field equal to its journaled expectations and a verifying signature of its producer (`halt_voter_signature_expect`) |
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

## Per-node producer identity (`[producer_identity]`)

On the successor every validator signs as its OWN producer with its OWN key. PulseVM does not let a node boot that
way directly, so the kit does it in two steps. What PulseVM does (PR #129, `controller.rs`):

- A node's identity is its chain config: `producer_name` and `producer_key`. Both are per node; nothing else.
- At a migration restore the node seeds schedule v0 with ONE entry: its own `producer_name` with the genesis
  `initial_key`. The source schedule at H is checked by the restore gate, not installed. Nodes that boot with
  different names therefore seed different schedules and reject each other's blocks ("block producer X is not in the
  active schedule").
- A node builds only when its `producer_name` is in the active schedule with its own key; otherwise every build
  attempt fails with "node key is not the active schedule key for producer X; refusing to produce". There are no
  production slots: any scheduled producer may sign any block, and MetalGo's proposer windows decide which validator
  tries. A validator that cannot build loses the window it was given; the block waits for a validator that can.

The procedure:

1. **Pick the genesis producer**: one real producer that is in the source schedule. Its registered block-signing key
   is the migration genesis `initial_key`. Its node keeps its name for good.
2. **Every validator boots naming the genesis producer**, with its own key. The agent does this: the chain config base
   holds THIS node's own identity (`producer_name` = its producer, `producer_key` = its key, 0600) and the agent writes
   `chain-config-<H>.json` with `producer_name = genesis_producer` and that key. Until the schedule changes only the
   genesis producer's node can build; the others verify and vote. A validator without a producer boots the same way.
3. **The schedule changes on chain** to the producers with their own keys (the migrated system contract's election,
   or a privileged `setprods`).
4. **Each other node switches** once that schedule is ACTIVE: stop the node, install `chain-config-<H>.own.json`
   (written by the agent next to the boot config: the same file with this node's own `producer_name`) as its chain
   config, start it. On restart the node rebuilds the schedule from its accepted block log, so the boot name no
   longer matters. Switch one node at a time and wait until it has rejoined. Never switch before the schedule is
   active: a node restarted with its own name while v0 is still active rejects the genesis producer's blocks.
   `pulse-cutover identity --config <cfg> --schedule <get_producer_schedule answer>` says READY or NOT YET.
5. A node that must later re-sync from H (a new disk, not a restart) replays the v0 blocks: it must boot with
   `producer_name = genesis_producer` again, then switch, or join by state sync.

The section, the same node list on every validator (public keys only):

```toml
[producer_identity]
mode = "per-node"                 # the default inside this section; "shared" = the older rehearsal form, refused for XPR mainnet
genesis_producer = "bpa"          # registered key = genesis initial_key
this_node = "node2"               # which entry is this agent's node
[[producer_identity.nodes]]
node = "node1"
producer = "bpa"
signing_key = "PUB_K1_..."        # or EOS..., the key the source schedule names
[[producer_identity.nodes]]
node = "node2"
producer = "bpb"
signing_key = "PUB_K1_..."
[[producer_identity.nodes]]
node = "node9"                    # a validator with no producer
```

Without a `[producer_identity]` section the agent uses the legacy shared identity (every validator signs as the chain
config base's `producer_name` with the genesis key): add the section on every validator.

Checked at config load: every node, producer and key appears once (two nodes as one producer, or two producers on one
key, is a shared identity and is refused); `genesis_producer` and `this_node` are in the list. Checked at ARM and again
before ignition: `initial_key` is the genesis producer's key; the chain config base is this node's own identity; every
producer in the source's active schedule runs on exactly one node with the scheduled key, and the genesis producer is
scheduled; the source's `eosio/producers` registers this node's key and the genesis key. Validators with no scheduled
producer are listed in the evidence. `pulse-cutover identity` runs the same checks by hand.

Operational consequences:

- Until step 4 only the genesis producer's node builds. Every block waits for a proposer window that MetalGo gives
  to that node, so blocks come far less often than with every node able to build; with N equal-weight validators
  expect roughly N proposer windows (5 s each) per block in the worst case. Keep this phase short: change the
  schedule right after LIVE and switch the nodes promptly.
- After step 4 a validator whose producer is not scheduled (a standby, or a validator voted out) keeps being given
  proposer windows and loses each one. More such validators mean more slow blocks.
- If the schedule names no producer that any running node signs for, nobody can build and the chain stops (upstream
  #122). A producer voted in with no validator behind it never signs. The block after the one that publishes a new
  schedule must be signed by a member of that new schedule, so the stop happens right there; keep at least one producer
  whose node is ALREADY running under that name in every new schedule (for the first change: the genesis producer).
- That stop is quiet: every node logs "refusing to produce" on each attempt, but MetalGo's health endpoint stays
  healthy (no block is processing). Alert on head height not advancing, not on health:
  `pulse-cutover stall-check --url http://127.0.0.1:9650/ext/bc/<BID>/rpc --max-idle-secs 30` exits 1 with
  `STALLED: head N has not advanced for S s` (run it from cron or a monitoring probe; `--watch` keeps polling). It needs
  no config or journal, so API and history nodes can run it too. After LIVE, `pulse-cutover status` also reports
  `target_live: FAILING (no new block for S s …)` once `target.post_live_max_idle_secs` (default 60) passes.
- Two nodes configured as the same producer with the same key both build and nothing on chain objects; only the
  config check above catches it.

## Configuration

| Key | Default | Meaning |
|---|---|---|
| `stop_height` | 0 | the agreed stop height P; written by `await` from the signed event; `run` refuses 0 |
| `declaration_digest` | unset | from the signed event; `run` refuses none |
| `schedule_version` | unset | from the signed event; `run` refuses none when `ceremony_contract` is set |
| `schedule_sha256` | unset | the published schedule hash, from the signed event; `run` refuses none; checked against the live schedule at `await`, ARM and right before the freeze; passed to the converter and written into the genesis |
| `min_stop_window_blocks` | 12 | P − H must be at least this (and at most 4,096); set it to 2 × (largest measured head − LIB + 2) + 12 (18 for a single producer, whose LIB trails the head by about one block). Independently of it, ARM and the step right before the freeze apply the upstream voter's own rule (`stop_window_covers_finality`: P − H ≥ 2 × lag + 12) to the LARGEST head − LIB sampled on every head read from ARM to the freeze, plus `lag_margin_blocks`. The upstream voter samples the lag ONCE, at its start, and exits before H if the window is too small; the lag varies across a producer round, so one low sample proves nothing |
| `lag_window_ms` | one schedule round (`committee_size` × 6000) | at most 3,600,000; 0 is rehearsal only (a production-profile problem). ARM must arrive at least `freeze_lead_blocks` + the window in 500 ms blocks + 2 blocks before H: `await` refuses an event or an ARM later than that, and the agent refuses such an ARM. The freeze is refused unless the lag was sampled over at least the window minus those 2 blocks. The samples are journaled (`halt_lag`), so an agent restarted inside the window keeps them. Part of the halt binding |
| `lag_margin_blocks` | 2 | added to the largest sampled lag; at most 4096; 0 is rehearsal only. Part of the halt binding |
| `pause_timeout_secs` | 1800 | after the H snapshot lands: how long to wait for head ≥ P with the producer paused and the head still; then STRANDED (lock held) |
| `quiescence_min_ms` | `committee_size` × 6000 | the paused head must stay still this long as well as `quiescence_polls` polls (the poll count is raised to cover it). One full schedule round (12 blocks × 500 ms per producer, 126 s for 21): only then has every scheduled producer had its slot and shown it stopped; one producer turn would only show the next producer stopped. Below a round is a production-profile problem |
| `ceremony_contract` | unset | the ceremony contract account; enables the declaration check before the lock (unset: a production-profile problem) |
| `capture_dir` | required | where `halt-capture` writes `block-<n>.json` and `block-<n>.state.json` for H..P |
| `capture_poll_ms` | 100 | `halt-capture` sleeps this long between passes that fetched nothing; a pass that fetched pairs is followed at once by another (catch-up). 1..=400: with a single producer each header state is served for only about one block interval (500 ms) |
| `capture_stable_polls` | 10 | `halt-capture` is complete once every pair is captured and reconciled, the producer reports paused and block P's id stayed the same this many polls |
| `voter_config` | unset | the voter's JSON config; the agent writes `confirmation.checkpoint_sha256`, `confirmation.migration_genesis` and `confirmation.platform_chain_id`, keeping the file's owner, group and mode (unset: by hand; a production-profile problem) |
| `voter_restart_cmd` | unset | restarts the voter after each write (needs `voter_config`; required by the production profile) |
| `voter_manual_restart` | false | without `voter_restart_cmd`: the operator restarts the voter; the agent waits for `voter_check_cmd` (which is then required) |
| `voter_check_cmd` | unset | exits 0 once the voter runs with the values just written; polled after every restart until `voter_check_timeout_secs`. Placeholders `{voter_config}`, `{checkpoint_sha256}`, `{migration_genesis}`, `{platform_chain_id}`, `{phase}` (`checkpoint`, then `platform`). A failure stops the ceremony: STRANDED for the first feed, HALTED for the second. After the second feed the agent also waits for the voter's `out_file` (running is not signing). Required by the production profile. Example: `examples/halt-voter-check.sh` (it also checks that the voter's user can read the genesis, and the known-defect log line) |
| `voter_check_timeout_secs` | 120 | also bounds the wait for the voter's signed `out_file` after the second feed |
| `voter_stop_cmd` | unset | stops the voter; run first on every abort (required by the production profile) |
| `voter_stopped_cmd` | unset | optional: exits 0 only when the voter is stopped (run after `voter_stop_cmd`, result journaled) |
| `confirmations_dir` | required | file drop of the confirmations: a directory of single-signature files, or one merged file |
| `committee_size` | 21 | the size of the frozen schedule the declaration names (1..=1024); quorum = signed × 3 > size × 2; must equal the schedule in H's header state |
| `confirmations_timeout_secs` | 1800 | after chain creation: how long to wait for a quorum before halting. For a first run allow an hour or more: collection and redistribution are by hand |
| `successor_id_cmd` | required | prints the successor chain id from this node's genesis: `xpr_halt_ceremony chain-id --genesis {genesis}` (last 64-hex line); run only once that genesis carries both pins (`migration_checkpoint_sha256` = this node's own, `migration_schedule_sha256` = the published hash) |
| `declaration_window_blocks` | unset | K: declaration votes may land this many blocks before H; at least H minus the block of `init`. Required when a manifest command uses `{max_declaration_lag}` or `{decl_from}`; must be below H |
| `confirmation_lag_blocks` | unset | J: at least P − H (checked at load). Required when a manifest command uses `{max_confirmation_lag}` |
| `manifest_cmds` | `[]` | the manifest commands, in order (empty: a production-profile problem) |

`committee_size` must be the size of the declared (frozen) schedule, not the number of hosts. Quorums: 1 → 1, 2 → 2,
3 → 3, 4 → 3, 5 → 4, 7 → 5, 21 → 15. A rehearsal with a 4-producer schedule uses `committee_size = 4` and needs 3
confirmations (its default quiescence is then 24 s); a single-producer rehearsal needs its one.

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
| `{declaration}` | `<work_dir>/halt-declaration-<H>.json` (the scan's `--declare-out`, the attach tool's `--declaration`) |
| `{decl_from}`, `{decl_to}`, `{singleton_block}` | H − K, H − 1, H − 1 (the vote scan's window and the block the singleton is read at) |
| `{max_declaration_lag}`, `{max_confirmation_lag}`, `{schedule_version}` | K, J, and the signed event's schedule version |
| `{blockchain_id}`, `{platform_chain_id}` | the Metal blockchain id `create_chain_cmd` printed, and the same id as 64 hex |

The upstream order (its rehearsal harness): `xpr_scan_contract_votes` (the on-chain declaration votes into a
fragment, and with `--declare-out` the declaration file), `xpr_attach_source_block <checkpoint manifest> <block H>
<out> --declaration … --confirmation … --max-declaration-lag K --max-confirmation-lag J --contract-ceremony
<fragment> --schedule-version <v> --halt-state <H state> --post-block … --post-state … --deferred-sidecar …`, then
`xpr_verify_manifest <out> <checkpoint> --genesis <genesis> --platform-chain-id <id> --deferred-sidecar …`.
`examples/ceremony.toml` has a template set in which every value comes from the event and the config: nothing to edit
per host or per round. A placeholder the agent does not know is refused at load, and a command that would still carry
an unfilled placeholder is refused before it runs.

The lags: **K** bounds how many blocks before H a declaration vote may land; for the contract vehicle the verifier
checks every scanned vote's height against it (`verify_migration_contract_evidence`), so K must be at least H minus
the block of the first vote (the upstream rehearsal uses 30 on a small rig; size it to your declaration window).
**J** bounds a recorded confirmation inclusion; with the file drop no inclusion is recorded, so J is recorded but has
nothing to bound (any value ≥ P − H is safe).

`--declaration-inclusion` is not in the template. The attach tool records it and the verifier then also checks that
one block against H and K (`check_halt_inclusion_window`); for the contract vehicle the scanned votes already prove the
timing, vote by vote, so it adds no proof. The upstream harness passes the block where the vote quorum completed;
you may add `--declaration-inclusion <that block>` (computed from the fragment's votes) to match it exactly.

### What the manifest step checks

1. The source is still on the audited branch (head id and LIB; a difference is audited again from the fork point).
   The capture of H..P is complete (every pair, each header state for its block, H+1..P linked and empty), its block
   H is this ceremony's cut block, its block P is the audited branch's block P, and it is still the chain's block P
   (re-read; an unreadable source halts).
2. The frozen schedule from H's captured header state has exactly `committee_size` members.
3. Confirmations, collected tolerantly from `confirmations_dir` and polled until `confirmations_timeout_secs`, while
   the lock is re-asserted every poll (a producer found unpaused is re-locked and left to its voter). Every
   expectation is this node's own, never taken from the files: H, P, block H id, block P id (capture), checkpoint
   sha256 (VERIFIED), declaration digest (signed event), platform chain id (its own blockchain id, as hex), and the
   successor id (`successor_id_cmd`). The expectations are journaled (`halt_confirmation_expect`). Every signature is
   verified before it counts: the producer is in the frozen schedule, the claimed key is its schedule key, and the
   signature recovers to that key over the upstream confirmation digest (version 3: sha256 of
   `PULSEVM-XPR-HALT-CONFIRMATION-v3` || declaration digest || H and P as big-endian u32 || block P id || block H id ||
   checkpoint || successor id || platform id). Files are grouped by their unsigned body; only bodies that match count;
   a producer or key counts once, and a bad signature never counts, so it can never displace a good one. Ignored
   files (malformed, another ceremony with the differences listed, a bad signature, a duplicate, another matching
   body in a smaller group) and names never read (starting with `.` or not ending in `.json`) are journaled once each
   and never veto the rest. Files that cannot be read or parsed yet are retried. It proceeds as soon as the matching
   group reaches the quorum; it halts only at the deadline.
4. Each of `manifest_cmds` exits 0 (no hook deadline: the verify step restores the checkpoint; the lock is re-asserted
   while they run).
5. The result is JSON, holds no private key, and its `checkpoint_sha256` is this node's own.

The result is journaled (`halt_manifest_built`, sha256) before it is installed over `boot-<H>.manifest.json`;
`halt_manifest_installed` then carries it as the new `boot_manifest_sha256`, which a resumed run's pre-ignition
check accepts. A resumed run whose boot manifest already is that file does not rebuild it.

Cross-checking the digest: `pulse-cutover halt-confirmations --config … --print-digests` prints the digest this agent
computes for each file. The voter logs the digest it signed when it writes its confirmation:
`journalctl -u xpr-cutover-voter | grep ' confirmation '` shows `confirmation <digest> height <H> declaration <digest>
new-chain <id> written to <out_file>`; the two digests must be equal for that producer's file. Since `b0663ba` the
voter's `--print-digest` also prints the confirmation digest after finalization (`"role": "confirmation"`), under the
same policy as its signing loop (finalized ceremony, pause held, P settled, window empty); on Leap 5.0.3 with
`stop_producer.producer_api_url` set it hits known defect (a) and prints nothing. The confirmation digest layout itself
did not change between `7a8be9e` and `b0663ba` (`HaltConfirmation` in `migration.rs` is untouched). What stays
uncross-checked on a rehearsal without a signing voter (see known defect (a)): the digest against upstream code at
run time; it is checked against an independently computed vector in the tests only.

### The confirmation drop convention

- Every voter writes its confirmation to its own `confirmation.out_file`, typically the same path on every host
  (`/var/lib/xpr-cutover-voter/confirmation.json` in `examples/halt-voter.json`). So the files must be renamed when
  collected: each becomes `<producer>.json` in the drop.
- Write into a drop directory under a temporary name that does not end in `.json` or that starts with `.`, then
  rename it to `<producer>.json` in the same directory (a rename is atomic). For example:
  `scp /var/lib/xpr-cutover-voter/confirmation.json collector:/var/lib/pulse-cutover/halt-confirmations/.bpa.json.part &&
  ssh collector mv /var/lib/pulse-cutover/halt-confirmations/.bpa.json.part
  /var/lib/pulse-cutover/halt-confirmations/bpa.json`.
- Every producer's agent runs its own manifest step, so every producer host needs the whole set in its own
  `confirmations_dir`: the collector redistributes the files the same way (temporary name, then rename).
- A file written in place anyway is read as "not readable yet" while incomplete and retried.
- Single host: `confirmations_dir` may point straight at the voter's own state directory (`/var/lib/xpr-cutover-voter`)
  when the agent's user can read it and nothing else there ends in `.json`: the voter writes `out_file` through a
  temporary `<out_file>.tmp-<pid>` and a rename, and that temporary name is never read.
- At committee size 1 the voter's own vote finalizes the declaration, and from then on it logs `refusing: ceremony
  already finalized` on every poll (`decide`, ~452 and ~2210): that is expected, not a failure.

### The header capture

`pulse-cutover halt-capture --config <config>` captures H's block and header state and every pair H+1..P into
`capture_dir` while they are still reversible, and re-reads every captured block's id from the chain on every pass
(below LIB too): a block a micro-fork replaced is fetched again while its header state is still served; one that is
already irreversible loses the capture (exit 1, the round cannot boot). It ends (exit 0) when every pair is captured
and reconciled, the local producer reports paused (`source.producer_api_url`), and block P's id has stayed the same for
`capture_stable_polls` polls. It does not wait for P to become irreversible: once every producer pauses at P, LIB
stops short of P. With a single producer LIB trails the head by about one block, so each block's header state can be
fetched for about one block interval only: run the capture on the producer host itself (a local API), start it before
H (the `on_freeze` hook below does), and keep `capture_poll_ms` well under 500 ms (default 100). A capture that falls
behind there exits `capture lost to finality` and the round cannot boot. Observed on the one-producer dry run (Leap
5.0.3, schedule version 0): `get_block_header_state` was served only for the head (head − 1 was already
irreversible), so each block of H..P was capturable for about one block interval, and the 100 ms poll captured all 25
pairs. Given the base config (no H yet, as `await` uses it) it reads the config `await` derived for the
ceremony in progress, `<journal dir>/ceremony-<event id>.toml`, written when the ARM arrives; so the `on_freeze` hook
(which runs after ARM) can name the base config: `setsid pulse-cutover halt-capture --config
/etc/pulse-cutover/ceremony.toml >/var/log/halt-capture.log 2>&1 &`.

## Before provisioning anything

- [ ] Upstream tools, the PulseVM VM plugin and the node build all from **one** upstream commit (the PR #129 head; no
      release carries the halt ceremony). Upstream's README lists the toolchain: stable Rust with 2024-edition support,
      LLVM 22 development libraries (`llvm-22-dev`, `libpolly-22-dev`, `LLVM_SYS_221_PREFIX`), `protoc`, CMake,
      `pkg-config`, zlib, OpenSSL and zstd; `scripts/setup-ubuntu-ec2.sh` in the upstream repo prepares an Ubuntu host.
      Pin every binary's sha256 and install the same ones on every host.
- [ ] This agent built from this branch (`cargo build --locked --release`) on every host.
- [ ] A source chain with one producer per host, each with its **own** K1 block-signing key, active in the schedule.
- [ ] A `create_chain_cmd` that creates the chain on one host and makes every other host print the same
      `BLOCKCHAIN_ID=`.
- [ ] The ceremony contract deployed, and who holds its account's authority to run `init`.
- [ ] Who publishes the schedule hash (`xpr_snapshot_schedule` on a current snapshot) and when; no schedule change
      may be pending or proposed from then until P.
- [ ] Mission control (the relay in `control/`) reachable by every host, and the coordinator's ed25519 key.
- [ ] How confirmation files get from every host to every other host (one collector, temporary name then rename).
- [ ] A **single-host, one-producer dry run end to end first** (`committee_size = 1`, quorum 1), then the multi-host
      rehearsal.

## Prerequisites for a rehearsal

- **Builds** (from the upstream commit above): `cargo build --locked --release -p pulsevm_core --example
  xpr_cutover_voter --example xpr_scan_contract_votes --example xpr_attach_source_block --example xpr_halt_ceremony
  --example make_probe_tx` and `cargo build --locked --release -p pulsevm_database --example xpr_import_check --example
  xpr_verify_manifest`, plus the plugin and node as upstream's README says.
- **The producer's own registration.** The agent's producer-key check (at ARM and again before ignition) reads
  `eosio/producers` on the source: the chain config base's `producer_name` must have an ACTIVE row whose key is the
  key the target signs with (the chain config base's `producer_key`, or the genesis `initial_key` without one). A
  rehearsal chain therefore needs the system contract's producers table: deploy the system contract and `regproducer`
  each producer with its block-signing key (a bios-only chain has no `eosio/producers` and fails the check).
- **The scan tool and the Host header.** `xpr_scan_contract_votes` takes `--host-header VALUE`, but the example
  `manifest_cmds` template passes none, so the request carries the Host of `source.rpc_url` as written. nodeos must
  accept it: with Leap's default `http-validate-host = true` the URL's host and port must be one nodeos listens on or
  an `http-alias` (for a port-mapped container add `http-alias = <host:port as used>`, or add `--host-header` to the
  template), or set `http-validate-host = false` on a node that is not exposed.
- **Ceremony contract.** Create a fresh account and deploy upstream `contracts/cutover` (`cutover.wasm`,
  `cutover.abi`), with RAM on that account for the singleton and one row per member. Since `b0663ba` `init` requires
  the contract account's own authority (`require_auth(get_self())`): push it signed by `<contract>@active`. While no
  vote has landed a later `init` (by that authority) replaces the freeze. The voter latches "finalized" only for a row
  whose digest, H and source chain equal its own expected declaration, and this agent checks the same before the
  freeze. Once one vote has landed, `init` is locked for the 7-day vote window (an `init` after the window wipes a
  finalized ceremony): run `init` within 7 days of P, never re-`init` after the quorum landed. A retried round needs a
  fresh contract account, which changes the digest: a new event and a new `await` on every host.
- **Pushing `init`.** `init(uint32 h, checksum256 source_chain_id, uint32 schedule_version, vector<{name producer,
  public_key key}> schedule)`, with the schedule exactly as `get_producer_schedule` shows it active (names in schedule
  order, each producer's one K1 key). With Leap's `cleos` (it packs the arguments with the contract's ABI):
  `cleos -u <source api> push action <contract> init '[<H>, "<source chain id>", <version>, [{"producer": "bpa",
  "key": "PUB_K1_…"}, …]]' -p <contract>@active`. Upstream's own test (`contracts/cutover/test-voter.sh`) instead
  builds the raw action with its `make_probe_tx raw <chain-id> <wif> <ref-num> <ref-prefix> <expiration> <contract>
  init <contract account> <hex data>` helper, the data packed as H (u32 little endian), the 32 chain-id bytes, the version
  (u32 little endian), the member count (varuint32), then per member the name (u64 little endian), the key type 0 and
  the 33-byte compressed key; it sends the result to `/v1/chain/send_transaction`. Either way, read the row back
  (`get_table_rows` on the contract's `ceremony` table) and check H, the chain id, the version and the digest.
- **A multi-key active schedule** on a small source chain: one producer account per host, each with its own K1
  block-signing key; install the schedule with `eosio.bios::setprods` (or the system contract's election), configure
  each host's nodeos with `producer-name` and `signature-provider` for its own key, and wait until
  `get_producer_schedule` shows that schedule active with nothing pending or proposed and a stable version. That
  version is the event's `schedule_version`; the roster file lists exactly those producers and keys.
- **Voter install** on every host: create the user and directory (`useradd --system --home-dir /nonexistent --shell
  /usr/sbin/nologin cutover-voter`; `install -d -o cutover-voter -g cutover-voter -m 0750 /etc/xpr-cutover-voter`),
  install `examples/halt-voter.json` (as `/etc/xpr-cutover-voter/config.json`, owned by that user),
  `examples/halt-roster.json`, the two key files (mode 0600, owned by that user), `examples/halt-voter.service` and
  `examples/halt-voter-check.sh`. Run `--preflight` as that user (`sudo -u cutover-voter xpr_cutover_voter --config …
  --preflight`) so it reads exactly what the service reads. The voter JSON has no `coordinator_url` (with it the voter
  posts and never writes `out_file`). The vote key file is the block-signing key: protect it like the nodeos signature
  provider. The agent's `[upstream] work_dir` must not be under `/root` or `/home` (the unit's `ProtectHome` hides
  both): the voter reads the migration genesis written there.
- **Coordination.** The base ceremony config needs `[coordination]` with `url` (mission control), `network` (its id in
  `control/networks.json`), `coordinator_keys` (the coordinator's ed25519 public key, from `node control/coord.mjs keygen
  --out coordinator.pem`), and usually `[beacon]` (each host's report, with a token) so the fleet gate counts it. Run the
  relay as `control/README.md` says (`NETWORKS=… TOKENS=… COORD_FILE=… PORT=8787 node control/server.js` behind TLS).
  `min_lead_blocks` defaults to 120: an event whose H is fewer blocks ahead of the head is refused. With `auto_arm =
  false` (the default) each host must also `touch <journal dir>/confirm-<event id>` before the signed ARM starts it.
- **Non-creating hosts** need the created chain's id: their `create_chain_cmd` must print the same `BLOCKCHAIN_ID=`
  (e.g. read it from the creating host's journal, `target_blockchain_id`, or from the P-Chain by the genesis hash).
- **Do not restart nodeos between the two voter restarts** (VERIFIED to chain creation) without watching it: a
  restart clears the producer's pause and lock; the agent re-locks it and waits for the voter to re-pause, but if the
  voter is not running at that moment the producer builds blocks past P and the round is lost.
- **The target's first boot.** The chain is created before the halt manifest exists; `create_chain_cmd` must not start
  the chain with its migration config, and ignition starts it only after the manifest step, so the target never boots
  without the manifest on this path. A validator that tracks the subnet and starts the chain on its own before that
  is refused by the upstream restore gate (no halt pair yet); that refusal is expected, not an incident.
- **Host time.** `examples/halt-voter-check.sh` reads the unit's start time in UTC, so it does not depend on the host's
  timezone.

## Recommended starting values (4 producers, 0.5 s blocks) — UNTESTED

A starting point, each value within `src/config.rs` validation and the voter's own checks; none has been run.

| Setting | Value | Why |
|---|---|---|
| finality lag | measure first | head − LIB from `get_info`, several samples, on the live rehearsal chain |
| P − H | 180 | must be ≥ 2 × (largest measured lag + `lag_margin_blocks`) + 12, or the snapshot of H never finalizes; the voter refuses a shorter window before H and exits (the example unit does not restart it) |
| `min_stop_window_blocks` | 136 | the bound for a largest lag of 60 with the default margin of 2: 2 × (60 + 2) + 12; raise it if the measured lag is larger |
| ARM lead | ≥ 74 blocks before H | freeze lead 24 + the lag window (24000 ms = 48 blocks) + 2 blocks of tolerance; `await` and ARM refuse a later ARM |
| `freeze_lead_blocks` and the event's `--lead` | 24 and 24 | must be equal (`await` refuses otherwise) |
| `init` | ≥ 3600 blocks before H | time for the voters to vote and the declaration to finalize before H − 24 |
| `declaration_window_blocks` (K) | ≈ 4000 | ≥ H minus the block of `init` |
| `confirmation_lag_blocks` (J) | ≥ 180 | ≥ P − H |
| `quiescence_min_ms` | 24000 (the default for 4) | one schedule round: 4 × 12 × 500 ms |
| `pause_timeout_secs` | 1800 | |
| `confirmations_timeout_secs` | 3600 | collection is by hand |
| `committee_size` | 4 | quorum 3 |

## Single-host, one-producer dry run — starting values (used once)

The first run to do, on one host with one producer (`committee_size = 1`, quorum 1). These values were suggested by a
review as a starting point. The first dry run used them (with P − H = max(24, 2 × (largest lag + 2) + 12) and
`confirmations_timeout_secs = 3600`) and reached LIVE; one run is not a characterisation.

| Setting | Value | Why |
|---|---|---|
| P − H | 24 | ≥ 2 × (lag + margin) + 12 = 18 for LIB one block behind the head and the default margin of 2, with room for a lag of 3 |
| ARM | at least 60 blocks before H | freeze lead 24 + the lag window (one producer: 6000 ms = 12 blocks) + 2 = 38 is the minimum `await` and ARM accept; 60 leaves room |
| `min_stop_window_blocks` | 18 | the agent's own bound for a lag of 1 with the default margin |
| `capture_poll_ms` | 100 | each header state lives about one block interval (see the header capture) |
| `declaration_window_blocks` (K) | 2400 | ≥ H minus the block of `init`; needs H > K (the config refuses K ≥ H) |
| `confirmation_lag_blocks` (J) | 120 | ≥ P − H |
| `pause_timeout_secs` | 1800 | |
| `confirmations_timeout_secs` | 600 | the single confirmation is local |
| schedule version | 0 on a fresh chain | the chain's genesis schedule |
| `ceremony.rehearsal_allow_chain_id_change` | true | REHEARSAL ONLY: with the upstream backend the target reports metalgo's blockchain id, not the source chain id; this accepts a different target chain id after ignition (journaled) instead of halting, and is refused for XPR mainnet |

**Keep the source nodeos running, paused and reachable until LIVE.** The branch guard and the lock re-assertion run
until `on_live`; `post_ignite` must not stop the source nodeos or repoint its API. A source that cannot be read after
ignition HALTS (with the `--accept-source-finding` exit), it does not go LIVE on its own.

**Two checks with one curl each, before any run** (on the producer host, against its own API):

- the schedule shape: `curl -s -X POST http://127.0.0.1:8888/v1/chain/get_producer_schedule -d '{}'`. Every
  `active.producers[]` entry must be `{"producer_name": .., "authority": [<tag>, {"threshold": 1, "keys": [{"key":
  .., "weight": 1}]}]}` with `<tag>` one of `0`, `1` or `"block_signing_authority_v0"` (the forms this agent accepts,
  hashed identically; the upstream voter accepts 0 and 1). Anything else is refused: record what the node prints;
- the empty-block shape: `curl -s -X POST http://127.0.0.1:8888/v1/chain/get_block -d '{"block_num_or_id": <a recent
  empty block>}'`. It must carry `"transactions": []` and a `transaction_mroot` of exactly 64 zeros; an answer without
  either is never counted as empty, and the round strands.

Both shapes were observed as described on a Leap 5.0.3 node in the dry run (schedule version 0): the authority printed
as `[0, {"threshold": 1, "keys": [..]}]`, and an empty block carried `"transactions": []` and a `transaction_mroot` of
64 zeros.

Version 0: the schedule pin is enforced at every version (converter, genesis, voters, this agent), but upstream's
consistency check of the snapshot's active schedule against the pending-schedule hash in H's signed digest applies
only above version 0. A fresh chain never changed its schedule, so to exercise that check do a second run after a
schedule change (version ≥ 1), with a new published hash.

## 21 producers: the arithmetic — COMPUTED, NOT MEASURED

With 21 producers of 12 blocks each, LIB can trail the head by up to about two thirds of a round plus a turn; take a
largest lag of about **336 blocks**. Then:

- P − H ≥ 2 × (336 + 2) + 12 = **688 blocks** (about 5.7 minutes of 500 ms blocks), well within the 4,096 limit;
- the lag window is one round, 21 × 6000 ms = 126 s = 252 blocks, so ARM needs freeze lead 24 + 252 + 2 = **278 blocks**
  before H (about 2.3 minutes);
- the default `coordination.min_lead_blocks` (120) is too small for that: an event published 120 blocks ahead cannot
  be armed in time. Publish the event, and set `min_lead_blocks`, well above 278.

Measure the real lag over several rounds on the live chain before choosing P.

## Safe stop and the seal

From the freeze on, every wait and every command the agent runs keeps the seal: each wait tick re-asserts the
admission lock (and, after the voter's pause, re-locks a producer found unpaused and leaves it to the voter), and every
command (voter restart, check and stop, the successor id, chain creation, each manifest command) runs through one path
that re-asserts the lock while it runs and once right after. A SIGTERM:

- during a manifest command, the successor id or the voter check: that command is killed (its output is rebuilt on the
  next run), the lock is re-asserted, and the agent exits at that point (exit 6);
- during chain creation or the voter's restart: the command finishes, and the stop lands at the next stop point;
- always before ignition: a stop requested at any point before it lands before `ignite_started`.

The stop lands with the lock held, but **nothing re-asserts it after the exit**: a nodeos restart then drops it. The
exit message says so. The next `run` re-asserts it first.

## A small multi-host rehearsal with the file drop, step by step

Example: four producer hosts `bpa`..`bpd` on a test chain whose schedule is those four producers (so
`committee_size = 4`, quorum 3), one coordinator running mission control, one collector host for the confirmations
(any of them). Budget at least 30 minutes for a first run, from `init` to the declaration finalizing, plus the
conversion and the manual collection. Start with the single-host dry run.

Before the event, on every producer host:

1. Install the prerequisites above. Run `pulse-cutover doctor`.
2. Measure the finality lag and agree P − H with the other operators; set `min_stop_window_blocks`.
3. Configure the voter from `examples/halt-voter.json` (`height` = H, `pause_height` = P, `schedule_version`, the
   roster file, the key files, `stop_producer.at_pause = true`, `producer_api_url`, `out_file`). Do not start it yet.
4. Write the base ceremony config (`/etc/pulse-cutover/ceremony.toml`): `[ceremony]` with `rehearsal = true`,
   `freeze_height = 0`, `freeze_strategy = "schedule_at_h"`, `import_backend = "upstream"`, `freeze_lead_blocks = 24`;
   `[coordination]` and `[beacon]` as above; `[halt_ceremony]` with `ceremony_contract`, `capture_dir`, `voter_config`,
   `voter_restart_cmd`, `voter_check_cmd`, `voter_stop_cmd`, `voter_stopped_cmd`, `confirmations_dir`,
   `committee_size = 4`, `successor_id_cmd`, `declaration_window_blocks`, `confirmation_lag_blocks`,
   `min_stop_window_blocks`, `confirmations_timeout_secs = 3600` and the example `manifest_cmds` unchanged. Leave
   `stop_height`, `declaration_digest` and `schedule_version` to `await`.
5. Make `on_freeze` also start the capture, detached, naming the base config (it finds the derived one):
   `setsid pulse-cutover halt-capture --config /etc/pulse-cutover/ceremony.toml >/var/log/halt-capture.log 2>&1 &`.
6. Make sure every host's `create_chain_cmd` yields the same `BLOCKCHAIN_ID`.

The event, in this order, all of it before H − `freeze_lead_blocks`:

7. Chain ops publishes the schedule hash (`xpr_snapshot_schedule` on a current snapshot) and pushes `init` (above,
   signed by the contract account), at least 3600 blocks before H.
8. Every host runs the voter's `--preflight` as the voter user. Until the row exists it prints `PREFLIGHT WAIT` lines:
   they are not failures. It must end with GO and print the declaration digest.
9. The coordinator takes the declaration digest (the preflight line; it must equal the contract row's
   `declaration_digest`) and signs: `node control/coord.mjs event --url <mission control> --net <network> --key
   coordinator.pem --chain-id <source chain id> --h <H> --lead 24 --cpu-scale none --roster bpa,bpb,bpc,bpd --quorum 3
   --stop-height <P> --declaration-digest <digest> --schedule-version <v> --schedule-sha256 <published hash>
   --rehearsal yes` (add `--producer-gate yes
   --source-rpc <nodeos>` for a non-rehearsal producer event; `--target-chain-id` when the new id is pinned).
10. Every host: `pulse-cutover await --config /etc/pulse-cutover/ceremony.toml`; it accepts the event.
11. Every host starts its voter right away (`systemctl start xpr-cutover-voter`); it votes.
12. Arm only once the contract row shows `finalized` (`get_table_rows` on the `ceremony` table): every host creates
    `<journal dir>/confirm-<event id>` (when `auto_arm = false`), then the coordinator runs `node control/coord.mjs arm
    --url … --net … --key coordinator.pem --event-id <id> --event-file <id>.event.json`. Each `await` writes
    `<journal dir>/ceremony-<event id>.toml` and runs the ceremony from it; at H − 24 the agent checks the declaration
    and freezes, and `on_freeze` starts the capture.

From the freeze on, nothing on a producer host is done by hand except steps 14–15:

13. Watch `pulse-cutover status --config <journal dir>/ceremony-<event id>.toml` on each host: FROZEN → SNAPSHOTTED
    (after the voter's pause at P and one schedule round of stillness) → VERIFIED. `halt-capture` exits 0 once P is
    stable with the producer paused; `halt-capture --config … --check` shows the capture is complete.
14. After chain creation each agent writes its own platform id into its voter, restarts it and waits for its own
    signed confirmation in `out_file` (see known defect (a)). Each operator copies that file to the collector as
    `<producer>.json` (temporary name, then rename).
15. The collector checks the set (`pulse-cutover halt-confirmations --config <derived config> --print-digests`: count,
    ignored files, skipped checks, digests; compare each digest with that producer's voter log line) and copies every
    file into every producer host's `confirmations_dir` (temporary name, then rename).
16. Each agent sees the quorum, runs the manifest commands, installs the manifest and ignites; LIVE as usual.

If it stops: see the abort path; the dead round's H is never reused, and a round where any vote landed needs a fresh
contract account.

## Abort path

**On every abort and every rollback, stop the voters first.** The agent runs `voter_stop_cmd` before anything else on
any abort it takes and on every `rollback` that proceeds (a rollback journals its intent first, so a crash after the
stop replays as a pending rollback that only `rollback` can finish; a failed stop blocks the rollback); `cutover.sh abort` reminds you to stop the voter on every
other host too. A voter left running pauses its producer at P as soon as the declaration finalizes, with no ceremony
behind it.

| Where | What the agent does | What the operator does |
|---|---|---|
| any abort before the freeze (declaration not finalized or of another digest, chain, H or schedule version; the live schedule no longer hashes to the published pin; a preflight refusal), or an agent stopped while ARMED and then rolled back | stops the voter; ABORTED with nothing frozen or locked. If the voter cannot be confirmed stopped, the operator `rollback` changes nothing else, is not reported done and stays pending (`run` refuses); the agent's own abort records its rollback as incomplete | stop every voter (all hosts; by hand if `voter_stop_cmd` failed, then re-run `rollback`); a new event, with `init` and the votes earlier (a changed schedule: the recovery above) |
| any failure after the freeze, before chain creation (pause timeout, snapshot timeout, source unreachable, signed abort, a transaction in H+1 … paused head, conversion, voter feed or check, fleet gate) | stops the voter; STRANDED, lock and edge freeze held and re-asserted until the agent is stopped | (1) confirm the voter is stopped (`voter_stopped_cmd`, or `systemctl is-active`); (2) stop the agent (`cutover.sh abort`: it stops it, its plain rollback refuses and prints these steps); (3) `./cutover.sh abort --force-stranded --i-understand`: resumes the producer, restores its whitelist and reopens writes, whatever hooks are configured (journaled) |
| after chain creation (capture incomplete or stale, voter check or no signature, no confirmation quorum, a manifest command fails) | HALTED, lock held and re-asserted until the agent is stopped; ignition never started; the voter is not stopped (an `unhalt` may continue the round) | to continue: stop the lock-holding agent (SIGTERM, or `cutover.sh abort`, whose rollback then refuses), fix the cause, `pulse-cutover unhalt --config … --i-understand`, `run` again (the voter feeds and chain creation are not repeated). To abandon, after a fleet-wide decision: stop the voter, then `./cutover.sh abort --force-after-ignite --force-stranded --i-understand` (both flags: chain creation counts as "ignition may have started"; it fences this box's target first) |

**Use the ceremony's own config for every command here.** `await` derives `ceremony-<event id>.toml` (in the journal's
directory) and the journal is bound to that file's `[halt_ceremony]`; the base config has no stop height or digest, so
`cutover.sh`, `rollback`, `unhalt` and `status` with the base config are refused ("this journal armed with
halt_ceremony = … but the config says …"). Point `cutover.sh` at it:
`PULSE_CUTOVER_CONFIG=<journal dir>/ceremony-<event id>.toml ./cutover.sh abort …`, and pass the same file as
`--config` to `pulse-cutover`.

**Close the event on mission control after every round, whatever its end.** The relay keeps the event active until
the coordinator signs `complete` (the event ran: armed, and the fleet went past chain creation; the relay counts a
HALTED report as that) or `abort` (published and never armed, or armed and stopped before chain creation). Until then
the next `coord.mjs event` is refused with 409 "event … is active"; the 409 names which of the two the relay will take
and the exact `coord.mjs` line (`close_with`, `close_cmd`). A plain `abort` is refused for an event that went forward
(an abort is a veto, and agents never honour it after their own ignition): sign `complete` for a HALTED-after-creation
round, not `abort --after-creation yes`.

Once the agent has exited (a signal, `cutover.sh abort`), **nothing re-asserts the lock**: a nodeos restart then
drops it. A `run` on such a journal re-asserts it first; on a journal with a rollback still pending (for example a
voter stop that failed) `run` refuses to continue the ceremony but re-asserts the lock and holds it, as STRANDED does,
until it is stopped. `unhalt` only edits the journal and holds nothing: start `run` right after it. The exit message and `cutover.sh abort` say so. A plain `pulse-cutover rollback` of a halt ceremony past its
freeze refuses and changes nothing; this guard stands in for the coordinated resume guard (no `[coordination]` is
required by this mode). A dead round is never retried with the same H (upstream `docs/xpr-cutover-operations.md`,
"Abort and resume").

**Journals from before the halt binding.** A journal whose arming record has no `halt_ceremony` binding (written by
an agent from before this round) is refused with a `[halt_ceremony]` config, the forced rollback included. If it ran
with exactly that `[halt_ceremony]`, `pulse-cutover run|rollback … --adopt-halt-binding` prints the binding it will
record, journals it (`halt_binding_adopted`) and goes on; from then on the journal is a halt journal like any other.
Journals of ceremonies without the halt ceremony keep working unchanged.

## Chain ids

- **The agent pins** `ceremony.target_chain_id`, from the signed event, unchanged by this mode: after ignition the
  target's `getInfo` chain_id must equal it, or the ceremony halts; without a pin the existing rules apply (the
  source id, or a rehearsal override).
- **The upstream ceremony binds** (a) the source chain id, in the declaration; (b) the successor id
  (`new_chain_id`, `compute_ceremony_chain_id` in `genesis.rs` ~184–194), the hash of the migration genesis fields
  including the checkpoint sha256, the published schedule hash (`migration_schedule_sha256`, tagged) and, when present,
  the genesis `chain_id` override (tagged): since `b0663ba` the override is part of the ceremony id, so whoever creates
  the chain cannot choose it after the quorum signed; and (c) the platform id (`platform_chain_id`), the MetalGo blockchain id. On
  this upstream branch transaction signatures are checked against the platform id, which exists only once the chain
  is created; the voter's confirmation needs it, so confirmations can only be signed after chain creation.
- The agent checks (a) at the declaration check, (b) through `successor_id_cmd`, and (c) against its own journaled
  blockchain id converted to hex (the voter accepts hex or CB58 and binds hex). It adds no mapping between the
  event's `target_chain_id` and these ids; whether a pinned `target_chain_id` can equal what the target reports on
  this branch is not established here.
- **Pre-publishing the final id is still open upstream**: [UPSTREAM-ASKS.md](UPSTREAM-ASKS.md) U-1 (a genesis-set
  id, plus a MetalGo launcher change to register a fixed id).

## Not yet implemented or not tested

Not implemented:

- a network coordinator source for confirmations (the voter's `coordinator_url` endpoints `/cutover/params` and
  `/cutover/confirmations`); `halt::ConfirmationSource` is the extension point. Today: file drop only, with the
  collection and redistribution done by the operators;
- `join` in this mode (refused);
- obtaining the declaration digest without running a voter (no standalone upstream tool computes it from a roster
  file without a key);
- re-asserting the lock after the agent has exited;
- a workaround for the upstream voter's pause check on Leap 5.0.3, for its window scan, or for the compare's
  source-schedule rows (see known upstream defects): reported upstream.

Observed once, on a single-host, one-producer dry run on a Leap 5.0.3 rehearsal chain at schedule version 0 (upstream
at `b0663ba`, its voter locally patched for defect (a) and its compare replaced by a filtering build for defect (c); the
source seeded with secondary-index rows and a permission link because of an agent defect since fixed, see the
changelog). The run reached LIVE, so the conversion, the voter feeds, chain creation, the manifest step and a target
booting with `migration_local_checkpoint_sha256` and the halt manifest have each run once end to end; beyond that:

- `/v1/producer/paused` returns a bare boolean;
- `get_producer_schedule` prints each authority as `[0, {threshold, keys}]`;
- an empty block has `"transactions": []` and a `transaction_mroot` of 64 zeros;
- `get_block_header_state` is served only for the head (head − 1 is already irreversible with one producer), so each
  block of H..P is capturable for about one block interval; `halt-capture` at `capture_poll_ms = 100` captured all 25
  pairs;
- this agent's schedule hash equals `xpr_snapshot_schedule`'s on the real snapshot, and its confirmation digest
  (`--print-digests`) equals the voter's;
- one block of overshoot past P was produced before the pause and was audited by the branch audit;
- after the voter's pause, the documented abort (stop the voter, stop the agent, the plain rollback refusing, then
  `--force-stranded --i-understand`) resumed the producer and reopened writes.

Verified only by unit and integration tests with mock nodes and shell fakes (`src/halt.rs`, `src/keys.rs`,
`tests/halt_ceremony.rs`, `src/coord.rs`, `control/test/halt.test.mjs`), or seen only in the one run above; never run
against:

- more than one producer: overshoot past P across many producers, the fleet gate with voter pauses, several hosts
  agreeing on one blockchain id through their `create_chain_cmd`, the lag sampling against a real 21-producer round;
- a schedule version above 0 (upstream's check of the snapshot's active schedule against the pending-schedule hash in
  H's signed digest applies only there; see version 0 above);
- the branch audit and its guards against a real reorg above P, and after ignition on a real target over time;
- a sustained LIVE period after ignition (the dry run shows only that LIVE was reached);
- the HALTED hold under a real `cutover.sh abort`, and the post-ignition accept path (`unhalt
  --accept-source-finding`) on real nodes;
- the unpatched upstream voter signing (defect (a)), and the unmodified upstream compare passing a halt checkpoint
  (defect (c));
- the example voter unit and check script on a real host (systemd, ownership, the `ProtectHome` / state directory
  layout);
- the recommended starting values for 4 producers;
- the timing on mainnet scale: P − H against the real finality lag, the capture keeping up, the conversion and
  confirmation windows, one schedule round of quiescence against 21 producers;
- the model checker (`tests/model.rs`) does not cover this mode.
