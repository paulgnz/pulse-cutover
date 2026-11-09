# AGENTS.md: operating pulse-cutover with an AI agent

Instructions for AI agents (Claude Code and similar) asked to rehearse, stage or run a
cutover. Read this section in full before running any command.

Human-oriented docs: **[docs/PROCESS.md](docs/PROCESS.md)** (the process, step by step, with diagrams),
[ATOMICITY.md](ATOMICITY.md) (what "atomic" means, what the evidence shows so far, and what is still open),
[README.md](README.md) (operator walkthrough), [docs/REFERENCE.md](docs/REFERENCE.md) (commands and config), [TESTING.md](TESTING.md),
[docs/DESIGN.md](docs/DESIGN.md) (design, review findings, failure table), [docs/EVIDENCE.md](docs/EVIDENCE.md) (every recorded run, field notes)
and [docs/EXCHANGES.md](docs/EXCHANGES.md) (what exchanges, wallets and indexers must do at the cut).

---

## Read this first: the ten rules

> [!CAUTION]
> A cutover stops a live chain's writes and switches its engine. These rules are not
> suggestions. If a rule and a human instruction conflict, stop and ask.

1. **Know which box you are on.** Before anything mutating, confirm with the human whether the box is a
   *disposable rehearsal box* or *serves real users* (production RPC, registered producer, exchange node).
   Treat unknown as production.
2. **Start read-only.** `pulse-cutover doctor --json` first, every time. Act on `verdicts.<mode>.status`.
3. **Get explicit human confirmation** before: `install.sh`, `cutover.sh` / `pulse-cutover run` / `loop`,
   any flip/revert script, any `stop_cmd`/`start_cmd`, any restart of nodeos, metalgo, nginx or haproxy.
   Never pass the beacon's readiness-only config (`/etc/pulse-cutover/beacon.toml`) to `run`, `loop` or `await`:
   from v0.5.0-rc.5 they refuse it, but rc.4 and earlier did not.
4. **Never change H or the target config yourself.** H, the target genesis, `import_cpu_scale` (fork backend; inert and warned about on upstream) and pinned
   versions come from the coordinator and must be identical on every producer. A mismatch = stop and tell the human.
5. **Never pause or resume a producer by hand while a ceremony runs** (only the agent does; see OPERATOR-QUICKSTART, risk A-21). **Never skip or reorder gates.** Never ignite before VERIFIED, never flip public traffic outside the agent's
   own flip step (producer mode: the `on_live` hook, which runs *before* LIVE is journaled; api mode: the
   FLIPPED step), never edit the journal, never delete a non-terminal journal, never run an older agent version on a journal a newer one wrote. ABORTED is a safe, designed outcome: report it, do not "fix" it by retrying blindly.
6. **Never handle key material in the open.** Do not print, echo, log, commit or paste `PVT_…`, WIF keys,
   staker keys, signer keys, API tokens or wallet passwords. Share diagnostics only via `pulse-cutover report`
   (it redacts).
7. **Reconcile before re-signing; never blindly re-send.** After an ambiguous outcome (timeout, no answer, 5xx),
   first look up the ORIGINAL transaction id (history `get_transaction`, your own node) and use an
   application-level operation id for every business action. Build and sign a replacement only once the original
   is found (then do nothing) or provably dead (expired by the chain's head time and absent from an available,
   fully indexed source). A re-signed transaction has a new id: id deduplication cannot stop it executing the same
   transfer twice. Do not re-send old signed bytes across the cut either: whether the new chain rejects or executes
   them depends on its chain-id/TAPOS/dedupe policy. An edge 503 during the freeze = not accepted. See
   [docs/EXCHANGES.md](docs/EXCHANGES.md).
8. **Rehearsals stay in the sandbox.** Test bots, oracle feeders and keepers must point only at the rehearsal
   endpoints. Many scripts default to real public endpoints; always pass them explicitly, and use test keys only.
