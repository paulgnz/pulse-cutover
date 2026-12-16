//! Ceremony configuration: everything the agent needs to run unattended.
//!
//! The config file IS the (v1, single-node) ceremony manifest. In multi-BP
//! mode the `[ceremony]` block's contents are what the consortium declares by
//! msig on the source chain; the agent's trust model for each field is
//! documented inline.

use std::path::PathBuf;

use serde::Deserialize;

/// XPR Network MAINNET chain_id. Rehearsal-only overrides are refused for it, at config load and
/// again at ARM (when the chain_id is discovered rather than configured).
pub const XPR_MAINNET_CHAIN_ID: &str =
    "384da888112027f0321850a169f737c33e53b388aad48b5adace4bab97f437e0";

/// r30 round 7: why an XPR mainnet config without an explicit `[ceremony] lock_dir` is refused.
pub const MAINNET_LOCK_DIR_REQUIRED: &str = "an XPR MAINNET config must set [ceremony] lock_dir explicitly (an absolute \
    directory every pulse-cutover ceremony, drill and loop on this box shares, whatever user runs it): the default \
    depends on which user runs, and two processes using different defaults would not exclude each other";

/// True when `chain_id` is XPR mainnet (case-insensitive).
pub fn is_xpr_mainnet(chain_id: &str) -> bool {
    chain_id.trim().eq_ignore_ascii_case(XPR_MAINNET_CHAIN_ID)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub ceremony: Ceremony,
    pub source: Source,
    pub snapshot: Snapshot,
    pub target: Target,
    /// api mode only: how the public /v1 URL is swapped from nodeos to the
    /// PulseVM gateway, and how the swap is health-checked.
    #[serde(default)]
    pub flip: Option<Flip>,
    /// hyperion mode = api mode + this section: /v2 history continuity.
    /// hyperion-rs is stood up against the new chain's SHiP after IGNITED,
    /// hydration is gated on its /v2/health, and the FLIP stage additionally
    /// swaps the public /v2 to the federating history router (pre-cut rows
    /// keep coming from the legacy Hyperion, post-cut from hyperion-rs —
    /// "your endpoint keeps its memory").
    #[serde(default)]
    pub hyperion: Option<Hyperion>,
    /// The official (#61) import pipeline — required when
    /// `ceremony.import_backend = "upstream"`.
    #[serde(default)]
    pub upstream: Option<Upstream>,
    /// loop-harness settings (`pulse-cutover loop`).
    #[serde(default)]
    pub r#loop: Option<LoopCfg>,
    #[serde(default)]
    pub hooks: Hooks,
    /// Mission control reporting (`pulse-cutover beacon`): readiness checks and
    /// ceremony evidence posted to a central status board. Optional; the
    /// ceremony never depends on it.
    #[serde(default)]
    pub beacon: Option<Beacon>,
    /// Coordinated arming (`pulse-cutover await`) and the pre-ignite fleet gate.
    #[serde(default)]
    pub coordination: Option<Coordination>,
    /// SHADOW cutover (docs/DESIGN-shadow.md): the full ceremony on a private network from real mainnet
    /// state with the mainnet chain_id. Required with `ceremony.shadow = true`, refused without it.
    #[serde(default)]
    pub shadow: Option<crate::shadow::ShadowCfg>,
    /// Opt-in: cooperate with the upstream halt ceremony (PR #129; docs/HALT-CEREMONY.md). Producer mode,
    /// `schedule_at_h`, upstream backend only. Unset (the default): the ceremony runs exactly as without it.
    #[serde(default)]
    pub halt_ceremony: Option<HaltCeremony>,
    /// Producer identity of the target validators (docs/HALT-CEREMONY.md "Per-node producer identity"). Absent: the
    /// legacy shared identity (the chain config base's producer_name and producer_key, which must be the genesis key).
    /// New configs set it; `mode = "per-node"` is the default inside the section.
    #[serde(default)]
    pub producer_identity: Option<crate::identity::ProducerIdentity>,
    /// Append-only JSONL journal — the ceremony's evidence log and the
    /// resume-after-crash source of truth.
    pub journal_path: PathBuf,
    /// Poll interval against the source chain while waiting for H.
    #[serde(default = "default_poll_ms")]
    pub poll_ms: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Beacon {
    /// Mission control report endpoint, e.g. `https://control.example/api/report`.
    /// Empty + `--once` prints the report instead of sending it.
    #[serde(default)]
    pub url: String,
    /// This producer's account name as it appears in the producer schedule.
    pub producer: String,
    /// Network id as mission control knows it: "mainnet", "testnet", "rehearsal"…
    pub network: String,
    /// This machine's name on the board (default: its hostname). One producer usually runs several
    /// nodes (producer, API, history); each reports separately so a missing one is visible.
    #[serde(default)]
    pub node: Option<String>,
    /// What this node does for the producer: "producer", "api", "history", "seed" (default: "producer"
    /// in producer mode, otherwise "api").
    #[serde(default)]
    pub role: Option<String>,
    /// File holding this producer's bearer token (one line, mode 600). Never
    /// put the token itself in the config.
    #[serde(default)]
    pub token_file: Option<PathBuf>,
    #[serde(default = "default_beacon_interval")]
    pub interval_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Coordination {
    /// Mission control base URL (relays signed coordinator messages; trusts nothing itself).
    pub url: String,
    /// Network id, as in mission control's networks.json.
    pub network: String,
    /// ed25519 public keys (hex) whose signatures this node accepts. Empty = trust nobody.
    #[serde(default)]
    pub coordinator_keys: Vec<String>,
    /// false (default): a signed ARM also needs the local file `confirm-<event_id>` next to the journal.
    #[serde(default)]
    pub auto_arm: bool,
    /// Reject events whose H is fewer than this many blocks ahead of head.
    #[serde(default = "default_min_lead")]
    pub min_lead_blocks: u64,
    /// Before igniting, wait until this many producers (including this one) report VERIFIED with
    /// the same snapshot hash and fingerprints on mission control. 0 = no fleet gate.
    #[serde(default)]
    pub fleet_quorum: usize,
    #[serde(default = "default_fleet_timeout")]
    pub fleet_timeout_secs: u64,
    /// Set by `await` in the derived config: the event this ceremony belongs to (enables signed aborts).
    #[serde(default)]
    pub event_id: Option<String>,
    /// Set by `await` in the derived config (rc.29): sha256 of the accepted event's exact signed payload. Before
    /// chain creation and ignition the relay's answer counts as "no abort" only when it carries this signed event.
    #[serde(default)]
    pub event_hash: Option<String>,
    /// Set by `await` from the signed event: the servers that MUST agree before ignition.
    /// When non-empty the fleet gate counts only these members (matched by beacon
    /// `instance_id` when given, else by producer account), only with FRESH reports, and
    /// ignores everything else the relay says. Empty = legacy quorum-of-anyone gate.
    #[serde(default)]
    pub roster: Vec<RosterMember>,
    /// Max age of a roster member's beacon report for the fleet gate to count it.
    #[serde(default = "default_report_max_age")]
    pub report_max_age_secs: u64,
    /// rc.23, after ignition: a local liveness symptom (a block gap in the sustained-LIVE window, the
    /// head not past the cut by `quorum_timeout_secs`, a failing `post_ignite` / `on_live` hook) is
    /// waited out as DEGRADED instead of halting while a quorum of the event's roster reports the SAME
    /// target chain (common block after the cut, heads past it, still advancing). This bounds that wait:
    /// past it, or as soon as the fleet view stops showing that, the ceremony halts as before.
    #[serde(default = "default_degraded_patience")]
    pub degraded_patience_secs: u64,
    /// First retry delay for a failing post-ignition hook while degraded (doubles, at most 120 s).
    /// Hooks must be safe to re-run (they already are re-run on resume).
    #[serde(default = "default_degraded_retry")]
    pub degraded_retry_secs: u64,
    /// While degraded: the fleet's highest reported target head must move at least this often, or
    /// the fleet counts as stalled too (and the ceremony halts).
    #[serde(default = "default_fleet_stall")]
    pub fleet_stall_secs: u64,
    /// rc.31: stop waiting early (and never freeze) once the fleet's quorum is provably unreachable. OFF by default:
    /// with it off the ceremony waits for the fleet timeout exactly as rc.30 did. Set by `await` from the SIGNED event
    /// (`early_abort: true`) so the whole fleet runs one setting; a hand-written config must match on every member.
    #[serde(default)]
    pub early_abort: bool,
    /// rc.33: the all-producers gate (src/producer_gate.rs), written by `await` from the SIGNED event's `producer_gate`:
    /// every producer that could produce before the pause, the roster member running each one's agent, the bound
    /// schedule and the minimum agent version. With it, the agent checks the live schedule at ARM and, right before the
    /// freeze, the schedule again and every member's beacon report (ARMED for this event, lock on, lock probe green);
    /// any gap aborts before anything is frozen.
    #[serde(default)]
    pub producer_gate: Option<crate::producer_gate::ProducerGate>,
}

fn default_degraded_patience() -> u64 {
    900
}
fn default_degraded_retry() -> u64 {
    10
}
fn default_fleet_stall() -> u64 {
    300
}

#[derive(Debug, Clone, Deserialize, serde::Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RosterMember {
    pub producer: String,
    /// The beacon's persisted instance id (`beacon.instance`). Optional: without it any
    /// fresh report from that producer's servers counts.
    #[serde(default)]
    pub instance_id: Option<String>,
}

/// A roster must name each member once: a duplicate would let one report count twice toward
/// the quorum. Two entries for one producer are fine only with distinct instance ids.
pub fn check_roster(roster: &[RosterMember]) -> Result<(), String> {
    for (i, m) in roster.iter().enumerate() {
        for other in &roster[i + 1..] {
            // Same producer twice is a duplicate unless BOTH name distinct instances.
            let dup = m.producer == other.producer
                && match (&m.instance_id, &other.instance_id) {
                    (Some(a), Some(b)) => a == b,
                    _ => true,
                };
            if dup {
                return Err(format!(
                    "roster lists {} more than once (each member may count once toward the quorum)",
                    m.producer
                ));
            }
        }
    }
    Ok(())
}

fn default_report_max_age() -> u64 {
    60
}

fn default_min_lead() -> u64 {
    120
}
/// rc.32 (F4): 900 s. The gate starts when THIS node verifies, so it must outlast the slowest roster member's verify
/// lag behind it: in the 8-BP rehearsal (fleet-step3) the slowest box verified 5 m 31 s after the fastest, and run
/// s1b aborted the whole fleet at the old 300 s default. Set it from the drills (`drill_fleet_timeout_warning`).
fn default_fleet_timeout() -> u64 {
    900
}

fn default_beacon_interval() -> u64 {
    5
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ceremony {
    /// What this config file is FOR:
    /// - "ceremony" (default): a real ceremony config; `run`/`loop`/`await` accept it.
    /// - "readiness": a beacon-only config (what `beacon-install.sh` writes). `beacon`,
    ///   `doctor` and `status` work; every ceremony-mutating command (`run`, `loop`,
    ///   `await`) REFUSES it before touching anything. Ceremony-only validation (flip
    ///   section, stop_cmd, H) is skipped, so a readiness file never needs placeholders
    ///   that could accidentally drive a cut.
    #[serde(default)]
    pub profile: Profile,
    /// Who this agent is in the ceremony:
    /// - "producer": the node PRODUCES the source chain — freeze = stop
    ///   writes, pause production (order per R1/R2). The rehearsed v1 path.
    /// - "api": the node is an API provider — it does not produce and cannot
    ///   freeze the chain; it observes the (declared or simulated) freeze,
    ///   snapshots via its own producer_api (read-only create_snapshot works
    ///   on non-producers), and the user-visible commitment is the /v1 URL
    ///   flip (state FLIPPED). The source nodeos keeps serving reads until
    ///   AFTER the flip is healthy — reads never gap — and is stopped via
    ///   `source.stop_cmd` only then.
    #[serde(default)]
    pub mode: Mode,
    /// Freeze height H: the agent freezes as soon as head >= H (producer
    /// mode) or LIB >= H (api mode — snapshot at finality, R1). 0 = derive
    /// from `freeze_margin` at ARM time (journaled as `resolved_h`).
    #[serde(default)]
    pub freeze_height: u64,
    /// If `freeze_height = 0`: H := (source LIB at ARM) + freeze_margin.
    /// This is the loop-harness / simulated-freeze mode of declaring H; in a
    /// real ceremony H is exact because the BPs freeze at it — api mode
    /// trusts the declared H either way.
    #[serde(default)]
    pub freeze_margin: Option<u64>,
    /// Rehearsal/loop only: allow `freeze_height = 0` + `freeze_margin` to DERIVE H at ARM
    /// (H := LIB-at-ARM + margin). Without this explicit opt-in a config with no H is
    /// rejected: a real ceremony's H comes from the signed coordinator event (`await`
    /// writes it into the derived config) or is typed in, never guessed.
    #[serde(default)]
    pub derive_h_at_arm: bool,
    /// Rehearsal only: accept a cut that is NOT exactly H (pause_at_h landing at H+1 on a
    /// single-producer stand-in). Default false: every mode must snapshot exactly H, and a
    /// snapshot at any other height aborts. `simulate_freeze` implies this (a live chain that
    /// will not stop cannot be cut at an exact height by an API node) and is journaled as such.
    #[serde(default)]
    pub allow_inexact_cut: bool,
    /// api mode against a LIVE source chain that will NOT actually freeze
    /// (rehearsals on the real testnet): when LIB >= H the agent PROCEEDS as
    /// if frozen — the snapshot lands at ~finality near H and the journal
    /// records the actual cut block. In a real event the BPs stop at H and
    /// this flag is false (the observed head simply stops moving at H).
    #[serde(default)]
    pub simulate_freeze: bool,
    /// Expected source chain_id (hex). Everything downstream — snapshot,
    /// import, target chain — must present exactly this id. Optional only so
    /// a rehearsal against a freshly booted dev chain can discover it at ARM
    /// time (it is then journaled and enforced from there on).
    #[serde(default)]
    pub chain_id: Option<String>,
    /// Import-time CPU unit conversion (metering points per source µs). FORK BACKEND ONLY:
    /// part of the migrated chain's identity there (the staged PulseVM chain config MUST carry
    /// the same value, and fingerprint goldens are only comparable across nodes using the same
    /// value). With `import_backend = "upstream"` it changes nothing on the target (PulseVM
    /// v1.0.0 has no such setting; the #61 checkpoint carries the source's CPU limits as they
    /// are): a non-default value only warns (at load and at ARM). It is still compared with a
    /// coordinator event that carries `import_cpu_scale` (that field is part of the signed
    /// payload), and it scales the fork_audit fingerprints.
    #[serde(default = "default_cpu_scale")]
    pub import_cpu_scale: u64,
    /// How writes stop at H (see docs/DESIGN.md, review finding R1):
    /// - "pause_at_h": poll head, pause the producer the moment head >= H.
    ///   Single-producer rehearsal mode; cut height may land a block or two
    ///   past H, and finality of the cut block is by quiescence, not DPoS LIB.
    /// - "schedule_at_h": production continues (writes already frozen at the
    ///   API edge) and the snapshot is pinned to exactly H once H is
    ///   irreversible; pause happens after the snapshot lands. Multi-BP mode.
    #[serde(default)]
    pub freeze_strategy: FreezeStrategy,
    /// After pausing, require this many consecutive polls with an unchanged
    /// head before trusting the cut height (quiescence window — catches a
    /// producer that did not actually stop, or late blocks arriving on p2p).
    #[serde(default = "default_quiescence_polls")]
    pub quiescence_polls: u32,
    /// Upper bound on the quiescence wait. A producer that keeps producing after
    /// the pause (pause ignored, another producer still on our schedule, a
    /// replica still syncing) would otherwise hold the ceremony in FROZEN, with
    /// writes closed, forever. On expiry the ceremony aborts (before ignition:
    /// the on_abort hook reopens writes on the old chain). Must be > 0.
    #[serde(default = "default_quiescence_timeout")]
    pub quiescence_timeout_secs: u64,
    /// `schedule_at_h` only: freeze writes this many blocks BEFORE H. The
    /// cut stays exactly H; the lead lets transactions already accepted at
    /// an API edge or in flight on p2p land at or before H instead of in
    /// H+1.. (where the burn-off audit would abort the ceremony — observed
    /// in the 5-producer rehearsal: freezing at head >= H left 3 in-flight
    /// transfers in H+1 on every producer). 24 blocks = 12s at 0.5s blocks.
    #[serde(default = "default_freeze_lead_blocks")]
    pub freeze_lead_blocks: u64,
    /// rc.32 (F1, producer mode): close this producer's own transaction admission at the freeze, not just the API
    /// edge. The agent sets nodeos' SUBJECTIVE actor whitelist (`/v1/producer/set_whitelist_blacklist`) to
    /// [`ADMISSION_LOCK_SENTINEL`], a 13-character name no account can ever have (native `newaccount` refuses names
    /// over 12 characters). Every input or deferred transaction has at least one authorizing actor, so from then on
    /// every transaction this nodeos executes for a block it builds (or speculatively, for its API and p2p) fails
    /// with `actor_whitelist_exception`: it is dropped from the unapplied queue (whatever its expiry), never relayed,
    /// and a deferred one stays scheduled (a subjective failure). `onblock` is implicit and not subject to the list,
    /// and validation of other producers' blocks never applies it, so consensus is unchanged. The original list is
    /// journaled first and restored when a rollback reopens writes. The fleet-wide guarantee needs every producer
    /// that produces between the freeze and the pause to run it (docs/DESIGN.md R2); the burn-off audit stays the
    /// backstop. Default true; false is a rehearsal-only escape (a production-profile problem in producer mode).
    #[serde(default = "default_true")]
    pub admission_lock: bool,
    /// Which import stack turns the cut snapshot into PulseVM state:
    /// - "fork": our arena-snapshot-import branch reads the Leap `.bin`
    ///   directly and the target chain boots via `snapshot_path`. This is
    ///   the interim/bridge implementation, and it stays the DEFAULT only
    ///   until MetalBlockchain/pulsevm#61 merges — once the official path
    ///   ships, the default flips to "upstream" and the fork path retires.
    /// - "upstream": the core team's official migration path (#61):
    ///   export.sh replays the `.bin` through a pinned Leap into a SHiP
    ///   full-state log, `xpr_import_check` hydrates it into an Arena
    ///   checkpoint, and verification uses upstream's OWN tools
    ///   (`xpr_19_table_compare` + `xpr_state_fingerprint`). Requires the
    ///   `[upstream]` section. Ignition from the checkpoint needs
    ///   `upstream.genesis_base` + `target.create_chain_cmd` (without them the
    ///   ceremony is verify-only and stops after VERIFIED); it is refused for
    ///   XPR mainnet while `upstream::ignite_pending_reasons()` is non-empty.
    #[serde(default)]
    pub import_backend: ImportBackend,
    /// REHEARSAL ONLY (default false). With the upstream backend the target signs with metalgo's
    /// blockchain id, not the source chain_id (PulseVM v1.0.0 does not pin it). When true, the
    /// post-ignition chain_id check accepts a target chain_id that differs from the source's and
    /// journals both; when false (the default) a different target chain_id HALTS the ceremony.
    /// Refused at config load for XPR mainnet, and at ARM if the source turns out to be mainnet.
    /// Shown by `status`, failed as the `rehearsal_overrides` beacon setup check, and on
    /// mission control.
    #[serde(default)]
    pub rehearsal_allow_chain_id_change: bool,
    /// rc.33 (decision 2026-10-19: the XPR→PulseVM cutover uses a NEW chain_id): the chain_id the target chain must
    /// have, written by `await` from the SIGNED event's `target_chain_id` (bound into the event hash). When set, the
    /// target this agent creates or joins must have exactly this id (otherwise the ceremony aborts before ignition
    /// completes, or halts after it), and the flip waits for it. XPR mainnet requires it at ARM, and it must differ
    /// from the source chain_id there. Unset (rehearsals, other chains): the target must keep the source chain_id
    /// unless `rehearsal_allow_chain_id_change`. 64 hex characters.
    #[serde(default)]
    pub target_chain_id: Option<String>,
    /// REHEARSAL ceremony (default false). Without it every ceremony config must pass the
    /// PRODUCTION PROFILE (`Config::production_problems`): exact cut, real freeze, lineage check,
    /// the required hooks, a sustained LIVE window, the post-LIVE watch and probe, a state
    /// comparison, no rehearsal override. With it those relaxations are allowed but the config is
    /// marked as a rehearsal everywhere (journal, `status`, beacon, mission control), and it is
    /// refused for XPR mainnet (at load and at ARM).
    #[serde(default)]
    pub rehearsal: bool,
    /// SHADOW cutover (default false; docs/DESIGN-shadow.md): the full ceremony on a PRIVATE Metal network
    /// from real mainnet state, mainnet chain_id kept. Needs a complete `[shadow]` section; verified against
    /// the target network id and the source's producer schedule at ARM and before the freeze. Shown as
    /// SHADOW on the journal, `status`, the beacon and mission control; never a real cut.
    #[serde(default)]
    pub shadow: bool,
    /// r30 round 6: the directory for the per-producer lock and drill work markers that keep a ceremony, a readiness
    /// drill and a `loop` on the same producer apart, whatever journal directory each uses. Absolute. Every agent,
    /// drill and loop on one box must share it. Default: `/var/lib/pulse-cutover/locks` when it is (or can be made)
    /// writable, else `<journal dir>/../locks`. Nothing is ever written into nodeos's `snapshot.dir`.
    #[serde(default)]
    pub lock_dir: Option<std::path::PathBuf>,
    /// Where the agent writes the history boundary file for the federating router in producer mode
    /// (or api mode without `[hyperion]`), once the target is verified at the cut and before LIVE.
    /// `[hyperion] boundary_path` does the same in hyperion mode.
    #[serde(default)]
    pub boundary_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    #[default]
    Ceremony,
    Readiness,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ImportBackend {
    #[default]
    Fork,
    Upstream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FreezeStrategy {
    #[default]
    PauseAtH,
    ScheduleAtH,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Producer,
    Api,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// nodeos chain API (get_info / get_block).
    pub rpc_url: String,
    /// nodeos producer_api (pause / paused / create_snapshot /
    /// schedule_snapshot). MUST NOT be publicly reachable — it can stop the
    /// chain. The agent talks to it over localhost.
    pub producer_api_url: String,
    /// Timeout for the create_snapshot call itself (a mainnet-scale snapshot
    /// takes minutes to write; Leap also defers the write until the block is
    /// final).
    #[serde(default = "default_snapshot_timeout")]
    pub snapshot_timeout_secs: u64,
    /// rc.32 (fleet run r3): how long a source RPC (get_info, block reads, the producer-paused read, the admission
    /// lock's whitelist read and set) is retried on a TRANSIENT error (connection refused or reset, timeout, HTTP 5xx)
    /// from the freeze to the pause and through the snapshot wait, with backoff, before the ceremony takes the abort
    /// path. A nodeos restart in that window used to kill the agent. Must be > 0 and < `snapshot_timeout_secs`.
    /// Unset: 180 s, capped at half of `snapshot_timeout_secs`.
    #[serde(default)]
    pub rpc_retry_secs: Option<u64>,
    /// api mode: the operator's own stop script for the source nodeos
    /// (arbitrary command — `./stop.sh`, `docker stop nodeos`, `systemctl
    /// stop nodeos`, …). Runs ONLY after FLIPPED health-checks green: the
    /// nodeos must outlive the flip so reads never gap.
    #[serde(default)]
    pub stop_cmd: Option<String>,
    /// api mode, optional: how to bring the source nodeos BACK if the
    /// ceremony aborts after stop_cmd already ran (defense in depth; the
    /// only abort left after stop is a post-stop public health failure).
    #[serde(default)]
    pub start_cmd: Option<String>,
    /// producer mode, optional: runs immediately after the producer pause,
    /// before the quiescence window. In a REAL multi-BP ceremony every
    /// producer pauses, so no new blocks arrive and quiescence passes on its
    /// own. A single-node stand-in rehearsing the producer ceremony against
    /// a live-syncing replica must emulate "everyone paused" by also
    /// severing p2p — this hook is where that happens. Journaled; a failure
    /// aborts (an un-quiesced head would otherwise poison the cut pin).
    #[serde(default)]
    pub quiesce_cmd: Option<String>,
}

/// api mode: the /v1 URL swap. `cmd` performs the swap (e.g. rewrite the
/// nginx upstream + reload); the agent then polls `public_url` until it
/// serves the TARGET chain. The chain_id is checked at ignition (the event's
/// pinned target_chain_id); the flip's discriminator is head agreement with the
/// target RPC within `head_tolerance` blocks, `health_polls` consecutive times.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Flip {
    pub cmd: String,
    /// The PUBLIC endpoint clients actually use (through nginx), e.g.
    /// "http://<public-ip>" — the agent appends /v1/chain/get_info.
    pub public_url: String,
    /// Optional revert command (swap nginx back to nodeos) run on abort if
    /// the flip already happened.
    #[serde(default)]
    pub revert_cmd: Option<String>,
    #[serde(default = "default_health_polls")]
    pub health_polls: u32,
    #[serde(default = "default_head_tolerance")]
    pub head_tolerance: u64,
    #[serde(default = "default_flip_timeout")]
    pub health_timeout_secs: u64,
}

/// `pulse-cutover loop`: run the ceremony N times against resettable source
/// and target, aggregating per-run metrics. Requires `freeze_margin` (H is
/// re-derived per run) and a `reset_cmd` that returns both sides to a
/// pre-ARM state (fresh target chain dir, staged snapshot removed — R12).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoopCfg {
    /// Shell command that resets the world for the next iteration.
    pub reset_cmd: String,
    /// Seconds to wait after reset before ARMing (services settling).
    #[serde(default)]
    pub settle_secs: u64,
    /// Where per-run metrics JSONL lines are appended.
    pub metrics_path: PathBuf,
    /// r30 round 6: allow `reset_cmd` while the source does not answer (a reset that must start a stopped node).
    /// Default false: an unreachable source refuses the reset (its identity cannot be checked). Refused for any
    /// config whose pinned chain_id is XPR mainnet (including shadows).
    #[serde(default)]
    pub reset_when_source_down: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    /// Where the verified snapshot must land: the exact `snapshot_path` the
    /// staged PulseVM chain config declares. The agent copies (never moves —
    /// the original stays for forensics) the nodeos-produced file here after
    /// verification.
    pub staged_path: PathBuf,
    /// nodeos reports the snapshot path in ITS filesystem namespace; when
    /// nodeos runs in a container these two fields remap the reported prefix
    /// to the host path the agent actually reads. Identity when unset.
    #[serde(default)]
    pub path_map_from: Option<String>,
    #[serde(default)]
    pub path_map_to: Option<String>,
    /// Strict file-level golden: sha256 of the snapshot. Only comparable
    /// across nodes running the ceremony-pinned nodeos version (finding R3);
    /// the binding cross-node check is the fingerprints.
    #[serde(default)]
    pub expected_sha256: Option<String>,
    /// Golden 19-table fingerprint file to verify against (multi-BP mode:
    /// pre-published; format = golden_import_roots.txt).
    #[serde(default)]
    pub golden_roots: Option<PathBuf>,
    /// Rehearsal / first-node mode: CAPTURE the fingerprints to this path
    /// (with full provenance header) instead of comparing against a
    /// pre-published set. Mutually exclusive with `golden_roots`.
    #[serde(default)]
    pub capture_roots: Option<PathBuf>,
    /// Advisory stubbed-intrinsic preflight: a pre-staged/rehearsal snapshot
    /// (NOT the ceremony's own cut — that one is scanned automatically after
    /// verification) to run `scan-contracts` against at ARM time, so the
    /// at-risk contract table is in the journal before anything freezes.
    /// Never a gate: unserved imports are journaled and the ceremony
    /// continues (referenced != reachable).
    #[serde(default)]
    pub prescan_path: Option<PathBuf>,
    /// Host directory where nodeos writes its snapshots (`schedule_at_h`
    /// only): the scheduled snapshot lands here as
    /// `snapshot-<block_id_at_H>.bin` once H is irreversible, and the agent
    /// picks it up by that exact name — the schedule pins the cut to H, the
    /// filename pins it to H's block id.
    #[serde(default)]
    pub dir: Option<PathBuf>,
    /// Upstream alignment (MetalBlockchain/pulsevm#61): optional path to an
    /// `xpr_state_fingerprint`-compatible binary — upstream's canonical
    /// verification tool (whole-state root + per-table SHA-256 report). When
    /// set and the binary exists, it runs at verify time ALONGSIDE (never
    /// replacing) the 19-table fingerprint check, and its report is journaled
    /// next to ours. When unset — or set but absent on this box — the step is
    /// a journaled no-op: #61 is not merged yet, so absence is the normal
    /// case. Advisory, never a gate; once the tool ships upstream it becomes
    /// the preferred cross-implementation check.
    #[serde(default)]
    pub upstream_fingerprint_bin: Option<PathBuf>,
    /// Arguments for the upstream fingerprint binary. `{snapshot}` expands to
    /// the verified snapshot file, `{staged}` to `staged_path`. Defaults to
    /// `["{snapshot}"]`; set explicitly to match the merged tool's final CLI
    /// (currently `<checkpoint> <arena-directory>` on the #61 branch).
    #[serde(default)]
    pub upstream_fingerprint_args: Option<Vec<String>>,
}

/// The official import pipeline from MetalBlockchain/pulsevm#61 (unmerged;
/// fetch `pull/61/head` and `cargo build --release --examples -p
/// pulsevm_database` for the tools). The ceremony drives it for the
/// SNAPSHOTTED -> VERIFIED stages when `ceremony.import_backend = "upstream"`:
///
///   export_cmd (export.sh: pinned Leap replays the cut `.bin` into a SHiP
///   chain_state_history.log) -> import_bin (xpr_import_check: SHiP ->
///   Arena checkpoint + manifest) -> compare_bin (xpr_19_table_compare:
///   wire-level nodeos-vs-Arena 19-table comparison, THE verification gate)
///   plus fingerprint_bin (xpr_state_fingerprint: whole-state root, journaled,
///   golden-comparable across nodes).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upstream {
    /// Scratch root for export/import artifacts. The agent creates
    /// `export-<cut_height>/` (the export.sh work dir lands under it),
    /// `checkpoint-<cut_height>.bin`, and per-tool arena directories here.
    pub work_dir: PathBuf,
    /// Runs the official export.sh flow against the cut snapshot.
    /// Placeholders: `{snapshot}` = host path of the cut `.bin`,
    /// `{export_dir}` = a fresh directory the agent names (the command may
    /// nest export.sh's own `--work-dir` under it — the agent finds
    /// `chain_state_history.log` and `manifest.env` anywhere below).
    /// Typical (dockerized Leap, the validated shape):
    ///   docker run --rm -v <work_dir>:/w nodeos:5.0.3 bash /w/export.sh
    ///     --nodeos /usr/local/bin/nodeos --snapshot /w/<cut>.bin
    ///     --work-dir /w/export-<h>/work --chain-state-db-size-mb 4096
    /// (export.sh's `rg` calls need the rg->grep patch on images without
    /// ripgrep — see README "Import backends".)
    pub export_cmd: String,
    /// READINESS DRILL only (r30 round 4; the ceremony ignores it): the Leap 5.0.3 sidecar image the drill runs the
    /// export in, ideally pinned by digest (`name@sha256:…`). A drill never runs `export_cmd` (it is shell): it runs
    /// a fixed `docker run --rm --network none` argument vector with the snapshot, this image and
    /// `export_tools_dir` mounted read-only (src/upstream.rs `drill_export_argv`).
    #[serde(default)]
    pub export_image: Option<String>,
    /// READINESS DRILL only: the absolute directory holding the official `export.sh` (a plain file, not a link),
    /// mounted read-only at /xce.
    #[serde(default)]
    pub export_tools_dir: Option<PathBuf>,
    /// READINESS DRILL only: export.sh `--chain-state-db-size-mb` (12288 for XPR mainnet state).
    #[serde(default)]
    pub chain_state_db_size_mb: Option<u64>,
    /// READINESS DRILL only (r30 round 5): the docker CLI the drill runs, by absolute path (a plain native
    /// executable, pinned by `docker_bin_sha256`). A drill never looks `docker` up through PATH and runs it with a
    /// cleared environment, so no `DOCKER_*` variable can pick another binary or daemon.
    #[serde(default)]
    pub docker_bin: Option<PathBuf>,
    /// READINESS DRILL only: sha256 of `docker_bin`, checked at config time and again right before every run.
    #[serde(default)]
    pub docker_bin_sha256: Option<String>,
    /// READINESS DRILL only: the LOCAL docker daemon socket the drill talks to (`--host unix://<this>`); default
    /// `/var/run/docker.sock`. Must be an absolute path to a unix socket (not a link).
    #[serde(default)]
    pub docker_socket: Option<PathBuf>,
    /// READINESS DRILL only: sha256 of `import_bin` (a drill runs a tool only when its content matches its pin).
    #[serde(default)]
    pub import_bin_sha256: Option<String>,
    /// READINESS DRILL only: sha256 of `compare_bin`.
    #[serde(default)]
    pub compare_bin_sha256: Option<String>,
    /// READINESS DRILL only: sha256 of `fingerprint_bin`.
    #[serde(default)]
    pub fingerprint_bin_sha256: Option<String>,
    /// xpr_import_check binary: `<chain_state_history.log> <arena-dir>
    /// [checkpoint]` — writes the Arena checkpoint + `.manifest.json`.
    pub import_bin: PathBuf,
    /// xpr_state_fingerprint binary: `<checkpoint> <arena-dir>` — prints
    /// `revision` / `state_root` / per-table sha256 lines (journaled; the
    /// cross-node golden once multiple operators run the same cut).
    pub fingerprint_bin: PathBuf,
    /// xpr_19_table_compare binary: `<log> <checkpoint> <arena-dir>
    /// <chain-id-hex> [report.json]`. When set this is a hard gate: a
    /// non-zero exit (any table mismatch between nodeos's SHiP snapshot and
    /// Arena's re-serialization) fails verification.
    #[serde(default)]
    pub compare_bin: Option<PathBuf>,
    /// Multi-node mode: the published golden `state_root` this node must
    /// reproduce (from another operator's journal / the coordinator).
    #[serde(default)]
    pub golden_state_root: Option<String>,
    /// Dev/audit only, default OFF: additionally run our fork importer's
    /// dual-arena 19-table fingerprint over the same cut `.bin` and journal
    /// it. This is a release-validation tool, not an operator step, and it
    /// is NEVER a gate — the one-time published cross-check against #61
    /// already established equivalence; the ceremony verifies with the
    /// official tools above.
    #[serde(default)]
    pub fork_audit: bool,
    /// REHEARSAL ONLY (default empty). Table names that `xpr_19_table_compare` may report as
    /// differing without failing verification — for known upstream regressions such as v1.0.0's
    /// `contract_index_double` / `global_property` (crates/pulsevm_chaindb/src/history.rs).
    /// The compare still runs and its full output is journaled; it passes only if EVERY failing
    /// table it names is listed here (exact names parsed from its output), and any other failing
    /// table (or a failure that names no table) still aborts. Refused for XPR mainnet.
    #[serde(default)]
    pub rehearsal_allow_compare_mismatch: Vec<String>,
    /// rc.27: the PulseVM protocol upgrade schedule for the NEW chain (the coordinator's file, the same
    /// on every validator; PulseVM `docs/protocol-features.md`: `{"protocol_upgrades": [{"protocol_version",
    /// "activation_height"}]}`). Validated with PulseVM's rules, installed as `<chain_config_dir>/<blockchain
    /// id>/upgrade.json`, its canonical hash compared at the fleet gate and against the target's `getInfo`.
    /// Unset = the empty schedule (protocol version 1 forever), which has a hash too.
    #[serde(default)]
    pub protocol_upgrades_file: Option<PathBuf>,
    /// rc.27: no scheduled activation may fall within this many blocks after the cut height H (an
    /// activation right at the cut would switch consensus rules while the fleet is still igniting).
    #[serde(default = "default_protocol_upgrade_margin")]
    pub protocol_upgrade_margin_blocks: u64,
    /// Ignition from the checkpoint: the operator's base migration genesis (JSON object with
    /// `initial_timestamp`, `initial_key`, `initial_configuration`; the coordinator's file, the
    /// same on every validator). The agent writes `migration-genesis-<h>.json` = this +
    /// `migration_checkpoint_sha256` of the verified checkpoint. Unset = verify-only: the
    /// ceremony stops (ABORTED, source resumed) after VERIFIED.
    #[serde(default)]
    pub genesis_base: Option<PathBuf>,
    /// Ignition: the operator's base PulseVM chain config (JSON object, e.g. `system_account`,
    /// `native_system_contract`, `producer_name`). The agent writes `chain-config-<h>.json` =
    /// this + `migration_checkpoint` (the checkpoint path) + `migration_manifest` (the boot
    /// manifest it built). Default: an empty object.
    #[serde(default)]
    pub chain_config_base: Option<PathBuf>,
    /// Where to fetch the FULL cut block (all transaction receipts) for the boot manifest's
    /// anchor: a nodeos `/v1` base URL of the SOURCE chain. Default: `source.rpc_url`. Any
    /// endpoint is safe to use — the agent packs the block itself and requires its computed id
    /// to equal the pinned cut block id. Useful when the local source nodeos started from a
    /// snapshot and has no blocks at or before the cut.
    #[serde(default)]
    pub source_block_rpc_url: Option<String>,
}

/// The upstream halt ceremony (PR #129), opt-in (docs/HALT-CEREMONY.md). The producers' voters (one per producer,
/// upstream's `xpr_cutover_voter`) pause every producer at an agreed stop height P > H and sign a confirmation over
/// P's block id and the checkpoint; the target refuses to boot without that proof in its manifest. With this section
/// the agent keeps its admission lock and edge freeze from H − `freeze_lead_blocks`, snapshots exactly H as before,
/// and then, instead of pausing the producer itself, waits for the voter's pause at P; it converts with
/// `--leap-snapshot`, pins its own checkpoint in the chain config, feeds its voter, and builds the boot manifest with
/// the halt pair before ignition.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HaltCeremony {
    /// The agreed stop height P. Written by `await` from the SIGNED event's `stop_height` (bound into the event hash).
    /// 0 = not known yet (an `await` base config); `run` refuses 0.
    #[serde(default)]
    pub stop_height: u64,
    /// The declaration digest (64 hex) the producers vote on, written by `await` from the SIGNED event's
    /// `declaration_digest`. It binds the source chain, H, the frozen schedule and the ceremony contract account; the
    /// declaration check before the freeze and every counted confirmation must carry exactly it. `run` refuses none.
    #[serde(default)]
    pub declaration_digest: Option<String>,
    /// The frozen schedule's version the declaration names, from the SIGNED event's `schedule_version`. Required by
    /// `run` when `ceremony_contract` is set (the contract row must carry it).
    #[serde(default)]
    pub schedule_version: Option<u64>,
    /// The published hash of the source's active producer schedule (64 hex; upstream `pack_schedule_hash`, what
    /// `xpr_snapshot_schedule <snapshot>` prints), from the SIGNED event's `schedule_sha256`. Every host pins the same
    /// value before H: the agent checks its node's live active schedule against it at ARM and again right before the
    /// freeze (a changed schedule aborts with nothing frozen), passes it to the converter (`--schedule-sha256`) and
    /// writes it into the migration genesis (`migration_schedule_sha256`). `run` refuses none.
    #[serde(default)]
    pub schedule_sha256: Option<String>,
    /// P − H must be at least this many blocks (and at most 4096, the upstream gate's limit). Set it from the measured
    /// finality lag: P − H >= 2 × (head − LIB) + 12, or the snapshot of H never finalizes. Default 12.
    #[serde(default = "default_min_stop_window")]
    pub min_stop_window_blocks: u64,
    /// After the H snapshot lands: how long to wait for the local head to reach P with the producer paused by its
    /// voter and the head still. Past it the ceremony aborts (docs/HALT-CEREMONY.md, abort path). Default 1800.
    #[serde(default = "default_halt_pause_timeout")]
    pub pause_timeout_secs: u64,
    /// The voter's pause counts only once the head has been still for at least this long (as well as
    /// `ceremony.quiescence_polls` polls; the poll count is raised to cover it). Default: one full schedule round,
    /// `committee_size` x 12 blocks x 500 ms (126 s for 21 producers): only then has every scheduled producer had its
    /// slot and shown it stopped. Shorter is a production-profile problem.
    #[serde(default)]
    pub quiescence_min_ms: Option<u64>,
    /// The ceremony contract account (upstream `contracts/cutover`). Right before the freeze the agent reads its
    /// `ceremony` singleton and refuses to lock unless the declaration for H is FINALIZED: the lock refuses every
    /// transaction, the remaining declaration votes included, and the voters pause only after a finalized declaration.
    /// Unset = no check (a production-profile problem; the memo vehicle is rehearsal-only upstream).
    #[serde(default)]
    pub ceremony_contract: Option<String>,
    /// Where `pulse-cutover halt-capture` writes H's block and header state and the pairs H+1..P
    /// (`block-<n>.json`, `block-<n>.state.json`). The manifest step requires a complete capture.
    pub capture_dir: PathBuf,
    /// The voter's JSON config file. After VERIFIED the agent writes its OWN checkpoint sha256 and migration genesis
    /// path into `confirmation.checkpoint_sha256` / `confirmation.migration_genesis` (journaled, idempotent). Unset =
    /// configure the voter by hand (a production-profile problem).
    #[serde(default)]
    pub voter_config: Option<PathBuf>,
    /// Restarts the voter after its config changed (e.g. `systemctl restart xpr-cutover-voter`). Needs `voter_config`.
    /// Required by the production profile; without it `voter_manual_restart` must be set.
    #[serde(default)]
    pub voter_restart_cmd: Option<String>,
    /// The operator restarts the voter by hand after each config write (no `voter_restart_cmd`): the agent then waits
    /// for `voter_check_cmd` to pass before it records the feed as done. Default false.
    #[serde(default)]
    pub voter_manual_restart: bool,
    /// Exits 0 once the voter runs with the values just written (e.g. the unit is active and started after the config
    /// file changed). Polled after every voter restart until `voter_check_timeout_secs`; a failure stops the ceremony
    /// (before chain creation: STRANDED; after it: HALTED). Placeholders: {voter_config}, {checkpoint_sha256},
    /// {migration_genesis}, {platform_chain_id}, {phase} (`checkpoint` after the first feed, `platform` after the
    /// second). Required by the production profile and by `voter_manual_restart`. After the second feed the agent also
    /// waits for the voter's `confirmation.out_file` to hold its confirmation (running is not signing).
    #[serde(default)]
    pub voter_check_cmd: Option<String>,
    #[serde(default = "default_voter_check_timeout")]
    pub voter_check_timeout_secs: u64,
    /// Stops this producer's voter (e.g. `systemctl stop xpr-cutover-voter`). Run first on every abort: a voter left
    /// running pauses its producer at P once the declaration finalizes, with no ceremony behind it. Required by the
    /// production profile.
    #[serde(default)]
    pub voter_stop_cmd: Option<String>,
    /// Optional: exits 0 only when the voter is stopped; run after `voter_stop_cmd`.
    #[serde(default)]
    pub voter_stopped_cmd: Option<String>,
    /// `halt-capture`: the capture is complete once every pair H..P is captured and linked, the producer reports paused,
    /// and block P's id has stayed the same for this many polls. Default 10.
    #[serde(default = "default_capture_stable_polls")]
    pub capture_stable_polls: u32,
    /// `halt-capture`: how long it sleeps between passes when a pass fetched nothing (a pass that fetched pairs is
    /// followed at once by another). Each header state is served only while its block is reversible: with one producer
    /// LIB trails the head by about one block, so a block's header state lives for about 500 ms. Default 100.
    #[serde(default = "default_capture_poll_ms")]
    pub capture_poll_ms: u64,
    /// The stop-window check samples the source's finality lag (head − LIB) on every head read from ARM until the
    /// freeze and applies the upstream voter's rule to the LARGEST sample over at least this window (the lag varies
    /// across a producer round, and the voter samples once). Default: one schedule round (`quiescence_min_ms`'s
    /// default). The freeze is refused when fewer milliseconds of samples exist (ARM at least this long before it).
    #[serde(default)]
    pub lag_window_ms: Option<u64>,
    /// Added to the largest sampled lag before the rule (P − H >= 2 × (lag + margin) + 12). Default 2.
    #[serde(default = "default_lag_margin_blocks")]
    pub lag_margin_blocks: u64,
    /// File-drop source of the collected confirmations: a directory of single-signature confirmation files (each
    /// producer's voter `out_file`) or one merged file. The manifest step merges them (`halt-confirmations` does the
    /// same by hand). A network coordinator source is not implemented.
    pub confirmations_dir: PathBuf,
    /// The frozen active schedule's size: the quorum is strictly more than two thirds of it (15 of 21). Default 21.
    #[serde(default = "default_committee_size")]
    pub committee_size: usize,
    /// How long the manifest step waits (after chain creation) for a quorum of confirmations before it halts. Default
    /// 1800.
    #[serde(default = "default_confirmations_timeout")]
    pub confirmations_timeout_secs: u64,
    /// REQUIRED. Prints the successor chain id the confirmations bind (`new_chain_id`), computed from this node's own
    /// migration genesis: upstream `xpr_halt_ceremony chain-id --genesis {genesis}`. Its last 64-hex output line counts.
    #[serde(default)]
    pub successor_id_cmd: Option<String>,
    /// K: how many blocks before H the declaration votes may land (`{max_declaration_lag}`, and the vote scan's window
    /// `{decl_from}` = H - K). At least H minus the block of the contract's `init`. Required when a manifest command uses
    /// it.
    #[serde(default)]
    pub declaration_window_blocks: Option<u64>,
    /// J: how many blocks after H a recorded confirmation inclusion may land (`{max_confirmation_lag}`). At least P - H.
    /// Required when a manifest command uses it.
    #[serde(default)]
    pub confirmation_lag_blocks: Option<u64>,
    /// The commands that build the boot manifest with the halt pair, run in order after chain creation and before
    /// ignition (upstream order: `xpr_scan_contract_votes`, `xpr_attach_source_block`, `xpr_verify_manifest`). Each
    /// must succeed; any failure stops the agent before ignition (it halts: chain creation has happened). The result
    /// (`{manifest_out}`) replaces the boot manifest and its sha256 is journaled. Placeholders: {checkpoint_manifest},
    /// {checkpoint}, {manifest_out}, {genesis}, {chain_config}, {block_h}, {halt_state}, {post_pairs},
    /// {confirmation}, {fragment}, {sidecar}, {h}, {p}, {source_rpc}, {contract}, {blockchain_id},
    /// {platform_chain_id} (the blockchain id as 64 hex), {capture_dir}.
    #[serde(default)]
    pub manifest_cmds: Vec<String>,
}

