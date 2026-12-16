# Connect your node to Cutover Mission Control

**For block producers. Takes about 2 minutes. Safe on a live producing node.**

This installs a small reporter (the *beacon*) that tells
[Cutover Mission Control](../control/README.md) (the coordinator publishes its URL; none runs between rehearsals) whether your node is ready for a future
PulseVM cutover. The running beacon only reads local state; it **does not** touch nodeos, its config, your keys or
block production, and it opens no ports. (Installing it writes the binary, a config, a token and a systemd
service; see below.)

---

> **Before a real cut** (not needed for the beacon): your ceremony's `on_freeze` hook must close **every** write
> path into your producer's nodeos (public and private APIs, relays, bots, other direct clients), and the head
> block number your endpoints report will step back once at the flip to H + 1 (the source's blocks after H, up to
> the agreed stop height P, are discarded; see [EXCHANGES.md](EXCHANGES.md)). The new chain has a **new chain_id**:
> clients must sign for it. Tell your API users and exchanges.
>
> **The signed halt ceremony and per-node producer identity are not in a release yet.** `v0.5.0-rc.33` (and the
> beacon installer below) refuses a config with `[halt_ceremony]` or `[producer_identity]` (unknown section).
> For a ceremony, every validator builds the same commit of this branch (`cargo build --locked --release`) and
> follows [HALT-CEREMONY.md](HALT-CEREMONY.md), which covers the voter, the boot as the genesis producer and the
> switch to each node's own producer name.

## 1. Run one command on your node

Log in to the server that runs your **producer** nodeos. Download the installer from a **release tag** (not
`main`: the tag is what was reviewed and released, and the pulse-cutover version it installs is pinned inside it),
read it, then run it:

```bash
V=v0.5.0-rc.33
curl -fsSLO https://raw.githubusercontent.com/paulgnz/pulse-cutover/$V/tools/beacon-install.sh
less beacon-install.sh          # you are about to run this as root: read it
sudo bash beacon-install.sh --url <mission-control-url>   # the coordinator publishes it
```

It works out everything itself: mainnet or testnet (from your chain), your producer account (from
`producer-name` in your nodeos `config.ini`), and your nodeos API address. What you trust by running it: GitHub
serving that tag, the pulse-cutover release the script pins (it verifies the binary against the release's
`sha256sums.txt`), and mission control only as the place reports go.

> Want to look before you install? `sudo bash beacon-install.sh --dry-run` shows what it found and your readiness
> checklist, and changes nothing.
>
> Checking the download: from v0.5.0-rc.29 each release attaches the scripts and lists them in its
> `sha256sums.txt` (`curl -fsSLO https://github.com/paulgnz/pulse-cutover/releases/download/$V/sha256sums.txt &&
> sha256sum -c sha256sums.txt --ignore-missing`). For any tag, `git clone --branch $V --depth 1
> https://github.com/paulgnz/pulse-cutover` gives you the same file, verified by git against the tag, at
> `tools/beacon-install.sh`.

## 2. Send one line

The last thing it prints looks like this:

```
  ✓ Done. Last step: send this ONE line to the mission-control operator (it is only a hash):

      network=testnet producer=youraccount token_sha256=3f9c…e21a
```

Send that line to the operator (Telegram or email). It is only a **hash** of your token. The token itself stays
on your server except that the beacon sends it, over HTTPS, with each report: that is how mission control knows
the report is yours. Re-running the installer later (to upgrade) keeps the same token, so there is nothing to send
again unless you change the producer or network.

## 3. Watch your node

Once you're approved, your node appears on the dashboard with its readiness checks:
`<mission-control-url>/testnet/youraccount`

Until then (or without sending anything at all) you can see the same report locally:
`sudo pulse-cutover beacon --config /etc/pulse-cutover/beacon.toml --once` prints one report instead of sending it,
and `sudo systemctl status pulse-beacon` shows the service.

A few red items are expected today (for example "validator not running" until the Metal node is set up).
That list is a **preparation** checklist. A fully green list does not authorize a cutover: release, validator
admission, funding and routing are checked separately.