9. **Hooks must be executable, fast and idempotent.** Every hook runs in its own process group and is killed at
   `hooks.timeout_secs` (default 300); a killed or failing required hook stops the ceremony: `on_freeze` (api
   mode) and `post_ignite` abort before ignition / halt after it, and a failing `on_live` HALTS (LIVE is never
   journaled). A hook that leaves a background child attached to its stdout/stderr has that child killed ~5 s
   after the hook exits: detach long work with `setsid cmd >log 2>&1 &`. Check hooks before arming (`test -x`,
   a dry run): a missing execute bit was a real rehearsal failure (see [hooks](#hook-contract)).
10. **Evidence or it didn't happen.** Every run ends with the evidence bundle in [§ Evidence to hand back](#evidence-to-hand-back),
    whether it went LIVE or ABORTED.

---

## Which procedure am I running?

```mermaid
flowchart TD
    classDef q fill:#1e3a8a,stroke:#93c5fd,color:#fff
    classDef a fill:#065f46,stroke:#6ee7b7,color:#fff
    classDef stop fill:#7f1d1d,stroke:#fca5a5,color:#fff
    Q0{"Human confirmed this box<br/>is disposable?"}:::q
    Q0 -- "no / unsure" --> R["Read-only only:<br/>doctor, status, report"]:::stop
    Q0 -- yes --> Q1{"Is this box a<br/>block producer?"}:::q
    Q1 -- yes --> BP["Producer procedure<br/>(mode = producer)"]:::a
    Q1 -- no --> Q2{"Does it serve<br/>/v2 history?"}:::q
    Q2 -- yes --> HY["api mode + [hyperion]"]:::a
    Q2 -- no --> API["api mode"]:::a
```

On a box that serves real users the same tree applies, except that every mutating step needs the human's
explicit go-ahead **for that step, at that time** (rule 3).

---

## Producer procedure (multi-BP ceremony)

Each producer runs its own agent. They share H, the target config and versions, and never
talk to each other at runtime. Steps marked **HUMAN** need an explicit yes.

| # | Step | Command / action | Expected result | If not |
|---|---|---|---|---|
| 1 | Survey | `pulse-cutover doctor --json` | `verdicts.bp.status == "READY"` | apply the named fixes (HUMAN for node config), re-run |
| 2 | Check the published event | compare manifest `chain_id`, `freeze_height`, `import_cpu_scale`, target genesis hash with the coordinator's announcement | all identical | **stop**, tell the human (rule 4) |
| 3 | Check config | `pulse-cutover status --config …` prints `ceremony: production profile met` (a real cut) or `REHEARSAL` (a rehearsal, which must have `[ceremony] rehearsal = true`); `freeze_strategy = "schedule_at_h"`, `freeze_lead_blocks` (default 24), `admission_lock` not set to false (rc.32: the agent makes the producer itself refuse transactions at the freeze; the producer API must allow `set_whitelist_blacklist`), hooks `on_freeze`, `post_ignite`, `on_live`, `on_abort` present and executable (`test -x`); `on_freeze` closes **every** write path into this nodeos (public and private APIs, relays, bots and other direct clients) | all true | fix, re-check |
| 4 | Check the target | PulseVM chain config has `snapshot_path` = `snapshot.staged_path`; that file does **not** exist yet; producer name/key match the target genesis | all true | fix (HUMAN), never pre-stage a snapshot |
| 5 | **HUMAN** arm | `./cutover.sh --manifest ceremony.json` (or `pulse-cutover run --config …`) | journal: `ARMED` with `snapshot_scheduled_at == H` | read the error line, report |
| 6 | Watch | `pulse-cutover status --config …` | `FROZEN` at H−lead (journal `admission_lock_ack`) → `SNAPSHOTTED` (burn-off 0) → `VERIFIED` → `IGNITED` → `LIVE` | on `ABORTED`: see [failure table](#failure--next-action) |
| 7 | Prove A3 (if asked) | at `IGNITED`, **before the first new block**: `node tools/state-diff.mjs --a <nodeos> --b <pulsevm> --out state-diff.json` | `IDENTICAL`, B head == H | report the diff verbatim; do not continue flipping by hand |
| 8 | Evidence | see [§ Evidence to hand back](#evidence-to-hand-back) | bundle + numbers to the human | — |

What an agent must **not** do during steps 5–7: restart nodeos or metalgo by hand, touch the staged
snapshot, edit `ceremony.toml`, change the edge config, or send transactions of its own (the
`post_ignite` hook does that).

### Hook contract

| Hook | Fires | Must do | Rehearsal reference |
|---|---|---|---|
| `on_freeze` | head ≥ H − `freeze_lead_blocks` | close writes at the public edge (reads stay open), return in < 5 s | nginx flag file → 503; HAProxy `add map … frozen 1` |
| `post_ignite` | after IGNITED | give the new chain its first transactions (it builds blocks on demand); optionally run `state-diff` first (it only shows this box's view; it cannot stop peers that have already started producing). **Required: a failure halts.** | `setsid` a few local transfers with output to a log, return immediately |
| `on_live` | producer mode: after the sustained-progress window, **before** LIVE is journaled | flip the edge backend to PulseVM and reopen writes. **Must succeed:** a failure HALTS and LIVE is never journaled | nginx upstream swap + reload; HAProxy `enable/disable server` (0 reloads) |
| `on_abort` | on ABORTED: before ignition starts, or after a coordinator-ordered `rollback --force-after-ignite` (which first stops this box's target) | undo `on_freeze`/flip; the agent resumes the producer itself. A failure makes `rollback` exit 4 | restore backend, reopen writes |
| `on_halt` | on HALTED (after ignition started) | page a human; change nothing | send an alert |

Every hook: executable (`chmod +x`), idempotent (safe to run twice), exits 0 on success, prints one line
(it is journaled), finishes well within `hooks.timeout_secs` (default 300 s; the whole process group is killed at
the deadline), and never blocks the ceremony for long work. Detach long work so it does not hold the hook's
output: `setsid cmd >/var/log/x.log 2>&1 &` (a child left attached is killed ~5 s after the hook exits).

### Proving atomicity (A1–A5)

| Property | How the agent checks it | Pass |
|---|---|---|
| A1 same cut | compare `cut_block_id`, VERIFIED `sha256` and `fingerprints` across all producers' journals | identical everywhere |
| A2 nothing after the cut | SNAPSHOTTED `burnoff_transactions` | `0` |
| A3 same state | `tools/state-diff.mjs` at IGNITED, before block H+1 | `identical: true`, same digest on every producer |
| A4 exactly once | `tools/replay-canary.mjs prepare` → `pre` (before freeze) → `post` (after LIVE) | **all** of: `pre_cut_replays_accepted: 0`, `held_first_send_accepted` = number held, `held_second_send_accepted: 0` (don't rely on `exactly_once` alone: it is derived from an aggregate balance delta). Report it as a sample, not a proof |
| A5 all or nothing | **not provable with the current tooling** (no fleet-wide authority boundary). Report what was exercised: every producer's terminal state, and on aborts `source_producer_resumed: true` | say "symmetric outcome observed" or "not exercised", never "A5 proven" |

Details and the recorded proof: [ATOMICITY.md](ATOMICITY.md).

### Evidence to hand back

Always, LIVE or ABORTED:

- terminal state, and on ABORTED the last `error` line's `data.message`, in plain words
- `cut_height`, `cut_block_id`, snapshot `sha256`, fingerprints (from the journal)
- `state-diff.json` and the canary verdict, if they were run
- `pulse-cutover report` bundle path + its sha256
- anything unexpected, quoted verbatim from logs (never paraphrase an error into a conclusion)

---

## Repo map

| path | what it is |
|---|---|
| `src/main.rs` | CLI entry: `run`, `loop`, `status`, `verify`, `doctor`, `scan-contracts`, `report` |
| `src/machine.rs` | the ceremony state machine (ARMED → … → LIVE), all transition/abort logic |
| `src/journal.rs` | fsynced JSONL journal: write, replay/resume |
| `src/doctor.rs` | read-only environment survey + per-mode verdicts |
| `src/verify.rs` | snapshot sha256 + dual-import 19-table fingerprint verification |
| `src/scan.rs` | wasm import scan: contracts referencing stubbed host functions |
| `src/report.rs` + `src/sanitize.rs` | sanitized feedback bundle (secret redaction) |
| `src/looper.rs` | N-run rehearsal loop harness + metrics |
| `src/config.rs` | `ceremony.toml` agent config (see `examples/*.toml`, fully commented) |
| `install.sh` | stages a box for a ceremony (doctor-gated, sha256-pinned manifest artifacts; re-running before a ceremony converges; a refusal can leave a partial install) |
| `cutover.sh` | day-of wrapper: validate → run agent → plain-language streaming; `status` / `abort` |
| `gateway/` | the /v1 edge (`gateway.mode = "edge"`): native `/v1/chain` pass-through + Leap 5 polyfills + `/v1/history` via the federator; coverage table in `docs/V1-COVERAGE.md` |
| `federator/` | /v2 history federation router (pre-cut = legacy Hyperion, post-cut = local); state endpoints read values from the chain, indexes only for discovery |
| `tools/capture-static.mjs` | captures the source chain's activated protocol features + consensus parameters for the edge (run before the source nodeos stops) |
| `examples/` | `ceremony.json` (the documented install.sh manifest), `ceremony.toml` (every config field) and commented configs per mode + the reference loop deployment + the containerized haproxy test rig (`haproxy-test/`) |
| `tools/state-diff.mjs` | byte-exact state comparison of two `/v1/chain` endpoints (atomicity A3) |
| `tools/replay-canary.mjs` | exactly-once test across a same-chain_id cutover (atomicity A4) *(same-chain_id era)* |
| `docs/PROCESS.md` | the process, step by step, with diagrams |
| `docs/V1-COVERAGE.md` | every Leap 5 `/v1` endpoint after the cut: native, polyfill, federator or 501, plus the upstream asks |
| `docs/DESIGN.md` | the design as of rc.28: review findings R1–R12, state machine, config format, failure/rollback table, v2 sketch |
| `docs/EVIDENCE.md` | every recorded rehearsal run, what it proves and does not, findings R13–R23 |
| `docs/DESIGN-authority-boundary.md` | fleet-wide commit-or-abort design (not implemented) |
| `src/halt.rs` | opt-in halt ceremony glue (`[halt_ceremony]`): stop height, declaration check, voter feed, header capture, confirmation merge ([docs/HALT-CEREMONY.md](docs/HALT-CEREMONY.md)) |
| `src/beacon.rs` + `control/` | `pulse-cutover beacon` (readiness + evidence reporter) and Cutover Mission Control (multi-network status board) |

## Command surface + contracts

Read-only (always safe, any box, including production):

- `pulse-cutover doctor [--json]` — environment survey. Exit 0 always,
  except with `--mode <m>` (install.sh's path): exit 3 if that mode's
  verdict is not READY.
- `pulse-cutover status --config /etc/pulse-cutover/ceremony.toml` — replays
  the journal, prints current state + pinned evidence. Exit 0.
- `pulse-cutover scan-contracts <snapshot.bin> [--json]` — advisory scan.
  Exit 0 even with at-risk rows.
- `pulse-cutover beacon --config c.toml [--once]` — observational readiness checks + journal evidence, posted to
  mission control (`[beacon]` section) with the bearer token. `--once` with an empty url prints the report
  without sending it; `--once` with a url **sends** one report. Changes nothing on the box.
- `pulse-cutover report [--out f.tar.gz] [--paranoid]` — reads configs/logs,
  writes ONE tar.gz (sanitized). No service changes.
- `pulse-cutover verify --snapshot f.bin [--cpu-scale N]` — CPU/RAM heavy
  (imports the snapshot twice in-process) but touches no services.
  `--capture` / `--golden` write/read a fingerprint file only.

Mutating (see SAFETY RAILS before running):

- `./install.sh --mode bp|api|hyperion --manifest ceremony.json` — installs
  binaries to `/usr/local/bin` + `/opt/{metalgo,pulsevm,pulse-cutover,pulse-gateway}`,
  stages systemd services (`metalgo-pulse`, api modes: `pulse-gateway`,
  hyperion: `hyperion-*`), writes `/etc/pulse-cutover/ceremony.{toml,json}`,
  may install nginx/socat and stage flip scripts. Edge selection: manifest
  `flip.edge` = `nginx|haproxy|auto` (default auto; refuses if both edges
  route /v1). NOTE the one haproxy exception to "touches nothing": on a
  haproxy edge it stages a `disabled` gateway server into the operator's
  backend and gracefully reloads haproxy ONCE, at install time — announced
  in the output, verified against the running process. Does NOT touch the
  running nodeos, does NOT flip traffic, does NOT start a ceremony.
  Idempotent. Exit 0 staged; exit 1 refused (reason printed, nothing
  half-done); exit 2 usage.
- `./cutover.sh --manifest ceremony.json` (wraps `pulse-cutover run`) — ARMS
  AND RUNS a ceremony: will pause producers (bp mode), snapshot, ignite the
  target chain, FLIP public traffic (api modes) and run the manifest's
  source stop command. Exit 0 = LIVE; non-zero = did not reach LIVE
  (journal has the evidence).
- `./cutover.sh abort` — stops a running agent, then runs `pulse-cutover rollback`: it takes the
  journal's exclusive lock (waits for the stopping agent; never decides while another process holds the
  journal), kills a hook the stopped agent left running, and rolls back (reverts flips / resumes the
  source producer) ONLY when the journal proves ignition has NOT started. On every path, including
  "already rolled back", it first kills an orphaned hook and moves a staged snapshot aside (the agent's
  own abort also moves aside the snapshot it staged). Each step is journaled as it completes; re-running
  redoes only what is left, and "already rolled back" requires the journal to prove every step, `on_abort`
  included. Exit codes: 0 = rolled back / already rolled back; **3 = REFUSED, nothing changed** (missing,
  corrupt or locked journal, unloadable config, an orphaned hook that cannot be stopped, or ignition
  started): read the journal and escalate, do not force; **4 = attempted but INCOMPLETE** (a step failed
  and is printed; the source may NOT be producing): fix it, then re-run. `--no-journal-i-know` is only for a box that never ran a ceremony (it writes
  a separate `journal.jsonl.rollback-<ms>.jsonl` audit record, not the ceremony journal);
  `--force-after-ignite` only on the coordinator's fleet-wide order: it first stops THIS box's target
  (`target.stop_cmd`, default `systemctl stop <metalgo_unit> && ! systemctl is-active --quiet
  <metalgo_unit>`; runs under `hooks.timeout_secs`) and refuses to resume the source if that fails (a
  local fence only). The fence runs on EVERY forced attempt (a proof from an earlier attempt is never
  reused: the target may have been restarted since).
- A rollback journals its intent (`rollback_requested`) before any step. If it dies before ABORTED,
  `run` refuses to continue and `status` shows `rollback_pending: yes` / `rollback: pending` (the beacon
  reports it; mission control flags it). Finish it by re-running `rollback`. `unhalt` does NOT clear it.
  Only while no rollback step has completed, `pulse-cutover rollback --config c.toml --cancel-intent
  --i-understand` withdraws it (journaled with who ran it); after a step ran it refuses (exit 3).
- `run` on an ABORTED journal: exit 1 "stopped safely and rolled back" ONLY when the journal proves the
  rollback finished (`rollback_done`); otherwise exit 4 "rollback INCOMPLETE": run `rollback`.
- A resumed `run` first stops a hook (or upstream pipeline step) that the previous agent left running,
  and refuses to resume if it cannot. Hooks and pipeline steps record their process group (and its
  start time) in `<journal>.hook.pgid` while they run.
- `pulse-cutover unhalt --config c.toml --i-understand` — clears a durable HALTED (journaled with
  who ran it). Only after a human has decided; never as a retry.
- `pulse-cutover loop --config c.toml --runs N` — repeated ceremonies with a
  reset between runs. Rehearsal boxes only.

Where things land: work dir = manifest `.paths.work_dir` (journal.jsonl,
doctor.json, snapshot-cut.bin, captured-roots.txt); agent config =
`/etc/pulse-cutover/ceremony.toml`; flip scripts = `/opt/pulse-cutover/`.

### `doctor --json` schema (stable; key on these)

Top level: `schema` (currently `"pulse-cutover-doctor-v1"`), `agent_version`,
`generated_at`, `hostname`, plus:

- `verdicts` — **the field to key on**: map of mode (`"bp"|"api"|"hyperion"`) →
  `{ "status": "READY"|"NEEDS"|"UNSUPPORTED", "needs": [string], "unsupported": [string] }`.
  Each `needs`/`unsupported` entry is a human sentence naming the condition
  AND the fix; surface them verbatim to the human.
- `host` — `os`, `os_version`, `os_supported` (bool), `kernel`, `arch`,
  `cpu_model`, `cpu_cores`, `ram_mb`, `disks[] {mount, avail_gb, total_gb}`,
  `virtualization`.
- `nodeos` — `detected`, `runtime` (`"native"|"docker"|"unknown"`), `pid`,
  `binary`, `container_name`, `container_image`, `systemd_units[]`,
  `chain_api_url`, `chain_id`, `head_block_num`, `server_version_string`,
  `producer_api` (`"enabled"|"enabled-restricted"|"missing"|"unreachable"`),
  `state_history`, `config_dir`, `host_kubelet`.
- `web` — `server` (`"nginx"|"apache"|"caddy"|"none"` — haproxy is reported
  separately, below, because both can run at once), `version`,
  `routes[] {file, server_names[], listens[], location, proxy_pass,
  upstream_name, backends[]}`, `upstreams` (name → backends), `tls[]`,
  `dump_failed`.
- `haproxy` — `detected`, `running` (verdicts key on running), `version`,
  `runtime` (`"native"|"docker"|"unknown"`), `systemd_unit`,
  `container_name`, `cfg_path` (host view), `container_cfg_path` (the
  process's `-f` path when not host-readable), `routes[] {frontend, binds[],
  tls, rule, backend, servers[]}` (rule = `"default"` or the use_backend
  condition with named ACLs expanded, e.g. `"if path_beg /v1"`),
  `backends` (name → `servers[] {name, addr, check, backup, disabled}`),
  `stats_sockets[] {path, level, admin}`, `admin_socket` (first admin-level
  UNIX socket — selects the zero-reload flip strategy), `socket_tool`
  (`"socat"|"nc"|null`), `parse_failed`. Multi-server backends fronting the
  nodeos produce a NEEDS verdict ("decide the drain strategy") — surface it
  verbatim; the fix is an operator decision, not a config you should make.
- `hyperion_legacy` — `detected`, `manager` (`"pm2"|"systemd"`), `processes[]`,
  `api_url`, `healthy`.
- `elasticsearch` — `detected`, `url`, `version`, `heap`, `in_docker`.
- `metalgo` — `binary_present`, `binary_path`, `version`, `node_running`,
  `plugins_dir`, `plugins[]`.
- `pulse_services` — map of staged unit name → systemd state.
- `ports[]` — `{port, needed_by, in_use, process}`.
- `docker_present`, `systemd_present` — bools.

### Journal JSONL schema (source of truth for resume)

One JSON object per line, append-only, fsynced. Envelope:

```json
{"seq": 9, "ts_ms": 1787282482151, "ts": "2026-08-21T03:21:22.151Z",
 "kind": "transition", "state": "VERIFIED", "data": { ... }}
```

- `kind` — `"transition"` (state entered), `"evidence"` (progress/detail
  within a state), `"error"` (abort reason; followed by the ABORTED
  transition).
- `state` — `ARMED | FROZEN | SNAPSHOTTED | VERIFIED | IGNITED | FLIPPED |
  LIVE | ABORTED`.
- `data` — evidence for that step. Load-bearing fields:
  ARMED: `resolved_h`, `chain_id`, `mode`; SNAPSHOTTED: `cut_height`,
  `cut_block_id`, `snapshot_file`, `size_bytes`, `snapshot_wall_ms`;
  VERIFIED (fork backend): `sha256`, `fingerprints` (table → 16-hex-digit
  root), `golden_mode` (`"verified"|"captured"|"none"`), `dual_import`;
  VERIFIED (`import_backend = "upstream"`): `verify_backend`, `sha256`,
  `checkpoint`, `checkpoint_sha256`, `checkpoint_revision`, `table_compare`
  (`"MATCH"` or `"not configured"`), `state_root`, `export_manifest`;
  IGNITED: `target_chain_id`, `target_head`; FLIPPED: `flip_cmd_output`,
  `health`; LIVE: `ceremony_gap_ms_wallclock`; `error` lines:
  `{"message": "<plain-words reason>", "detail": {…}}`.

Resume semantics: `pulse-cutover run` replays the journal on start and
re-runs the current (idempotent) step — a crashed/killed agent can simply be
re-run with the same config. `LIVE` and `ABORTED` are terminal: a journal
ending in either will not re-run; a new ceremony needs a fresh journal path
AND a reset target (an ignited PulseVM chain cannot be re-ignited — see
`examples/loop/reset.sh`). **In a coordinated ceremony a new attempt also needs a
NEW event id from the coordinator** (rc.31): a producer that ended an event
without verifying is durably marked on mission control, its peers may already
have stopped on that fact, so an rc.31 agent refuses to ARM that producer for the
same event id on ANY journal, and no rc.31 gate counts it for that event again.
Never re-run a coordinated event on a fresh journal under the old event id. The early abort is OFF unless the signed event
turns it on (`early_abort`; the config must match, and the agent checks the signed event at ARM). With it off the
ceremony behaves as rc.30 did, except that a resume guard may STRAND where rc.30 resumed (a peer this agent saw verified,
or relay marks lost or restored) and mission control may raise the alarm below; whenever an agent stops early, or mission control shows "ALARM QUORUM UNREACHABLE",
the coordinator signs an abort for the event (`node control/coord.mjs abort …`, the exact command is in the alarm).

## State machine, in agent terms

```mermaid
stateDiagram-v2
    direction LR
    [*] --> ARMED
    ARMED --> FROZEN
    FROZEN --> SNAPSHOTTED
    SNAPSHOTTED --> VERIFIED
    VERIFIED --> IGNITED
    IGNITED --> FLIPPED: api modes
    IGNITED --> LIVE: producer mode
    FLIPPED --> LIVE
    FROZEN --> ABORTED
    SNAPSHOTTED --> ABORTED
    VERIFIED --> ABORTED
    IGNITED --> ABORTED
    FLIPPED --> ABORTED
    LIVE --> [*]
    ABORTED --> [*]
```

- Nothing user-visible changes before FLIPPED (bp mode: before LIVE hooks).
  Abort earlier = zero public impact, source chain untouched/authoritative.
- ABORTED means: the run stopped **before ignition started**, rollback ran (flip
  reverted / producer resumed per mode + `auto_rollback`), and the journal's last
  `error` line has the reason. It is a normal, designed outcome — not a crash.
  Do not retry blindly; read the reason.
- HALTED means: something failed **after ignition started**. Nothing was rolled
  back and the source was NOT resumed (the target may be running). `run` refuses
  a HALTED journal. Escalate to the coordinator; never `unhalt` to retry.
- Hooks run in their own process group and are killed at `hooks.timeout_secs`;
  a hook that leaves background work attached to its output is killed ~5 s after
  it exits. Detach long-running work: `setsid cmd >log 2>&1 &`.
- All states are resumable via journal replay except the two terminals.

## SAFETY RAILS (hard rules for agents)

1. **Read-only first.** `doctor`, `status`, `scan-contracts`, `report`, and
   `verify` are always safe. Start every engagement with `doctor --json` and
   act on the verdict.
2. **Human confirmation gates.** You MUST obtain explicit human confirmation
   before:
   - arming or running a ceremony (`cutover.sh` / `pulse-cutover run` /
     `loop`) against ANY node that serves real traffic (production RPC,
     registered producer, anything with users behind it);
   - executing any flip or revert script (`/opt/pulse-cutover/flip-*.sh`)
     outside a ceremony the human already approved;
   - running any `stop_cmd`/`start_cmd` against the operator's nodeos.
   A rehearsal on a disposable box the human told you to use is what
   `install.sh` + `cutover.sh` are for — confirm the box is that box.
3. **Never print, echo, log, or persist private key material** you encounter
   in manifests, configs (`producer_key`, `PVT_K1_…`, `PVT_R1_…`, WIF,
   signer/staking keys), or process environments. When sharing diagnostics,
   use `pulse-cutover report` — its sanitizer redacts keys/tokens/passwords
   and prints a redaction summary. Do not build ad-hoc bundles by hand.
4. **Never bypass a doctor verdict.** If the verdict is NEEDS, fix the named
   underlying condition (e.g. enable the producer_api plugin, free disk) —
   do not hand-edit generated scripts or the staged `ceremony.toml` to slip
   past the gate. If it is UNSUPPORTED, stop and file a report bundle; that
   is the supported path to support.
5. **Respect the pinning.** Artifacts are sha256-pinned in the manifest,
   fail-closed. A hash mismatch is a stop-and-tell-the-human event, never a
   "download it from somewhere else" event.
6. **One ceremony at a time, journal is truth.** Before any run: check
   `status`. If a journal exists and is non-terminal, resume (same command)
   or `abort` — never delete a journal to "start clean" on a box you don't
   fully own. **Never run an older agent version on a journal written by a
   newer one** (never downgrade mid-ceremony; `rollback` with the version that
   ran the cut or newer). From rc.30 the agent refuses a journal containing a
   record kind or state it does not know.

## Failure → next action

| observation | agent action |
|---|---|
| doctor verdict NEEDS | apply the named fixes (with human confirm for anything touching their node config), re-run doctor |
| doctor verdict UNSUPPORTED | `pulse-cutover report`, give bundle + sha256 to the human to share (Telegram/issue); do not improvise around it |
| `install.sh` exit 1 | read the printed reasons — each names its fix; nothing was half-installed; re-run after fixing |
| `cutover.sh` refuses pre-start ("NOT starting") | manifest vs live-chain mismatch; verify chain_id/freeze height with the human/coordinator |
| ceremony ABORTED | `pulse-cutover status` + read the journal's last `error` line (`data.message`); run `report`; surface reason + bundle to the human. Source chain is still authoritative — no user impact unless the journal shows FLIPPED (then confirm the revert ran: `flip_cmd_output`/abort lines) |
| ABORTED: "fleet quorum unreachable …" (rc.31) | enough roster members ended the event without verifying (mission control holds their durable exit marks) that the quorum cannot be reached: the journal's `quorum_unreachable` names them. Expected and safe (before the freeze nothing was frozen; after it the resume guard decided). Tell the human; a new attempt needs a NEW event id from the coordinator. `early_abort: deferred` = the proof held but the resume guard would have stranded this node: it kept waiting as before |
| preflight refused: "already exited event … without verifying" (rc.31) | this producer ended the event earlier (any journal); its peers may have stopped on that. Do NOT move the journal aside and retry: ask the coordinator for a NEW event id |
| agent process died mid-run | re-run the same `pulse-cutover run --config …` — it resumes from the journal |
| ceremony LIVE | verify: public URL serves the event's pinned target_chain_id, head advancing; report bundle for the record |
| stuck at IGNITED, target head == H | the new chain has no transactions: check the `post_ignite` hook ran (journal `post_ignite_hook`; `Permission denied` = missing execute bit). Tell the human; with approval, run the hook by hand |
| ABORTED: "transactions landed after the cut" | writes were not closed early enough: check `on_freeze` really closes every write path (API edge, other public endpoints); raise `freeze_lead_blocks` for the next attempt |
| clients see timeouts / "expired" right after LIVE | expected briefly after ignite (validators re-peer); tell the human if it lasts > 2 min. Clients must reconcile the original transaction id before re-signing (rule 7) |
| head block number dropped by ~300 at the flip | expected: the source's empty burn-off blocks above H are discarded and the new chain reuses those heights ([docs/EXCHANGES.md](docs/EXCHANGES.md)) |
| HALTED: "create_chain_cmd failed after it started" / "resumed after create_chain_cmd started" | chain creation is past the point of no return (rc.21): a chain may exist. Do NOT unhalt or roll back on your own; escalate with the report bundle |

## Worked example: agent-driven rehearsal on a spare box

```text
# 0. Establish scope with the human
HUMAN-CONFIRM: "This box (1.2.3.4) is disposable / non-production, and I
                want a rehearsal in api mode" — do not proceed without this.

# 1. Survey (read-only)
pulse-cutover doctor --json > doctor.json
jq '.verdicts.api' doctor.json
#    READY        -> continue
#    NEEDS        -> apply named fixes; anything touching their nodeos
#                    config (e.g. producer_api plugin + restart):
#                    HUMAN-CONFIRM first. Re-run doctor.
#    UNSUPPORTED  -> pulse-cutover report; hand bundle to human; stop.

# 2. Obtain the manifest (from the human / test coordinator / examples/)
jq '.mode, .ceremony.chain_id, .paths.work_dir' ceremony.json   # sanity, never echo .target.producer_key

# 3. Stage (mutating, but touches no traffic and no running nodeos)
sudo ./install.sh --mode api --manifest ceremony.json
# exit 1 -> read reasons, fix, re-run. exit 0 -> ARMED-READY banner tells
# you exactly what the ceremony will do.

# 4. Run the ceremony
HUMAN-CONFIRM: "Arm and run the ceremony now on this box" — the flip stage
               will change what this box's nginx serves.
./cutover.sh --manifest ceremony.json
# watch states; exit 0 = LIVE, else ABORTED (safe; journal has the reason)

# 5. Evidence, either way
pulse-cutover report
# give the human: terminal state, journal path, bundle path + sha256,
# and (on ABORT) the last error line's reason in plain words.
```

## Building from source

`pulse-cutover` pulls the PulseVM import crates (`pulsevm_snapshot`, `pulsevm_snapshot_import`,
`pulsevm_chaindb`) from `github.com/paulgnz/pulsevm` at a pinned git rev (see `Cargo.toml`).
`cargo build --release --locked && cargo test --locked`. CI runs the same plus script checks.
The sanitizer test suite (`src/sanitize.rs` + `tests/`) is the review gate
for changes to report/redaction code.