fn default_min_stop_window() -> u64 {
    12
}
fn default_halt_pause_timeout() -> u64 {
    1800
}
/// One producer's turn: 12 blocks of 500 ms.
pub const PRODUCER_TURN_MS: u64 = 12 * 500;
/// The finality-lag sampling tolerance, in blocks of 500 ms: ARM must leave this much more than the window, and the freeze
/// accepts a sampled span this much shorter than it (blocks arrive a little faster or slower than 500 ms).
pub const LAG_TOLERANCE_BLOCKS: u64 = 2;
fn default_voter_check_timeout() -> u64 {
    120
}
fn default_capture_stable_polls() -> u32 {
    10
}
fn default_capture_poll_ms() -> u64 {
    100
}
fn default_lag_margin_blocks() -> u64 {
    2
}

impl HaltCeremony {
    /// How many blocks before H an ARM must arrive so the finality lag can be sampled over `lag_window` before the
    /// freeze: the freeze lead, the window in 500 ms blocks, and 2 blocks of tolerance (the freeze accepts a span up to
    /// those 2 blocks short of the window). `await` and the agent's ARM check use the same number.
    pub fn arm_lead_blocks(&self, freeze_lead_blocks: u64) -> u64 {
        freeze_lead_blocks
            .saturating_add(self.lag_window().div_ceil(500))
            .saturating_add(LAG_TOLERANCE_BLOCKS)
    }