## 4. Set up your Metal node

One more script installs metalgo and prints your NodeID, BLS key and proof of possession:
[METAL-QUICKSTART.md](METAL-QUICKSTART.md). The metalgo version and checksums it installs are pinned inside the
script at the release tag; mission control's manifest only tells it which network and, once one exists, which
PulseVM chain to track.

## 5. API and Hyperion operators: serve /v1 through the edge

If your node serves a public `/v1` (install mode `api`) or `/v1` + `/v2` history (mode `hyperion`), set
`"gateway": {"mode": "edge"}` in the ceremony manifest with PulseVM v1.0.0+ (the coordinator pins
`artifacts.edge`; with a PulseVM PR #129 node the edge must be a build that asks the node's per-method
`/v1/chain/<method>` routes first: the edge of rc.32/rc.33 only uses v1.0.0's `/v1/chain?route=…` form, which a
PR #129 node answers 404 for every call; [`examples/ceremony.json`](../examples/ceremony.json) is the documented manifest with the public
values filled in). After the cut your `/v1` URL keeps answering the Leap 5 endpoints dapps call: the node's own
API where it has one, translations for the rest, and a clear 501 where PulseVM cannot answer yet. In `hyperion`
mode `/v1/history` and `/v2` go through the federator, which reads balances and permissions from the new chain
and uses the old and new Hyperion indexes only to find accounts. What each endpoint does:
[V1-COVERAGE.md](V1-COVERAGE.md).

Before your source nodeos stops, capture two facts the edge serves from the old chain:

```bash
node tools/capture-static.mjs http://127.0.0.1:8888 /etc/pulse-cutover/static
```

## 6. During a ceremony: read the fleet verdict, not only your own state

