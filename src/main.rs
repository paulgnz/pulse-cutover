//! pulse-cutover — programmatic, zero-read-downtime Antelope -> PulseVM
//! cutover ceremony agent.
//!
//!   pulse-cutover run    --config ceremony.toml   # drive the ceremony
//!   pulse-cutover status --config ceremony.toml   # print journal state
//!   pulse-cutover verify --snapshot file.bin [--cpu-scale N]
//!                        [--golden roots.txt | --capture roots.txt]
//!   pulse-cutover doctor [--json]                 # read-only environment survey
//!   pulse-cutover scan-contracts snap.bin [--served f] [--json]
//!   pulse-cutover report [--config f] [--out f.tar.gz] [--paranoid]
//!
//! The reviewed design is in docs/DESIGN.md; recorded rehearsal evidence in docs/EVIDENCE.md.

use std::path::PathBuf;

use pulse_cutover::{
    config::Config, doctor, journal::Journal, machine::Machine, ops::HttpOps, report, scan, state,
    verify,
};

const USAGE: &str = "\
pulse-cutover — drives an Antelope -> PulseVM cutover ceremony: same URL,
same state under a new chain_id, zero read downtime. Operator walkthrough: README.md.

usage: pulse-cutover <command> [options]   (pulse-cutover <command> --help for examples)

read-only, safe anywhere (including production):
  doctor          survey this box (nodeos, nginx/haproxy, disk, ports) + per-mode verdicts
  status          how far the ceremony got, from the journal
  identity        per-node producer identity: the fleet map, this node's config, a schedule's coverage
  stall-check     is a chain's head advancing? (PulseVM RPC or any /v1 base; exit 1 = stalled; --watch to keep polling)
  scan-contracts  list contracts that reference host functions PulseVM stubs (advisory)
  report          build a sanitized tar.gz to share (keys/tokens auto-redacted)
  beacon          report readiness + ceremony evidence to mission control
  await           arm from a signed coordinator event (same H on every producer)
  verify          hash + dual-import fingerprint a snapshot (heavy but touches nothing)
  drill           readiness drill: snapshot the LIVE chain at an agreed H (no freeze, no pause),
                  convert it, report the evidence; never creates or ignites anything (heavy;
                  --cancel stops a running one)
  halt-capture    halt ceremony: capture blocks + header states H..P while still reversible (reads the
                  source API, writes only [halt_ceremony] capture_dir; --check: completeness only)
  halt-confirmations  halt ceremony: merge single-signature confirmation files, refuse duplicates,
                  count them against the quorum (writes only --out)

mutating (normally driven by install.sh / cutover.sh):
  run             run the ceremony to LIVE (exit 0), ABORTED or HALTED (exit 1)
  loop            run N ceremonies back to back with a reset between (rehearsal boxes)
  unhalt          clear a HALTED (sealed) journal after a fleet-wide decision (--i-understand)
  rollback        roll this node back, only if ignition provably has not started (what cutover.sh abort runs)
  join            a STRANDED/ABORTED producer joins the target chain a quorum of the event already runs LIVE";

const HELP_RUN: &str = "\
pulse-cutover run --config ceremony.toml [--adopt-halt-binding]

Runs the cutover ceremony described by the config, journaling every step:
ARMED -> FROZEN -> SNAPSHOTTED -> VERIFIED -> IGNITED [-> FLIPPED] -> LIVE.
Before ignition starts, a failure ABORTS and rolls this node back. Once ignition
has started (journaled before the ignite command runs), a failure HALTS: nothing
is rolled back and the journal is sealed until an operator runs `unhalt`. Most operators run ./cutover.sh instead, which
wraps this with preflight checks and plain-language output.

Exit codes: 0 = LIVE, 1 = did not reach LIVE (journal has the reason), 4 = ABORTED with the rollback incomplete,
6 = stopped by SIGTERM / SIGINT at a safe point (journaled `stopped_by_signal`; never inside a pause or resume).
--adopt-halt-binding: a journal armed before the halt ceremony binding existed is bound to this config's
[halt_ceremony] (printed, then journaled `halt_binding_adopted`); without it such a journal is refused with a halt
config. Journals without the halt ceremony are unaffected.
If the process dies, re-run the same command — it resumes from the journal.

EXAMPLES
  pulse-cutover run --config /etc/pulse-cutover/ceremony.toml
  ./cutover.sh --manifest ceremony.json     # the friendly wrapper";

const HELP_UNHALT: &str = "\
pulse-cutover unhalt --config ceremony.toml --i-understand [--accept-source-finding]

--accept-source-finding (the halt ceremony, a HALT after ignition only): the operator accepts exactly the old-chain
finding the halt recorded (a transaction after H with its blocks, ids and counts; a replaced block P with its new id;
or an old-chain node that cannot be read), after a fleet-wide decision. It is journaled with the finding; the next
`run` goes on to LIVE with the admission lock still held on the old chain, and HALTS again on any OTHER finding.

A HALTED journal is sealed: ignition may have started on this node, so the agent
refused to continue or roll back on its own. After the coordinator has made the
fleet-wide decision, this clears the seal: it journals who/when and returns the
journal to the state it halted from, so the next `run` resumes from there (a
resumed run with ignition started halts again unless the cause is fixed).
It never resumes the source chain or reverts routing itself.

SHADOW journals: a shadow halted because its identity proof failed (shadow_refused) stays
refused after unhalt: `run`, `rollback` and `join` touch nothing on it. Check by hand which
chain the source belongs to (docs/DESIGN-shadow.md, manual recovery); a new shadow starts on a
fresh journal.";

const HELP_ROLLBACK: &str = "\
pulse-cutover rollback --config ceremony.toml [--wait SECS] [--force-after-ignite] [--force-stranded --i-understand] [--no-journal-i-know] [--adopt-halt-binding]
pulse-cutover rollback --config ceremony.toml --cancel-intent --i-understand

What `./cutover.sh abort` runs. It takes the journal's exclusive lock (waiting up to --wait
seconds, default 30, for a stopping agent to let go; it never decides while another process
holds the journal), replays it, and rolls this node back (resume the paused source producer;
api mode: revert the flips, restart the source if the agent stopped it) ONLY when the journal
positively shows ignition has not started.

Exit codes:
  0  rolled back (every step succeeded), or already rolled back: the journal proves every step
     completed, on_abort and the unstage included, so a repeat does nothing again (it still stops
     an orphaned hook and moves a late staged file aside)
  3  REFUSED, nothing changed: the config cannot be loaded; there is no journal (absence is not
     proof: pass --no-journal-i-know only on a box that never ran a ceremony); the journal is
     locked past --wait, corrupt or unreadable; or ignition may have started (ignite_started
     journaled, IGNITED or later, HALTED) and --force-after-ignite was not given
  4  INCOMPLETE: a rollback step failed (resume, flip revert, source restart, on_abort, unstage,
     or the target fence of a forced rollback); the failed steps are printed. The source may NOT
     be producing: check by hand. Re-running redoes only the steps not yet journaled as done.
  An orphaned hook that cannot be stopped is a refusal (3): nothing is rolled back.