    /// The finality-lag sampling window: `lag_window_ms`, or one full schedule round.
    pub fn lag_window(&self) -> u64 {
        self.lag_window_ms
            .unwrap_or((self.committee_size as u64).saturating_mul(PRODUCER_TURN_MS))
    }

    /// The effective quiescence window: `quiescence_min_ms`, or one full schedule round.
    pub fn quiescence_ms(&self) -> u64 {
        self.quiescence_min_ms
            .unwrap_or((self.committee_size as u64).saturating_mul(PRODUCER_TURN_MS))
    }
}
fn default_committee_size() -> usize {
    21
}
fn default_confirmations_timeout() -> u64 {
    1800
}

impl Upstream {
    /// Both halves of the upstream ignition are configured (else the ceremony is verify-only).
    pub fn ignite_configured(&self, target: &Target) -> bool {
        self.genesis_base.is_some() && target.create_chain_cmd.is_some()
    }
}

/// hyperion mode (api mode + `[hyperion]`): /v2 history continuity across
/// the cut. Post-IGNITED, hyperion-rs indexes the new chain from its SHiP;
/// once hydrated, the flip stage swaps the public /v2 to the federating
/// router, which merges pre-cut history (legacy Hyperion — either the public
/// source-chain archive, or the operator's own old ES) with post-cut history
/// (local hyperion-rs) at the ceremony's cut block.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hyperion {
    /// Stands up hyperion-rs (indexer + api) against the new chain. Runs
    /// once, right after IGNITED. Optional: leave unset if the services are
    /// already running (they will simply start indexing when SHiP appears).
    #[serde(default)]
    pub start_cmd: Option<String>,
    /// Local hyperion-rs /v2/health. The hydration gate requires every
    /// service OK and the Indexer caught up (last_indexed_block against the
    /// RPC head / the cut) before the flip may proceed.
    pub health_url: String,
    #[serde(default = "default_hydration_timeout")]
    pub hydration_timeout_secs: u64,
    /// Indexer lag (blocks) tolerated by the hydration gate.
    #[serde(default)]
    pub max_lag_blocks: u64,
    /// Where the agent writes the ceremony boundary facts for the federating
    /// router ({cut_block, cut_time, cut_block_id, chain_id}): the router
    /// re-reads this file, so the cut discovered mid-ceremony configures the
    /// history boundary without a restart.
    #[serde(default)]
    pub boundary_path: Option<PathBuf>,
    /// Swaps the public /v2 upstream to the federating router. Runs in the
    /// flip stage, right after the /v1 flip command.
    pub flip_cmd: String,
    /// Reverts the /v2 swap on abort (mirror of flip.revert_cmd).
    #[serde(default)]
    pub revert_cmd: Option<String>,
    /// PUBLIC /v2/health through the flipped edge. The FLIPPED gate requires
    /// it to answer with `federation.local.ok == true` (the router is live
    /// AND its post-cut source is the hydrated hyperion-rs).
    #[serde(default)]
    pub public_health_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// systemd unit that runs the (pre-staged, pre-bootstrapped) metalgo
    /// instance tracking the target subnet. Ignition = restart of this unit
    /// with the verified snapshot in place.
    pub metalgo_unit: String,
    /// Override for ignition (rehearsals/tests); default is
    /// `systemctl restart <metalgo_unit>`.
    #[serde(default)]
    pub ignite_cmd: Option<String>,
    /// The target chain's pulsevm JSON-RPC endpoint (…/ext/bc/<chainID>/rpc).
    pub rpc_url: String,
    /// LIVE gate: require head to advance this many blocks past the cut
    /// height before declaring LIVE (and before any traffic flip hook runs).
    #[serde(default = "default_live_blocks")]
    pub live_blocks: u64,
    /// How long to wait for the target chain to respond and reach the LIVE
    /// gate before declaring the ignition failed (partial-quorum limbo,
    /// finding R5). On expiry the agent ABORTs and (if `auto_rollback`)
    /// resumes the source producer — the source chain stays authoritative.
    #[serde(default = "default_quorum_timeout")]
    pub quorum_timeout_secs: u64,
    /// On abort, automatically resume the source chain producer. Only ever applies BEFORE
    /// IGNITED: once this node's target is ignited a local failure seals (halts and alerts)
    /// instead — resuming the source then could create a second writable history.
    #[serde(default = "default_true")]
    pub auto_rollback: bool,
    /// LIVE gate, sustained: after head passes `cut + live_blocks`, keep watching for this
    /// many seconds; the chain must keep producing (no gap longer than `live_max_gap_secs`).
    /// 0 disables (single-block smoke runs).
    #[serde(default = "default_live_sustain")]
    pub live_sustain_secs: u64,
    #[serde(default = "default_live_max_gap")]
    pub live_max_gap_secs: u64,
    /// Require the target's block id AT the cut height to equal the source's (lineage), not
    /// just height + chain_id. Default true; if the target RPC cannot show block H the
    /// ceremony aborts before IGNITED. false = journaled as unverified (rehearsals only).
    #[serde(default = "default_true")]
    pub require_lineage_check: bool,
    /// Optional: the installed PulseVM plugin binary. When set and a coordinated event pins a
    /// `release_sha256`, `await` rejects the event unless this file hashes to it.
    #[serde(default)]
    pub plugin_path: Option<PathBuf>,
    /// Local fence for a forced rollback after ignition (`rollback --force-after-ignite`): must
    /// stop THIS box's target and succeed only if it is no longer running. It runs BEFORE the
    /// source is resumed; if it fails the source is not resumed. Default:
    /// `systemctl stop <metalgo_unit> && ! systemctl is-active --quiet <metalgo_unit>`.
    /// A local fence only: other producers' targets are not affected.
    #[serde(default)]
    pub stop_cmd: Option<String>,
    /// Upstream backend: creates the target subnet + blockchain on Metal from the migration
    /// genesis the agent wrote (in production this is the coordinator's / validators' job; on a
    /// rehearsal rig a helper with the local network's key). Runs once, after VERIFIED and the
    /// fleet gate, BEFORE `ignite_started` (a failure aborts and resumes the source). It must
    /// print `BLOCKCHAIN_ID=<id>` (optionally `SUBNET_ID=<id>`); the id is journaled at once,
    /// so a resumed agent never creates a second chain. It must NOT start the chain with its
    /// migration config on any validator: ignition does that. Placeholders: `{genesis}`,
    /// `{genesis_sha256}`, `{chain_config}`, `{manifest}`, `{checkpoint}`, `{cut_height}`.
    #[serde(default)]
    pub create_chain_cmd: Option<String>,
    /// Upstream backend, optional: metalgo's `--chain-config-dir`. When set, the agent installs
    /// the chain config it built as `<dir>/<blockchain_id>/config.json` right before ignition
    /// (otherwise `ignite_cmd` must do it). Once the chain exists, `{blockchain_id}`,
    /// `{subnet_id}`, `{chain_config}`, `{genesis}`, `{manifest}`, `{checkpoint}` and
    /// `{cut_height}` expand in `target.rpc_url`, `ignite_cmd` and every hook (e.g. ignite must
    /// make metalgo track `{subnet_id}`; a flip script repoints the edge at `/ext/bc/{blockchain_id}`).
    #[serde(default)]
    pub chain_config_dir: Option<PathBuf>,
    /// Post-LIVE watch (reporting only): the beacon and `status` keep checking the target after
    /// LIVE and report the HEALTH check `target_live` as failing once no new block has appeared
    /// for this many seconds (PulseVM builds blocks only when there are transactions, so on a
    /// chain with traffic a still head means admitted transactions are not being included).
    /// Never rolls anything back. 0 disables.
    #[serde(default = "default_post_live_max_idle")]
    pub post_live_max_idle_secs: u64,
    /// Optional, post-LIVE: an operator probe the beacon runs at most every 30 s (killed after
    /// 5 s), e.g. a script that checks a recent transaction was included. Exit 0 = healthy;
    /// anything else fails `target_live`. `{blockchain_id}` / `{subnet_id}` expand.
    #[serde(default)]
    pub post_live_probe_cmd: Option<String>,
    /// The Metal network id this target runs on. Default: the network the source chain moves to
    /// (XPR mainnet → 1, XPR testnet → Tahoe 5; unknown chains are not judged). Set it for a
    /// private Metal network (rehearsals): the beacon's `metal_synced` then checks against it and
    /// `metal_reachable` is not probed from the internet. A value that differs from the network an
    /// XPR chain moves to is a rehearsal override (refused for XPR mainnet). A coordinator event
    /// may pin it (`metal_network_id`); `await` refuses an event that disagrees.
    #[serde(default)]
    pub metal_network_id: Option<u64>,
}