> [!IMPORTANT]
> **XPR mainnet is cut only by a coordinated ceremony.** An agent whose source is XPR mainnet refuses a ceremony
> config without a `[coordination]` section (at load, when `chain_id` is configured) and refuses to ARM (before
> anything freezes) unless it runs the config `pulse-cutover await` derived from the signed event: `event_id` and
> `event_hash` set and, in producer mode, the event's roster and a quorum of at least 2. API-mode nodes need the
> signed event but no roster (they are not members of the producers' quorum). At that ARM the agent also re-fetches
> the event from mission control and checks it is the signed payload it was derived from and that it names this
> chain, this H, this roster and this quorum; if mission control does not answer, it does not ARM. Coordinators:
> `coord.mjs event` requires `--chain-id` and `--h`. `pulse-cutover doctor` reports a
> host whose memory or chain cannot be read instead of passing it.

> [!IMPORTANT]
> **rc.33: every producer that can produce before the pause must be armed** (docs/DESIGN.md §2b). A real event binds
> the producer schedule (active, pending, proposed) and the standbys. The arm is not relayed, and every agent aborts
> before its freeze, unless each of those producers runs pulse-cutover rc.33 or newer with its beacon reporting. Each
> one needs to have accepted the event and to start on the arm (`auto_arm = true`, or `touch confirm-<event_id>` next to
> the journal BEFORE the coordinator arms). `admission_lock` must be on, and the `admission_lock_probe` check must be
> green (the agent can read `/v1/producer/get_whitelist_blacklist` locally). Mission control names each producer that
> is not ready and why. Coordinators: `coord.mjs event --producer-gate yes --source-rpc <nodeos>` (with `--standby` and,
> for servers that sign for several names, `--cover`); `coord.mjs arm --source-rpc <nodeos>` refuses a changed schedule.

Each agent decides from its own observations, so one event can end with different states on different BPs (the
5-BP rehearsal on the upstream stack ended every run with some BPs LIVE and some HALTED on the same new chain).
Since rc.23 mission control shows one **fleet verdict** for the current event, under the network switch, computed
from the event's signed roster and the beacons' reports (`fleet` in `GET /api/status`):

| Verdict | Means | What you do |
|---|---|---|
| `PENDING` | no roster member has started chain creation or ignition | nothing; follow your agent |
| `LIVE` | at least `quorum` roster members are LIVE on **one** target chain, with the same first block after H | if your box is HALTED or STRANDED on that chain, recover onto it (`unhalt` + `run`, or `join`; see below) |
| `DEGRADED` | a target chain may be running, but no quorum is LIVE on one chain yet | do not reopen writes by hand; wait for LIVE or for the coordinator |
| `SPLIT` (red) | a roster member resumed the old chain after others started chain creation or ignition, the old chain's head moved after every member had paused and someone had started chain creation, or members report different target chains / different blocks after H / different blocks at one height | stop: do not reopen writes anywhere until the coordinator resolves it; the alarm names the BPs |
| `STALLED` (rc.27, red) | a quorum is LIVE on one chain, but a quorum of those BPs' beacons report the post-LIVE watch failing (no new block beyond `post_live_max_idle_secs` and the workload probe failing) | the new chain is not taking transactions: check validators and the `target_live` detail; it clears by itself when blocks resume |
| `STRANDED` (rc.26) | every reporting member stopped before chain creation and is sealed (STRANDED or ABORTED), at least one STRANDED | the coordinator decides: `pulse-cutover rollback` on each STRANDED box (it re-runs the resume guard), or `join` once a quorum is LIVE |
| `ABORTED` | every roster member is present with a fresh report and every one aborted before chain creation (rc.29; a missing or stale member keeps the verdict at PENDING/STRANDED) | the old chain continues; wait for a new event |

**Re-running after an abort (rc.31).** A producer that ended an event without verifying (a refused ARM, an abort before
VERIFIED) carries a durable exit mark on mission control for that event id: peers may already have stopped because of
it. Fixing the config and re-running on a fresh journal under the **same** event id is refused at ARM (and never counted
by an rc.31 peer's gate; mission control raises an ALARM on the re-entry). A new attempt needs a **new event id** from the
coordinator.

**One release per fleet.** Every BP of an event must run the same pulse-cutover release, the one mission control
announces for the event (`upgrade every agent to vX before arming`). An older agent's reports lack fields the newer
gates compare (since rc.27 the protocol schedule hash, for example) and never count toward the quorum. A
STRANDED/ABORTED journal left by an older agent joins a LIVE fleet with `join --reverify`.

A `SPLIT` stays red (latched) for that event even if the reports that showed it change later. Only the
mission-control operator clears it, once the split is resolved, from a shell on the mission-control host:
`curl -X POST -H "Authorization: Bearer $(cat /var/lib/pulse-control/admin.token)" 'http://127.0.0.1:8787/api/admin/clear-split?net=testnet'`
(its own port; accepted on loopback only, never through the public proxy, and from rc.29 only with the admin token). If the condition still holds, it latches again. Details: `control/README.md`.

**SPLIT after `complete`.** `coord.mjs complete` closes the event but does not clear a SPLIT: if the old chain keeps
advancing after the event went LIVE (for example a rehearsal that resumes the old chain afterwards), the board stays
SPLIT until the next event is published, or the operator clears it as above. In a real cutover that is the intended
reading: the old chain must not advance after LIVE, so a moving old chain is a finding, not noise. In rehearsals that
restart the old chain on purpose, expect it and say so in the run notes.

How it is computed: for each roster member (its pinned instance, if the event names one) the freshest report for this
event; LIVE members are grouped by target chain (Metal blockchain id, else chain id) and by the id of the first block
after the cut, which every member of one chain shares and any fork does not. Each beacon reports its target's head,
head block id and that first-block id (`ceremony.target`) once its target may be running. The verdict is
relay-reported and unsigned: it is evidence for people, not an authorization; the agents' own gates still decide.

The old chain is judged two ways (rc.24), neither with a guessed burn-off length (the old chain keeps making empty
blocks past H until H is final and the producers pause, a few hundred on XPR, and that lag is not fixed):

- **Pause-head bound.** When every member that reached SNAPSHOTTED published its pause head (`head_at_pause`), a
  source head more than 12 blocks above the highest one while a member is past chain creation is a split. With any
  pause head missing (an older beacon) this rule is skipped.
- **Movement.** Once every roster member has reached SNAPSHOTTED (all producers paused) and one is past chain
  creation, the relay records each member's source head from then on (first and highest). If it moves more than 12
  blocks, a producer resumed the old chain: split. A member that went silent before reaching SNAPSHOTTED does not
  hold this rule back forever: it also applies once every member that is still reporting has reached SNAPSHOTTED and
  at least `quorum` members are past chain creation. Before that, a slow BP's producer may still be making burn-off
  blocks and the head moving is normal.

What your agent does with the same view (rc.23, coordinated events only):

- **Before chain creation.** If your ceremony has to stop after writes froze (fleet timeout, a failed check, the
  relay unreachable) it resumes the old chain only when its **resume guard** passes: the relay answers, no roster
  member is missing, identity-conflicted or was ever reported past chain creation, and either fewer than `quorum`
  other members are still in the ceremony (fresh reports, not ABORTED / STRANDED: the event cannot reach its quorum
  without this node), or the coordinator signed an abort and every member has a report for the event. It checks
  twice: after the first pass it withdraws its own VERIFIED report (abort intent) and waits until the relay shows that
  (or the report is too old for any gate), then re-checks. That is evidence from unsigned relay reports, not proof
  that no peer ignites. A producer-mode event must carry a roster (`await` refuses one without). Otherwise it ends
  **STRANDED**: sealed like HALTED, the source stays paused, writes
  stay frozen, `on_halt` pages you. Put your `[beacon] producer` in the ceremony config so the agent can recognize
  its own entry in the roster: since rc.25 it never resumes unless its OWN report for the event is visible on the
  relay (peers cannot account for a node they cannot see), and the config warns when a roster has no `[beacon]` or
  the beacon's producer is not in it. From STRANDED: if the verdict is `LIVE`, run
  `pulse-cutover join --config <the event's ceremony config> --event <id>` (it checks your verified artifacts
  against the LIVE members' and that your source took nothing after H, then tracks and ignites their chain;
  if your own verification failed or never finished, e.g. a broken table compare, fix the cause and add
  `--reverify`: it re-runs the verification on your journaled cut snapshot first and joins only if the snapshot
  sha256, state fingerprints and migration genesis all equal theirs; a node that did verify uses plain `join`; in a
  rehearsal that verified under the compare allowlist, every LIVE member and mission control must run rc.26 or later);
  otherwise `pulse-cutover rollback --config …` re-runs the guard and resumes the old chain only if it passes
  (`--force-stranded --i-understand` records a fleet-wide decision instead, journaled with the fleet view it
  overrides). Since rc.29 the same guard runs when you abort a coordinated producer by hand
  (`./cutover.sh abort` on a journal in FROZEN, SNAPSHOTTED or VERIFIED: if the guard fails the rollback exits 3 and
  the node is STRANDED, producer paused) and when a rollback is re-run on an ABORTED journal that froze but whose
  source was never resumed (if the guard fails it refuses, exit 3, nothing changed). A producer's `on_abort` (writes
  reopen) runs only once its source produces again. Also since rc.29 the agent treats the relay's answer as
  "no abort" before chain creation and ignition only when it carries this event's signed payload (the `event_hash`
  `await` writes; `run` refuses a derived config without it, while `rollback`, `status` and `join` still load it); an empty answer is unknown and the step is
  refused. Before creating or igniting, the producer must still be paused at its journaled pause head. A STRANDED
  journal whose pause could not be confirmed says UNSEALED: pause the producer by hand (`run`/`rollback` retry it).