Before anything else it kills a hook left running by a killed agent. --force-after-ignite first
FENCES this box's target (target.stop_cmd, default `systemctl stop <unit> && ! systemctl
is-active --quiet <unit>`); if that fails the source is not resumed (exit 4). This is a local
fence only: other producers' targets are not affected. A staged snapshot is moved aside
(<staged>.rolled-back-<ms>) on every path (the agent's own abort moves the one it staged). Each step
is journaled as it completes (`rollback_step`); the rollback counts as finished only when a final
`rollback_done` record follows on_abort and the unstage. Every rollback is journaled (ABORTED, `operator_rollback`,
`force_after_ignite`); with --no-journal-i-know the record goes to <journal>.rollback-<ms>.jsonl
and the ceremony journal is not created.

STRANDED (rc.23: a coordinated producer stopped before its own chain creation without proof that no
peer had created or ignited the target): `rollback` first re-checks the fleet through the relay and
refuses (exit 3) unless the resume guard passes now (nobody past chain creation, and the event's
quorum unreachable without this node, or a signed coordinator abort with every member accounted
for). --force-stranded --i-understand records an operator's fleet-wide decision instead (journaled
with the fleet view it overrides). If the fleet went LIVE, use `pulse-cutover join` instead.
rc.29: the same guard runs for a coordinated producer killed mid-ceremony (FROZEN, SNAPSHOTTED or
VERIFIED, e.g. `cutover.sh abort`) and for an ABORTED journal whose source was paused but never
resumed. From FROZEN..VERIFIED it is two-pass (the node first withdraws its VERIFIED report); if it
fails the node is STRANDED (sealed, writes stay frozen) and `rollback` exits 3.

A rollback records its intent (`rollback_requested`) before doing anything. If it dies before
reaching ABORTED, `run` refuses to continue (`status` shows `rollback_pending: yes`); re-run
`rollback` to finish it. `unhalt` does not clear it. Only if NO rollback step has completed yet,
`--cancel-intent --i-understand` withdraws it (journaled with who ran it) so `run` may continue.
The forced target fence runs on every forced attempt (never reused from an earlier attempt).";

const HELP_BEACON: &str = "\
pulse-cutover beacon --config ceremony.toml [--once]

Reports this node's readiness and ceremony evidence to mission control (the
[beacon] section: url, producer, network, token_file, interval_secs). Every
interval it checks the source API, producer API, chain_id, H, freeze lead,
hooks (exist + executable), staged snapshot absent, validator running and
disk, then summarizes the journal (state, cut id, snapshot sha256,
fingerprint digest, state-diff digest) and POSTs one JSON report.
Read-only on the box; runs beside the ceremony, never inside it.

EXAMPLES
  pulse-cutover beacon --config /etc/pulse-cutover/ceremony.toml
  pulse-cutover beacon --config ceremony.toml --once     # print one report";

const HELP_AWAIT: &str = "\
pulse-cutover await --config ceremony.toml

Coordinated arming. Waits for the coordinator's SIGNED event (network, chain_id, H,
freeze lead, cpu scale) relayed by mission control ([coordination] url/network),
verifies it against [coordination] coordinator_keys and this node's own config and
head, then waits for a signed ARM. With auto_arm = false (default) the operator must
also `touch <journal dir>/confirm-<event_id>`. It then runs the ceremony at exactly
that H. A signed ABORT is honoured before arming and, during the ceremony, up to
VERIFIED (never after IGNITED).

EXAMPLES
  pulse-cutover await --config /etc/pulse-cutover/ceremony.toml";

const HELP_LOOP: &str = "\
pulse-cutover loop --config ceremony.toml --runs N

Runs N full ceremonies back to back on a rehearsal box: [loop].reset_cmd
returns both sides to a pre-arm state between runs. Failures don't stop the
loop — they are counted and categorized in the final summary. Per-run
metrics go to [loop].metrics_path (JSONL).

EXAMPLES
  pulse-cutover loop --config ceremony.toml --runs 22
  # reference reset harness: examples/loop/ in the repo";

const HELP_STATUS: &str = "\
pulse-cutover status --config ceremony.toml

Read-only. Replays the journal and prints the current state plus the pinned
facts (cut block, snapshot hash...). 'no journal' means the ceremony was
never started on this config. After LIVE it also asks the target for its head
and prints `target_live: ok|FAILING (...)` (failing after
target.post_live_max_idle_secs without a new block; nothing is rolled back).

EXAMPLES
  pulse-cutover status --config /etc/pulse-cutover/ceremony.toml";

const HELP_VERIFY: &str = "\
pulse-cutover verify --snapshot file.bin [--cpu-scale N]
                     [--golden roots.txt | --capture roots.txt]

Read-only for the box (CPU/RAM heavy): hashes the snapshot and imports it
TWICE through the exact code path a PulseVM node boots with, printing the
per-table state fingerprints. --golden checks them against a published
golden file (exit non-zero on any difference); --capture writes them out
for others to check against. --cpu-scale must match the ceremony's
import_cpu_scale (fingerprints depend on it).

EXAMPLES
  pulse-cutover verify --snapshot snapshot-cut.bin --cpu-scale 143 --capture roots.txt
  pulse-cutover verify --snapshot snapshot-cut.bin --cpu-scale 143 --golden golden-roots.txt";

const HELP_DOCTOR: &str = "\
pulse-cutover doctor [--json] [--mode bp|api|hyperion]

Strictly read-only survey of this box: how nodeos runs (native/docker),
what nginx and/or haproxy serve, history stack, metalgo, disk, ports. Ends with a
verdict per mode: READY, NEEDS (precise list of what's missing and how to
fix it), or UNSUPPORTED (precise reason — run 'pulse-cutover report' and
share the bundle so we can add support). Safe to run anywhere, including
production.

--json prints the machine-readable survey (schema: AGENTS.md).
--mode makes the exit code reflect that mode's verdict (0 = READY, 3 =
not ready) — this is what install.sh uses.

EXAMPLES
  pulse-cutover doctor
  pulse-cutover doctor --json | jq '.verdicts.api'";

const HELP_SCAN: &str = "\
pulse-cutover scan-contracts <snapshot.bin> [--served served.txt] [--json]

Read-only. Lists deployed contracts that reference host functions PulseVM
stubs: such a contract still loads, but traps if it ever CALLS the missing
function. Advisory, never a gate — a referenced function is not necessarily
a reachable one. The ceremony runs this automatically on the actual cut
snapshot and journals the table.

EXAMPLES
  pulse-cutover scan-contracts snapshot-cut.bin
  pulse-cutover scan-contracts snapshot-cut.bin --json | jq '.at_risk'";

const HELP_REPORT: &str = "\
pulse-cutover report [--config ceremony.toml] [--out bundle.tar.gz] [--paranoid]

Read-only survey + one sanitized tar.gz: doctor output, ceremony journal,
staged config, recent service logs. Private keys, tokens and passwords are
ALWAYS redacted ([REDACTED-<type>]); chain/block ids and hashes are kept
(they're the evidence). Prints the redaction summary and full file list so
you can review before sharing. --paranoid also placeholders hostnames/IPs.

Share the bundle (plus its printed sha256) in the testing Telegram group or
a rehearsal-feedback GitHub issue — see TESTING.md.

EXAMPLES
  pulse-cutover report
  pulse-cutover report --paranoid --out /tmp/bundle.tar.gz";

const HELP_DRILL: &str = "\
pulse-cutover drill --config ceremony.toml --height H [--keep-work]
pulse-cutover drill --config ceremony.toml --cancel
pulse-cutover drill --config ceremony.toml --clear-marker

A readiness drill with no state or write impact (rung 4 of the mainnet test ladder): every producer runs it with the SAME
H, on the live chain, and mission control compares the results.

It schedules nodeos's snapshot at exactly H (the ceremony's schedule_at_h call), waits while the chain
keeps producing until H is final, picks up snapshot-<id of H>.bin, and runs the configured upstream
pipeline on it (export -> import -> 21-table compare -> state fingerprint) in <journal dir>/drill/<H>/.
It records each step's duration and publishes the result as <journal dir>/drill/latest.json, which the
beacon reports as `drill` (never as the ceremony).

It never: closes writes, pauses or resumes the producer, runs a hook, creates or ignites a chain, flips
an edge, stops the source, or touches snapshot.staged_path or the ceremony journal. Every chain call goes
through a guard that refuses all of those. The compare result is the TRUE result: a rehearsal allowlist
and a pinned golden_state_root are ignored for a drill. Allowed on XPR mainnet (that is its purpose);
rehearsal overrides in the config are still refused for mainnet at load, as always.

No shell runs in a drill (r30 round 4). It never runs upstream.export_cmd: the export is a fixed
`docker run --rm --network none` argument vector built from [upstream] export_image, export_tools_dir (holding
export.sh) and chain_state_db_size_mb, with the snapshot and tools mounted read-only; import_bin, compare_bin and
fingerprint_bin must be absolute paths to native executables (ELF or Mach-O; not scripts, not links, not hard
links, not group/other-writable) and run by argument vector. The guard refuses every shell command and every
program but those four. A tool whose process group cannot be verified gone (it survived the kill, or `ps` cannot
tell) keeps its process-group record and ends the drill FAILED-INCOMPLETE: it stays RUNNING until --cancel stops it.

Pinned (r30 round 5): every program a drill runs must match its sha256 pin ([upstream] import_bin_sha256,
compare_bin_sha256, fingerprint_bin_sha256, docker_bin_sha256), checked at load and again right before each
run; export_image must be pinned by digest (name@sha256:<64 hex>). Docker runs by absolute path (docker_bin)
against the LOCAL daemon only (--host unix://<docker_socket>, default /var/run/docker.sock), with a cleared
environment (no DOCKER_* variables). The export container is named and recorded before it exists; it is
stopped and verified gone (docker kill / rm -f / inspect) after the export and on every failure or cancel,
and until then the drill counts as running. A drill, --cancel and the ceremony also share one lock per
producer (keyed by source.producer_api_url, in snapshot.dir), whatever their journal directories.

Refused when: the config is not import_backend = \"upstream\" with compare_bin and snapshot.dir; export_image,
export_tools_dir or chain_state_db_size_mb is missing or invalid, or a tool is not a plain native executable;
source.producer_api_url carries a query, fragment or credentials; the ceremony journal is in progress, sealed,
unfinished or LIVE, or its lock is held; another drill is running (the drill directory has its own lock too); any
path the drill writes (the whole drill directory, latest.json, the journal lock) overlaps snapshot.staged_path, the
journal, upstream.work_dir or snapshot.dir (symlinks resolved); H < head + 20; a drill at H already ran. The other
way round, a fresh ceremony refuses to ARM while a drill is RUNNING.

What it costs: CPU, RAM and disk (on XPR mainnet state the conversion took 9.6 min and 13.7 GB RAM,
2026-10-13), and nodeos writes the snapshot at H synchronously, which on a producing node can cost blocks
in its own round. Prefer a non-producing node with the same snapshot directory, or an H outside your
production round. The multi-GB work files are deleted at the end (the evidence is kept) unless
--keep-work. nodeos's snapshot file stays in snapshot.dir (yours to remove). A drill that fails or is
cancelled before H is final removes its pending snapshot request by the request id it recorded (never by
height: a ceremony may hold a request at the same height).

--cancel: asks the running drill to stop (it checks while waiting for H and between and during pipeline
steps), waits up to 60 s, then stops the pipeline tool's process group and checks it is gone (if not: a
cancel INCOMPLETE, non-zero exit, the drill stays RUNNING and its process-group record is kept). If the
drill process is gone it takes the drill's locks, refuses next to a ceremony in progress, removes only the
recorded snapshot request (on the producer API it was made on, at its recorded H: run --cancel with the
drill's own config) and marks the drill FAILED (cancelled). Every check runs before anything is written; a
refused cancel writes nothing. A drill never writes through a symlink or a hard link.

--clear-marker (r30 round 7): removes an orphaned drill work marker (its drill died, or the docker daemon was down
when it ended), which otherwise blocks a fresh ARM on this producer, using ANY config on the same producer (same
lock_dir and snapshot.dir). It takes the locks, refuses next to a ceremony in progress, and removes the marker only
when the marker's drill process is not running, its pipeline process group has no members, and the pinned docker CLI
on the local socket says the recorded export container does not exist; anything unknown refuses. Every marker names
its drill (drill_id), and only that drill, or this command, removes it. `status` and the beacon show the marker.

Exit codes: 0 = evidence complete and the compare matched; 5 = evidence complete, the compare did NOT
match (the finding a drill exists to surface; the fingerprint is still reported); 7 = evidence complete, the compare
did not match ONLY on the known PulseVM v1.0.0 gaps (contract_index_double, global_property), each with exactly its
recorded signature and every other table matching (still a mismatch: `compare` stays MISMATCH, `compare_class` says
known_gaps_only); 1 = the drill failed.";

const HELP_JOIN: &str = "\
pulse-cutover join --config ceremony-<event>.toml --event <event_id> [--reverify]

rc.23. For a producer whose ceremony ended STRANDED (it stopped before its own chain creation and
could not prove its peers had not ignited) or ABORTED, while a quorum of the event's roster went
LIVE on one target chain (mission control: FLEET LIVE). It tracks and ignites THAT chain, without
creating one, then runs post_ignite / the LIVE gate / on_live like any producer.

Refused (nothing changed) unless: the upstream backend, producer mode, the config of this event;
this node reached VERIFIED and its boot artifacts (manifest, migration genesis, chain config) are
unchanged; a quorum of fresh roster reports is LIVE on one target chain with one common block after
H and the SAME snapshot sha256, fingerprints and migration genesis hash as this node; and this
node's source did not produce past its journaled pause head and carries no transaction after H (a
source that resumed and took writes is an operator decision, not a join).

--reverify (rc.25): for a producer whose own verification failed or never finished (it took the cut
snapshot but has no VERIFIED evidence, e.g. its table compare broke; a node that verified uses plain
join). It re-runs the upstream verification on the journaled cut snapshot first and joins only if the
snapshot sha256, the state fingerprints and the migration genesis hash ALL equal the LIVE quorum's.
A refused re-verification changes nothing on either chain and journals no evidence (only this node's
verification work files are rewritten).

From the `join` journal record on, a failure HALTS: it never resumes the old chain. A crash resumes
with `pulse-cutover run`. Exit codes as `run`: 0 = LIVE.

EXAMPLES
  pulse-cutover join --config /var/lib/pulse-cutover/ceremony-ev-42.toml --event ev-42
  pulse-cutover join --config /var/lib/pulse-cutover/ceremony-ev-42.toml --event ev-42 --reverify";

const HELP_HALT_CAPTURE: &str = "\
pulse-cutover halt-capture --config ceremony.toml [--rpc URL] [--host-header HOST] [--timeout-secs N]
pulse-cutover halt-capture --config ceremony.toml --check

The halt ceremony ([halt_ceremony], docs/HALT-CEREMONY.md). The upstream restore gate needs H's block and header
state and every (block, header state) pair H+1..P. nodeos serves a header state only while its block is still
reversible, so the capture must run from before H until P: start it from the on_freeze hook, detached:
`setsid pulse-cutover halt-capture --config <base config> >/var/log/halt-capture.log 2>&1 &`. With an `await` base
config (no H) it uses the config `await` derived for the ceremony in progress (<journal dir>/ceremony-<event id>.toml).

It polls the source API (source.rpc_url, or --rpc) and writes block-<n>.json and block-<n>.state.json for H..P into
halt_ceremony.capture_dir, atomically. Resumable: pairs already captured and linked are kept; a block replaced by a
micro-fork is fetched again, also after P is captured: every pass re-reads every captured block's id from the chain.
It ends when every pair H..P is captured and reconciled, the local producer reports paused (source.producer_api_url)
and block P's id has stayed the same for halt_ceremony.capture_stable_polls polls (exit 0), or
when a missing pair's block is already irreversible (exit 1: the capture is lost for this H; the round cannot boot).
--host-header sets the Host header nodeos validates (e.g. 0.0.0.0:8888 for a port-mapped container).

--check runs only the completeness check (every pair present, each header state for its block, H+1..P linked and
empty) and prints the report. Read-only on the chain; writes only the capture directory.";

const HELP_HALT_CONFIRMATIONS: &str = "\
pulse-cutover halt-confirmations --config ceremony.toml [--from DIR|FILE] [--out FILE] [--new-chain-id HEX] [--print-digests]

The halt ceremony ([halt_ceremony], docs/HALT-CEREMONY.md). Merges single-signature confirmation files (what each
producer's voter writes to its confirmation.out_file) into the one document upstream's xpr_attach_source_block takes
as --confirmation. The agent's manifest step does the same from halt_ceremony.confirmations_dir; this command is the
manual step and a check before H+J.

Reads every *.json in --from (default halt_ceremony.confirmations_dir; names starting with `.` are skipped), or one
file. Tolerant, like the agent's manifest step: a file that cannot be read or parsed yet is listed and skipped; a
malformed file, a confirmation of another ceremony (another H, P, block id, checkpoint, declaration digest, successor or
platform id than this node's own) and a second signature from a producer or key already counted are listed as ignored
and never counted. Checks it cannot make (this node does not know the value yet: no journal, no capture, no
--new-chain-id) are printed as NOT checked. Signatures are not verified here: the upstream attach and verify tools
recover each one. Prints the count against the quorum (strictly more than two thirds of halt_ceremony.committee_size).
Each signature is verified (from a complete capture: the frozen schedule in H's header state): the producer must be in
the schedule, the key must be its schedule key, and the signature must recover to it over the confirmation digest; a
bad signature never counts and never displaces a good one. --print-digests prints the digest computed per file:
compare it with the voter's `--print-digest` output (\"digest\") on any host to cross-check the digest computation.
Exit 0 = merged with a quorum, 3 = short of the quorum (still written when anything matched). Writes only --out
(default: stdout).

A network coordinator source (the voter's coordinator_url endpoints) is NOT implemented: drop the files by hand.";

const HELP_IDENTITY: &str = "\
pulse-cutover identity --config ceremony.toml [--schedule FILE]

Per-node producer identity ([producer_identity], docs/HALT-CEREMONY.md \"Per-node producer identity\"). Checks, without
touching any chain: the fleet map (every node once, every producer on one node, every key once); that the genesis
initial_key (upstream.genesis_base) is genesis_producer's key; that upstream.chain_config_base is THIS node's own identity
(producer_name, and producer_key's public key = this node's signing_key). Prints public keys only.

--schedule FILE: a get_producer_schedule answer (the source's before the cut, or the successor's after a schedule
change). Checks that every scheduled producer runs on exactly one node with the scheduled key, lists validators with no
scheduled producer, and says whether THIS node may switch to its own producer_name now (only once the ACTIVE schedule
names its producer with its key; restart the node with <chain config>.own.json then).
Exit 0 = no problem, 1 = a problem (printed).";

const HELP_STALL_CHECK: &str = "\
pulse-cutover stall-check --url URL [--max-idle-secs 30] [--watch [--interval-secs 5]]

Is the chain's head advancing? Read-only; needs no config or journal, so validators, API nodes and history nodes can
all run it (cron, a monitoring probe, a terminal during a ceremony). MetalGo's /ext/health stays `healthy: true` while a
PulseVM chain is halted (every node refusing to build, e.g. a schedule with no running producer), so watch the head.

URL: the PulseVM JSON-RPC endpoint (http://127.0.0.1:9650/ext/bc/<BID>/rpc, pulsevm.getInfo) or any nodeos-compatible
/v1 base (http://127.0.0.1:8888 for nodeos, http://127.0.0.1:9650/ext/bc/<BID> for the node's native /v1, the
pulse-edge gateway): /v1/chain/get_info.
One-shot (default): judged by the head block's own time. Prints `advancing: …` (exit 0), `STALLED: head N has not
advanced for S s (limit L s)` (exit 1), or the URL did not answer (exit 2).
--watch: poll every --interval-secs, print one line per poll (UTC time, head, verdict) and keep going; the head is
also judged by when THIS observer saw it move (a node clock off by minutes does not fake a stall). Ctrl-C to stop.
--max-idle-secs: PR #129 nodes build an empty block every empty_block_interval_ms (default 5000) on an idle chain,
so the default 30 s is six heartbeats. Raise it if you set a longer interval. nodeos: 0.5 s blocks.";

fn help_for(cmd: &str) -> Option<&'static str> {
    match cmd {
        "identity" => Some(HELP_IDENTITY),
        "stall-check" => Some(HELP_STALL_CHECK),
        "run" => Some(HELP_RUN),
        "loop" => Some(HELP_LOOP),
        "status" => Some(HELP_STATUS),
        "verify" => Some(HELP_VERIFY),
        "doctor" => Some(HELP_DOCTOR),
        "scan-contracts" => Some(HELP_SCAN),
        "report" => Some(HELP_REPORT),
        "beacon" => Some(HELP_BEACON),
        "await" => Some(HELP_AWAIT),
        "unhalt" => Some(HELP_UNHALT),
        "rollback" => Some(HELP_ROLLBACK),
        "join" => Some(HELP_JOIN),
        "drill" => Some(HELP_DRILL),
        "halt-capture" => Some(HELP_HALT_CAPTURE),
        "halt-confirmations" => Some(HELP_HALT_CONFIRMATIONS),
        _ => None,
    }
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str).unwrap_or("");
    if command == "--version" || command == "-V" || command == "version" {
        println!("pulse-cutover {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    // `pulse-cutover help [command]` and `pulse-cutover <command> --help|-h`.
    if command == "help" || command == "--help" || command == "-h" {
        match args.get(1).and_then(|c| help_for(c)) {
            Some(h) => println!("{h}"),
            None => println!("{USAGE}"),
        }
        return;
    }
    if flag(&args, "--help") || flag(&args, "-h") {
        match help_for(command) {
            Some(h) => println!("{h}"),
            None => println!("{USAGE}"),
        }
        return;
    }
    // r30 round 13: a ceremony stops on SIGTERM / SIGINT only at a safe point (never inside a pause or resume
    // episode), journals `stopped_by_signal` and exits 6; `cutover.sh abort` waits for that before `rollback`.
    // rc.32 (review): `await` too: it forwards the stop to the `run` child it started and waits for its safe stop.
    if matches!(command, "run" | "join" | "loop" | "await") {
        pulse_cutover::stop::install();
    }
    let result = match command {
        "run" => cmd_run(&args),
        "loop" => cmd_loop(&args),
        "status" => cmd_status(&args),
        "identity" => cmd_identity(&args),
        "stall-check" => cmd_stall_check(&args),
        "verify" => cmd_verify(&args),
        "doctor" => cmd_doctor(&args),
        "scan-contracts" => cmd_scan(&args),
        "report" => cmd_report(&args),
        "beacon" => cmd_beacon(&args),
        "await" => cmd_await(&args),
        "unhalt" => cmd_unhalt(&args),
        "rollback" => cmd_rollback(&args),
        "join" => cmd_join(&args),
        "drill" => cmd_drill(&args),
        "halt-capture" => cmd_halt_capture(&args),
        "halt-confirmations" => cmd_halt_confirmations(&args),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("pulse-cutover: {e}");
        if e.starts_with(pulse_cutover::stop::STOPPED) {
            std::process::exit(pulse_cutover::stop::EXIT_STOPPED);
        }
        std::process::exit(1);
    }
}

/// Read-only environment survey: human table by default, machine JSON with
/// --json (stdout carries ONLY the JSON so install.sh can consume it).
fn cmd_doctor(args: &[String]) -> Result<(), String> {
    let survey = doctor::survey();
    if flag(args, "--json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&survey).map_err(|e| e.to_string())?
        );
    } else {
        print!("{}", doctor::render_human(&survey));
    }
    // Doctor informs; it does not gate. Exit 0 unless a requested mode's
    // verdict is UNSUPPORTED/NEEDS AND --mode was given (install.sh path).
    if let Some(mode) = arg(args, "--mode") {
        let verdict = survey
            .verdicts
            .get(&mode)
            .ok_or(format!("unknown mode {mode} (bp|api|hyperion)"))?;
        if verdict.status != "READY" {
            std::process::exit(3);
        }
    }
    Ok(())
}

/// Stubbed-intrinsic exposure scan over a portable snapshot. Advisory:
/// exit 0 even with at-risk rows (referenced != reachable).
fn cmd_scan(args: &[String]) -> Result<(), String> {
    let snapshot = args
        .iter()
        .skip(1)
        .find(|a| !a.starts_with("--"))
        .cloned()
        .or_else(|| arg(args, "--snapshot"))
        .ok_or("usage: pulse-cutover scan-contracts <snapshot.bin> [--served f] [--json]")?;
    let served = match arg(args, "--served") {
        Some(path) => scan::parse_served(
            &std::fs::read_to_string(&path).map_err(|e| format!("read {path}: {e}"))?,
        ),
        None => scan::parse_served(scan::DEFAULT_SERVED),
    };
    let report = scan::scan_snapshot_path(&PathBuf::from(&snapshot), &served)?;
    if flag(args, "--json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
    } else {
        print!("{}", scan::format_table(&report));
    }
    Ok(())
}

fn cmd_report(args: &[String]) -> Result<(), String> {
    report::run(&report::ReportOptions {
        config_path: arg(args, "--config").map(PathBuf::from),
        out: arg(args, "--out").map(PathBuf::from),
        paranoid: flag(args, "--paranoid"),
    })
}

/// `--adopt-halt-binding` (run, rollback): a journal armed before the halt ceremony binding existed is bound to this
/// config's `[halt_ceremony]`; what will be bound is printed first.
fn adopt_halt_binding_if_asked<O: pulse_cutover::ops::ChainOps>(
    args: &[String],
    cfg: &Config,
    machine: &mut Machine<'_, O>,
) {
    if flag(args, "--adopt-halt-binding") {
        eprintln!(
            "--adopt-halt-binding: if this journal's arming record has no halt ceremony binding, it will be bound to: {}",
            cfg.halt_binding()
        );
        machine.adopt_halt_binding();
    }
}

fn load_config(args: &[String]) -> Result<Config, String> {
    let path = arg(args, "--config").ok_or("missing --config")?;
    let cfg = Config::load(&PathBuf::from(path))?;
    for w in cfg.warnings() {
        eprintln!("WARNING: {w}");
    }
    Ok(cfg)
}

fn cmd_run(args: &[String]) -> Result<(), String> {
    let cfg = load_config(args)?;
    cfg.ensure_ceremony_profile()?;
    cfg.ensure_h_known()?;
    let ignite_cmd = cfg
        .target
        .ignite_cmd
        .clone()
        .unwrap_or_else(|| format!("systemctl restart {}", cfg.target.metalgo_unit));
    let ops = HttpOps::new(
        &cfg.source.rpc_url,
        &cfg.source.producer_api_url,
        &cfg.target.rpc_url,
        &ignite_cmd,
        cfg.source.snapshot_timeout_secs,
    )
    .with_hook_timeout(cfg.hooks.timeout_secs)
    .with_pgid_file_for(&cfg.journal_path);
    let (journal, recovered) = Journal::open(&cfg.journal_path)?;
    if let Some(state) = recovered.state {
        eprintln!("resuming ceremony from journaled state {state}");
    }
    let mut machine = Machine::new(&cfg, &ops, journal, recovered);
    adopt_halt_binding_if_asked(args, &cfg, &mut machine);
    let terminal = match machine.run() {
        Ok(t) => t,
        Err(e) if e.starts_with("HALTED") || e.contains("HALTED (journaled)") => {
            return Err(format!(
                "{e}\nThe ceremony is SEALED: this node's target was already ignited, so the source was \
                 NOT resumed and writes were NOT re-opened (that could create a second writable \
                 history). A human decides what happens next; the journal {} has the evidence.",
                cfg.journal_path.display()
            ))
        }
        Err(e) => return Err(e),
    };
    println!("{terminal}");
    if terminal == state::State::Aborted {
        // Only a rollback the journal PROVES finished (`rollback_done`) may be called safe.
        let rec = Journal::replay(&cfg.journal_path)?;
        if !rec.aborted_rollback_complete {
            eprintln!(
                "ceremony ended in ABORTED but rollback INCOMPLETE: the journal does not prove every rollback \
                 step finished (the source may NOT be producing, writes may still be closed). Run \
                 `pulse-cutover rollback --config …` to finish it. Journal: {}",
                cfg.journal_path.display()
            );
            std::process::exit(4);
        }
    }
    if terminal == state::State::Live {
        Ok(())
    } else {
        Err(format!(
            "ceremony ended in {terminal} — it stopped safely and rolled back; the source \
             chain is still authoritative. The reason is the last 'error' line in {}. \
             'pulse-cutover report' packs it (keys redacted) for sharing.",
            cfg.journal_path.display()
        ))
    }
}

fn cmd_join(args: &[String]) -> Result<(), String> {
    let cfg = load_config(args)?;
    cfg.ensure_ceremony_profile()?;
    let event = arg(args, "--event").ok_or("missing --event <event_id>")?;
    let ignite_cmd = cfg
        .target
        .ignite_cmd
        .clone()
        .unwrap_or_else(|| format!("systemctl restart {}", cfg.target.metalgo_unit));
    let ops = HttpOps::new(
        &cfg.source.rpc_url,
        &cfg.source.producer_api_url,
        &cfg.target.rpc_url,
        &ignite_cmd,
        cfg.source.snapshot_timeout_secs,
    )
    .with_hook_timeout(cfg.hooks.timeout_secs)
    .with_pgid_file_for(&cfg.journal_path);
    let (journal, recovered) = Journal::open(&cfg.journal_path)?;
    let mut machine = Machine::new(&cfg, &ops, journal, recovered);
    let terminal = machine.join_with(&event, args.iter().any(|a| a == "--reverify"))?;
    println!("{terminal}");
    if terminal == state::State::Live {
        Ok(())
    } else {
        Err(format!(
            "join ended in {terminal}; see {}",
            cfg.journal_path.display()
        ))
    }
}

fn cmd_loop(args: &[String]) -> Result<(), String> {
    let cfg = load_config(args)?;
    cfg.ensure_ceremony_profile()?;
    if let Some(why) = cfg.mainnet_lock_dir_problem() {
        return Err(why.into());
    }
    cfg.ensure_h_known()?;
    let runs: u32 = arg(args, "--runs")
        .ok_or("missing --runs")?
        .parse()
        .map_err(|e| format!("bad --runs: {e}"))?;
    let ignite_cmd = cfg
        .target
        .ignite_cmd
        .clone()
        .unwrap_or_else(|| format!("systemctl restart {}", cfg.target.metalgo_unit));
    let ops = HttpOps::new(
        &cfg.source.rpc_url,
        &cfg.source.producer_api_url,
        &cfg.target.rpc_url,
        &ignite_cmd,
        cfg.source.snapshot_timeout_secs,
    )
    .with_hook_timeout(cfg.hooks.timeout_secs)
    .with_pgid_file_for(&cfg.journal_path);
    pulse_cutover::looper::run_loop(&cfg, &ops, runs)
}

fn cmd_beacon(args: &[String]) -> Result<(), String> {
    let path = arg(args, "--config").ok_or("--config <ceremony.toml> is required")?;
    // Read-only reporter: a config short of the production profile is reported (failing setup check),
    // not fatal, so a beacon never crash-loops on it.
    let cfg = Config::load_for_report(&PathBuf::from(path))?;
    pulse_cutover::beacon::run(&cfg, flag(args, "--once"))
}

fn cmd_await(args: &[String]) -> Result<(), String> {
    let path = PathBuf::from(arg(args, "--config").ok_or("--config <ceremony.toml> is required")?);
    let cfg = Config::load(&path)?;
    cfg.ensure_ceremony_profile()?;
    // r30 round 8: a new mainnet event is never armed without an explicit lock_dir (checked again at ARM).
    if let Some(why) = cfg.mainnet_lock_dir_problem() {
        return Err(why.into());
    }
    let code = pulse_cutover::coord::run_await(&cfg, &path)?;
    std::process::exit(code);
}

fn cmd_unhalt(args: &[String]) -> Result<(), String> {
    if !flag(args, "--i-understand") {
        return Err(
            "unhalt clears a SEALED ceremony (ignition may have started). Only after a \
                    fleet-wide decision: re-run with --i-understand"
                .into(),
        );
    }
    let cfg = load_config(args)?;
    cfg.ensure_ceremony_profile()?;
    let (mut journal, recovered) = Journal::open(&cfg.journal_path)?;
    if recovered.state != Some(state::State::Halted) {
        return Err(format!(
            "journal state is {:?}, not HALTED: nothing to clear",
            recovered.state.map(|s| s.to_string())
        ));
    }
    if let Some(why) =
        pulse_cutover::shadow::journal_mismatch(&cfg, recovered.armed_shadow.as_ref())
    {
        return Err(format!("unhalt refused: {why}. Nothing was changed."));
    }
    // Round-2 review (D-10): an XPR mainnet journal continues only with the event its fresh ARM authenticated.
    if let Some(why) = pulse_cutover::coord::mainnet_binding_problem(
        &cfg,
        recovered.chain_id.as_deref(),
        recovered.state,
        recovered.mainnet_event_binding.as_ref(),
    ) {
        return Err(format!("unhalt refused: {why}"));
    }
    let back = recovered.halted_from.unwrap_or(state::State::Verified);
    let who = std::env::var("SUDO_USER")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "unknown".into());
    if flag(args, "--accept-source-finding") {
        let finding = pulse_cutover::machine::halted_source_finding(&cfg.journal_path, back)?;
        journal.evidence(
            state::State::Halted,
            serde_json::json!({"halt_source_finding_accepted": finding, "by": who,
                "note": "the operator accepts exactly this old-chain finding after ignition; the lock stays held"}),
        )?;
        println!("accepted the old-chain finding: {finding}");
    }
    journal.evidence(
        state::State::Halted,
        serde_json::json!({"unhalted_by": who, "returning_to": back.as_str()}),
    )?;
    // Carry the established evidence forward on the transition, so nothing that reads "the
    // latest <state> record" (beacon summary, fleet gate) sees it as erased.
    let mut data = serde_json::json!({"unhalted": true, "by": who,
        "note": "seal cleared by operator; ignition-started is still recorded, so a failure halts again"});
    for (k, v) in [
        ("sha256", &recovered.sha256),
        ("chain_id", &recovered.chain_id),
        ("cut_block_id", &recovered.cut_block_id),
        ("snapshot_file", &recovered.snapshot_file),
    ] {
        if let Some(v) = v {
            data[k] = serde_json::json!(v);
        }
    }
    if let Some(h) = recovered.cut_height {
        data["cut_height"] = serde_json::json!(h);
    }
    journal.transition(back, data)?;
    println!("unhalted: journal returned to {back}");
    if cfg.halt_ceremony.is_some() {
        println!("halt ceremony: nothing holds the admission lock until an agent runs again (a nodeos restart drops it): \
                  start `pulse-cutover run` with this config now; it re-asserts the lock before anything else");
    }
    Ok(())
}

/// Exit codes: 0 = rolled back (or already rolled back); 3 = REFUSED, nothing changed;
/// 4 = rollback attempted but INCOMPLETE (some step failed: the source may NOT be producing).
fn cmd_rollback(args: &[String]) -> Result<(), String> {
    let refuse = |msg: String| -> ! {
        eprintln!("pulse-cutover rollback: REFUSED — {msg}");
        eprintln!(
            "Nothing was changed: the source was NOT resumed and public routing was NOT reverted."
        );
        std::process::exit(3);
    };
    let incomplete = |failed: &[String]| -> ! {
        eprintln!(
            "pulse-cutover rollback: INCOMPLETE — {} step(s) failed:",
            failed.len()
        );
        for f in failed {
            eprintln!("  - {f}");
        }
        eprintln!(
            "The source may NOT be producing and routing may NOT be reverted: check by hand."
        );
        std::process::exit(4);
    };
    // Every failure before any rollback action runs is a refusal (exit 3): nothing changed.
    let cfg = load_config(args).unwrap_or_else(|e| refuse(format!("cannot load the config: {e}")));
    cfg.ensure_ceremony_profile().unwrap_or_else(|e| refuse(e));
    if flag(args, "--cancel-intent") {
        return cancel_rollback_intent(&cfg, flag(args, "--i-understand")).map_err(|e| refuse(e));
    }
    let force = flag(args, "--force-after-ignite");
    if flag(args, "--force-stranded") && !flag(args, "--i-understand") {
        refuse("--force-stranded resumes the old chain although peers may have ignited: it records an operator's \
                fleet-wide decision. Re-run with --force-stranded --i-understand".into());
    }
    let wait: u64 = match arg(args, "--wait").map(|s| s.parse::<u64>()) {
        None => 30,
        Some(Ok(w)) => w,
        Some(Err(e)) => refuse(format!("bad --wait: {e}")),
    };
    // --no-journal-i-know on a box without a journal: do the reverts, but never create the
    // ceremony journal (a terminal ABORTED there would make the next `run` a no-op). The record
    // goes to a separate audit file instead.
    let mut journal_path = cfg.journal_path.clone();
    let mut audit_only = false;
    if !cfg.journal_path.exists() {
        if !flag(args, "--no-journal-i-know") {
            refuse(format!(
                "no journal at {}. A missing journal is not proof that ignition never started (wrong path, \
                 deleted, unreadable). If this box never ran a ceremony, re-run with --no-journal-i-know.",
                cfg.journal_path.display()));
        }
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let mut p = cfg.journal_path.as_os_str().to_owned();
        p.push(format!(".rollback-{ms}.jsonl"));
        journal_path = std::path::PathBuf::from(p);
        audit_only = true;
    }
    // Hold the journal's exclusive lock while deciding: a still-running agent must not race us.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait);
    let (journal, recovered) = loop {
        match Journal::open(&journal_path) {
            Ok(x) => break x,
            Err(e) if e.contains("holds") && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            Err(e) => refuse(format!(
                "cannot take and read the journal to decide safely: {e}"
            )),
        }
    };
    let ignite_cmd = cfg
        .target
        .ignite_cmd
        .clone()
        .unwrap_or_else(|| format!("systemctl restart {}", cfg.target.metalgo_unit));
    let ops = HttpOps::new(
        &cfg.source.rpc_url,
        &cfg.source.producer_api_url,
        &cfg.target.rpc_url,
        &ignite_cmd,
        cfg.source.snapshot_timeout_secs,
    )
    .with_hook_timeout(cfg.hooks.timeout_secs)
    .with_pgid_file_for(&cfg.journal_path);
    let mut machine = Machine::new(&cfg, &ops, journal, recovered);
    adopt_halt_binding_if_asked(args, &cfg, &mut machine);
    let result = machine.operator_rollback_opts(force, flag(args, "--force-stranded"));
    drop(machine); // releases the journal lock
    if audit_only {
        // The audit record's lock file is not needed once the record is written: leave no litter.
        let _ = std::fs::remove_file(format!("{}.lock", journal_path.display()));
    }
    match result {
        Ok(out) => {
            for n in &out.notes {
                println!("  {n}");
            }
            if !out.failed.is_empty() {
                incomplete(&out.failed);
            }
            if out.already {
                println!(
                    "already rolled back: journal {} (nothing done again)",
                    cfg.journal_path.display()
                );
            } else if audit_only {
                println!(
                    "rolled back (no ceremony journal existed; audit record: {})",
                    journal_path.display()
                );
            } else {
                println!(
                    "rolled back: journal now {} (see {})",
                    out.state,
                    cfg.journal_path.display()
                );
            }
            Ok(())
        }
        Err(e) if e.starts_with("refusing") => refuse(e),
        // A failure after rollback actions may have started (e.g. the journal could not be written).
        Err(e) => incomplete(&[e]),
    }
}

/// `rollback --cancel-intent --i-understand`: withdraw a recorded operator rollback intent so `run`
/// may continue, ONLY while no rollback step has completed in this episode (after a step ran, the
/// only way forward is to finish the rollback). Journaled with who and when.
fn cancel_rollback_intent(cfg: &Config, understood: bool) -> Result<(), String> {
    if !understood {
        return Err(
            "--cancel-intent withdraws a recorded rollback so the ceremony may continue: pass \
                    --i-understand to confirm"
                .into(),
        );
    }
    let (mut journal, rec) = Journal::open(&cfg.journal_path)
        .map_err(|e| format!("cannot take and read the journal: {e}"))?;
    if !rec.rollback_pending {
        return Err("no pending rollback intent in this journal: nothing to cancel".into());
    }
    if !rec.rollback_steps_done.is_empty() {
        return Err(format!(
            "rollback step(s) already completed ({}): the rollback cannot be cancelled, only finished \
             (re-run `pulse-cutover rollback`)",
            rec.rollback_steps_done.join(", ")
        ));
    }
    let by = std::env::var("SUDO_USER")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "unknown".into());
    let st = rec.state.unwrap_or(state::State::Armed);
    journal.evidence(
        st,
        serde_json::json!({"rollback_intent_cancelled": true, "cancelled_by": by}),
    )?;
    println!("rollback intent cancelled (journaled, by {by}); `run` may continue from state {st}");
    Ok(())
}

/// The `[halt_ceremony]` section and the agreed H and P, or a usage error.
fn halt_params(cfg: &Config) -> Result<(&pulse_cutover::config::HaltCeremony, u64, u64), String> {
    let hc = cfg
        .halt_ceremony
        .as_ref()
        .ok_or("this config has no [halt_ceremony] section")?;
    let (h, p) = (cfg.ceremony.freeze_height, hc.stop_height);
    pulse_cutover::halt::check_stop_height(h, p, hc.min_stop_window_blocks)
        .map_err(|e| format!("H and P are not both known in this config: {e}"))?;
    Ok((hc, h, p))
}

fn cmd_halt_capture(args: &[String]) -> Result<(), String> {
    let mut cfg = load_config(args)?;
    // An `await` base config has no H yet: use the config `await` derived for the ceremony in progress (written at
    // ARM as <journal dir>/ceremony-<event id>.toml), so an on_freeze hook can name the base config.
    if cfg.ceremony.freeze_height == 0 {
        let (id, derived, _) = pulse_cutover::coord::resumable_ceremony(&cfg).ok_or(
            "this config has no H and no ceremony derived from it is in progress (run `await` first, or pass the \
             derived config <journal dir>/ceremony-<event id>.toml)",
        )?;
        eprintln!(
            "halt-capture: using the config derived for event {id}: {}",
            derived.display()
        );
        cfg = Config::load(&derived)?;
    }
    let (hc, h, p) = halt_params(&cfg)?;
    let dir = hc.capture_dir.clone();
    let report = |r: &pulse_cutover::halt::CaptureReport| {
        println!(
            "{}",
            serde_json::json!({"complete": true, "h": r.h, "p": r.p, "pairs": r.pairs,
                "h_block_id": r.h_block_id, "p_block_id": r.p_block_id, "capture_dir": dir})
        )
    };
    if flag(args, "--check") {
        return match pulse_cutover::halt::check_capture(&dir, h, p) {
            Ok(r) => {
                report(&r);
                Ok(())
            }
            Err(e) => Err(format!(
                "capture of H={h}..P={p} in {} is not complete: {e}",
                dir.display()
            )),
        };
    }
    let rpc = arg(args, "--rpc").unwrap_or_else(|| cfg.source.rpc_url.clone());
    let src = pulse_cutover::halt::HttpPairSource::new(&rpc, arg(args, "--host-header"))
        .with_producer_api(&cfg.source.producer_api_url);
    let timeout_ms = arg(args, "--timeout-secs")
        .map(|v| {
            v.parse::<u64>()
                .map_err(|_| format!("--timeout-secs {v} is not a number"))
        })
        .transpose()?
        .map(|s| s * 1000);
    let started = std::time::Instant::now();
    let mut last: Option<u64> = None;
    let r = pulse_cutover::halt::run_capture(
        &src,
        &dir,
        h,
        p,
        hc.capture_poll_ms,
        hc.capture_stable_polls,
        &mut |ms| std::thread::sleep(std::time::Duration::from_millis(ms)),
        &mut || {
            timeout_ms
                .filter(|t| started.elapsed().as_millis() as u64 > *t)
                .map(|_| format!("halt-capture: P={p} not captured before --timeout-secs"))
        },
        &mut |t| match t {
            Ok(t) if t.through != last => {
                eprintln!(
                    "halt-capture: head {} lib {}: pairs captured through {} (H={h}, P={p})",
                    t.head,
                    t.lib,
                    t.through
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "none yet".into())
                );
                last = t.through;
            }
            Ok(_) => {}
            Err(e) => eprintln!("halt-capture: {e} (retrying)"),
        },
    )?;
    report(&r);
    Ok(())
}

fn cmd_halt_confirmations(args: &[String]) -> Result<(), String> {
    let cfg = load_config(args)?;
    let (hc, h, p) = halt_params(&cfg)?;
    let from = arg(args, "--from")
        .map(PathBuf::from)
        .unwrap_or_else(|| hc.confirmations_dir.clone());
    let (files, skipped_names) =
        pulse_cutover::halt::ConfirmationSource::FileDrop(from.clone()).read_all()?;
    // What this node knows of its own ceremony: H, P and the declaration digest from the config; the cut block id, its
    // own checkpoint and blockchain id from its journal; P's block id from a complete capture; the successor id from
    // --new-chain-id. Never from the files being merged. Unknown ones are listed as skipped.
    let rec = Journal::replay(&cfg.journal_path).unwrap_or_default();
    let capture = pulse_cutover::halt::check_capture(&hc.capture_dir, h, p).ok();
    let expect = pulse_cutover::halt::ConfirmationExpect {
        halt_height: Some(h),
        pause_height: Some(p),
        halt_block_id: rec.cut_block_id.clone(),
        pause_block_id: capture.as_ref().map(|c| c.p_block_id.clone()),
        checkpoint_sha256: rec.checkpoint_sha256.clone(),
        declaration_digest: hc.declaration_digest.clone(),
        new_chain_id: arg(args, "--new-chain-id"),
        platform_chain_id: rec
            .target_blockchain_id
            .as_deref()
            .and_then(|b| pulse_cutover::halt::platform_id_hex(b).ok()),
    };
    let skipped = expect.skipped();
    if !skipped.is_empty() {
        eprintln!(
            "halt-confirmations: NOT checked (unknown to this node yet): {}",
            skipped.join(", ")
        );
    }
    let roster = capture.as_ref().and_then(|_| {
        std::fs::read_to_string(pulse_cutover::halt::state_path(&hc.capture_dir, h))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .and_then(|v| pulse_cutover::halt::roster_from_header_state(&v).ok())
    });
    if roster.is_none() {
        eprintln!("halt-confirmations: NOT checked: signatures (no complete capture with H's header state yet)");
    }
    for name in &skipped_names {
        eprintln!("halt-confirmations: not read (name starts with `.` or does not end in `.json`): {name}");
    }
    if flag(args, "--print-digests") {
        for (f, doc) in &files {
            let d = doc.as_ref().map_err(|e| e.clone()).and_then(|v| {
                let mut body = v.clone();
                if let Some(o) = body.as_object_mut() {
                    o.remove("signatures");
                }
                pulse_cutover::halt::confirmation_digest(&body)
            });
            match d {
                Ok(d) => eprintln!("halt-confirmations: digest {} {f}", hex::encode(d)),
                Err(e) => eprintln!("halt-confirmations: digest ? {f}: {e}"),
            }
        }
    }
    let c = pulse_cutover::halt::collect_confirmations(
        &files,
        hc.committee_size,
        &expect,
        roster.as_ref(),
    );
    for i in &c.ignored {
        eprintln!("halt-confirmations: ignored: {i}");
    }
    for (f, e) in &c.pending {
        eprintln!("halt-confirmations: not readable yet (retry): {f}: {e}");
    }
    let Some(merged) = c.merged else {
        eprintln!(
            "halt-confirmations: no confirmation of this node's ceremony in {}",
            from.display()
        );
        std::process::exit(3);
    };
    let text =
        serde_json::to_string_pretty(&merged.confirmation).map_err(|e| e.to_string())? + "\n";
    match arg(args, "--out") {
        Some(out) => std::fs::write(&out, text).map_err(|e| format!("write {out}: {e}"))?,
        None => print!("{text}"),
    }
    eprintln!(
        "halt-confirmations: {} of {} signed ({} needed for the quorum){}: {}",
        merged.signers.len(),
        merged.total,
        pulse_cutover::halt::quorum_needed(merged.total),
        if merged.quorum {
            ""
        } else {
            " — NO QUORUM YET"
        },
        merged.signers.join(", ")
    );
    if !merged.quorum {
        std::process::exit(3);
    }
    Ok(())
}

fn cmd_drill(args: &[String]) -> Result<(), String> {
    let cfg = load_config(args)?;
    if flag(args, "--cancel") {
        let ops = HttpOps::new(
            &cfg.source.rpc_url,
            &cfg.source.producer_api_url,
            "",
            "false",
            cfg.source.snapshot_timeout_secs,
        );
        let msg = pulse_cutover::drill::cancel(&cfg, &ops, std::time::Duration::from_secs(60))?;
        println!("{msg}");
        return Ok(());
    }
    if flag(args, "--clear-marker") {
        let ops = HttpOps::new(
            &cfg.source.rpc_url,
            &cfg.source.producer_api_url,
            "",
            "false",
            cfg.source.snapshot_timeout_secs,
        );
        let msg = pulse_cutover::drill::clear_marker(&cfg, &ops)?;
        println!("{msg}");
        return Ok(());
    }
    let height: u64 = arg(args, "--height")
        .ok_or("missing --height H (the agreed drill height, the same on every producer)")?
        .parse()
        .map_err(|e| format!("bad --height: {e}"))?;
    // Never the ceremony's ignite command or hook process-group file: the drill has its own.
    let pgid_for = pulse_cutover::drill::pgid_journal_for(&cfg, height);
    let ops = HttpOps::new(
        &cfg.source.rpc_url,
        &cfg.source.producer_api_url,
        "",
        "false",
        cfg.source.snapshot_timeout_secs,
    )
    .with_pgid_file_for(&pgid_for);
    let opts = pulse_cutover::drill::DrillOptions {
        height,
        keep_work: flag(args, "--keep-work"),
    };
    let out = pulse_cutover::drill::run(&cfg, &ops, &opts)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&out.view).unwrap_or_default()
    );
    if out.evidence_complete && !out.compare_match && out.compare_known_gaps_only {
        // rc.31: distinct from a real mismatch, never reported as a match.
        eprintln!(
            "readiness drill DONE: the 21-table compare did NOT match, but ONLY on the known PulseVM v1.0.0 compare gaps \
             (tables: {}; each failure equals its recorded signature, every other table matched). A real ceremony \
             would still refuse to verify without the rehearsal allowlist. Exit 7.",
            out.view["compare_failing_tables"]
        );
        std::process::exit(7);
    }
    if out.evidence_complete && !out.compare_match {
        eprintln!(
            "readiness drill DONE, but the 21-table compare did NOT match (tables: {}): a real ceremony would refuse \
             to verify this state. The fingerprint above is still comparable across producers.",
            out.view["compare_failing_tables"]
        );
        std::process::exit(5);
    }
    Ok(())
}

fn print_drill_status(cfg: &pulse_cutover::config::Config) {
    if let Some(d) = pulse_cutover::drill::beacon_view(cfg) {
        println!(
            "drill (readiness drill, NOT a ceremony): H={} state={} compare={} fingerprints_digest={}",
            d["h"], d["state"].as_str().unwrap_or("?"), d["compare"].as_str().unwrap_or("-"),
            d["fingerprints_digest"].as_str().unwrap_or("-")
        );
        if let Some(w) = d.get("work_marker").filter(|w| !w.is_null()) {
            println!(
                "drill work marker on this producer: state={} H={} drill_id={}{}",
                w["state"].as_str().unwrap_or("?"),
                w["h"],
                w["drill_id"].as_str().unwrap_or("-"),
                if w["state"] == "unknown" {
                    " (blocks a fresh ARM: `pulse-cutover drill --clear-marker` verifies its work gone and removes it)"
                } else {
                    ""
                }
            );
        }
    }
}

/// `stall-check` (phase 25): head advancing or not, for any operator. Exit 0 advancing, 1 stalled, 2 no answer.
fn cmd_stall_check(args: &[String]) -> Result<(), String> {
    use pulse_cutover::live_watch::{fetch_head_any, stall_verdict};
    let url = arg(args, "--url").ok_or("stall-check needs --url (PulseVM …/rpc or a /v1 base)")?;
    let num = |name: &str, d: u64| -> Result<u64, String> {
        match arg(args, name) {
            Some(v) => v.parse::<u64>().map_err(|_| format!("{name} {v:?} is not a whole number")),
            None => Ok(d),
        }
    };
    let max_idle = num("--max-idle-secs", 30)?;
    let interval = num("--interval-secs", 5)?.max(1);
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(5))
        .build();
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    };
    if !flag(args, "--watch") {
        let Some(h) = fetch_head_any(&agent, &url) else {
            println!("NO ANSWER: {url} did not return a head (get_info)");
            std::process::exit(2);
        };
        match stall_verdict(now(), &h, None, max_idle) {
            Ok(d) => {
                println!("{d}");
                return Ok(());
            }
            Err(d) => {
                println!("{d}");
                std::process::exit(1);
            }
        }
    }
    let (mut max_head, mut moved): (Option<u64>, Option<u64>) = (None, None);
    loop {
        let t = now();
        let stamp = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(t as i64)
            .map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
            .unwrap_or_default();
        match fetch_head_any(&agent, &url) {
            None => println!("{stamp} NO ANSWER from {url}"),
            Some(h) => {
                if max_head.is_some_and(|m| h.head < m) {
                    println!("{stamp} head went BACKWARDS: {} after {} (another chain or a rollback)", h.head, max_head.unwrap_or(0));
                }
                if max_head.is_none_or(|m| h.head > m) {
                    if max_head.is_some() {
                        moved = Some(t);
                    }
                    max_head = Some(h.head);
                }
                match stall_verdict(t, &h, moved, max_idle) {
                    Ok(d) | Err(d) => println!("{stamp} {d}"),
                }
            }
        }
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
        std::thread::sleep(std::time::Duration::from_secs(interval));
    }
}

fn cmd_identity(args: &[String]) -> Result<(), String> {
    use pulse_cutover::identity::IdentityMode;
    let cfg = load_config(args)?;
    let Some(pi) = cfg.producer_identity.as_ref() else {
        println!("producer_identity: not set (legacy shared identity: every node signs as the chain config base's \
                  producer_name with the genesis key)");
        return Ok(());
    };
    println!(
        "producer_identity: mode {}, genesis_producer {}, this_node {}, {} node(s)",
        pi.mode.as_str(),
        pi.genesis_producer,
        pi.this_node.as_deref().unwrap_or("-"),
        pi.nodes.len()
    );
    for n in &pi.nodes {
        println!(
            "  node {:<16} producer {:<13} key {}",
            n.node,
            n.producer.as_deref().unwrap_or("(none)"),
            n.signing_key.as_deref().unwrap_or("-")
        );
    }
    let mut problems = vec![];
    let read = |p: &std::path::Path| -> Result<serde_json::Value, String> {
        let t = std::fs::read_to_string(p).map_err(|e| format!("read {}: {e}", p.display()))?;
        serde_json::from_str(&t).map_err(|e| format!("{} is not JSON: {e}", p.display()))
    };
    if let Some(up) = cfg.upstream.as_ref() {
        if let Some(g) = up.genesis_base.as_deref() {
            match read(g).and_then(|g| {
                let k = g["initial_key"].as_str().ok_or("genesis_base has no initial_key")?.to_string();
                pulse_cutover::keys::parse_public_k1(&k)
            }) {
                Ok(k) => match pi.check_genesis_key(&k) {
                    Ok(()) => println!("genesis initial_key: {} = {}'s key: ok", pulse_cutover::keys::format_public_k1(&k), pi.genesis_producer),
                    Err(e) => problems.push(e),
                },
                Err(e) => problems.push(format!("upstream.genesis_base: {e}")),
            }
        }
        if let Some(b) = up.chain_config_base.as_deref() {
            match read(b) {
                Ok(v) => match pi.check_base(&v.as_object().cloned().unwrap_or_default()) {
                    Ok(()) => println!("chain config base: this node's own identity: ok"),
                    Err(e) => problems.push(e),
                },
                Err(e) => problems.push(format!("upstream.chain_config_base: {e}")),
            }
        }
    }
    if let Some(f) = arg(args, "--schedule") {
        let v = read(std::path::Path::new(&f))?;
        let active = pulse_cutover::halt::PinnedSchedule::from_active(&v["active"])?;
        println!(
            "schedule v{}: {}",
            active.version,
            active.producers.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ")
        );
        if v["pending"].is_object() || v["proposed"].is_object() {
            println!("note: a schedule change is pending or proposed; the switch waits for the ACTIVE one");
        }
        match pi.check_schedule(&active.producers) {
            Ok(ev) => println!("coverage: ok {ev}"),
            Err(e) => problems.push(e),
        }
        if pi.mode == IdentityMode::PerNode {
            match pi.switch_ready(&active.producers) {
                Ok(Some(p)) => println!("switch: READY: restart this node with producer_name = {p} (the agent's <chain config>.own.json)"),
                Ok(None) => println!("switch: nothing to do (this node keeps producer_name = {})", pi.genesis_producer),
                Err(e) => println!("switch: NOT YET: {e}"),
            }
        }
    }
    if problems.is_empty() {
        println!("identity: no problem");
        Ok(())
    } else {
        for p in &problems {
            println!("PROBLEM: {p}");
        }
        Err(format!("{} identity problem(s)", problems.len()))
    }
}

fn cmd_status(args: &[String]) -> Result<(), String> {
    let cfg = load_config(args)?;
    let overrides = cfg.rehearsal_overrides();
    if overrides.is_empty() {
        println!("rehearsal_overrides: none");
    } else {
        println!(
            "rehearsal_overrides: ACTIVE (REHEARSAL ONLY, never a real cut): {}",
            overrides.join("; ")
        );
    }
    if cfg.is_shadow() {
        let l = pulse_cutover::shadow::label(&cfg);
        println!("ceremony: SHADOW {} on private Metal network {} (never a real cut; the chain keeps the source chain_id, \
                  so never sign on it with a real key)", l["label"].as_str().unwrap_or(""), cfg.target.metal_network_id.unwrap_or(0));
    }
    if cfg.ceremony.rehearsal {
        println!(
            "ceremony: REHEARSAL (ceremony.rehearsal = true; never a real cut); relaxations: {}",
            if cfg.production_problems().is_empty() {
                "none".to_string()
            } else {
                cfg.production_problems().join("; ")
            }
        );
    } else if cfg.ceremony.profile == pulse_cutover::config::Profile::Ceremony {
        println!("ceremony: production profile met");
    }
    print_drill_status(&cfg);
    // r30 round 7: the effective lock directory (shared by every ceremony, drill and loop on this box).
    println!(
        "lock_dir: {} ({})",
        pulse_cutover::drill::lock_dir(&cfg).display(),
        if cfg.ceremony.lock_dir.is_some() {
            "explicit"
        } else {
            "DEFAULT: set [ceremony] lock_dir so every user shares it"
        }
    );
    if !cfg.journal_path.exists() {
        println!(
            "no journal at {} — ceremony not started",
            cfg.journal_path.display()
        );
        return Ok(());
    }
    let recovered = Journal::replay(&cfg.journal_path)?;
    println!(
        "state: {}",
        recovered
            .state
            .map(|s| s.to_string())
            .unwrap_or_else(|| "(no transitions)".into())
    );
    for (k, v) in [
        ("chain_id", recovered.chain_id),
        ("cut_block_id", recovered.cut_block_id),
        ("snapshot_file", recovered.snapshot_file),
        ("sha256", recovered.sha256),
        ("last_source_block_time", recovered.last_source_block_time),
    ] {
        if let Some(v) = v {
            println!("{k}: {v}");
        }
    }
    if let Some(h) = recovered.cut_height {
        println!("cut_height: {h}");
    }
    if let Some(b) = &recovered.target_blockchain_id {
        println!("target_blockchain_id: {b}");
    }
    if let Some(s) = &recovered.target_subnet_id {
        println!("target_subnet_id: {s}");
    }
    if let Some(c) = &recovered.accepted_target_chain_id {
        println!("target_chain_id: {c} (differs from the source: pinned by the signed event, or a rehearsal override)");
    }
    // After LIVE: is the target still producing? (reporting only; never an action)
    let summary = pulse_cutover::beacon::journal_summary(&cfg.journal_path);
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(5))
        .build();
    if let Some(c) = pulse_cutover::live_watch::check(&cfg, &summary, Some(&agent), false) {
        let detail = c["detail"].as_str().unwrap_or("");
        if c["ok"].as_bool() == Some(true) {
            println!("target_live: ok ({detail})");
        } else {
            println!("target_live: FAILING ({detail}). Not rolled back: after LIVE that is an operator decision");
        }
    }
    // cutover.sh reads this: once ignition may have started, a local rollback is refused.
    println!(
        "ignition_started: {}",
        if recovered.reached_ignited {
            "yes"
        } else {
            "no"
        }
    );
    // An operator rollback that started and did not finish blocks `run` until it is finished
    // (re-run `rollback`) or, if no step ran yet, cancelled (`rollback --cancel-intent`).
    let rollback = if recovered.rollback_pending {
        "pending (a rollback, the operator's or the agent's own abort, started and did not finish: re-run `pulse-cutover rollback`)"
    } else if recovered.state == Some(state::State::Aborted) {
        if recovered.aborted_rollback_complete {
            "complete"
        } else {
            "INCOMPLETE (run `pulse-cutover rollback`)"
        }
    } else {
        "none"
    };
    if recovered.state == Some(state::State::Stranded) {
        println!("stranded: yes (sealed: the source was NOT resumed; `pulse-cutover join` if the fleet went LIVE, \
                  `pulse-cutover rollback` (re-runs the resume guard) otherwise)");
    }
    println!(
        "rollback_pending: {}",
        if recovered.rollback_pending {
            "yes"
        } else {
            "no"
        }
    );
    println!("rollback: {rollback}");
    Ok(())
}

fn cmd_verify(args: &[String]) -> Result<(), String> {
    let snapshot = PathBuf::from(arg(args, "--snapshot").ok_or("missing --snapshot")?);
    let cpu_scale: u64 = arg(args, "--cpu-scale")
        .map(|s| s.parse().map_err(|e| format!("bad --cpu-scale: {e}")))
        .transpose()?
        .unwrap_or(1);
    let outcome = verify::verify_snapshot(&snapshot, cpu_scale)?;
    println!(
        "sha256 {}\nsize {}\nchain_id {}\ncut_height {}\ncut_block_id {}\ndual_import identical",
        outcome.sha256,
        outcome.file_size,
        outcome.chain_id,
        outcome.head_block_num,
        outcome.head_block_id
    );
    for (name, root) in &outcome.roots {
        println!("{name} {root:016x}");
    }
    if let Some(golden) = arg(args, "--golden") {
        let text = std::fs::read_to_string(&golden).map_err(|e| format!("read {golden}: {e}"))?;
        verify::compare_goldens(&outcome.roots, &verify::parse_goldens(&text)?)?;
        println!("goldens: MATCH ({golden})");
    }
    if let Some(capture) = arg(args, "--capture") {
        std::fs::write(&capture, verify::format_goldens(&outcome, cpu_scale))
            .map_err(|e| format!("write {capture}: {e}"))?;
        println!("goldens: captured -> {capture}");
    }
    Ok(())
}