impl Target {
    /// The Metal network id the target is expected on (config, else derived from the source chain).
    pub fn expected_metal_network(&self, source_chain_id: Option<&str>) -> Option<u64> {
        self.metal_network_id
            .or_else(|| crate::beacon::expected_metal_network(source_chain_id))
    }
}

/// Public Metal networks (mainnet 1, Tahoe 5): anything else is a private network.
pub fn is_public_metal_network(id: u64) -> bool {
    matches!(id, 1 | 5)
}

impl Target {
    /// The command that fences this box's target (see `stop_cmd`).
    pub fn fence_cmd(&self) -> String {
        self.stop_cmd.clone().unwrap_or_else(|| {
            format!(
                "systemctl stop {u} && ! systemctl is-active --quiet {u}",
                u = self.metalgo_unit
            )
        })
    }
}

fn default_live_sustain() -> u64 {
    60
}
fn default_live_max_gap() -> u64 {
    20
}
fn default_protocol_upgrade_margin() -> u64 {
    100_000
}

fn default_post_live_max_idle() -> u64 {
    60
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hooks {
    /// Runs at freeze time, BEFORE the snapshot is requested: this is the
    /// write-freeze (review finding R2) — flip tx acceptance off / make the
    /// gateway reject writes. Block production keeps running (finding R1:
    /// the snapshot block can only finalize if blocks keep coming), so the
    /// blocks between the cut and the pause stay empty instead of carrying
    /// writes that would be silently discarded.
    #[serde(default)]
    pub on_freeze: Option<String>,
    /// Runs once after IGNITED (e.g. send the first transactions: PulseVM builds
    /// blocks on demand). Required: a failure halts the ceremony (ignition has started).
    #[serde(default)]
    pub post_ignite: Option<String>,
    /// Runs once the LIVE gate has passed, BEFORE LIVE is journaled (e.g. flip the
    /// edge to PulseVM and reopen writes). In producer mode this is the user-visible
    /// commitment (finding R5 ratchet rule). Required: a failure halts the ceremony.
    #[serde(default)]
    pub on_live: Option<String>,
    /// Runs on ABORT after auto-rollback (e.g. re-open writes at the
    /// gateway, page the operator).
    #[serde(default)]
    pub on_abort: Option<String>,
    /// Runs when the ceremony HALTS after IGNITED (sealed: the source is NOT resumed and
    /// writes are NOT re-opened). Use it to page humans — it must not undo anything.
    #[serde(default)]
    pub on_halt: Option<String>,
    /// Every hook (and flip/stop/start command) is killed after this many seconds and
    /// treated as failed. Required hooks failing abort before IGNITED and halt after it.
    #[serde(default = "default_hook_timeout")]
    pub timeout_secs: u64,
}

fn default_hook_timeout() -> u64 {
    300
}

impl Default for Hooks {
    fn default() -> Self {
        Hooks {
            on_freeze: None,
            post_ignite: None,
            on_live: None,
            on_abort: None,
            on_halt: None,
            timeout_secs: default_hook_timeout(),
        }
    }
}

fn default_poll_ms() -> u64 {
    500
}
fn default_health_polls() -> u32 {
    4
}
fn default_head_tolerance() -> u64 {
    8
}
fn default_flip_timeout() -> u64 {
    120
}
fn default_cpu_scale() -> u64 {
    1
}
/// rc.32 (F1): the only actor the admission lock whitelists. 13 characters (the 13th from `.1-5a-j`, so it is a valid
/// `name`), which `newaccount` refuses ("account names can only be 12 chars long"): no account, and so no
/// authorization, can ever carry it.
pub const ADMISSION_LOCK_SENTINEL: &str = "pulse.frozen1";

fn default_freeze_lead_blocks() -> u64 {
    24
}
fn default_quiescence_polls() -> u32 {
    6
}
fn default_quiescence_timeout() -> u64 {
    120
}
fn default_snapshot_timeout() -> u64 {
    600
}
/// rc.32: the default bound of [`Source::rpc_retry_secs`].
pub const DEFAULT_RPC_RETRY_SECS: u64 = 180;
fn default_hydration_timeout() -> u64 {
    900
}
fn default_live_blocks() -> u64 {
    1
}
fn default_quorum_timeout() -> u64 {
    600
}
fn default_true() -> bool {
    true
}

impl Config {
    pub fn load(path: &std::path::Path) -> Result<Self, String> {
        Self::load_inner(path, true)
    }

    /// For the beacon only: a ceremony config that fails the production profile is still loaded, so the
    /// beacon keeps reporting (with a failing setup check listing the problems) instead of crash-looping.
    /// Every other check, including the mainnet refusal of rehearsal overrides, still applies. A command
    /// that can mutate anything (run, loop, await, rollback, unhalt) must use `load`.
    pub fn load_for_report(path: &std::path::Path) -> Result<Self, String> {
        Self::load_inner(path, false)
    }

    fn load_inner(path: &std::path::Path, enforce_production: bool) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("read config {}: {e}", path.display()))?;
        let config: Config =
            toml::from_str(&text).map_err(|e| format!("parse config {}: {e}", path.display()))?;
        if let Some(r) = config.source.rpc_retry_secs {
            if r == 0 || r >= config.source.snapshot_timeout_secs {
                return Err(format!(
                    "source.rpc_retry_secs = {r} must be > 0 and below source.snapshot_timeout_secs ({})",
                    config.source.snapshot_timeout_secs
                ));
            }
        }
        if let Some(pi) = &config.producer_identity {
            pi.validate()?;
            if pi.mode == crate::identity::IdentityMode::Shared
                && !config.ceremony.rehearsal
                && config.ceremony.chain_id.as_deref().is_some_and(is_xpr_mainnet)
            {
                return Err("producer_identity.mode = \"shared\" puts one signing key on every validator: refused for XPR \
                            mainnet (each validator signs as its own producer; use mode = \"per-node\")"
                    .into());
            }
        }
        if config.ceremony.quiescence_timeout_secs == 0 {
            return Err("ceremony.quiescence_timeout_secs must be > 0 (0 would abort every ceremony at the pause)".into());
        }
        // rc.29: mission control calls a beacon silent after 3 × its interval, capped at 600 s.
        if let Some(b) = config
            .beacon
            .as_ref()
            .filter(|b| b.interval_secs == 0 || b.interval_secs > 200)
        {
            return Err(format!("beacon.interval_secs = {} must be 1..=200 (mission control treats a beacon as silent \
                after 3 × its interval, at most 600 s)", b.interval_secs));
        }
        if config.snapshot.golden_roots.is_some() && config.snapshot.capture_roots.is_some() {
            return Err(
                "snapshot.golden_roots and snapshot.capture_roots are mutually exclusive: \
                        a node either verifies against published goldens or captures its own"
                    .into(),
            );
        }
        if config
            .r#loop
            .as_ref()
            .is_some_and(|l| l.reset_when_source_down)
            && config
                .ceremony
                .chain_id
                .as_deref()
                .is_some_and(is_xpr_mainnet)
        {
            return Err("loop.reset_when_source_down is refused for an XPR MAINNET chain_id (a reset must always see \
                        the source it acts on)".into());
        }
        if let Some(d) = &config.ceremony.lock_dir {
            if !d.is_absolute() {
                return Err(format!(
                    "ceremony.lock_dir must be an absolute path (got {})",
                    d.display()
                ));
            }
        }
        if config.snapshot.path_map_from.is_some() != config.snapshot.path_map_to.is_some() {
            return Err("snapshot.path_map_from and path_map_to must be set together".into());
        }
        crate::shadow::check_config(&config)?;
        config.check_rehearsal_overrides()?;
        if let Some(t) = &config.ceremony.target_chain_id {
            if t.len() != 64 || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!(
                    "ceremony.target_chain_id {t:?} is not a chain_id (64 hex characters)"
                ));
            }
            if !config.ceremony.shadow
                && config
                    .ceremony
                    .chain_id
                    .as_deref()
                    .is_some_and(|c| is_xpr_mainnet(c) && c.eq_ignore_ascii_case(t))
            {
                return Err("ceremony.target_chain_id equals the XPR MAINNET source chain_id: the cutover moves to a NEW \
                            chain_id (decision 2026-10-19)"
                    .into());
            }
        }
        // rc.33: a producer gate in the config must be the one a signed event carries: well formed, hash intact, every
        // name covered by a roster member.
        if let Some(co) = &config.coordination {
            if let Some(g) = &co.producer_gate {
                g.check(&co.roster)
                    .map_err(|e| format!("coordination.{e}"))?;
                if co.event_id.as_deref().is_some_and(|id| id != g.event_id) {
                    return Err(format!(
                        "coordination.producer_gate is for event {}, not coordination.event_id {}",
                        g.event_id,
                        co.event_id.as_deref().unwrap_or("")
                    ));
                }
                if let Some(p) = g.mainnet_cover_problem(
                    config.ceremony.chain_id.as_deref(),
                    config.ceremony.rehearsal || config.ceremony.shadow,
                ) {
                    return Err(format!("coordination.{p}"));
                }
                if config.ceremony.freeze_height > 0 && config.ceremony.freeze_height != g.h {
                    return Err(format!(
                        "coordination.producer_gate is for H {}, not ceremony.freeze_height {}",
                        g.h, config.ceremony.freeze_height
                    ));
                }
            }
        }
        if enforce_production
            && config
                .ceremony
                .chain_id
                .as_deref()
                .is_some_and(is_xpr_mainnet)
        {
            let problems = config.mainnet_coordination_problems(false);
            if !problems.is_empty() {
                return Err(problems.join("; "));
            }
        }
        if enforce_production
            && config.ceremony.profile == Profile::Ceremony
            && !config.ceremony.rehearsal
        {
            let problems = config.production_problems();
            if !problems.is_empty() {
                return Err(format!(
                    "this ceremony config does not meet the PRODUCTION PROFILE (a real cut):\n  - {}\n\
                     Fix them, or, for a rehearsal, set `rehearsal = true` in [ceremony] (shown on the journal, \
                     status, beacon and mission control; refused for XPR mainnet).",
                    problems.join("\n  - ")
                ));
            }
        }
        if let Some(b) = &config.beacon {
            check_beacon_url(&b.url)?;
        }
        if let Some(co) = &config.coordination {
            check_roster(&co.roster)?;
            if !co.roster.is_empty() {
                // A roster with quorum 0 used to skip the fleet gate entirely (no event id): an
                // explicit quorum is required, and it must be reachable.
                if co.fleet_quorum == 0 {
                    return Err(format!(
                        "[coordination] has a roster of {} but fleet_quorum = 0: set fleet_quorum explicitly \
                         (1..={}); a roster without a quorum would skip the fleet gate",
                        co.roster.len(), co.roster.len()));
                }
                if co.fleet_quorum > co.roster.len() {
                    return Err(format!("[coordination] fleet_quorum {} exceeds the roster of {}: it can never be met",
                        co.fleet_quorum, co.roster.len()));
                }
            }
        }
        if config.ceremony.profile == Profile::Readiness {
            // Beacon/doctor/status only: none of the ceremony requirements apply, and every
            // mutating command refuses this file (see `ensure_ceremony_profile`).
            return Ok(config);
        }
        // An `await` config legitimately has no H yet: the signed coordinator event supplies it
        // (await writes the derived config with that H). `run`/`loop` refuse it via ensure_h_known.
        let awaiting_event = config.ceremony.freeze_height == 0
            && config.ceremony.freeze_margin.is_none()
            && config.coordination.is_some();
        if config.ceremony.freeze_height == 0 && !awaiting_event {
            if config.ceremony.freeze_margin.is_none() {
                return Err(
                    "ceremony.freeze_height is 0: set the event's H (or use `await`, which \
                            takes H from the signed coordinator event)"
                        .into(),
                );
            }
            if !config.ceremony.derive_h_at_arm {
                return Err("ceremony.freeze_height = 0 with freeze_margin would DERIVE H at arm time. \
                            That is a rehearsal/loop feature only: set derive_h_at_arm = true to opt \
                            in explicitly, or set freeze_height to the event's H"
                    .into());
            }
        }
        if config.ceremony.mode == Mode::Api
            && !config.ceremony.simulate_freeze
            && config.snapshot.dir.is_none()
        {
            return Err(
                "api mode (without simulate_freeze) cuts at exactly H via schedule_snapshot and \
                        needs snapshot.dir (where nodeos writes snapshot-<block_id_at_H>.bin)"
                    .into(),
            );
        }
        if config.ceremony.mode == Mode::Api {
            if config.flip.is_none() {
                return Err(
                    "api mode requires a [flip] section (cmd + public_url): the \
                            /v1 URL swap IS the user-visible cutover"
                        .into(),
                );
            }
            if config.source.stop_cmd.is_none() {
                return Err(
                    "api mode requires source.stop_cmd (the operator's own nodeos \
                            stop script; runs only after FLIPPED is healthy)"
                        .into(),
                );
            }
        }
        if config.ceremony.simulate_freeze && config.ceremony.mode != Mode::Api {
            return Err(
                "simulate_freeze is only meaningful in api mode (a producer freezes \
                        the chain for real)"
                    .into(),
            );
        }
        if config.hyperion.is_some() && config.ceremony.mode != Mode::Api {
            return Err(
                "[hyperion] composes with api mode (mode = \"api\"): /v2 continuity \
                        is an API-provider concern — the flip is the user-visible act"
                    .into(),
            );
        }
        if config.ceremony.import_backend == ImportBackend::Upstream && config.upstream.is_none() {
            return Err(
                "ceremony.import_backend = \"upstream\" requires an [upstream] section \
                        (work_dir, export_cmd, import_bin, fingerprint_bin — the official #61 \
                        pipeline the ceremony drives)"
                    .into(),
            );
        }
        if let Some(up) = &config.upstream {
            if up.genesis_base.is_some() != config.target.create_chain_cmd.is_some() {
                return Err("upstream ignition needs BOTH upstream.genesis_base and target.create_chain_cmd \
                            (leave both unset for a verify-only run)"
                    .into());
            }
        }
        if config.ceremony.freeze_strategy == FreezeStrategy::ScheduleAtH
            && config.ceremony.mode == Mode::Producer
            && config.snapshot.dir.is_none()
        {
            return Err(
                "freeze_strategy = \"schedule_at_h\" requires snapshot.dir (the host \
                        directory where the scheduled snapshot-<block_id>.bin lands)"
                    .into(),
            );
        }
        if let Some(hc) = &config.halt_ceremony {
            config.check_halt_ceremony(hc)?;
        }
        // r30 round 7 (review F2): the default lock_dir depends on which user runs (a root ceremony and a non-root
        // drill or loop would lock different directories and stop excluding each other). XPR mainnet configs (the
        // ceremony, its drills and loops all load a ceremony-profile config) must name it.
        // r30 round 8 (review R8-F1): enforced only where something new would start (`await`, `loop`, a drill, and a
        // fresh ARM in the state machine), never at load: the beacon, `status`, `report`, `rollback`, `unhalt` and a
        // resumed cut must keep working on existing installer-generated configs. Here it is a warning.
        if let Some(why) = config.mainnet_lock_dir_problem() {
            eprintln!("WARNING: {why}");
        }
        Ok(config)
    }

    /// `[halt_ceremony]` is the producer-side cooperation with the upstream halt ceremony: a scheduled cut at exactly H,
    /// converted with the upstream tools, on a producer whose voter pauses it.
    fn check_halt_ceremony(&self, hc: &HaltCeremony) -> Result<(), String> {
        let c = &self.ceremony;
        if c.mode != Mode::Producer
            || c.freeze_strategy != FreezeStrategy::ScheduleAtH
            || c.import_backend != ImportBackend::Upstream
        {
            return Err("[halt_ceremony] needs mode = \"producer\", freeze_strategy = \"schedule_at_h\" and \
                        import_backend = \"upstream\" (the upstream halt ceremony boots from an upstream checkpoint)"
                .into());
        }
        if c.derive_h_at_arm {
            return Err("[halt_ceremony] cannot derive H at arm time: H and the stop height P are agreed in advance".into());
        }
        if hc.pause_timeout_secs == 0 || hc.confirmations_timeout_secs == 0 {
            return Err(
                "halt_ceremony.pause_timeout_secs and confirmations_timeout_secs must be > 0"
                    .into(),
            );
        }
        if hc.committee_size == 0 || hc.committee_size > crate::halt::MAX_COMMITTEE_SIZE {
            return Err(format!(
                "halt_ceremony.committee_size = {} must be within 1..={}",
                hc.committee_size,
                crate::halt::MAX_COMMITTEE_SIZE
            ));
        }
        // The stop height first: everything below that uses P - H relies on P > H.
        if c.freeze_height > 0 && hc.stop_height > 0 {
            crate::halt::check_stop_height(
                c.freeze_height,
                hc.stop_height,
                hc.min_stop_window_blocks,
            )
            .map_err(|e| format!("halt_ceremony.stop_height: {e}"))?;
        }
        if let (Some(j), true) = (
            hc.confirmation_lag_blocks,
            c.freeze_height > 0 && hc.stop_height > 0,
        ) {
            // P > H was checked above, so the window is defined; checked anyway, never wrapped.
            let window = hc.stop_height.checked_sub(c.freeze_height).ok_or_else(|| {
                format!(
                    "halt_ceremony.stop_height = {} is not past H = {}",
                    hc.stop_height, c.freeze_height
                )
            })?;
            if j < window {
                return Err(format!(
                    "halt_ceremony.confirmation_lag_blocks = {j} is below P - H = {window}"
                ));
            }
        }
        if hc.min_stop_window_blocks == 0
            || hc.min_stop_window_blocks > crate::halt::MAX_STOP_WINDOW_BLOCKS
        {
            return Err(format!(
                "halt_ceremony.min_stop_window_blocks = {} must be within 1..={}",
                hc.min_stop_window_blocks,
                crate::halt::MAX_STOP_WINDOW_BLOCKS
            ));
        }
        if let Some(d) = &hc.declaration_digest {
            if crate::halt::hex64(d).is_none() {
                return Err(format!(
                    "halt_ceremony.declaration_digest {d:?} is not 64 hex characters"
                ));
            }
        }
        if let Some(d) = &hc.schedule_sha256 {
            if crate::halt::hex64(d).is_none() {
                return Err(format!(
                    "halt_ceremony.schedule_sha256 {d:?} is not 64 hex characters"
                ));
            }
        }
        if hc.voter_restart_cmd.is_some() && hc.voter_config.is_none() {
            return Err("halt_ceremony.voter_restart_cmd needs halt_ceremony.voter_config".into());
        }
        if hc.voter_config.is_some() && hc.voter_restart_cmd.is_none() && !hc.voter_manual_restart {
            return Err("halt_ceremony.voter_config needs voter_restart_cmd (or voter_manual_restart = true with \
                        voter_check_cmd): the voter reads its config only at start"
                .into());
        }
        if hc.voter_manual_restart && hc.voter_check_cmd.is_none() {
            return Err("halt_ceremony.voter_manual_restart needs voter_check_cmd (the agent waits for it to pass)".into());
        }
        if hc.successor_id_cmd.is_none() {
            return Err("halt_ceremony.successor_id_cmd is required: the confirmations' successor chain id must be \
                        computed from this node's own genesis (xpr_halt_ceremony chain-id --genesis {genesis})"
                .into());
        }
        // Every placeholder in a manifest command must be one the agent fills in (nothing left for per-host editing),
        // and the ones that need K or J need those keys.
        for t in &hc.manifest_cmds {
            for name in crate::halt::template_placeholders(t) {
                if !crate::halt::MANIFEST_PLACEHOLDERS.contains(&name.as_str()) {
                    return Err(format!(
                        "halt_ceremony.manifest_cmds: unknown placeholder {{{name}}} (known: {})",
                        crate::halt::MANIFEST_PLACEHOLDERS.join(", ")
                    ));
                }
                if matches!(name.as_str(), "max_declaration_lag" | "decl_from")
                    && hc.declaration_window_blocks.is_none()
                {
                    return Err(format!("halt_ceremony.manifest_cmds uses {{{name}}}: set halt_ceremony.declaration_window_blocks (K)"));
                }
                if name == "max_confirmation_lag" && hc.confirmation_lag_blocks.is_none() {
                    return Err("halt_ceremony.manifest_cmds uses {max_confirmation_lag}: set halt_ceremony.confirmation_lag_blocks (J)".into());
                }
                if name == "schedule_version"
                    && hc.schedule_version.is_none()
                    && c.freeze_height > 0
                {
                    return Err("halt_ceremony.manifest_cmds uses {schedule_version}: it comes from the signed event".into());
                }
            }
        }
        if hc.declaration_window_blocks == Some(0) {
            return Err("halt_ceremony.declaration_window_blocks (K) must be at least 1".into());
        }
        if let (Some(k), true) = (hc.declaration_window_blocks, c.freeze_height > 0) {
            if k >= c.freeze_height {
                return Err(format!(
                    "halt_ceremony.declaration_window_blocks = {k} reaches below block 1 (H = {})",
                    c.freeze_height
                ));
            }
        }
        if hc.capture_stable_polls == 0 {
            return Err("halt_ceremony.capture_stable_polls must be at least 1".into());
        }
        // The finality-lag sampling: 0 (window or margin) is a rehearsal-only setting (a production-profile problem);
        // an hour of sampling or a margin past the stop window's own limit would make ARM impossible.
        if hc.lag_window_ms.is_some_and(|w| w > 3_600_000) {
            return Err(format!(
                "halt_ceremony.lag_window_ms = {} must be within 0..=3600000 (one hour)",
                hc.lag_window_ms.unwrap_or(0)
            ));
        }
        if hc.lag_margin_blocks > crate::halt::MAX_STOP_WINDOW_BLOCKS {
            return Err(format!(
                "halt_ceremony.lag_margin_blocks = {} must be within 0..={}",
                hc.lag_margin_blocks,
                crate::halt::MAX_STOP_WINDOW_BLOCKS
            ));
        }
        // The halt ceremony's seal is the admission lock: without it nothing refuses transactions from the freeze on,
        // and the strand and halt holds have nothing to hold.
        if !c.admission_lock {
            return Err("[halt_ceremony] needs ceremony.admission_lock = true (the lock is what the halt ceremony holds \
                        from the freeze until LIVE)"
                .into());
        }
        if hc.capture_poll_ms == 0 || hc.capture_poll_ms > 400 {
            return Err(format!(
                "halt_ceremony.capture_poll_ms = {} must be within 1..=400: a header state may be served for only one \
                 block interval (500 ms) when LIB trails the head by one block",
                hc.capture_poll_ms
            ));
        }
        if let Some(n) = &hc.ceremony_contract {
            if n.is_empty()
                || n.len() > 12
                || !n
                    .bytes()
                    .all(|b| matches!(b, b'a'..=b'z' | b'1'..=b'5' | b'.'))
            {
                return Err(format!(
                    "halt_ceremony.ceremony_contract {n:?} is not an account name"
                ));
            }
        }
        Ok(())
    }

    /// The halt ceremony parameters a journal is bound to at ARM (Null without `[halt_ceremony]`): a later run, rollback
    /// or join with a config whose binding differs is refused, so a config without the section can never take the
    /// default rollback path on a journal whose voter may still be armed.
    pub fn halt_binding(&self) -> serde_json::Value {
        match &self.halt_ceremony {
            None => serde_json::Value::Null,
            Some(hc) => serde_json::json!({
                "stop_height": hc.stop_height,
                "declaration_digest": hc.declaration_digest.as_ref().map(|d| d.to_lowercase()),
                "schedule_version": hc.schedule_version,
                "schedule_sha256": hc.schedule_sha256.as_ref().map(|d| d.to_lowercase()),
                "lag_window_ms": hc.lag_window(),
                "lag_margin_blocks": hc.lag_margin_blocks,
                "ceremony_contract": hc.ceremony_contract,
                "committee_size": hc.committee_size,
            }),
        }
    }

    /// r30 round 7/8: Some(why) when this is an XPR mainnet ceremony-profile config without an explicit
    /// `[ceremony] lock_dir`. Refused by the entry points that start something new; a warning everywhere else.
    pub fn mainnet_lock_dir_problem(&self) -> Option<&'static str> {
        (self.ceremony.profile == Profile::Ceremony
            && self.ceremony.lock_dir.is_none()
            && self
                .ceremony
                .chain_id
                .as_deref()
                .is_some_and(is_xpr_mainnet))
        .then_some(MAINNET_LOCK_DIR_REQUIRED)
    }

    /// Settings that are accepted but do nothing in this configuration, one line each (printed at
    /// load by the CLI and journaled at ARM). Not errors: see each case.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = vec![];
        // Not rejected: a coordinator event may carry import_cpu_scale and every producer must
        // hold the same value to accept it (signed payload, agreement check), so refusing a
        // non-default here would make an inert field block the event. Warned loudly instead.
        if self.ceremony.import_backend == ImportBackend::Upstream
            && self.ceremony.import_cpu_scale != default_cpu_scale()
        {
            out.push(format!(
                "ceremony.import_cpu_scale = {} is IGNORED with import_backend = \"upstream\": PulseVM v1.0.0 has no \
                 import CPU scale (the #61 checkpoint carries the source's CPU limits unchanged). It only has to match \
                 a coordinator event that carries it, and scales fork_audit fingerprints. It does not change CPU billing \
                 on the target",
                self.ceremony.import_cpu_scale
            ));
        }
        // rc.32 (F4): the fleet gate must outlast the verify lag the drill measured.
        if let Some(w) = crate::drill::fleet_timeout_warning(self) {
            out.push(w);
        }
        // rc.25 F6: the resume guard needs this node's own report visible on the relay. Without a beacon (or with a
        // beacon under a name the roster does not list) peers never see it and every guarded abort strands.
        if let Some(co) = self
            .coordination
            .as_ref()
            .filter(|co| !co.roster.is_empty())
        {
            match self.beacon.as_ref() {
                None => out.push("[coordination] has a roster but no [beacon]: peers cannot see this node, so it is never counted \
                                  at the fleet gate and every guarded abort strands (the old chain is never resumed automatically)".into()),
                Some(b) if !co.roster.iter().any(|m| m.producer == b.producer) => out.push(format!(
                    "[beacon] producer {} is not in the event roster: this node's report never counts and every guarded abort strands",
                    b.producer)),
                _ => {}
            }
        }
        // Re-check #5: a roster entry for THIS producer that pins another instance id never matches this node:
        // its own report never counts at the gate and every guarded abort strands.
        if let (Some(co), Some(b)) = (self.coordination.as_ref(), self.beacon.as_ref()) {
            if let Some(mine) = crate::beacon::instance_id_readonly(self) {
                for m in co.roster.iter().filter(|m| m.producer == b.producer) {
                    if let Some(pin) = m
                        .instance_id
                        .as_deref()
                        .filter(|p| !p.eq_ignore_ascii_case(&mine))
                    {
                        out.push(format!(
                            "the event roster pins instance {pin} for producer {}, but this node's beacon instance is {mine}: \
                             this node will not recognize itself (its report never counts, and a guarded abort strands). \
                             Check the roster / beacon.instance next to the token", b.producer));
                    }
                }
            }
        }
        out
    }

    /// The REHEARSAL-ONLY overrides this config turns on, one human-readable line each (empty for
    /// a config fit for a real cut). Shown by `status`, the beacon and the journal.
    pub fn rehearsal_overrides(&self) -> Vec<String> {
        let mut out = vec![];
        if self.ceremony.rehearsal_allow_chain_id_change {
            out.push("ceremony.rehearsal_allow_chain_id_change (target may sign with a different chain_id)".to_string());
        }
        if let Some(up) = &self.upstream {
            if !up.rehearsal_allow_compare_mismatch.is_empty() {
                out.push(format!(
                    "upstream.rehearsal_allow_compare_mismatch = [{}] (xpr_19_table_compare may fail on these tables)",
                    up.rehearsal_allow_compare_mismatch.join(", ")
                ));
            }
        }
        // A SHADOW runs on a private network by definition (checked by `shadow::check_config` and verified against
        // the target at ARM): that is its identity, not a relaxation.
        if let (Some(n), Some(want), false) = (
            self.target.metal_network_id,
            crate::beacon::expected_metal_network(self.ceremony.chain_id.as_deref()),
            self.is_shadow(),
        ) {
            if n != want {
                out.push(format!("target.metal_network_id = {n} (private Metal network; this chain moves to network {want})"));
            }
        }
        out
    }

    /// rc.32: the effective transient-retry bound for source RPCs in the freeze window, in milliseconds.
    pub fn rpc_retry_ms(&self) -> u64 {
        self.source
            .rpc_retry_secs
            .unwrap_or_else(|| DEFAULT_RPC_RETRY_SECS.min(self.source.snapshot_timeout_secs / 2))
            .max(1)
            * 1000
    }

    /// Everything that makes this config unfit for a REAL cut, one line each, across both import
    /// backends (empty = production profile met). Checked at load (refused unless
    /// `ceremony.rehearsal = true`) and again right before the write freeze.
    pub fn production_problems(&self) -> Vec<String> {
        let mut out = self.rehearsal_overrides();
        let c = &self.ceremony;
        if c.allow_inexact_cut {
            out.push("ceremony.allow_inexact_cut = true (the cut must be exactly H)".into());
        }
        if c.simulate_freeze {
            out.push("ceremony.simulate_freeze = true (a real cut freezes the source)".into());
        }
        if c.derive_h_at_arm {
            out.push("ceremony.derive_h_at_arm = true (H comes from the signed event or is typed in, never derived)".into());
        }
        if !self.target.require_lineage_check {
            out.push("target.require_lineage_check = false (the target's block at H must be the source's)".into());
        }
        if self.target.live_sustain_secs == 0 {
            out.push("target.live_sustain_secs = 0 (LIVE needs a sustained window)".into());
        }
        if self.target.post_live_max_idle_secs == 0 {
            out.push("target.post_live_max_idle_secs = 0 (the post-LIVE watch must run)".into());
        }
        if self.target.post_live_probe_cmd.is_none() {
            out.push("target.post_live_probe_cmd is not set (a post-LIVE probe that executes the intended workload is required)".into());
        }
        if c.mode == Mode::Producer {
            for (name, h) in [
                ("on_freeze", &self.hooks.on_freeze),
                ("post_ignite", &self.hooks.post_ignite),
                ("on_live", &self.hooks.on_live),
                ("on_abort", &self.hooks.on_abort),
            ] {
                if h.is_none() {
                    out.push(format!(
                        "hooks.{name} is not set (required in producer mode)"
                    ));
                }
            }
            if c.freeze_strategy != FreezeStrategy::ScheduleAtH {
                out.push("ceremony.freeze_strategy is not \"schedule_at_h\" (pause_at_h is the single-producer rehearsal mode)".into());
            }
            if self.source.quiesce_cmd.is_some() {
                out.push("source.quiesce_cmd is set (a stand-in for \"every producer paused\"; rehearsals only)".into());
            }
            if !c.admission_lock {
                out.push("ceremony.admission_lock = false (the producer must refuse transactions from the freeze on, whatever their expiry)".into());
            }
            // rc.33: a coordinated producer cut runs from an event that binds every producer that can produce before the
            // pause (an uncoordinated config has no event; D-10 covers XPR mainnet).
            if self
                .coordination
                .as_ref()
                .is_some_and(|co| co.event_id.is_some() && co.producer_gate.is_none())
            {
                out.push("coordination.producer_gate is not set (the signed event must bind every producer that can produce before the pause: coord.mjs event --producer-gate yes)".into());
            }
        }
        if let Some(hc) = &self.halt_ceremony {
            if hc.ceremony_contract.is_none() {
                out.push("halt_ceremony.ceremony_contract is not set (the declaration must be checked finalized before the lock refuses its votes)".into());
            }
            if hc.voter_config.is_none() {
                out.push("halt_ceremony.voter_config is not set (the voter must sign this node's own checkpoint, fed by the agent)".into());
            }
            let round = (hc.committee_size as u64).saturating_mul(PRODUCER_TURN_MS);
            if hc.quiescence_ms() < round {
                out.push(format!("halt_ceremony.quiescence_min_ms = {} is shorter than one schedule round ({} producers x 12 blocks x 500 ms = {round} ms)", hc.quiescence_ms(), hc.committee_size));
            }
            if hc.lag_window() < round {
                out.push(format!("halt_ceremony.lag_window_ms = {} is shorter than one schedule round ({round} ms): the largest finality lag over a round is not sampled (0 is rehearsal only)", hc.lag_window()));
            }
            if hc.lag_margin_blocks == 0 {
                out.push("halt_ceremony.lag_margin_blocks = 0 (rehearsal only: the stop window gets no margin over the largest sampled lag)".into());
            }
            for (k, unset) in [
                ("voter_restart_cmd", hc.voter_restart_cmd.is_none()),
                ("voter_check_cmd", hc.voter_check_cmd.is_none()),
                ("voter_stop_cmd", hc.voter_stop_cmd.is_none()),
            ] {
                if unset {
                    out.push(format!("halt_ceremony.{k} is not set (the agent must restart, check and, on an abort, stop the voter itself)"));
                }
            }
            if hc.manifest_cmds.is_empty() {
                out.push("halt_ceremony.manifest_cmds is empty (the target refuses to boot without the halt pair in its manifest)".into());
            }
        }
        match c.import_backend {
            ImportBackend::Upstream => {
                if self
                    .upstream
                    .as_ref()
                    .is_some_and(|u| u.compare_bin.is_none())
                {
                    out.push(
                        "upstream.compare_bin is not set (VERIFIED requires the state comparison)"
                            .into(),
                    );
                }
            }
            ImportBackend::Fork => {
                if self.snapshot.golden_roots.is_none() {
                    out.push("snapshot.golden_roots is not set (fork backend: verify against published goldens; capture_roots is the rehearsal/first-node mode)".into());
                }
            }
        }
        out
    }

    /// XPR MAINNET is cut only by a coordinated ceremony (RISK-REGISTER D-10): without signed
    /// coordination an agent has no fleet gate, no roster and no positive "no abort" check.
    /// `at_arm = false` (config load) asks only for the `[coordination]` section, because the base
    /// config `pulse-cutover await` starts from has no event yet; `at_arm = true` (ARM preflight, the
    /// config `await` derived) also asks for the signed event, and in producer mode a roster and a
    /// quorum of at least 2. API mode needs the signed event but no roster: API nodes are not
    /// members of the producers' quorum. Readiness configs are not ceremonies and are not checked.
    pub fn mainnet_coordination_problems(&self, at_arm: bool) -> Vec<String> {
        let mut out = Vec::new();
        // A shadow (docs/DESIGN-shadow.md) is proven private before the freeze and again before creation, so it is
        // never a real mainnet cut; an API-mode shadow may run alone. A PRODUCER-mode shadow keeps the multi-party
        // controls of a real cut (signed event, roster, quorum ≥ 2), on a "shadow*" coordination network
        // (`shadow::check_config`).
        if self.ceremony.profile != Profile::Ceremony
            || (self.is_shadow() && self.ceremony.mode == Mode::Api)
        {
            return out;
        }
        let Some(co) = &self.coordination else {
            out.push(
                "an XPR MAINNET ceremony must be coordinated: add a [coordination] section (url, network, \
                 coordinator_keys) and arm it through `pulse-cutover await` with the signed event"
                    .into(),
            );
            return out;
        };
        if !at_arm {
            return out;
        }
        if co.event_id.is_none() || co.event_hash.is_none() {
            out.push(
                "an XPR MAINNET ceremony must run from a signed event: coordination.event_id and event_hash are \
                 written by `pulse-cutover await`; run the config it derived"
                    .into(),
            );
        }
        // rc.33: the new chain's id is pinned in the signed event (producers create or join it, API nodes flip to it).
        if self.ceremony.target_chain_id.is_none() && !self.is_shadow() {
            out.push("an XPR MAINNET ceremony needs the new chain's id pinned in the signed event (ceremony.target_chain_id, \
                      written by `await` from the event's target_chain_id: coord.mjs event --target-chain-id)"
                .into());
        }
        if self.ceremony.mode == Mode::Producer {
            if co.roster.is_empty() {
                out.push("an XPR MAINNET producer ceremony needs the event's roster (coordination.roster is empty)".into());
            }
            if co.fleet_quorum < 2 {
                out.push(format!(
                    "an XPR MAINNET producer ceremony needs a fleet quorum of at least 2 (coordination.fleet_quorum = {})",
                    co.fleet_quorum
                ));
            }
            if co.producer_gate.is_none() {
                out.push("an XPR MAINNET producer ceremony needs the event's producer gate (coordination.producer_gate: \
                          every producer that can produce before the pause must be armed with the admission lock)".into());
            }
        }
        out
    }

    /// Rehearsal overrides are refused outright for XPR mainnet, and the allowlist must name real
    /// table names (no wildcards, nothing empty).
    pub fn check_rehearsal_overrides(&self) -> Result<(), String> {
        if let Some(up) = &self.upstream {
            for t in &up.rehearsal_allow_compare_mismatch {
                if t.is_empty()
                    || !t
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                {
                    return Err(format!(
                        "upstream.rehearsal_allow_compare_mismatch entry {t:?} is not a table name \
                         (exact names as xpr_19_table_compare prints them, e.g. \"global_property\")"
                    ));
                }
                if !crate::upstream::KNOWN_COMPARE_DIFFERENCES.contains(&t.as_str()) {
                    return Err(format!(
                        "upstream.rehearsal_allow_compare_mismatch entry {t:?} has no known difference: only {} can be \
                         allowed, and only when the failure matches that table's known signature",
                        crate::upstream::KNOWN_COMPARE_DIFFERENCES.join(", ")
                    ));
                }
            }
        }
        let mut overrides = self.rehearsal_overrides();
        if self.ceremony.rehearsal {
            overrides.push("ceremony.rehearsal = true".into());
        }
        if overrides.is_empty() {
            return Ok(());
        }
        if self
            .ceremony
            .chain_id
            .as_deref()
            .is_some_and(is_xpr_mainnet)
            && !self.is_shadow()
        {
            return Err(format!(
                "rehearsal overrides are refused for XPR MAINNET (ceremony.chain_id {XPR_MAINNET_CHAIN_ID}): {}. \
                 They relax gates a real cut depends on; remove them.",
                overrides.join("; ")
            ));
        }
        Ok(())
    }

    /// A SHADOW ceremony whose config passed `shadow::check_config` (load refuses anything else). The
    /// runtime half (network id, producer schedule) is checked by the machine at ARM and before the freeze.
    pub fn is_shadow(&self) -> bool {
        self.ceremony.shadow && self.shadow.is_some()
    }

    /// The mainnet refusals apply: the chain is XPR mainnet and this is not a shadow ceremony.
    pub fn mainnet_refusals_apply(&self, chain_id: Option<&str>) -> bool {
        chain_id.is_some_and(is_xpr_mainnet) && !self.is_shadow()
    }

    /// Mutating commands (`run`, `loop`, `await`) call this first: a readiness-only config
    /// can never drive a ceremony, whatever else it contains.
    /// `run`/`loop`: the cut height must be known (explicit H, or the rehearsal derive opt-in).
    /// A coordination config with freeze_height = 0 is for `await` only.
    pub fn ensure_h_known(&self) -> Result<(), String> {
        if self.ceremony.freeze_height == 0
            && !(self.ceremony.derive_h_at_arm && self.ceremony.freeze_margin.is_some())
        {
            return Err("ceremony.freeze_height is 0: this config waits for a coordinator event. Run `pulse-cutover await` with it (H comes from the signed event), or set freeze_height"
                .into());
        }
        if let Some(hc) = &self.halt_ceremony {
            if hc.stop_height == 0 {
                return Err("halt_ceremony.stop_height is 0: the agreed stop height P comes from the signed event (`pulse-cutover await`) or is typed in with H"
                    .into());
            }
            if hc.declaration_digest.is_none() {
                return Err("halt_ceremony.declaration_digest is not set: it comes from the signed event (`pulse-cutover await`; coord.mjs event --declaration-digest)"
                    .into());
            }
            if hc.ceremony_contract.is_some() && hc.schedule_version.is_none() {
                return Err("halt_ceremony.schedule_version is not set: it comes from the signed event (`pulse-cutover await`; coord.mjs event --schedule-version)"
                    .into());
            }
            if hc.schedule_sha256.is_none() {
                return Err("halt_ceremony.schedule_sha256 is not set: the published schedule hash comes from the signed event (`pulse-cutover await`; coord.mjs event --schedule-sha256)"
                    .into());
            }
        }
        Ok(())
    }

    pub fn ensure_ceremony_profile(&self) -> Result<(), String> {
        if self.ceremony.profile == Profile::Readiness {
            return Err(
                "this config is a READINESS-ONLY profile ([ceremony] profile = \"readiness\", \
                        written by beacon-install.sh): it reports readiness to mission control and \
                        cannot run a ceremony. Use the ceremony config staged for the event."
                    .into(),
            );
        }
        Ok(())
    }

    /// Remap a nodeos-reported snapshot path into the agent's filesystem view.
    pub fn map_snapshot_path(&self, reported: &str) -> PathBuf {
        match (&self.snapshot.path_map_from, &self.snapshot.path_map_to) {
            (Some(from), Some(to)) if reported.starts_with(from.as_str()) => {
                PathBuf::from(format!("{to}{}", &reported[from.len()..]))
            }
            _ => PathBuf::from(reported),
        }
    }
}