- **After ignition.** A local symptom (a block gap in the sustained-LIVE window, a slow first block, a failing
  `post_ignite` / `on_live` hook) no longer halts at once while a quorum of the roster reports the same target chain
  with a common block after H and a moving head: the ceremony shows **degraded**, retries hooks with backoff (they
  must be safe to re-run) and keeps waiting up to `[coordination] degraded_patience_secs` (default 900). It halts
  when the fleet view stops vouching, when patience runs out, or when you create `operator-halt` next to the
  journal. It never resumes the old chain.

### Block producers on PulseVM: no rotation

There is no alphabetical 12-block rotation after the cut. Snowman / ProposerVM give validators stake-weighted
proposal windows and blocks are built on demand; a block's `producer` field is the producer name configured on the
node that built it. With per-node identity ([HALT-CEREMONY.md](HALT-CEREMONY.md#per-node-producer-identity-producer_identity))
every block carries the genesis producer's name until the successor schedule change is active and the nodes have
switched; after that each block carries the name of the validator that built it, in no fixed order (older rehearsals
shared one name and key, MetalBlockchain/pulsevm#107). A validator whose producer is not scheduled builds nothing.
**Monitor the head, not MetalGo health**: a PulseVM chain can stop with `/ext/health` green (every node refusing to
build); `pulse-cutover stall-check --url <node rpc or /v1 base>` exits 1 once the head has not advanced for
`--max-idle-secs` (default 30). Missed-block trackers,
`unpaid_blocks`-based pay and tools that assume a rotation will report nonsense. Details: [EXCHANGES.md §5](EXCHANGES.md#5-block-producers-after-the-cut-no-12-block-rotation).

---

## Running the agent under systemd (rc.32)

The installers do not write a unit for the ceremony agent. If you run `pulse-cutover await` as a service, use
`examples/pulse-cutover-await.service`. `await` starts the ceremony as a child (`run --config ceremony-<event>.toml`).
If that child fails, `Restart=on-failure` starts `await` again, and `await` resumes the ceremony it started: it finds
its tombstone, the derived config and a journal still ARMED through VERIFIED or STRANDED, journals `await_resume` and
runs it again from the journal. The resumed run in FROZEN re-checks the admission lock and re-pauses a producer that a
nodeos restart un-paused before anything else. LIVE, ABORTED and HALTED journals are never resumed (`await` waits for
the next event; a HALTED ceremony needs a human). The designed exits (2 to 7) are not restarted.

`systemctl stop` signals `await` only (`KillMode=mixed`); `await` forwards SIGTERM to the running ceremony and waits
for its safe stop (exit 6, never inside a pause or resume). Keep `TimeoutStopSec` (900 in the example) above the longest
step between safe points; a hook is killed at `hooks.timeout_secs` (default 300 s).

In fleet run r3 a nodeos restart in the freeze window killed an rc.32 pre-release agent on a `get_info` "Connection
reset by peer". Since rc.32 the agent retries transient source errors (connection refused or reset, timeouts, HTTP 5xx
that is not a nodeos exception) for `source.rpc_retry_secs` (default 180 s, at most half of `snapshot_timeout_secs`; one
shared deadline per poll tick) and takes the abort path, never a bare exit, when that runs out. From the pause until
chain creation every tick re-pauses and re-locks a producer that a restart un-paused (fleet run r3b).

## If something goes wrong

| You see | Do this |
|---|---|
| `could not find producer-name` | This box isn't your producer, or nodeos uses a custom config path. Add your account: `sudo bash beacon-install.sh --producer youraccount` |
| `could not reach nodeos chain API` | Your nodeos listens somewhere else. Add it: `sudo bash beacon-install.sh --api http://127.0.0.1:8888` |
| `unknown chain` | Not XPR mainnet or testnet. Add `--network <name>` |
| `checksum mismatch` | Stop. Don't install. Tell the operator. |
| Anything else | Run with `--dry-run` and send the output to the operator. |

**Remove it any time** (same script, same tag):

```bash
sudo bash beacon-install.sh --uninstall
```

---

<details>
<summary>What exactly does it install?</summary>

- `/usr/local/bin/pulse-cutover`: the prebuilt binary of the release the script pins (`VERSION_DEFAULT`, bumped with
  every release; `--version vX.Y.Z` to choose another) from the
  [GitHub releases](https://github.com/paulgnz/pulse-cutover/releases), checked against that release's sha256sums.
- `/etc/pulse-cutover/beacon.toml`: a readiness config for reporting only. **Never run `pulse-cutover run` with it.**
  From v0.5.0-rc.5 it is marked `profile = "readiness"` and the ceremony commands (`run`, `loop`, `await`)
  refuse it. Configs written by rc.4 and earlier lacked that guard; re-run the installer to upgrade.
- `/etc/pulse-cutover/beacon.token`: a random token made on your server (root and the beacon's service user only).
- `/etc/pulse-cutover/beacon.instance`: this server's stable instance id (kept across upgrades).
- `/var/lib/pulse-beacon`: the beacon's own state dir, the **only** place it can write.
- `pulse-beacon.service`: a systemd service, running as the unprivileged `pulse-beacon` user when it can read
  what it needs (otherwise root limited to read-only file access), with a read-only filesystem. The ceremony's
  directory `/var/lib/pulse-cutover` (journal, lock, staged snapshot) stays root-owned and read-only to the beacon,
  so the observer can never alter ceremony evidence.

Everything is downloaded, checksum-verified and test-run in a temp dir before the box changes (`--dry-run` writes
nothing outside it). The update itself is a transaction: if anything fails before the new beacon is confirmed
running, the previous binary, config, token, instance id and service are restored and the previous beacon restarted.
The report URL must be HTTPS (plain http only to localhost); it is parsed, so `localhost.example.org` or
`localhost@example.org` count as remote.

What the beacon reads: your nodeos `get_info`, whether the producer API answers locally, whether a Metal
validator service is running, and free disk. What it sends (the dashboard is public, so it is kept minimal):
pass/fail for each check with a short verdict (e.g. "83 GB free", "running"), head/LIB, your account, a node
label you choose (default: its role; use `--node` to tell several servers of the same role apart), your Metal
node's public identity (NodeID, BLS public key, version, peers), and the pulse-cutover version. Not sent: private
keys, hostnames, file paths or config contents. If a ceremony step fails, only a short error class is sent (paths,
URLs and IP addresses stripped, and mission control redacts again); the full error stays in your local journal.
Mission control does see the IP address your reports come from; it uses it only for two reachability checks
against that address: port 9651, and whether your producer API answers from the internet (below).
</details>

**Producer API must not be public.** Anyone who can reach `/v1/producer/*` can `resume` a producer the ceremony
paused at H (and pause, greylist, take snapshots). Mission control checks this for you: it sends the read-only
`POST /v1/producer/paused` to your server's own IP on :8888 and :80 and to your bp.json endpoints that resolve to
that IP (never anywhere else, no redirects followed), at most every 10 minutes. The result is the
**Producer API private** setup check; the dashboard shows only pass/fail and a count, and the beacon logs the open
URLs locally. Fix, with producer and API on the same box: in your nginx server blocks add
`location ^~ /v1/producer { return 403; }`, and if nodeos also listens publicly on :8888, bind it to
`http-server-address = 127.0.0.1:8889` and let nginx serve :8888 with the same rule (then point the beacon's
`rpc_url` and `producer_api_url` at `http://127.0.0.1:8889`).

**`producer_api_url` must point at the producing nodeos itself**, never at a load balancer, a proxy that fans out, or
a replica. The agent pauses, resumes and reads the paused state through it; a read answered by another node can be
stale. A stale "producing" read is safe (the agent fails closed) but strands the ceremony; a pause or resume sent to
the wrong node does nothing to the producer.

### One box, several configs: `lock_dir` (rc.30)

A ceremony, a readiness drill (`pulse-cutover drill`) and a `loop` on the same producer exclude each other through a
per-producer lock and a drill work marker in `[ceremony] lock_dir` (default `/var/lib/pulse-cutover/locks`, else
`locks/` beside the journal directory), keyed on nodeos's canonical `snapshot.dir`. Nothing is written into nodeos's
snapshot directory. If the agent, a drill or a loop on one box run as different users, set the same absolute
`lock_dir` in every config, writable by all of them. Only "another process holds it" refuses an ARM (before
anything changes); a `lock_dir` the agent cannot use is a journaled warning. A ceremony refused at ARM undoes
nothing: it never resumes a producer it did not pause or reopens writes it did not close.

**XPR mainnet requires an explicit `lock_dir`** (rc.30 rounds 7–8): the default depends on which user runs, so a root
ceremony and a non-root drill could lock different directories. `install.sh` writes `lock_dir =
"/var/lib/pulse-cutover/locks"` into generated configs. A mainnet config without one is refused only where something
new would start (`await`, `loop`, a drill, and a fresh ARM); the beacon, `status`, `report`, `rollback`, `unhalt` and a
resumed cut load it with a warning. Elsewhere the default is journaled (`producer_lock_dir_default`) and shown by
`pulse-cutover status` and the beacon.

### If someone else pauses the producer (rc.30 round 7)

> **Operating rule: during a ceremony, never pause or resume the producer by hand. Let the agent do it** (or stop it
> with `./cutover.sh abort` and let `rollback` decide). Leap's producer API does not record who paused a producer, so
> an un-pause and a re-pause by hand between two of the agent's reads cannot be told apart from the agent's own pause,
> and a later rollback would resume the second one (risk A-21). The agent narrows this (round 14: whenever it sees the
> producer running while its own pause should hold, it gives that pause up and treats any later pause as someone
> else's), but cannot close it.


If you (or a hook, or a scheduler) pause the producer **after** the ceremony froze writes, the agent adopts that pause
for the cut: it journals it (`side_effect: source_pause` with `adopted: true`), never pauses it again and never
resumes it, and the cut carries on. If the ceremony then has to stop, it does **not** resume your pause and does
**not** reopen writes into a paused chain (round 8: writes reopen only when a fresh read shows the producer producing,
whoever paused it): it ends STRANDED (`writes_kept_frozen`) and pages `on_halt`. Release
it deliberately with `pulse-cutover rollback --config <file> --force-stranded --i-understand` (resumes the producer and
reopens writes, journaled as `external_pause_release`), or follow a LIVE fleet with `pulse-cutover join`. A producer
already paused by someone else **before** the freeze is refused at ARM, with nothing touched.

`rollback` exit codes: **0** rolled back (or already rolled back); **3** refused, nothing changed; **4** INCOMPLETE: a
step failed, or (round 9) the rollback could not reopen writes because the producer was paused or unreadable, so the
journal is now STRANDED with writes still frozen. Exit 4 never means "rolled back": check the producer by hand (who
paused it? is it producing?), then run `rollback` again. A forced release (`--force-stranded --i-understand`) is
journaled only after the rollback's own intent, so a crash between them leaves a pending rollback that `run` refuses
to continue and a re-run of `rollback` finishes.

Without an `on_abort` hook, a rollback reopens nothing itself, but it still reads the producer before it resumes or
seals: if the producer API is unreachable for longer than the agent's 30 s read retry window at that moment, the
rollback cannot tell who holds the pause and ends STRANDED (exit 4). This is intended (an unknown producer state is
never treated as "producing"). Recovery: restore the producer API, check the producer by hand, then run
`pulse-cutover rollback --config <file> --force-stranded --i-understand`.

**Never run an older agent version on a journal written by a newer one.** A newer agent may journal facts an older
one cannot read (ownership records, new states). From rc.30 the agent refuses a journal with a record kind or state
it does not know; upgrade, never downgrade, mid-ceremony, and roll back with the same (or a newer) version that ran
the cut.

**Stopping the agent (round 13).** `./cutover.sh abort` now sends SIGTERM and **waits** (default 90 s, set
`PULSE_CUTOVER_STOP_WAIT`; keep it above the agent's 30 s producer-read retry window) for the agent to exit before it runs `rollback`. The agent stops only at a safe point (never
in the middle of pausing or resuming the producer), journals `stopped_by_signal` and exits **6**; `pulse-cutover run`
resumes it, `rollback` rolls it back. Only if it has not exited after the wait does the script SIGKILL it, with a
warning: then the rollback may report a pause of unknown ownership and ask for `--force-stranded --i-understand` after
you check the producer. Do not pause or resume the producer by hand while a rollback runs: a rollback reopens writes
only after reading "producing" right before it does, and withholds the reopen (exit 4) if the producer was paused in
between (risk register A-20).