/// The beacon sends a bearer token with every report: only over HTTPS, except to this machine.
/// Parsed with a real URL parser: userinfo is rejected outright (`http://localhost:80@example.org`
/// addresses example.org), and http is allowed only when the PARSED host is exactly
/// localhost / 127.0.0.1 / ::1 (not `localhost.example.org`, not `127.0.0.1.nip.io`).
pub fn check_beacon_url(raw: &str) -> Result<(), String> {
    if raw.is_empty() {
        return Ok(());
    }
    let u =
        url::Url::parse(raw).map_err(|e| format!("beacon.url {raw:?} is not a valid URL: {e}"))?;
    if !u.username().is_empty() || u.password().is_some() {
        return Err(format!("beacon.url {raw:?} contains userinfo (user@host): refused, the real destination would be ambiguous"));
    }
    let host_ok = match u.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() && ip == std::net::Ipv4Addr::LOCALHOST,
        Some(url::Host::Ipv6(ip)) => ip == std::net::Ipv6Addr::LOCALHOST,
        None => false,
    };
    match u.scheme() {
        "https" if u.host().is_some() => Ok(()),
        "http" if host_ok => Ok(()),
        "http" => Err(format!(
            "beacon.url {raw:?} is plain http to a remote host: the bearer token would travel \
             unencrypted. Use https:// (http is allowed only to localhost)"
        )),
        other => Err(format!(
            "beacon.url {raw:?}: scheme {other:?} is not allowed (https only)"
        )),
    }
}
