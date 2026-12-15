//! The cutover ceremony state machine.
//!
//! Forward-only: ARMED -> FROZEN -> SNAPSHOTTED -> VERIFIED -> IGNITED ->
//! LIVE, ABORTED terminal from anywhere before ignition may have started, HALTED (sealed,
//! durable) after it. Each state's step is idempotent so a
//! crashed agent resumes from the journal and simply re-runs the step it died
//! in. Every transition carries evidence (heights, block ids, hashes,
//! durations) into the journal.

use serde_json::json;

use crate::{
    config::{Config, FreezeStrategy, ImportBackend, Mode},
    journal::{Journal, Recovered},
    ops::ChainOps,
    scan,
    state::State,
    upstream, verify,
};

pub struct Machine<'a, O: ChainOps> {
    pub cfg: &'a Config,
    pub ops: &'a O,
    pub journal: Journal,
    pub state: State,
    resumed: bool,
    // Ceremony facts (journal-recovered on resume).
    pub chain_id: Option<String>,
    /// H as resolved at ARM (explicit freeze_height or LIB + freeze_margin).
    pub resolved_h: Option<u64>,
    pub cut_height: Option<u64>,
    pub cut_block_id: Option<String>,
    pub snapshot_file: Option<String>,
    pub sha256: Option<String>,
    pub frozen_ts_ms: Option<u64>,
    pub last_source_block_time: Option<String>,
    /// api mode rollback bookkeeping: did the flip command already run?
    flip_ran: bool,
    /// hyperion rollback bookkeeping: did the /v2 flip command already run?
    hyperion_flip_ran: bool,
    /// api mode rollback bookkeeping: did source.stop_cmd already run?
    source_stopped: bool,
    /// producer mode: did schedule_snapshot(H) succeed at ARM? (If not, the
    /// FROZEN step falls back to an immediate create_snapshot.)
    scheduled: bool,
    /// Last time the coordinator's abort signal was polled (rate limit).
    last_coord_check_ms: u64,
    /// rc.31: rate-limit clock of the quorum-reachability poll, and whether a "unreachable, guard not yet clear" note
    /// was journaled (once per run).
    last_quorum_check_ms: u64,
    quorum_blocked_noted: bool,
    /// rc.31 round 3 (review M-b): producers whose exit mark this ceremony has seen (journaled), loaded lazily.
    exit_marks_seen: Option<std::collections::BTreeSet<String>>,
    /// rc.31 round 4 (review MEDIUM-1): the journaled fleet memory, loaded lazily; and when the relay marks state was
    /// last journaled (rate limit).
    fleet_mem: Option<crate::fleet::FleetMemory>,
    /// rc.31 round 5: the early abort as bound at ARM (config AND signed event), from the ARMED record.
    early_abort_armed: Option<bool>,
    fleet_mem_state_journaled_ms: u64,
    /// Ignition may have started on this node (`ignite_started` journaled BEFORE the ignite
    /// command runs, or IGNITED or later, now or in a previous run). From here on a local
    /// failure SEALS (HALTED + alert) instead of resuming the source.
    reached_ignited: bool,
    /// Identity of the snapshot this ceremony staged (journaled `staged_artifact`).
    staged_sha256: Option<String>,
    /// An operator cleared a previous HALT: continue forward instead of halting on resume.
    unhalted: bool,
    /// The journal ends in an ABORTED whose rollback provably finished (`rollback_done`).
    aborted_rollback_complete: bool,
    /// Rollback steps already journaled as done in this abort episode (resumable rollback).
    rollback_steps_done: Vec<String>,
    rollback_pending: bool,
    /// Upstream backend: the Metal blockchain id create_chain_cmd created (journaled at once).
    target_blockchain_id: Option<String>,
    target_subnet_id: Option<String>,
    /// Upstream backend: create_chain_cmd was started (journaled before it ran).
    create_chain_started: bool,
    /// REHEARSAL ONLY: the different target chain_id `rehearsal_allow_chain_id_change` accepted.
    accepted_target_chain_id: Option<String>,
    /// Upstream backend: boot artifact hashes journaled at VERIFIED (manifest, genesis, config).
    boot_hashes: (Option<String>, Option<String>, Option<String>),
    /// rc.23: this ceremony is joining a target chain other roster members created (`join`): no
    /// fleet gate, no chain creation, no abort check before ignition (the fleet already committed);
    /// past the point of no return (a failure halts).
    joining: bool,
    head_at_pause: Option<u64>,
    /// rc.23: the post-ignition degraded wait (`degraded_continue`): when the first symptom was seen
    /// (patience counts from there, across symptoms), the fleet's highest reported target head and
    /// when it last moved, and the last journaled degraded note (journaled on change only).
    degraded_since_ms: Option<u64>,
    fleet_head: (u64, u64),
    /// When the fleet view first stopped showing a quorum during a degraded wait (None = it shows one).
    fleet_unhealthy_since: Option<u64>,
    degraded_note: String,
    /// The `shadow` value of this journal's ARMED record (None: not armed yet); every later run, join and rollback
    /// must present the same shadow identity (docs/DESIGN-shadow.md).
    armed_shadow: Option<serde_json::Value>,
    /// r30 round 3: the drill root's lock (`<journal dir>/drill/drill.lock`), held for the whole run of a ceremony.
    /// Configs that share a journal directory share `drill/latest.json` but lock different journal files, so the
    /// journal lock alone cannot keep a drill (with another journal name) from starting next to this ceremony. Lock
    /// order everywhere: journal lock, then drill-root lock (drill, `drill --cancel` and the ceremony).
    drill_root_lock: Option<std::fs::File>,
    /// r30 round 5 (review R5-6): the producer's own lock (`drill::producer_lock_base`, keyed by the normalised
    /// producer API, in nodeos's snapshot dir), held like the drill-root lock, so a drill under ANOTHER journal
    /// directory on the same producer cannot run next to this ceremony. Lock order: journal, drill root, producer.
    producer_lock: Option<std::fs::File>,
    /// r30 round 6 (review R6-1): undo only what this journal did. True once this journal recorded a source pause
    /// (`side_effect: source_pause`, written before the pause) / a write freeze (`side_effect: write_freeze`, written
    /// before on_freeze). A rollback resumes the producer and runs on_abort only for what this ceremony did; a
    /// preflight refusal (a busy lock, a producer someone else paused) touches nothing. Journals from older agents
    /// (`undo_tracking` absent on their arming record) keep the previous behaviour (both true).
    paused_by_us: bool,
    /// r30 round 7/8: the producer was found paused by someone else after this ceremony froze writes (an operator
    /// pausing by hand near H, a hook, a scheduler) and the pause was adopted for the cut. Round 8: evidence and display
    /// only; the abort decisions rest on two invariants checked at the action point (`paused_by_us` for a resume, a
    /// fresh "producing" read for reopening writes), never on this flag.
    pause_adopted: bool,
    /// r30 round 8 (review R8-6): an abort journaled that it keeps writes frozen and seals; a run that finds it (after a
    /// crash before the STRANDED transition) completes the strand and touches nothing else.
    strand_intent: bool,
    /// r30 round 7: the operator released an adopted pause (`rollback --force-stranded --i-understand`).
    adopted_released: bool,
    writes_closed_by_us: bool,
    /// rc.32 (F1): the actor whitelist to restore while this journal's admission lock may be in place (recovered).
    admission_lock: Option<Vec<String>>,
    /// rc.32: the lock this journal holds was confirmed on the producer (false: its set failed or never ran).
    admission_lock_applied: bool,
    /// rc.32: lock losses seen by this run (each journaled as `admission_lock_lost`, at most the first 20), for the
    /// burn-off abort detail.
    admission_lock_losses: Vec<serde_json::Value>,
    /// rc.32: transient-retry streaks this run (`src_retry`), so a step can tell an RPC needed retries.
    rpc_retry_streaks: u64,
    /// rc.32 (fleet run r3b): `source_unpaused` records this run (journaled at most 20).
    unpaused_seen: u64,
    /// rc.32 (review): the deadline every source-RPC retry inside the current tick shares (None outside a tick), so one
    /// tick never waits longer than `source.rpc_retry_secs` however many retried calls it makes.
    tick_deadline: Option<u64>,
    /// r30 round 9 (review R9-2): the pause-episode log (journal order, plus this run's records). `paused_by_us` is
    /// derived from it: the LATEST open episode is this ceremony's own.
    pause_events: Vec<crate::journal::PauseEvent>,
    /// r30 round 9: an older agent's journal whose agent demonstrably paused (an open episode of ours before the log).
    legacy_paused: bool,
    /// The older agent's freeze ownership (journaled with `legacy_paused` in the takeover record).
    legacy_froze: bool,
    /// An older agent's journal whose `legacy_takeover` record is not yet durable (see `ensure_legacy_takeover`).
    legacy_takeover_pending: bool,
    /// r30 round 9: this journal ever paused the producer itself (any own episode, open or closed).
    ever_paused_by_us: bool,
    /// r30 round 10: own pause intents need their `source_pause_ack` to count as ours (journals armed by round 10+).
    acks_tracked: bool,
    /// r30 round 10 (model checker, class B): the latest open episode is an own pause intent without its ack (a crash
    /// between the intent and the confirmed pause): ownership unknown, never resumed.
    pause_unknown: bool,
    /// r30 round 9 (review R9-1/R9-3): the current journal segment, and whether this run already started a new one.
    segment: u64,
    segment_started: bool,
    /// r30 round 9 (review R9-F3): the producer state the abort path observed right before it decided to seal, so the
    /// strand's journal text matches the decision (no second, possibly different, read).
    observed_paused: Option<bool>,
    /// The full shadow identity proof passed in THIS run, right before chain creation / ignition: the only thing that
    /// lets a shadow go past the XPR mainnet ignite refusal (never the config flag alone).
    shadow_verified: bool,
    /// Round-2 review: a shadow identity refusal is journaled (sticky across crashes): nothing may resume the source or
    /// run on_abort on this journal again.
    shadow_refused: bool,
    /// Round-2 review: the shadow identity (parts 1-3) was proven in THIS run; an abort or rollback that would resume
    /// the source of a shadow journal needs it, else it refuses without touching the source.
    shadow_proven: bool,
    /// Round-2 review (D-10): the bindings a fresh XPR mainnet ARM authenticated (journaled `mainnet_event_verified`).
    mainnet_binding: Option<serde_json::Value>,
    /// The halt ceremony (docs/HALT-CEREMONY.md): this node's own checkpoint sha256 (VERIFIED), the voter feed it
    /// completed, and the sha256 of the boot manifest with the halt pair (all journal-recovered).
    checkpoint_sha256: Option<String>,
    halt_voter_fed: Option<serde_json::Value>,
    halt_manifest_sha256: Option<String>,
    halt_voter_platform_fed: Option<String>,
    /// The halt ceremony binding of this journal's arming record (Null = without it; None = not armed yet).
    armed_halt: Option<serde_json::Value>,
    /// The operator passed `rollback --force-stranded --i-understand` in this process: in the halt ceremony the only
    /// path on which the agent resumes the producer.
    forced_release: bool,
    /// The arming record predates the halt binding (see `Recovered::armed_halt_unrecorded`).
    armed_halt_unrecorded: bool,
    /// The operator asked to adopt the config's halt binding for such a journal (`--adopt-halt-binding`).
    adopt_halt: bool,
    /// The halt ceremony: this abort could not confirm the voter stopped (why); the rollback that follows is recorded as
    /// incomplete, never as done, so a later `rollback` stops it again.
    halt_voter_stop_failed: Option<String>,
    /// The halt ceremony: the audited branch H+1..head (`halt_window_audit`; loaded from the journal when needed).
    halt_branch: Option<serde_json::Value>,
    /// The halt ceremony: since when the source has been seen producing past the audited head (ms; None = it is not).
    /// The open production episode's start (Some(None) = loaded, none open; None = not loaded from the journal yet).
    halt_producing_since: Option<Option<u64>>,
    /// The head id the guard last saw, and since when it has been the head.
    halt_head_still: Option<(String, u64)>,
    /// Since when the source head has been below P (a resync), and since when it has been unreadable.
    halt_below_p_since: Option<u64>,
    halt_unreadable_since: Option<u64>,
    /// An accepted source finding was journaled as applying (once).
    halt_finding_noted: bool,
    /// The halt ceremony: the finality-lag samples (head − LIB) since ARM in this process: (first sample ms, largest
    /// lag, count).
    halt_lag: Option<(u64, u64, u64)>,
}

/// What `pulse-cutover rollback` did. `failed` lists every step that did not succeed; the
/// command exits 4 ("rollback attempted, incomplete") unless it is empty.
#[derive(Debug, Clone, PartialEq)]
pub struct RollbackOutcome {
    pub state: State,
    pub failed: Vec<String>,
    pub notes: Vec<String>,
    /// The journal already ended in a complete rollback: nothing was done again.
    pub already: bool,
}

/// Hydration predicate over a hyperion-rs /v2/health document. Two ways in:
///
/// 1. Every service OK and the Indexer caught up (last_indexed_block within
///    `max_lag` of the RPC head, or at/past the cut).
/// 2. **Idle at the cut**: the chain presents head <= cut and nothing has
///    streamed yet — hyperion-rs then reports `Indexer: Warning` with
///    `last_indexed_block: 0` (observed live on an idle imported chain: an
///    all-OK gate deadlocks). With zero post-cut blocks the indexer is
///    caught up by definition; every NON-indexer service must still be OK.
///    Honest caveat: this arm cannot distinguish "nothing to index" from a
///    broken SHiP connection — the post-LIVE continuity proof (first write
///    appearing in /v2) is the definitive check, and a real migration has
///    traffic immediately.
pub fn hyperion_hydrated(
    health: &serde_json::Value,
    cut: u64,
    max_lag: u64,
) -> Option<serde_json::Value> {
    let services = health.get("health")?.as_array()?;
    if services.is_empty() {
        return None;
    }
    let status_ok = |s: &&serde_json::Value| s.get("status").and_then(|v| v.as_str()) == Some("OK");
    let all_ok = services.iter().all(|s| status_ok(&s));
    let non_indexer_ok = services
        .iter()
        .filter(|s| s.get("service").and_then(|v| v.as_str()) != Some("Indexer"))
        .all(|s| status_ok(&s));
    let field = |service: &str, key: &str| -> Option<u64> {
        services
            .iter()
            .find(|s| s.get("service").and_then(|v| v.as_str()) == Some(service))
            .and_then(|s| s.get("service_data")?.get(key)?.as_u64())
    };
    let last_indexed = field("Indexer", "last_indexed_block")?;
    let rpc_head = field("PulseVM-RPC", "head_block_num").unwrap_or(cut);
    let caught_up = all_ok && (last_indexed + max_lag >= rpc_head || last_indexed >= cut);
    let idle_at_cut = non_indexer_ok && rpc_head <= cut && last_indexed == 0;
    (caught_up || idle_at_cut).then(|| {
        json!({
            "last_indexed_block": last_indexed,
            "rpc_head": rpc_head,
            "cut_height": cut,
            "idle_at_cut": idle_at_cut && !caught_up,
        })
    })
}

/// What one poll of the coordinator's relay says about this event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortPoll {
    /// A valid signed abort for this event.
    Aborted,
    /// The relay answered and carries no abort for this event.
    Clear,
    /// Not asked (rate limit) or the relay did not answer: NOT evidence of "no abort".
    Unknown,
}

/// `Machine::coordinator_aborted` without borrowing the machine (the upstream pipeline polls it
/// while its progress callback holds the journal). `last` is the rate-limit clock.
fn coordinator_abort_poll<O: ChainOps>(cfg: &Config, ops: &O, last: &mut u64, force: bool) -> bool {
    coordinator_abort_state(cfg, ops, last, force) == AbortPoll::Aborted
}

fn coordinator_abort_state<O: ChainOps>(
    cfg: &Config,
    ops: &O,
    last: &mut u64,
    force: bool,
) -> AbortPoll {
    let Some(co) = cfg.coordination.as_ref() else {
        return AbortPoll::Clear;
    };
    let Some(id) = co.event_id.as_deref() else {
        return AbortPoll::Clear;
    };
    // An abort this node already saw is final, whatever the relay serves now (await tombstones).
    if crate::coord::is_tombstoned(cfg, id) {
        return AbortPoll::Aborted;
    }
    let now = ops.now_ms();
    if !force && now.saturating_sub(*last) < 3000 {
        return AbortPoll::Unknown;
    }
    *last = now;
    let url = format!("{}/api/coord/{}", co.url.trim_end_matches('/'), co.network);
    match ops.get_json(&url) {
        Ok(Some(doc)) if doc.is_object() => {
            if crate::coord::aborted(&doc, &co.coordinator_keys, &co.network, id) {
                crate::coord::record_tombstone(
                    cfg,
                    id,
                    "aborted",
                    "signed abort seen by the ceremony",
                );
                AbortPoll::Aborted
            } else if co.event_hash.is_some()
                && crate::coord::carries_event(
                    &doc,
                    &co.coordinator_keys,
                    &co.network,
                    id,
                    co.event_hash.as_deref(),
                )
            {
                // rc.29: only with the accepted payload's hash (a config without it, e.g. derived by rc.28, cannot tell
                // this event from another payload signed under the same id): no hash = unknown before create/ignite.
                AbortPoll::Clear
            } else {
                // rc.29: a 200 without our signed event (e.g. `{}` from a relay that lost its store) is not "no abort".
                AbortPoll::Unknown
            }
        }
        _ => AbortPoll::Unknown,
    }
}

/// rc.31: what one look at the relay says about whether this event's quorum can still be reached.
#[derive(Debug, Clone, PartialEq)]
pub enum QuorumPoll {
    /// Not asked (rate limit, no roster), the relay did not answer, or the quorum may still be reached.
    Reachable,
    /// Provably unreachable (`fleet::quorum_unreachable`) and, for a node that froze writes, the resume guard passes on
    /// the same view: stop waiting and abort.
    Unreachable(serde_json::Value),
    /// Provably unreachable, but the resume guard would refuse on this view (a member missing, stale, ...): keep
    /// waiting; the fleet timeout (or a signed abort) still ends the wait as before.
    GuardBlocked(serde_json::Value, String),
}

/// rc.31: the relay status document prepared as `Machine::fleet_status` prepares it (foreign-H reports neutralised,
/// creation evidence annotated), from one read.
fn prepare_status(
    cfg: &Config,
    resolved_h: Option<u64>,
    mut doc: serde_json::Value,
) -> Option<serde_json::Value> {
    let co = cfg.coordination.as_ref()?;
    if !doc.is_object() {
        return None;
    }
    let h = resolved_h?;
    crate::fleet::drop_foreign_ceremonies(&mut doc, &co.network, h);
    crate::fleet::annotate_evidence(&mut doc, &co.network, co.event_id.as_deref(), h);
    Some(doc)
}

/// rc.31: judge quorum reachability on a prepared status document. `frozen` = this node froze writes for the event
/// (FROZEN..VERIFIED, producer mode): then an early abort also needs the resume guard to pass on the same view.
fn quorum_verdict(
    cfg: &Config,
    resolved_h: Option<u64>,
    status: &serde_json::Value,
    frozen: bool,
    mem: &crate::fleet::FleetMemory,
) -> QuorumPoll {
    let (Some(co), Some(h)) = (cfg.coordination.as_ref(), resolved_h) else {
        return QuorumPoll::Reachable;
    };
    let me = cfg
        .beacon
        .as_ref()
        .map(|b| (b.producer.clone(), crate::beacon::instance_id(cfg)));
    let me_ref = me.as_ref().map(|(p, i)| (p.as_str(), i.as_str()));
    let Some(proof) = crate::fleet::quorum_unreachable_with(status, co, me_ref, h, mem) else {
        return QuorumPoll::Reachable;
    };
    if frozen {
        if let Err(why) = crate::fleet::resume_guard_with(Some(status), co, me_ref, false, mem) {
            return QuorumPoll::GuardBlocked(proof, why);
        }
    }
    QuorumPoll::Unreachable(proof)
}

/// rc.31: one rate-limited (10 s unless `force`) read of the relay for `quorum_verdict`. Without a roster, an event id
/// or an answer from the relay: Reachable (absent data never proves anything).
fn quorum_poll<O: ChainOps>(
    cfg: &Config,
    ops: &O,
    resolved_h: Option<u64>,
    last: &mut u64,
    force: bool,
) -> Option<serde_json::Value> {
    let co = cfg.coordination.as_ref()?;
    if co.roster.is_empty() || co.event_id.is_none() || cfg.ceremony.mode != Mode::Producer {
        return None;
    }
    let now = ops.now_ms();
    if !force && *last != 0 && now.saturating_sub(*last) < 10_000 {
        return None;
    }
    *last = now.max(1);
    let url = format!("{}/api/status", co.url.trim_end_matches('/'));
    match ops.get_json(&url) {
        Ok(Some(doc)) => prepare_status(cfg, resolved_h, doc),
        _ => None,
    }
}

/// The halt ceremony's emptiness audit (`halt_window_audit`): the branch H+1..`through` as one hash-linked chain of
/// empty blocks whose top is the head (`head_id`) read before and after the walk, LIB at that time, every block id
/// (`ids`, for H+1 upward), the id of block P and a digest of the ids. A block id commits to every block below it, so a
/// later read whose head id is the audited one describes the same branch.
fn halt_window_record(
    h: u64,
    through: u64,
    p: u64,
    head_id: &str,
    lib: u64,
    ids: &[String],
) -> serde_json::Value {
    use sha2::Digest;
    let p_block_id = p
        .checked_sub(h + 1)
        .and_then(|i| usize::try_from(i).ok())
        .and_then(|i| ids.get(i));
    json!({"h": h, "through": through, "p": p, "p_block_id": p_block_id, "head_id": head_id.to_lowercase(),
        "lib": lib, "blocks": ids.len(), "ids": ids,
        "ids_sha256": hex::encode(sha2::Sha256::digest(ids.join("\n").as_bytes()))})
}

/// The id an audited branch record holds for block `n` (None: outside H+1..through, or an older record without ids).
fn branch_id_at(rec: &serde_json::Value, n: u64) -> Option<String> {
    let h = rec["h"].as_u64()?;
    let i = usize::try_from(n.checked_sub(h + 1)?).ok()?;
    rec["ids"]
        .as_array()?
        .get(i)?
        .as_str()
        .map(str::to_lowercase)
}

/// The audited branch this journal recorded: the first full `halt_window_audit` (with `ids`), with every later delta
/// (`fork`, `ids_above_fork`) folded in. None: none yet.
fn journaled_halt_window(path: &std::path::Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut branch: Option<serde_json::Value> = None;
    for rec in text
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| v["data"].get("halt_window_audit").cloned())
        .filter(|a| a.is_object())
    {
        if rec["ids"].is_array() {
            branch = Some(rec);
            continue;
        }
        let (Some(base), Some(fork), Some(above)) = (
            branch.as_ref(),
            rec["fork"].as_u64(),
            rec["ids_above_fork"].as_array(),
        ) else {
            continue;
        };
        let h = base["h"].as_u64().unwrap_or(0);
        let keep = usize::try_from(fork.saturating_sub(h)).unwrap_or(0);
        let mut ids: Vec<serde_json::Value> = base["ids"].as_array().cloned().unwrap_or_default();
        ids.truncate(keep);
        ids.extend(above.iter().cloned());
        let mut full = rec.clone();
        if let Some(o) = full.as_object_mut() {
            o.remove("ids_above_fork");
            o.insert("ids".into(), json!(ids));
        }
        branch = Some(full);
    }
    branch
}

/// rc.31 round 4 (review MEDIUM-1): this journal's fleet memory for `event`: peers seen VERIFIED-or-later, the relay's
/// marks state (first state id, highest generation journaled) and whether it ever went backwards.
fn journaled_fleet_memory(path: &std::path::Path, event: &str) -> crate::fleet::FleetMemory {
    let mut mem = crate::fleet::FleetMemory::default();
    let text = std::fs::read_to_string(path).unwrap_or_default();
    for v in text
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
    {
        let d = &v["data"];
        if d["event_id"].as_str() != Some(event) {
            continue;
        }
        for p in d["peers_seen_verified"].as_array().into_iter().flatten() {
            if let Some(p) = p.as_str() {
                mem.verified_peers.insert(p.to_string());
            }
        }
        if let (Some(id), Some(g)) = (
            d["relay_marks_state"]["state_id"].as_str(),
            d["relay_marks_state"]["generation"].as_u64(),
        ) {
            match &mem.relay_state {
                None => mem.relay_state = Some((id.to_string(), g)),
                Some((jid, jg)) if jid == id && g > *jg => {
                    mem.relay_state = Some((id.to_string(), g))
                }
                Some((jid, _)) if jid != id => mem.relay_regressed = true,
                _ => {}
            }
        }
        if d["relay_marks_regressed"].as_bool() == Some(true) {
            mem.relay_regressed = true;
        }
    }
    mem
}

/// What a fresh relay view adds to `mem` (no journaling): its VERIFIED-or-later peers, and the marks state checks.
/// The second value says why the relay's marks are no longer trusted, when this view shows it for the first time.
fn merged_fleet_memory(
    cfg: &Config,
    doc: &serde_json::Value,
    mem: &crate::fleet::FleetMemory,
) -> (crate::fleet::FleetMemory, Option<String>) {
    let mut m = mem.clone();
    let Some(co) = cfg.coordination.as_ref() else {
        return (m, None);
    };
    let me = cfg
        .beacon
        .as_ref()
        .map(|b| (b.producer.clone(), crate::beacon::instance_id(cfg)));
    m.verified_peers.extend(crate::fleet::peers_seen_verified(
        doc,
        co,
        me.as_ref().map(|(p, i)| (p.as_str(), i.as_str())),
    ));
    let mut regressed_why = None;
    if let Some(ms) = crate::fleet::marks_state(doc, co) {
        let (id, g) = (ms["state_id"].as_str(), ms["generation"].as_u64());
        if ms["complete"].as_bool() == Some(false) {
            regressed_why = Some("the relay reports the event's marks as incomplete".to_string());
        } else if let (Some(id), Some(g)) = (id, g) {
            match &m.relay_state {
                None => m.relay_state = Some((id.to_string(), g)),
                Some((jid, jg)) if jid != id || g < *jg => {
                    regressed_why = Some(format!(
                        "relay marks state {jid}/{jg} journaled, {id}/{g} now"
                    ));
                }
                Some(_) => m.relay_state = Some((id.to_string(), g)),
            }
        }
    }
    if regressed_why.is_some() {
        m.relay_regressed = true;
    }
    (m, regressed_why)
}

/// rc.31 round 3 (review M-b): the exit marks this journal recorded for `event` (`exit_marks_seen` evidence).
fn journaled_exit_marks(path: &std::path::Path, event: &str) -> std::collections::BTreeSet<String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["data"]["event_id"].as_str() == Some(event))
        .flat_map(|v| {
            v["data"]["exit_marks_seen"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter_map(|p| p.as_str().map(str::to_string))
        .collect()
}

/// The target chain ids from the last journaled `join` record (blockchain_id, subnet_id).
fn journaled_join_ids(path: &std::path::Path) -> Option<(String, Option<String>)> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find_map(|v| {
            let j = &v["data"]["join"];
            j["blockchain_id"]
                .as_str()
                .map(|b| (b.to_string(), j["subnet_id"].as_str().map(str::to_string)))
        })
}

/// The protocol upgrade schedule as VERIFIED (or an accepted `reverified` record) journaled it: the latest record
/// carrying both `protocol_upgrades` and `protocol_schedule_hash`, rebuilt and re-hashed (rc.27 review: the schedule's
/// maximum version and empty-schedule exception come from what the fleet compared, never from a file that can change).
/// None = no such record (a journal from an older agent).
fn journaled_protocol_schedule(
    path: &std::path::Path,
) -> Option<Result<upstream::ProtocolSchedule, String>> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find_map(|v| {
            let d = &v["data"];
            let (Some(list), Some(hash)) = (
                d["protocol_upgrades"].as_array(),
                d["protocol_schedule_hash"].as_str(),
            ) else {
                return None;
            };
            let rebuilt = upstream::ProtocolSchedule::parse(
                json!({"protocol_upgrades": list}).to_string().as_bytes(),
            );
            Some(match rebuilt {
                Ok(s) if s.hash == hash => Ok(s),
                Ok(s) => Err(format!(
                    "journaled protocol schedule does not match its journaled hash ({} != {hash})",
                    s.hash
                )),
                Err(e) => Err(format!("journaled protocol schedule is invalid: {e}")),
            })
        })
}

/// What the upstream verification produced (SNAPSHOTTED→VERIFIED and `join --reverify` share it, rc.25 F5).
struct UpstreamVerified {
    sha256: String,
    file_size: u64,
    outcome: upstream::UpstreamOutcome,
    boot: serde_json::Value,
    boot_hashes: (Option<String>, Option<String>, Option<String>),
    table_compare: String,
    cut_height: u64,
    cut_block_id: String,
    chain_id: String,
    started: u64,
    /// rc.27: the new chain's protocol upgrade schedule (validated against the cut).
    protocol: upstream::ProtocolSchedule,
}

impl UpstreamVerified {
    /// The evidence the fleet compares (the beacon's snapshot_sha256 / fingerprints_digest / boot_genesis_sha256).
    fn fleet_evidence(&self) -> serde_json::Value {
        let fingerprints = self
            .outcome
            .state_root
            .as_ref()
            .map(|r| json!({"upstream_state_root": r}));
        json!({"snapshot_sha256": self.sha256, "boot_genesis_sha256": self.boot_hashes.1,
            "fingerprints_digest": fingerprints.map(|f| crate::beacon::fingerprints_digest(&f)),
            "protocol_schedule_hash": self.protocol.hash})
    }
}

/// rc.32 (fleet run r3b, review): one tick of [`Machine::hold_source_sealed`] for code that holds only the ops and the
/// journal (the upstream pipeline's poll callback). A source that produces although this ceremony's pause is open gets
/// the same bookkeeping as [`Machine::src_pause`]: `own_pause_released_externally` closes the episode, a
/// `side_effect: source_pause` intent opens the next one BEFORE the RPC, and a confirming read journals its
/// `source_pause_ack`. The pause events are returned in `events` for the machine to replay into memory afterwards.
/// The admission lock is re-applied. Journal records are capped by `records` (the pause bookkeeping never is).
/// `repause = false` (the halt ceremony: the voter owns the pause): only the admission lock is re-asserted.
#[allow(clippy::too_many_arguments)]
fn reassert_seal<O: ChainOps>(
    ops: &O,
    journal: &mut crate::journal::Journal,
    stage: State,
    repause: bool,
    lock_on: bool,
    acks_tracked: bool,
    episode: &mut usize,
    events: &mut Vec<crate::journal::PauseEvent>,
    records: &mut u32,
) {
    use crate::config::ADMISSION_LOCK_SENTINEL as S;
    use crate::journal::PauseEvent;
    if repause && matches!(ops.producer_paused(), Ok(false)) {
        let _ = journal.evidence(stage, json!({"own_pause_released_externally": true, "episode": *episode,
            "note": "the producer is producing although this ceremony's pause was open (a nodeos restart clears the runtime pause)"}));
        events.push(PauseEvent::Resume);
        *episode += 1;
        let _ = journal.evidence(
            stage,
            json!({"side_effect": "source_pause", "episode": *episode}),
        );
        events.push(PauseEvent::Pause { ours: true });
        let r = ops.pause(); // ungated: this ceremony's own re-pause (the pipeline callback excludes shadow journals)
        let confirmed = r.is_ok() && matches!(ops.producer_paused(), Ok(true));
        if confirmed && acks_tracked {
            let _ = journal.evidence(stage, json!({"source_pause_ack": *episode}));
            events.push(PauseEvent::Ack);
        }
        let head = ops.source_info().ok().map(|i| i.head_block_num);
        if *records < 20 {
            *records += 1;
            let _ = journal.evidence(stage, json!({"source_unpaused": {"at": "verification", "head": head,
                "repaused": confirmed, "result": format!("{r:?}"),
                "note": "the source produced although this ceremony paused it (a nodeos restart clears the runtime pause): paused again"}}));
        }
    }
    if lock_on {
        let sentinel = vec![S.to_string()];
        if let Ok(Some(l)) = ops.actor_whitelist() {
            if l != sentinel {
                let r = ops.set_actor_whitelist(&sentinel); // ungated: re-asserts this ceremony's own lock (no shadow journal)
                if *records < 20 {
                    *records += 1;
                    let head = ops.source_info().ok().map(|i| i.head_block_num);
                    let mut rec = json!({"admission_lock_lost": {"at": "verification", "head": head, "found": l,
                        "reapplied": r.is_ok()}});
                    if r.is_ok() {
                        rec["admission_lock_reapplied"] = json!(true);
                    }
                    let _ = journal.evidence(stage, rec);
                }
            }
        }
    }
}

/// The halt ceremony's quiescence: `quiescence_polls`, raised so that the polls span at least `min_ms`.
pub fn halt_quiescence_polls(quiescence_polls: u32, poll_ms: u64, min_ms: u64) -> u32 {
    let needed = min_ms.div_ceil(poll_ms.max(1));
    quiescence_polls.max(u32::try_from(needed).unwrap_or(u32::MAX))
}

/// r30 round 9 (review R9-F1/F2): how long a producer-paused read that ERRORS is retried before it counts as unknown.
const PAUSE_READ_RETRY_MS: u64 = 30_000;

/// rc.32 (fleet run r3): the prefix of the error a source RPC returns once its transient-retry bound
/// (`source.rpc_retry_secs`) ran out. The freeze-window waits turn it into an abort instead of exiting.
pub const SOURCE_UNREACHABLE: &str = "source unreachable";

/// rc.32 (fleet run r3): an error a nodeos restart or a brief outage produces (connection refused or reset, a timeout,
/// a broken connection, HTTP 5xx), as opposed to an answer that is wrong.
pub fn transient_rpc_error(e: &str) -> bool {
    // nodeos answers HTTP 500 for deterministic chain exceptions too (a JSON body with `code` and `error.name`): that
    // is a real answer, not an outage, and is never retried.
    if let Some(i) = e.find("HTTP 500: ") {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(e[i + 10..].trim()) {
            if v.get("code").is_some() && v["error"].get("name").is_some() {
                return false;
            }
        }
    }
    let l = e.to_ascii_lowercase();
    [
        "connection refused",
        "connection reset",
        "connection aborted",
        "timed out",
        "timeout",
        "broken pipe",
        "unexpected eof",
        "network error",
        "http 500",
        "http 502",
        "http 503",
        "http 504",
    ]
    .iter()
    .any(|k| l.contains(k))
}

/// r30 round 7: why an abort of a ceremony whose producer someone else paused seals instead of rolling back.
/// r30 round 13: the error a resume returns when its RPC answered ok but a confirming read still shows the producer
/// paused (ownership of that pause is then unknown).
const RESUME_IGNORED: &str = "the resume RPC answered ok but the producer is still paused";

/// The halt ceremony: the decision a voter stop belongs to, journaled before the stop (`Machine::halt_stop_voter`).
#[derive(Debug, Clone, Copy)]
enum VoterStopIntent {
    /// A rollback (operator or automatic): `rollback_requested`, then the stop.
    Rollback { by: &'static str },
    /// An abort past the freeze: `strand_intent`, then the stop, then the strand.
    Strand,
}

/// The halt ceremony's view of the source branch at one guard call.
#[derive(Debug, Clone)]
enum HaltBranch {
    /// On the audited branch (or the new one was audited from the fork point and is acceptable).
    Same,
    /// Not decided yet, waited out with the lock held (a resync below P, an unreadable source), each bounded.
    Pending(String),
    /// Refused: the reason and the detail (with `finding`).
    Refuse(String, serde_json::Value),
}

/// The finding the operator accepted after ignition (`unhalt --accept-source-finding`), the latest one.
fn journaled_accepted_finding(path: &std::path::Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find_map(|v| v["data"].get("halt_source_finding_accepted").cloned())
}

/// The old-chain finding of this journal's latest HALT, for `unhalt --accept-source-finding`: only a halt after
/// ignition (`halted_from` IGNITED) whose detail names an acceptable finding (`transaction`, `p_replaced`, `unreadable`).
pub fn halted_source_finding(
    path: &std::path::Path,
    halted_from: State,
) -> Result<serde_json::Value, String> {
    if halted_from != State::Ignited {
        return Err(format!(
            "--accept-source-finding applies only to a HALT after ignition (this one halted from {halted_from})"
        ));
    }
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let detail = text
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v["kind"] == "transition" && v["state"] == "HALTED")
        .map(|v| v["data"]["detail"].clone())
        .ok_or("no HALTED transition in this journal")?;
    match detail["finding"].as_str() {
        Some("transaction" | "p_replaced" | "unreadable") => Ok(detail),
        other => Err(format!(
            "the HALT names no acceptable old-chain finding ({other:?}): --accept-source-finding does not apply; \
             nothing was changed"
        )),
    }
}

/// Whether a finding is the one the operator accepted: the same kind and, for a transaction, the same blocks (number,
/// id, count); for a replaced P, the same new id. An unreadable source is accepted as such.
pub fn finding_matches(accepted: &serde_json::Value, found: &serde_json::Value) -> bool {
    let kind = found["finding"].as_str();
    if kind.is_none() || accepted["finding"].as_str() != kind {
        return false;
    }
    match kind {
        Some("transaction") => {
            let key = |v: &serde_json::Value| -> Vec<(Option<u64>, Option<String>, Option<u64>)> {
                v["blocks"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|b| {
                                (
                                    b["block"].as_u64(),
                                    b["id"].as_str().map(str::to_lowercase),
                                    b["transactions"].as_u64(),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            };
            key(accepted) == key(found)
        }
        Some("p_replaced") => accepted["now"] == found["now"],
        Some("unreadable") => true,
        _ => false,
    }
}

/// The halt ceremony's emptiness audit walk is bounded by at least this long (or `source.rpc_retry_secs` when longer).
const HALT_WALK_MIN_MS: u64 = 300_000;

/// The halt ceremony: why a ceremony that froze is stranded instead of rolled back, and what the operator does.
const HALT_STRAND_WHY: &str = "the halt ceremony: once the freeze started this agent never resumes the producer and \
    never lifts the admission lock or the edge freeze on its own, because the producer's voter is still armed and pauses \
    it at P (a reopened producer would take transactions into H+1..P). The lock is HELD and re-asserted while this agent \
    runs. To roll back: (1) stop the voter on this producer (`systemctl stop <voter unit>`) and confirm it is stopped; \
    (2) stop this agent (`cutover.sh abort`, or SIGTERM); (3) `pulse-cutover rollback --config <file> --force-stranded \
    --i-understand` resumes the producer, restores its whitelist and reopens writes (journaled)";

const EXTERNAL_PAUSE_HELD: &str = "the source producer was paused by someone else after this ceremony froze writes \
    (adopted for the cut): this ceremony never resumes another process's pause and never reopens writes into a paused \
    chain. Find out who paused it; then `pulse-cutover rollback --config <file> --force-stranded --i-understand` resumes \
    it and reopens writes (journaled), or `pulse-cutover join` follows a LIVE fleet";

impl<'a, O: ChainOps> Machine<'a, O> {
    pub fn new(cfg: &'a Config, ops: &'a O, journal: Journal, recovered: Recovered) -> Self {
        let resumed = recovered.state.is_some();
        let state = recovered.state.unwrap_or(State::Armed);
        // A resumed agent must assume any side effect it journaled as STARTED may have applied
        // (the flip runs inside IGNITED, before FLIPPED is journaled).
        let started = |name: &str| recovered.side_effects.iter().any(|s| s == name);
        let flip_ran = matches!(state, State::Flipped | State::Live) || started("flip_cmd");
        let hyperion_flip_ran =
            matches!(state, State::Flipped | State::Live) || started("hyperion_flip_cmd");
        let source_stopped = started("source_stop_cmd");
        let scheduled = recovered.scheduled;
        let reached_ignited = recovered.reached_ignited;
        let staged_sha256 = recovered.staged_sha256.clone();
        let unhalted = recovered.unhalted;
        let aborted_rollback_complete = recovered.aborted_rollback_complete;
        let rollback_steps_done = recovered.rollback_steps_done.clone();
        let rollback_pending = recovered.rollback_pending;
        let joining = recovered.side_effects.iter().any(|s| s == "join");
        let legacy_undo = recovered.undo_tracking == Some(false);
        // r30 round 8 (review R8-3): an older agent's journal never fabricates ownership. Its pause is ours only when
        // that agent demonstrably reached its pause step (a journaled pause head, a state past FROZEN, or a strand,
        // which pauses); its freeze only when it reached FROZEN.
        let derived_paused = legacy_undo
            && (recovered.head_at_pause.is_some()
                || matches!(
                    state,
                    State::Snapshotted
                        | State::Verified
                        | State::Ignited
                        | State::Flipped
                        | State::Live
                        | State::Halted
                        | State::Stranded
                ));
        let derived_froze = legacy_undo
            && recovered.segment == 0
            && (recovered.frozen_ts_ms.is_some()
                || matches!(
                    state,
                    State::Frozen
                        | State::Snapshotted
                        | State::Verified
                        | State::Ignited
                        | State::Flipped
                        | State::Live
                        | State::Halted
                        | State::Stranded
                ));
        // r30 round 14 (model R13-B): derive the older agent's ownership ONCE, from the journal as that agent left it,
        // and journal it, so a state this agent writes later (a strand over someone else's pause) never counts as the
        // older agent's pause. The record is written by `ensure_legacy_takeover`, the first thing every command does:
        // a command whose takeover record cannot be made durable refuses before any side effect or other record
        // (otherwise a later run could re-derive ownership from a strand this agent wrote).
        let (legacy_paused, legacy_froze) = match recovered.legacy_takeover {
            Some(t) if legacy_undo => t,
            _ => (derived_paused, derived_froze),
        };
        let legacy_takeover_pending = legacy_undo && recovered.legacy_takeover.is_none();
        // r30 round 7: an operator's forced release of an adopted external pause makes that pause ours to resume.
        let adopted_released = started("external_pause_release");
        // r30 round 9 (review R9-2): ownership is the LATEST open pause episode, never "some pause of ours ever".
        // r30 round 10: journals armed by round 10+ record a pause ack; an own intent without it is ownership unknown.
        // A journal with no arming record yet (None) is new: this run arms it with acks.
        let acks_tracked = recovered.pause_ack_tracking != Some(false);
        let eps =
            crate::journal::pause_episodes(&recovered.pause_events, legacy_paused, acks_tracked);
        let (paused_by_us, pause_adopted, ever_paused_by_us, pause_unknown) =
            (eps.ours, eps.external, eps.ever_ours, eps.unknown);
        let writes_closed_by_us = legacy_froze || recovered.writes_closed;
        let strand_intent = recovered.strand_intent;
        let create_chain_started =
            recovered.side_effects.iter().any(|s| s == "create_chain") || joining;
        Machine {
            cfg,
            ops,
            journal,
            state,
            resumed,
            chain_id: recovered.chain_id.or_else(|| cfg.ceremony.chain_id.clone()),
            resolved_h: recovered.resolved_h.or(if cfg.ceremony.freeze_height > 0 {
                Some(cfg.ceremony.freeze_height)
            } else {
                None
            }),
            cut_height: recovered.cut_height,
            cut_block_id: recovered.cut_block_id,
            snapshot_file: recovered.snapshot_file,
            sha256: recovered.sha256,
            frozen_ts_ms: recovered.frozen_ts_ms,
            last_source_block_time: recovered.last_source_block_time,
            flip_ran,
            hyperion_flip_ran,
            source_stopped,
            scheduled,
            last_coord_check_ms: 0,
            last_quorum_check_ms: 0,
            quorum_blocked_noted: false,
            exit_marks_seen: None,
            fleet_mem: None,
            early_abort_armed: None,
            fleet_mem_state_journaled_ms: 0,
            reached_ignited,
            staged_sha256,
            unhalted,
            aborted_rollback_complete,
            rollback_steps_done,
            rollback_pending,
            target_blockchain_id: recovered.target_blockchain_id,
            target_subnet_id: recovered.target_subnet_id,
            create_chain_started,
            accepted_target_chain_id: recovered.accepted_target_chain_id,
            boot_hashes: (
                recovered.boot_manifest_sha256,
                recovered.boot_genesis_sha256,
                recovered.boot_chain_config_sha256,
            ),
            joining,
            head_at_pause: recovered.head_at_pause,
            degraded_since_ms: recovered.degraded_since_ms,
            fleet_head: (0, 0),
            fleet_unhealthy_since: None,
            degraded_note: String::new(),
            armed_shadow: recovered.armed_shadow,
            drill_root_lock: None,
            producer_lock: None,
            paused_by_us,
            pause_adopted,
            strand_intent,
            adopted_released,
            writes_closed_by_us,
            admission_lock: recovered.admission_lock.clone(),
            admission_lock_applied: recovered.admission_lock_applied,
            admission_lock_losses: vec![],
            rpc_retry_streaks: 0,
            unpaused_seen: 0,
            tick_deadline: None,
            pause_events: recovered.pause_events.clone(),
            legacy_paused,
            legacy_froze,
            legacy_takeover_pending,
            ever_paused_by_us,
            acks_tracked,
            pause_unknown,
            segment: recovered.segment,
            segment_started: false,
            observed_paused: None,
            shadow_verified: false,
            shadow_refused: recovered.shadow_refused,
            shadow_proven: false,
            mainnet_binding: recovered.mainnet_event_binding,
            checkpoint_sha256: recovered.checkpoint_sha256,
            halt_voter_fed: recovered.halt_voter_fed,
            halt_manifest_sha256: recovered.halt_manifest_sha256,
            halt_voter_platform_fed: recovered.halt_voter_platform_fed,
            armed_halt: recovered.armed_halt.clone(),
            forced_release: false,
            armed_halt_unrecorded: recovered.armed_halt_unrecorded,
            adopt_halt: false,
            halt_voter_stop_failed: None,
            halt_branch: None,
            halt_producing_since: None,
            halt_head_still: None,
            halt_below_p_since: None,
            halt_unreadable_since: None,
            halt_finding_noted: false,
            halt_lag: None,
        }
    }

    /// A SHADOW that cannot prove its identity may be pointed at a REAL producer (one its peers may have paused for a real
    /// cut): it ends without touching the source. No resume, no hooks, no unstage; the journal records ABORTED with a
    /// completed (empty) rollback so a later `rollback` cannot resume anything either. Past chain creation it halts.
    fn shadow_refuse(&mut self, reason: &str, detail: serde_json::Value) -> Result<(), String> {
        if self.past_point_of_no_return() {
            return self.halt(reason, detail);
        }
        if !self.shadow_refused {
            // Round-2 review: the FIRST durable record makes the refusal authoritative (journal replay recovers it), so a
            // crash between this and the ABORTED / rollback_done records can never reopen a rollback that resumes the source.
            self.journal.evidence(
                self.state,
                json!({"shadow_refused": true, "reason": reason}),
            )?;
            self.shadow_refused = true;
            self.journal.error(
                self.state,
                reason,
                json!({"detail": detail, "shadow_refused": true}),
            )?;
        }
        self.finish_shadow_refusal(reason)
    }

    /// Idempotent tail of a shadow refusal (also run by a later `run` / `rollback` that finds a journaled refusal whose
    /// ABORTED or rollback_done record is missing): never resumes, never runs a hook, never unstages.
    fn finish_shadow_refusal(&mut self, reason: &str) -> Result<(), String> {
        if self.past_point_of_no_return() {
            return Ok(()); // halted (or halting): a human decides; nothing here resumes anything
        }
        if self.state != State::Aborted {
            let from = self.state;
            self.state = State::Aborted;
            self.journal.transition(State::Aborted, json!({"reason": reason, "from": from.as_str(), "shadow_refused": true,
                "source_untouched": true,
                "note": "SHADOW identity not proven: refused without touching the source (no resume, no hooks). If this \
                         agent paused a producer, it stays paused: check by hand which chain that node belongs to \
                         (docs/DESIGN-shadow.md, manual recovery)"}))?;
        }
        if !self.aborted_rollback_complete {
            self.journal.evidence(State::Aborted, json!({"rollback_done": true, "shadow_refused": true,
                "note": "nothing rolled back on purpose: an unproven shadow must not resume a node that may be real"}))?;
            self.aborted_rollback_complete = true;
        }
        self.rollback_pending = false;
        eprintln!("SHADOW REFUSED: {reason} (the source was NOT touched)");
        Ok(())
    }

    /// The journal (or the config, which `check_shadow_binding` keeps equal to it) is a shadow ceremony.
    fn is_shadow_journal(&self) -> bool {
        self.cfg.is_shadow() || self.armed_shadow.as_ref().is_some_and(|v| !v.is_null())
    }

    /// Round-2 review: before anything that resumes the source of a SHADOW journal, the identity must be proven in this
    /// run. Ok(true) = proven (now or earlier in this run), or not a shadow; Ok(false) = refused, nothing touched.
    fn shadow_reprove_before_resume(
        &mut self,
        why: &str,
        detail: &serde_json::Value,
    ) -> Result<bool, String> {
        if !self.is_shadow_journal() || self.shadow_proven {
            return Ok(true);
        }
        let problems = crate::shadow::identity_problems(self.cfg, self.ops);
        if problems.is_empty() {
            self.shadow_proven = true;
            self.journal.evidence(
                self.state,
                json!({"shadow_identity": format!("re-proven before {why}")}),
            )?;
            return Ok(true);
        }
        self.shadow_refuse(
            &format!("{why}: SHADOW identity not re-proven, so the source is NOT resumed"),
            json!({"identity_problems": problems, "detail": detail}),
        )?;
        Ok(false)
    }

    /// Round-3 review: THE gate for every source-side mutation (pause, resume, every hook but the paging-only on_halt,
    /// unstage). On a SHADOW journal nothing may touch the source before the full identity proof (parts 1-3) has passed in
    /// THIS run: a journal retargeted at a real producer (same label, network and keys, other URLs) is refused here,
    /// whatever entry point got this far (run, rollback, join, unhalt, cancel-intent). A failed proof refuses through
    /// `shadow_refuse` (touches nothing) and returns Err, so the caller's mutation never runs. Every mutating call in this
    /// file goes through `src_pause` / `src_resume` / `hook` / `unstage` (a test enforces it).
    fn shadow_mutation_gate(&mut self, what: &str) -> Result<(), String> {
        if !self.is_shadow_journal() {
            return Ok(());
        }
        if self.shadow_refused {
            return Err(format!("SHADOW identity refused on this journal: {what} was not done (the source was not touched)"));
        }
        if self.shadow_proven {
            return Ok(());
        }
        let problems = crate::shadow::identity_problems(self.cfg, self.ops);
        if problems.is_empty() {
            self.shadow_proven = true;
            self.journal.evidence(
                self.state,
                json!({"shadow_identity": format!("proven in this run before {what}")}),
            )?;
            return Ok(());
        }
        let reason = format!("SHADOW identity not proven in this run, so {what} was refused (the source was not touched)");
        self.shadow_refuse(&reason, json!({"identity_problems": problems}))?;
        Err(reason)
    }

    /// Round-4 review: on a SHADOW journal, right before EVERY pause/resume (not once per run), the producer API itself
    /// must still be the proven shadow node: its head block is the chain API's block at that height and not public
    /// mainnet's (`shadow::producer_binding_problems`). A failure refuses through `shadow_refuse` (touches nothing).
    fn shadow_producer_gate(&mut self, what: &str) -> Result<(), String> {
        if !self.is_shadow_journal() {
            return Ok(());
        }
        let problems = crate::shadow::producer_binding_problems(self.ops);
        if problems.is_empty() {
            return Ok(());
        }
        let reason = format!("SHADOW producer API not bound to the proven shadow node, so {what} was refused (the source was \
                              not touched)");
        self.shadow_refuse(&reason, json!({"identity_problems": problems}))?;
        Err(reason)
    }

    /// Round 6 (review R6-5): after the freeze, a drill's surviving work under another journal directory (named by the
    /// producer's work marker) is asked to stop and its recorded process group killed (evidence kept unless it is
    /// proven gone); the cut never waits on it. Its export container can only be stopped by `drill --cancel` with
    /// that drill's config (the ceremony never runs docker): journaled loudly.
    fn stop_foreign_drill_work(&mut self, why: &str) -> Result<(), String> {
        let crate::drill::MarkerWork::Live { journal_dir, h, .. } =
            crate::drill::marker_work(self.cfg)
        else {
            eprintln!("WARNING: {why}. The cut continues.");
            self.journal.evidence(self.state, json!({"readiness_drill_work_unknown": why,
                "WARNING": "a drill work marker on this producer cannot be read after the freeze; the cut continues"}))?;
            return Ok(());
        };
        let dir = journal_dir.join("drill").join(h.to_string());
        let cancel = crate::ops::write_fresh_in(
            &journal_dir,
            &dir.join("cancel"),
            format!("{}\n", self.ops.now_ms()).as_bytes(),
        );
        let killed = crate::ops::kill_recorded_hook_group_keep_evidence(
            &crate::ops::hook_pgid_path(&dir.join("drill.jsonl")),
            std::time::Duration::from_secs(10),
        );
        let still = matches!(
            crate::drill::activity_at(&journal_dir),
            crate::drill::DrillActivity::Running { .. }
        );
        let detail = json!({"journal_dir": journal_dir, "h": h,
            "cancel_file": cancel.as_ref().map(|_| "written".to_string()).unwrap_or_else(|e| e.to_string()),
            "group_kill": match &killed { Ok(Some(d)) => d.clone(), Ok(None) => "no live pipeline group".into(), Err(e) => e.clone() }});
        if still {
            eprintln!("WARNING: {why}. It could not be verified stopped; stop it by hand. The cut continues.");
            self.journal.evidence(self.state, json!({"readiness_drill_not_stopped": detail,
                "WARNING": "another directory's drill work could not be verified stopped next to a cut in progress; the cut continues"}))?;
        } else {
            self.journal.evidence(
                self.state,
                json!({"readiness_drill_stopped_for_the_cut": detail}),
            )?;
        }
        Ok(())
    }

    /// Round-4 review (R4-7): a ceremony resumed AFTER its write freeze must not share the box with a readiness drill
    /// (the drill's conversion needs up to ~14 GB of RAM on mainnet, exactly what the cut needs), and must never be
    /// stranded for one. So: ask a live drill to stop (its cancel file), stop its recorded pipeline process group
    /// (keeping the group record unless it is proven gone), wait a bounded time, re-take the drill-root lock, and
    /// journal what happened. If the drill cannot be verified stopped, journal a loud warning and continue.
    fn stop_drill_for_the_cut(&mut self) -> Result<(), String> {
        use crate::drill::{activity, DrillActivity};
        let lock_held = self.drill_root_lock.is_some();
        let DrillActivity::Running { h: dh, pid, group } = activity(self.cfg) else {
            if !lock_held {
                self.journal.evidence(self.state, json!({"readiness_drill_lock_busy": {"note": "resumed after the \
                    freeze: the drill lock is held but no drill is recorded running; the cut continues"}}))?;
            }
            if self.producer_lock.is_none() {
                // Round 5: a drill (or another agent) on this producer under ANOTHER journal directory holds the
                // producer lock: this ceremony cannot see or stop it. Loud, never stranding the cut.
                eprintln!("WARNING: another pulse-cutover process holds this producer's lock ({}.lock): a readiness \
                           drill under another journal directory may be running next to this cut. Stop it by hand \
                           (`pulse-cutover drill --cancel` with that config). The cut continues.",
                          crate::drill::producer_lock_base(self.cfg).display());
                self.journal.evidence(self.state, json!({"readiness_drill_producer_lock_busy": {
                    "lock": format!("{}.lock", crate::drill::producer_lock_base(self.cfg).display()),
                    "WARNING": "another process holds this producer's lock after the freeze; the cut continues"}}))?;
            }
            return Ok(());
        };
        let cancel_file = crate::drill::cancel_path(self.cfg, dh);
        // Round 5 (review R5-5): a fresh inode inside the journal directory, never written through a symlink or a hard
        // link (a planted hard link to this journal must not truncate the journal).
        let journal_dir = self
            .cfg
            .journal_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        let cancel_written = crate::ops::write_fresh_in(
            journal_dir,
            &cancel_file,
            format!("{}\n", self.ops.now_ms()).as_bytes(),
        );
        let killed = crate::ops::kill_recorded_hook_group_keep_evidence(
            &crate::drill::pgid_file(self.cfg, dh),
            std::time::Duration::from_secs(10),
        );
        let wait_ms = (self.cfg.poll_ms.max(1) * 120).min(60_000);
        let start = self.ops.now_ms();
        while matches!(activity(self.cfg), DrillActivity::Running { .. })
            && self.ops.now_ms().saturating_sub(start) < wait_ms
        {
            std::thread::sleep(std::time::Duration::from_millis(
                self.cfg.poll_ms.clamp(1, 1000),
            ));
        }
        if self.drill_root_lock.is_none() {
            if let Ok(f) = Journal::lock(&crate::drill::root_lock_base(self.cfg)) {
                self.drill_root_lock = Some(f);
            }
        }
        if self.producer_lock.is_none() {
            if let Ok(f) = Journal::lock(&crate::drill::producer_lock_base(self.cfg)) {
                self.producer_lock = Some(f);
            }
        }
        let still = activity(self.cfg);
        let detail = json!({"h": dh, "pid": pid, "group": group,
            "cancel_file": cancel_written.as_ref().map(|_| "written".to_string()).unwrap_or_else(|e| e.to_string()),
            "group_kill": match &killed { Ok(Some(d)) => d.clone(), Ok(None) => "no live pipeline group".into(), Err(e) => e.clone() },
            "drill_lock_held": self.drill_root_lock.is_some()});
        if matches!(still, DrillActivity::Running { .. }) {
            eprintln!("WARNING: a readiness drill at H = {dh} is still running next to this cut and could not be stopped; \
                       stop it by hand (`pulse-cutover drill --cancel`). The cut continues.");
            self.journal.evidence(self.state, json!({"readiness_drill_not_stopped": detail,
                "WARNING": "a readiness drill could not be verified stopped next to a cut in progress; the cut continues"}))?;
        } else {
            self.journal.evidence(
                self.state,
                json!({"readiness_drill_stopped_for_the_cut": detail}),
            )?;
        }
        Ok(())
    }

    /// r30 round 8: the producer is already paused by someone else (a fresh read), so this ceremony must neither
    /// pause it again (that would record it as ours) nor ever resume it: adopt it (evidence only) and carry on.
    /// Returns true when it adopted. The read and the pause RPC are not atomic: a pause made by someone else between
    /// them becomes indistinguishable from ours (the RPC is idempotent); nothing short of an atomic producer API closes
    /// that window, and the reopen invariant (`writes_may_reopen`) still never sends writes into a paused chain.
    fn adopt_external_pause(&mut self) -> Result<bool, String> {
        if self.cfg.ceremony.mode != Mode::Producer || self.paused_by_us {
            return Ok(false);
        }
        // r30 round 9 (review R9-F2): a transient read error is retried (bounded) instead of ending the run mid-FROZEN.
        let window = self.pause_read_window_ms();
        if !self.read_paused_retrying(window, "checking who paused the source producer")? {
            return Ok(false);
        }
        if !self.pause_adopted {
            let episode = self.next_episode();
            // r30 round 10: when the latest open episode is an own intent without its ack (a crash between the intent
            // and the confirmed pause), this pause may be ours or someone else's: it is adopted all the same (never
            // resumed by this ceremony), and the record says ownership is unknown.
            let unknown = self.pause_unknown;
            self.journal.evidence(self.state, json!({"side_effect": "source_pause", "adopted": true,
                "by": if unknown { "unknown" } else { "external" },
                "pause_ownership_unknown": unknown,
                "episode": episode,
                "note": "the producer was paused by someone else after this ceremony froze writes (or ownership is \
                         unknown after a crash between this ceremony's pause intent and its confirmed pause): adopted \
                         for the cut; this ceremony never resumes it, and writes reopen only into a producing chain"}))?;
            self.push_pause_event(crate::journal::PauseEvent::Pause { ours: false });
        }
        Ok(true)
    }

    /// r30 round 9: the number of the next pause episode (journaled on every pause, resume and release record).
    fn next_episode(&self) -> usize {
        self.pause_events
            .iter()
            .filter(|e| matches!(e, crate::journal::PauseEvent::Pause { .. }))
            .count()
            + usize::from(self.legacy_paused)
            + 1
    }

    /// r30 round 9: the latest episode number (0 = none).
    fn current_episode(&self) -> usize {
        self.next_episode() - 1
    }

    /// r30 round 9 (review R9-2): record a pause event in memory (its journal record is written by the caller first) and
    /// re-derive ownership from the episode log.
    fn push_pause_event(&mut self, e: crate::journal::PauseEvent) {
        self.pause_events.push(e);
        let eps = crate::journal::pause_episodes(
            &self.pause_events,
            self.legacy_paused,
            self.acks_tracked,
        );
        self.paused_by_us = eps.ours;
        self.pause_adopted = eps.external;
        self.ever_paused_by_us = eps.ever_ours;
        self.pause_unknown = eps.unknown;
    }

    /// r30 round 14 (model R13-A): every producer-state read goes through here. A "producing" answer while this
    /// journal's own acknowledged pause episode is open means someone else un-paused the producer (Leap's producer API
    /// cannot say who): the episode is closed (`own_pause_released_externally`), so any later pause is someone else's
    /// and is never resumed on this ceremony's authority. Narrows, does not close: an un-pause AND a re-pause entirely
    /// between two reads of this agent are invisible (docs/RISK-REGISTER.md A-21; operating rule: never pause or resume
    /// a producer by hand during a ceremony).
    fn read_paused(&mut self) -> Result<bool, String> {
        let r = self.ops.producer_paused();
        if matches!(r, Ok(false)) && self.cfg.ceremony.mode == Mode::Producer && self.paused_by_us {
            let episode = self.current_episode();
            self.journal.evidence(self.state, json!({"own_pause_released_externally": true, "episode": episode,
                "note": "the producer is producing although this ceremony's pause was open: someone else un-paused it; \
                         any later pause is not this ceremony's"}))?;
            self.push_pause_event(crate::journal::PauseEvent::Resume);
        }
        r
    }

    /// r30 round 9 (review R9-F1/F2): a fresh producer-paused read, retried on ERRORS only (a definite answer is returned
    /// at once) every poll_ms for up to `window_ms`. Failed reads are journaled (at most about one per second, so a long
    /// outage does not flood the journal). Err = still unreadable at the end of the window.
    fn read_paused_retrying(&mut self, window_ms: u64, what: &str) -> Result<bool, String> {
        let start = self.ops.now_ms();
        let mut failures = 0u64;
        let mut last_journaled: Option<u64> = None;
        loop {
            match self.read_paused() {
                Ok(v) => {
                    if failures > 0 {
                        self.journal.evidence(self.state, json!({"producer_state_read_recovered": what, "failed_reads": failures}))?;
                    }
                    return Ok(v);
                }
                Err(e) => {
                    failures += 1;
                    let now = self.ops.now_ms();
                    let elapsed = now.saturating_sub(start);
                    if last_journaled.is_none_or(|t| now.saturating_sub(t) >= 1000)
                        || elapsed >= window_ms
                    {
                        self.journal.evidence(
                            self.state,
                            json!({"producer_state_read_failed": e, "during": what,
                            "failed_reads": failures, "elapsed_ms": elapsed}),
                        )?;
                        last_journaled = Some(now);
                    }
                    if elapsed >= window_ms {
                        return Err(e);
                    }
                    self.ops.sleep_ms(self.cfg.poll_ms.max(1));
                }
            }
        }
    }

    fn src_pause(&mut self) -> Result<(), String> {
        self.shadow_mutation_gate("pausing the source producer")?;
        self.shadow_producer_gate("pausing the source producer")?;
        if !self.paused_by_us {
            // r30 round 8 (review R8-1): a pause someone else made (also one made during the snapshot wait) is never
            // recorded as ours: decided by a fresh read right here, at the action point.
            if self.adopt_external_pause()? {
                return Ok(());
            }
            // r30 round 6: journaled BEFORE the pause, so a rollback (even after a crash) knows this ceremony paused it.
            // Round 9: it opens a new pause episode of ours.
            let episode = self.next_episode();
            self.journal.evidence(
                self.state,
                json!({"side_effect": "source_pause", "episode": episode}),
            )?;
            self.push_pause_event(crate::journal::PauseEvent::Pause { ours: true });
        }
        // rc.32 (fleet run r3 follow-up): a nodeos restart at pause time is retried (the RPC is idempotent).
        self.src_retry("pause", |o| o.pause())?; // ungated: this IS the gate
                                                 // r30 round 10 (model checker, class B): the intent alone does not make the pause ours: a crash between the
                                                 // intent and the RPC, then someone else pausing, would otherwise let a rollback resume THEIR pause. Ours only
                                                 // once the RPC succeeded AND a (retried) read confirms the producer paused: then the ack is journaled.
        if self.pause_unknown && self.acks_tracked {
            // An unreadable or "producing" answer leaves the episode unacknowledged (ownership unknown, never
            // resumed): the callers' own confirmation read decides what happens next.
            if self.read_paused_retrying(
                PAUSE_READ_RETRY_MS,
                "confirming this ceremony's pause before acknowledging it",
            ) == Ok(true)
            {
                let episode = self.current_episode();
                self.journal
                    .evidence(self.state, json!({"source_pause_ack": episode}))?;
                self.push_pause_event(crate::journal::PauseEvent::Ack);
            }
        }
        Ok(())
    }

    /// r30 round 8, the reopen invariant: writes reopen (on_abort) only when this journal froze them AND a fresh read
    /// shows the source producing. Ok(None) = may reopen; Ok(Some(why)) = must keep writes frozen.
    ///
    /// r30 round 9 (review R9-F1): after a resume RPC that succeeded in THIS rollback (`retry`), a read ERROR is retried
    /// for up to 30 s before it counts as unknown (21 producers resuming at once can make one read time out); a
    /// definite "paused" seals at once, and without a resume of ours a single read decides. `observed_paused` keeps
    /// what was seen, for the strand's journal text.
    fn writes_may_reopen(&mut self, retry: bool) -> Result<Option<String>, String> {
        self.observed_paused = None;
        if self.cfg.ceremony.mode != Mode::Producer {
            return Ok(None);
        }
        let read = if retry {
            self.read_paused_retrying(
                PAUSE_READ_RETRY_MS,
                "checking the source produces before reopening writes",
            )
        } else {
            self.read_paused()
        };
        Ok(match read {
            Ok(false) => {
                self.observed_paused = Some(false);
                None
            }
            Ok(true) => {
                self.observed_paused = Some(true);
                Some("producer paused".into())
            }
            Err(e) => Some(format!("producer state unknown ({e})")),
        })
    }

    /// r30 round 6: the write freeze (on_freeze), journaled as a side effect BEFORE the hook runs, so a rollback
    /// reopens writes (on_abort) only when this ceremony closed them.
    fn freeze_writes(&mut self, hook: &str) -> Result<String, String> {
        if !self.writes_closed_by_us {
            self.journal
                .evidence(self.state, json!({"side_effect": "write_freeze"}))?;
            self.writes_closed_by_us = true;
        }
        self.hook(hook)
    }

    /// rc.32 (F1): close this producer's own transaction admission (docs/DESIGN.md R2). The original actor whitelist is
    /// journaled (`side_effect: admission_lock`) BEFORE the RPC, so a crash after it leaves a lock a rollback restores.
    /// A re-run keeps the original recorded by the first attempt (the node now reports the sentinel). The lock is
    /// confirmed by a fresh read; a node that keeps another list is an error (the caller aborts).
    fn lock_admission(&mut self) -> Result<serde_json::Value, String> {
        use crate::config::ADMISSION_LOCK_SENTINEL as S;
        self.shadow_mutation_gate("locking transaction admission on the source producer")?;
        self.shadow_producer_gate("locking transaction admission on the source producer")?;
        let sentinel = vec![S.to_string()];
        if self.admission_lock.is_none() {
            let original = self
                .ops
                .actor_whitelist()
                .map_err(|e| format!("reading the producer's actor whitelist: {e}"))?
                .unwrap_or_default();
            if original == sentinel {
                return Err(format!(
                    "the producer's actor whitelist is already [{S}] but this journal never set it: another ceremony's \
                     admission lock may still be in place; restore the original list by hand (set_whitelist_blacklist)"
                ));
            }
            self.journal.evidence(
                self.state,
                json!({"side_effect": "admission_lock", "sentinel": S, "original_actor_whitelist": original}),
            )?;
            self.admission_lock = Some(original);
        }
        let set = self.ops.set_actor_whitelist(&sentinel); // ungated: the shadow gates above ran for this call
        set.map_err(|e| format!("set_whitelist_blacklist: {e}"))?;
        self.admission_lock_applied = true;
        let confirmed = match self.ops.actor_whitelist() {
            Ok(Some(l)) if l == sentinel => json!(true),
            Ok(Some(l)) => {
                return Err(format!(
                    "set_whitelist_blacklist answered but the producer's actor whitelist is {l:?}, not [{S}]"
                ))
            }
            Ok(None) => json!("not readable by this ChainOps"),
            Err(e) => return Err(format!("confirming the admission lock: {e}")),
        };
        // Evidence only (never fails the lock): what this producer still held. Each of these is dropped at its next
        // execution attempt instead of landing after H.
        let queue = match self.ops.unapplied_transactions() {
            Ok(Some(q)) => q,
            Ok(None) => serde_json::Value::Null,
            Err(e) => json!({"error": e}),
        };
        let rec =
            json!({"admission_lock_ack": confirmed, "sentinel": S, "unapplied_at_lock": queue});
        self.journal.evidence(self.state, rec.clone())?;
        Ok(rec)
    }

    /// rc.32 (fleet run r3): run a source RPC, retrying TRANSIENT errors with backoff (poll_ms doubling to 5 s) for up to
    /// `source.rpc_retry_secs`. The streak is journaled (`source_rpc_retry` when it starts, `source_rpc_recovered` or
    /// `source_rpc_unreachable` when it ends). Exhaustion returns an error starting with [`SOURCE_UNREACHABLE`]; a
    /// non-transient error is returned at once, as before.
    fn src_retry<T>(
        &mut self,
        what: &str,
        f: impl Fn(&O) -> Result<T, String>,
    ) -> Result<T, String> {
        let ops = self.ops;
        let first = match f(ops) {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        if !transient_rpc_error(&first) {
            return Err(first);
        }
        let start = ops.now_ms();
        let bound = match self.tick_deadline {
            Some(d) => d.saturating_sub(start).min(self.cfg.rpc_retry_ms()),
            None => self.cfg.rpc_retry_ms(),
        };
        self.rpc_retry_streaks += 1;
        self.journal.evidence(
            self.state,
            json!({"source_rpc_retry": {"what": what, "error": first, "bound_secs": bound / 1000}}),
        )?;
        let mut backoff = self.cfg.poll_ms.max(100);
        let mut attempts = 1u64;
        let mut last = first;
        loop {
            let waited = ops.now_ms().saturating_sub(start);
            if waited >= bound {
                self.journal.evidence(
                    self.state,
                    json!({"source_rpc_unreachable": {"what": what,
                    "attempts": attempts, "waited_ms": waited, "error": last}}),
                )?;
                return Err(format!(
                    "{SOURCE_UNREACHABLE}: {what}: {last} (retried {attempts} times over {} s)",
                    waited / 1000
                ));
            }
            self.stop_point()?;
            ops.sleep_ms(backoff);
            backoff = (backoff * 2).min(5_000);
            attempts += 1;
            match f(ops) {
                Ok(v) => {
                    self.journal.evidence(
                        self.state,
                        json!({"source_rpc_recovered": {"what": what,
                        "attempts": attempts, "waited_ms": ops.now_ms().saturating_sub(start)}}),
                    )?;
                    return Ok(v);
                }
                Err(e) if transient_rpc_error(&e) => last = e,
                Err(e) => return Err(e),
            }
        }
    }

    /// rc.32 (fleet run r3): a source RPC in the freeze window, retried; exhaustion takes the abort path (Ok(None) after
    /// aborting) instead of ending the run.
    fn src_or_abort<T>(
        &mut self,
        what: &str,
        f: impl Fn(&O) -> Result<T, String>,
    ) -> Result<Option<T>, String> {
        match self.src_retry(what, f) {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.starts_with(SOURCE_UNREACHABLE) => {
                self.abort(
                    "the source nodeos stayed unreachable longer than source.rpc_retry_secs in the freeze window",
                    json!({"error": e, "rpc_retry_secs": self.cfg.rpc_retry_ms() / 1000}),
                )?;
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// rc.32 (review): run `f` as one tick: every `src_retry` inside it shares one deadline (`source.rpc_retry_secs` from
    /// the tick's start). Nested ticks use the outer deadline. The deadline is always cleared, whatever `f` returns.
    fn with_tick<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let owns = self.tick_deadline.is_none();
        if owns {
            self.tick_deadline = Some(self.ops.now_ms().saturating_add(self.cfg.rpc_retry_ms()));
        }
        let r = f(self);
        if owns {
            self.tick_deadline = None;
        }
        r
    }

    /// rc.32 (fleet run r3 follow-up): the retry window of the producer-paused reads around the pause: the existing 30 s,
    /// or `source.rpc_retry_secs` when that is longer.
    fn pause_read_window_ms(&self) -> u64 {
        PAUSE_READ_RETRY_MS.max(self.cfg.rpc_retry_ms())
    }

    /// rc.32 (fleet run r3 follow-up): a producer-paused read or the pause itself failed for good in FROZEN. A transient
    /// cause (nodeos restarting, unreachable) takes the abort path, which strands when the source cannot be read and
    /// re-applies the admission lock on an unsealed strand, instead of ending the run with an unpaused producer.
    /// Ok(None) after aborting; any other error is returned as before.
    fn frozen_rpc<T>(&mut self, r: Result<T, String>, what: &str) -> Result<Option<T>, String> {
        match r {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.starts_with(SOURCE_UNREACHABLE) || transient_rpc_error(&e) => {
                self.abort(
                    "the source nodeos stayed unreachable longer than source.rpc_retry_secs in the freeze window",
                    json!({"error": e, "during": what, "rpc_retry_secs": self.cfg.rpc_retry_ms() / 1000}),
                )?;
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// rc.32 (fleet run r3b): from this ceremony's pause until chain creation the source must stay paused and locked. A
    /// nodeos restart clears both (the runtime pause and the runtime whitelist). On every tick of the waits after the
    /// pause (quiescence, verification, the fleet gate) this reads the producer state: a source that produces although
    /// this ceremony paused it is paused again at once (`source_unpaused`, with the height; a new own pause episode),
    /// and the lock is re-applied. It never aborts by itself: the existing refusals still decide (the head moved past
    /// the pause head, burn-off), this only limits how long the producer runs unpaused and unlocked.
    fn hold_source_sealed(&mut self, at: &str) -> Result<(), String> {
        self.with_tick(|m| m.hold_source_sealed_tick(at))
    }

    fn hold_source_sealed_tick(&mut self, at: &str) -> Result<(), String> {
        // The halt ceremony: the voter holds (and re-asserts) the pause this ceremony adopted; the admission lock is this
        // ceremony's own and is kept in place.
        if self.cfg.halt_ceremony.is_some()
            && self.cfg.ceremony.mode == Mode::Producer
            && !self.joining
            && self.pause_adopted
            && !self.ever_paused_by_us
        {
            // A nodeos restart after P clears the voter's pause until the voter's next poll: this agent re-locks (the
            // restart dropped the lock too) and leaves the pause to the voter.
            if let Ok(false) = self.read_paused() {
                self.unpaused_seen += 1;
                if self.unpaused_seen <= 20 {
                    let head = self.ops.source_info().ok().map(|i| i.head_block_num);
                    self.journal.evidence(self.state, json!({"halt_source_unpaused": {"at": at, "head": head,
                        "note": "the producer runs unpaused after P (a nodeos restart clears the voter's pause): re-locked; \
                                 the voter re-pauses it"}}))?;
                }
            }
            self.check_admission_lock(at, None, true)?;
            // Every seal-keeping tick also holds the source to the audited branch (head id, LIB): a replaced block
            // is audited again at once, and a transaction strands (or, after chain creation, halts) with the lock held.
            if let Some((reason, detail)) = self.halt_branch_guard(at)? {
                let reason = self.halt_guard_reason(&reason, &detail);
                self.abort(&reason, detail)?;
                return Err(self.stranded_exit()?);
            }
            return Ok(());
        }
        if self.cfg.ceremony.mode != Mode::Producer || self.joining || !self.ever_paused_by_us {
            return Ok(());
        }
        if !self.pause_unknown && !self.pause_adopted {
            if let Ok(false) = self.read_paused() {
                {
                    // Pause first, then read the height (the read is not worth a block).
                    let r = match self.src_pause() {
                        Ok(()) => self.read_paused(),
                        Err(e) => Err(e),
                    };
                    let head = self.ops.source_info().ok().map(|i| i.head_block_num);
                    self.unpaused_seen += 1;
                    if self.unpaused_seen <= 20 {
                        self.journal.evidence(self.state, json!({"source_unpaused": {"at": at, "head": head,
                            "head_at_pause": self.head_at_pause, "repaused": matches!(r, Ok(true)),
                            "result": format!("{r:?}"),
                            "note": "the source produced although this ceremony paused it (a nodeos restart clears the runtime pause): paused again"}}))?;
                    }
                }
            }
        }
        self.check_admission_lock(at, None, true)?;
        Ok(())
    }

    /// rc.32 (review): a nodeos restart reloads the config file's whitelist and silently drops the lock. Re-read it
    /// at the points that matter (`at`): right before the pause (`reapply`: put it back, the producer still builds
    /// blocks until the pause takes effect) and right before the burn-off audit (evidence for the abort detail).
    /// Returns the `admission_lock_lost` record when the lock was not in place (journaled). Never fails the ceremony:
    /// the burn-off audit decides.
    fn check_admission_lock(
        &mut self,
        at: &str,
        head: Option<u64>,
        reapply: bool,
    ) -> Result<Option<serde_json::Value>, String> {
        self.with_tick(|m| m.check_admission_lock_tick(at, head, reapply))
    }

    fn check_admission_lock_tick(
        &mut self,
        at: &str,
        head: Option<u64>,
        reapply: bool,
    ) -> Result<Option<serde_json::Value>, String> {
        use crate::config::ADMISSION_LOCK_SENTINEL as S;
        if !self.cfg.ceremony.admission_lock || self.admission_lock.is_none() {
            return Ok(None);
        }
        let sentinel = vec![S.to_string()];
        let read = self.src_retry("get_whitelist_blacklist", |o| o.actor_whitelist());
        let found = match read {
            Ok(Some(l)) if l == sentinel => return Ok(None),
            Ok(None) => return Ok(None), // not modelled by this ChainOps
            Ok(Some(l)) => json!(l),
            Err(e) => json!({"unreadable": e}),
        };
        // The height the loss was seen at (a fresh read only on this rare path when the caller has none).
        let head = head.or_else(|| self.ops.source_info().ok().map(|i| i.head_block_num));
        let mut rec = json!({"at": at, "head": head, "found": found,
            "note": "the producer no longer reports the admission lock (a nodeos restart reloads the configured whitelist)"});
        if reapply {
            let set_lock = |o: &O| o.set_actor_whitelist(&sentinel); // ungated: the shadow gates below run before it
            let res = self
                .shadow_mutation_gate("re-applying the admission lock")
                .and_then(|_| self.shadow_producer_gate("re-applying the admission lock"))
                .and_then(|_| self.src_retry("set_whitelist_blacklist", set_lock)) // ungated: the shadow gates above ran for this call
                .and_then(|_| {
                    match self.src_retry("get_whitelist_blacklist", |o| o.actor_whitelist()) {
                        Ok(Some(l)) if l == sentinel => Ok(()),
                        Ok(None) => Ok(()),
                        Ok(Some(l)) => Err(format!("read back {l:?} after re-applying")),
                        Err(e) => Err(e),
                    }
                });
            match res {
                Ok(()) => {
                    rec["reapplied"] = json!(true);
                    self.admission_lock_applied = true;
                }
                Err(e) => rec["reapply_error"] = json!(e),
            }
        }
        let mut journaled = json!({"admission_lock_lost": rec.clone()});
        if rec["reapplied"] == json!(true) {
            journaled["admission_lock_reapplied"] = json!(true);
        }
        // A node whose re-apply keeps failing would otherwise write a record on every poll tick.
        if self.admission_lock_losses.len() < 20 {
            self.journal.evidence(self.state, journaled)?;
            self.admission_lock_losses.push(rec.clone());
        } else if rec["reapplied"] == json!(true) {
            self.admission_lock_applied = true;
        }
        Ok(Some(rec))
    }

    /// rc.32 (F1): restore the actor whitelist this journal's admission lock replaced. Only from the sentinel this
    /// journal set: a node that reports the original already (the lock never applied, or a restore whose record was
    /// lost) needs nothing; a node that reports any other list was changed by someone else since, and is left alone
    /// (journaled). Callers run it only where writes reopen (a producing source, read fresh).
    fn release_admission(&mut self) -> Result<(), String> {
        use crate::config::ADMISSION_LOCK_SENTINEL as S;
        let Some(original) = self.admission_lock.clone() else {
            return Ok(());
        };
        if self.step_done("admission_unlock") {
            self.admission_lock = None;
            return Ok(());
        }
        self.shadow_mutation_gate("restoring transaction admission on the source producer")?;
        self.shadow_producer_gate("restoring transaction admission on the source producer")?;
        let sentinel = vec![S.to_string()];
        let current = self
            .ops
            .actor_whitelist()
            .map_err(|e| format!("reading the producer's actor whitelist: {e}"))?;
        let note = match current {
            Some(l) if l == sentinel => {
                let set = self.ops.set_actor_whitelist(&original); // ungated: the shadow gates above ran for this call
                set.map_err(|e| format!("set_whitelist_blacklist (restore): {e}"))?;
                match self.ops.actor_whitelist() {
                    Ok(Some(l)) if l == original => "restored",
                    Ok(Some(l)) => {
                        return Err(format!(
                            "the restore answered but the producer's actor whitelist is {l:?}, not {original:?}"
                        ))
                    }
                    Ok(None) => "restored (not readable by this ChainOps)",
                    Err(e) => return Err(format!("confirming the restore: {e}")),
                }
            }
            Some(l) if l == original && !self.admission_lock_applied => {
                "the lock was never applied (setting it failed or never ran): nothing to restore"
            }
            Some(l) if l == original => "already the original list",
            Some(l) => {
                self.journal.evidence(self.state, json!({"admission_lock_changed_externally": l,
                    "note": "the producer's actor whitelist is neither the lock nor the original: someone else changed it; left as it is"}))?;
                "changed by someone else: left as it is"
            }
            None => "not readable by this ChainOps",
        };
        self.journal.evidence(
            self.state,
            json!({"rollback_step": "admission_unlock", "ok": true, "result": note, "restored_actor_whitelist": original}),
        )?;
        if !self.step_done("admission_unlock") {
            self.rollback_steps_done.push("admission_unlock".into());
        }
        self.admission_lock = None;
        Ok(())
    }

    /// Resumes this ceremony's own pause (the callers resume only when the latest open episode is ours).
    ///
    /// r30 round 11 (review R10-1), the mirror of round 10's pause ack: ownership is given up BEFORE the RPC. A
    /// `side_effect: source_resume` intent is journaled first (the episode becomes CLOSING); the caller journals the
    /// closing record once the resume succeeded (`rollback_step: resume`, or `resumed_production_for_snapshot`). If the
    /// outcome is never journaled (a crash, a lost response a read cannot settle), recovery finds the episode closing =
    /// ownership UNKNOWN and never resumes it again: the producer may have resumed and someone else paused it since. A
    /// failed RPC is settled by a fresh (retried) read: producing = the resume happened (Ok, the caller closes the
    /// episode); paused or unreadable = ownership UNKNOWN (round 12: `source_resume_outcome_unknown`, the episode stays
    /// closing, Err). A paused read cannot tell "our resume did not apply" from "it applied and someone else paused the
    /// producer since", so it never settles back to ours; only an operator's forced release resumes it.
    fn src_resume(&mut self, what: &str) -> Result<(), String> {
        if self.halt_froze() && !self.forced_release {
            return Err(format!(
                "refusing to resume the producer ({what}): in the halt ceremony only `rollback --force-stranded \
                 --i-understand` does, after the operator stopped the voter"
            ));
        }
        self.shadow_mutation_gate("resuming the source producer")?;
        self.shadow_producer_gate("resuming the source producer")?;
        let episode = self.current_episode();
        self.journal.evidence(
            self.state,
            json!({"side_effect": "source_resume", "episode": episode, "during": what}),
        )?;
        self.push_pause_event(crate::journal::PauseEvent::ResumeIntent);
        let err = match self.ops.resume() {
            // ungated: this IS the gate
            Ok(()) => {
                // r30 round 13 (review R12-F1a): an Ok answer is not proof. Only a confirming "producing" read (retried)
                // closes the episode; a paused or unreadable producer after an Ok resume is ownership UNKNOWN, exactly as
                // after a failed one (the resume may have been ignored, or applied and someone else paused since).
                match self.read_paused_retrying(
                    PAUSE_READ_RETRY_MS,
                    "confirming this ceremony's resume took effect",
                ) {
                    Ok(false) => return Ok(()),
                    Ok(true) => {
                        self.journal.evidence(self.state, json!({"source_resume_outcome_unknown": episode,
                            "rpc": "ok", "producer_paused": true,
                            "note": "the resume RPC answered ok but the producer is still paused: whether the resume was \
                                     ignored or someone else paused it since is unknown; this ceremony will not resume it \
                                     again on its own authority"}))?;
                        return Err(format!(
                            "{RESUME_IGNORED} (ownership of that pause is now unknown)"
                        ));
                    }
                    Err(re) => {
                        self.journal.evidence(self.state, json!({"source_resume_outcome_unknown": episode, "rpc": "ok",
                            "read_error": re,
                            "note": "the resume RPC answered ok but the producer state cannot be confirmed: ownership of \
                                     this pause is unknown from here on"}))?;
                        return Err(format!("the resume RPC answered ok but whether the producer resumed cannot be read ({re})"));
                    }
                }
            }
            Err(e) => e,
        };
        match self.read_paused_retrying(PAUSE_READ_RETRY_MS, "settling a resume RPC that failed") {
            Ok(false) => {
                self.journal.evidence(
                    self.state,
                    json!({"source_resume_applied_despite_error": err, "episode": episode}),
                )?;
                Ok(())
            }
            Ok(true) => {
                // r30 round 12: a paused read after a resume attempt cannot tell "our resume did not apply" from "it
                // applied and someone else paused the producer since": ownership is UNKNOWN from here on (the episode
                // stays closing), never settled back to ours. Only an operator's forced release resumes it.
                self.journal.evidence(self.state, json!({"source_resume_outcome_unknown": episode, "error": err,
                    "producer_paused": true,
                    "note": "the resume RPC failed and the producer is paused: whether that is still this ceremony's pause \
                             or someone else's since is unknown; this ceremony will not resume it again on its own authority"}))?;
                Err(format!(
                    "{err} (the producer is paused: ownership of that pause is now unknown)"
                ))
            }
            Err(re) => {
                self.journal.evidence(self.state, json!({"source_resume_outcome_unknown": episode, "error": err,
                    "read_error": re,
                    "note": "the resume RPC failed and the producer state cannot be read: ownership of this pause is \
                             unknown from here on; this ceremony will not resume it again"}))?;
                Err(format!("{err} (and the producer state could not be read: whether it resumed is unknown)"))
            }
        }
    }

    /// Runs a hook through the shadow gate (every hook except the paging-only on_halt).
    fn hook(&mut self, cmd: &str) -> Result<String, String> {
        self.shadow_mutation_gate(&format!("hook `{cmd}`"))?;
        self.ops.run_hook(cmd) // ungated: this IS the gate
    }

    /// Round-2 review (D-10): an XPR MAINNET journal continues only with the event its fresh ARM authenticated.
    fn check_mainnet_binding(&self) -> Result<(), String> {
        let state = if self.resumed { Some(self.state) } else { None };
        match crate::coord::mainnet_binding_problem(
            self.cfg,
            self.chain_id.as_deref(),
            state,
            self.mainnet_binding.as_ref(),
        ) {
            Some(why) => Err(format!("{why}. Journal: {}", self.journal.path().display())),
            None => Ok(()),
        }
    }

    /// Round-3 review (D-10): the H this ceremony executes (`self.h()`, recovered from the ARMED record) must be the H the
    /// signed event authorized. A crash right after ARMED followed by a resume with another config and a valid event for
    /// another H would otherwise authenticate H2 and cut H1. Checked at run start, at authentication, before the snapshot
    /// is scheduled and before the write freeze.
    fn check_mainnet_h(&self) -> Result<(), String> {
        let Some(h) = self.resolved_h else {
            return Ok(());
        };
        if !self
            .chain_id
            .as_deref()
            .is_some_and(crate::config::is_xpr_mainnet)
            && self.mainnet_binding.is_none()
        {
            return Ok(());
        }
        let config_h = self.cfg.ceremony.freeze_height;
        if self
            .chain_id
            .as_deref()
            .is_some_and(crate::config::is_xpr_mainnet)
            && config_h != 0
            && config_h != h
        {
            return Err(format!("XPR MAINNET: this journal executes H = {h} (its ARMED record) but the config's freeze_height \
                is {config_h}: refused. Nothing was changed. Journal: {}", self.journal.path().display()));
        }
        if let Some(bh) = self
            .mainnet_binding
            .as_ref()
            .and_then(|b| b.get("h"))
            .and_then(|v| v.as_u64())
        {
            if bh != h {
                return Err(format!("XPR MAINNET: the signed event authorized H = {bh} but this journal executes H = {h}: \
                    refused. Nothing was changed. Journal: {}", self.journal.path().display()));
            }
        }
        Ok(())
    }

    /// The halt ceremony: a config whose `[halt_ceremony]` (on or off, P, digest, schedule version, contract, committee)
    /// is not the one this journal armed with is refused before anything is done.
    fn check_halt_binding(&mut self) -> Result<(), String> {
        // A journal armed before the binding existed: a non-halt config runs as it always did; a halt config is bound
        // only on the operator's explicit adoption, journaled before anything else happens.
        if self.armed_halt.is_none()
            && self.armed_halt_unrecorded
            && self.cfg.halt_ceremony.is_some()
        {
            if !self.adopt_halt {
                return Err(format!(
                    "refusing to operate: this journal's arming record predates the halt ceremony binding, and the config \
                     has [halt_ceremony]. If this journal ran with exactly this [halt_ceremony] ({}), re-run with \
                     --adopt-halt-binding to record it; otherwise use the config it ran with. Nothing was changed. \
                     Journal: {}",
                    self.cfg.halt_binding(),
                    self.journal.path().display()
                ));
            }
            let binding = self.cfg.halt_binding();
            self.journal.evidence(
                self.state,
                json!({"halt_binding_adopted": binding, "by": std::env::var("SUDO_USER")
                    .or_else(|_| std::env::var("USER")).unwrap_or_else(|_| "unknown".into()),
                    "note": "the operator adopted the config's [halt_ceremony] for a journal armed before the binding existed"}),
            )?;
            self.armed_halt = Some(binding);
            return Ok(());
        }
        match &self.armed_halt {
            Some(armed) if *armed != self.cfg.halt_binding() => Err(format!(
                "refusing to operate: this journal armed with halt_ceremony = {armed} but the config says {}. A config \
                 without the journal's [halt_ceremony] would take the default rollback path while the voter is armed. \
                 Use the ceremony's own config. Nothing was changed. Journal: {}",
                self.cfg.halt_binding(),
                self.journal.path().display()
            )),
            _ => Ok(()),
        }
    }

    /// `--adopt-halt-binding`: bind a journal armed before the halt binding existed to this config's `[halt_ceremony]`
    /// (journaled `halt_binding_adopted` on the next run, rollback or join).
    pub fn adopt_halt_binding(&mut self) {
        self.adopt_halt = true;
    }

    /// A config flipped to or from shadow (or a shadow's label, network or keys changed) since ARM: refused.
    fn check_shadow_binding(&self) -> Result<(), String> {
        match crate::shadow::journal_mismatch(self.cfg, self.armed_shadow.as_ref()) {
            Some(why) => Err(format!("{why}. Journal: {}", self.journal.path().display())),
            None => Ok(()),
        }
    }

    /// r30 round 13: a safe stop point. Called only between states and inside long waits, never inside a pause or
    /// resume episode (`src_pause` / `src_resume` run to their ack or closing record before control comes back here),
    /// so a SIGTERM from `cutover.sh abort` can no longer cut an episode in half and leave the agent's own pause with
    /// "ownership unknown".
    fn stop_point(&mut self) -> Result<(), String> {
        if !crate::stop::requested() {
            return Ok(());
        }
        self.journal.evidence(self.state, json!({"stopped_by_signal": true, "state": self.state.as_str(),
            "note": "SIGTERM/SIGINT: stopped at a safe point (no pause or resume half-done); `pulse-cutover run` resumes \
                     the ceremony, `pulse-cutover rollback` rolls it back"}))?;
        if self.halt_froze() {
            // The stop lands with the lock held: re-assert it once more before exiting (this journal's own lock).
            use crate::config::ADMISSION_LOCK_SENTINEL as S;
            let sentinel = vec![S.to_string()];
            if self.cfg.ceremony.admission_lock
                && self.admission_lock.is_some()
                && !matches!(self.ops.actor_whitelist(), Ok(Some(ref l)) if *l == sentinel)
            {
                let r = self.ops.set_actor_whitelist(&sentinel); // ungated: re-asserts this journal's own lock at a stop (halt ceremony)
                self.journal.evidence(
                    self.state,
                    json!({"admission_lock_reasserted_at_stop": format!("{r:?}")}),
                )?;
            }
            return Err(format!("{}: stopped at a safe point in {} (journaled). The halt ceremony: NOTHING re-asserts the \
                admission lock after this exit (a nodeos restart drops it). Stop this producer's voter first and confirm it \
                is stopped, then `pulse-cutover rollback --config <file> --force-stranded --i-understand`; or resume the \
                ceremony with `pulse-cutover run`", crate::stop::STOPPED, self.state));
        }
        Err(format!("{}: stopped at a safe point in {} (journaled). Resume with `pulse-cutover run`, or roll back with \
            `pulse-cutover rollback`", crate::stop::STOPPED, self.state))
    }

    fn h(&self) -> u64 {
        self.resolved_h
            .expect("H resolved at ARM (freeze_height or LIB + freeze_margin)")
    }

    /// Drive the ceremony to a terminal state. Returns the terminal state.
    /// The older agent's ownership (`legacy_paused`, `legacy_froze`) must be durable before this agent writes any
    /// other record or touches anything: a failed write refuses the command (fail closed, nothing changed).
    fn ensure_legacy_takeover(&mut self, command: &str) -> Result<(), String> {
        if !self.legacy_takeover_pending {
            return Ok(());
        }
        let rec = json!({"legacy_takeover": {"paused": self.legacy_paused, "froze": self.legacy_froze},
            "note": "an older agent's journal: its pause and freeze ownership is fixed here, once"});
        self.journal.evidence(self.state, rec).map_err(|e| format!(
            "refusing to {command}: this journal was written by an older agent and the record fixing that agent's \
             pause/freeze ownership could not be written ({e}). Nothing was changed. Fix the journal's disk (space, \
             permissions) and run the command again. Journal: {}", self.journal.path().display()))?;
        self.legacy_takeover_pending = false;
        Ok(())
    }

    pub fn run(&mut self) -> Result<State, String> {
        self.ensure_legacy_takeover("run")?;
        // Defense in depth (main.rs checks too): a readiness-only config never drives anything.
        self.cfg.ensure_ceremony_profile()?;
        self.check_shadow_binding()?;
        self.check_halt_binding()?;
        self.check_mainnet_binding()?;
        self.check_mainnet_h()?;
        if self.shadow_refused {
            // Round-2 review: a journaled shadow refusal is final for this journal. Finish its records if a crash cut
            // them short, touch nothing, and stop.
            self.finish_shadow_refusal("shadow identity refused earlier in this journal")?;
            return Err(format!("refusing to run: this SHADOW journal recorded an identity refusal; nothing is resumed or \
                continued on it (the source was not touched). Check by hand which chain the source belongs to \
                (docs/DESIGN-shadow.md, manual recovery); a new shadow starts on a fresh journal. Journal: {}",
                self.journal.path().display()));
        }
        if self.strand_intent
            && !matches!(
                self.state,
                State::Stranded | State::Aborted | State::Halted | State::Live
            )
        {
            // r30 round 8 (review R8-6): an abort journaled that it keeps writes frozen and seals, then died before the
            // STRANDED transition. Complete the strand: nothing is resumed or reopened.
            self.strand("an abort decided to keep writes frozen and seal (journaled) before the agent stopped", json!({}),
                "writes stay frozen: the source was not producing when they would have reopened")?;
            return Err(self.stranded_exit()?);
        }
        if self.rollback_pending {
            let refused = "refusing to run: a rollback (`pulse-cutover rollback`, or this agent's own abort) was started \
                 on this journal and did not finish (it recorded `rollback_requested` but never reached ABORTED). \
                 The ceremony was going back, not carrying on: re-run `pulse-cutover rollback` to finish it.";
            // The halt ceremony past its freeze: nothing else holds the lock while the rollback is pending (a nodeos
            // restart drops it). This run re-asserts it and holds it, as STRANDED does, until it is stopped; it never
            // continues the ceremony.
            if self.halt_froze() {
                eprintln!("{refused} Meanwhile this run HOLDS the admission lock (re-asserted on every poll) until it is \
                    stopped: stop the voter (by hand if voter_stop_cmd fails), stop this run (SIGTERM), then re-run \
                    `pulse-cutover rollback` with the same flags.");
                self.journal.evidence(
                    self.state,
                    json!({"halt_pending_rollback_hold": true,
                        "note": "a rollback is pending on a halt ceremony past its freeze: the lock is held, the \
                                 ceremony is not continued"}),
                )?;
                let stopped = self.halt_hold_lock().err().unwrap_or_default();
                return Err(format!("{refused} {stopped}"));
            }
            return Err(refused.into());
        }
        // A previous agent that died mid-hook (or mid pipeline step) left that process group
        // running: stop it before this run does anything, or it would race the resumed step (e.g.
        // a still-running on_freeze beside on_abort). Refuse to resume if it cannot be stopped.
        match self.ops.kill_orphan_hooks() {
            Ok(None) => {}
            Ok(Some(desc)) => {
                eprintln!("{desc}");
                self.journal.evidence(
                    self.state,
                    json!({"orphan_hook_killed": desc, "at": "run resume"}),
                )?;
            }
            Err(e) => {
                self.journal.evidence(
                    self.state,
                    json!({"orphan_hook_kill_error": e, "resume_blocked": true}),
                )?;
                return Err(format!(
                    "refusing to resume: a hook left running by the previous agent could not be stopped ({e}). \
                     Stop it by hand (see {}), then re-run.",
                    crate::ops::hook_pgid_path(self.journal.path()).display()
                ));
            }
        }
        if self.target_blockchain_id.is_some() {
            // Resumed after create_chain: the target RPC / ignite placeholders need the id again.
            self.bind_target_vars();
        }
        if self.state == State::Halted {
            if self.halt_froze() {
                self.halt_hold_lock()?;
            }
            return Err(format!(
                "HALTED (journaled): this ceremony was sealed after ignition may have started. It will \
                 not continue or roll back on its own. After a fleet-wide decision, an operator clears \
                 it with `pulse-cutover unhalt --config <file> --i-understand` (journaled). Journal: {}",
                self.journal.path().display()
            ));
        }
        if self.state == State::Stranded {
            return Err(self.stranded_exit()?);
        }
        // rc.29: before chain creation and ignition the agent needs the accepted event's payload hash (`await` writes
        // it next to event_id). Refused here, before anything freezes; `rollback`, `status` and `join` still load it.
        if let Some(co) = self
            .cfg
            .coordination
            .as_ref()
            .filter(|co| co.event_id.is_some() && co.event_hash.is_none())
        {
            if !self.reached_ignited && !self.create_chain_started && !self.joining {
                return Err(format!("refusing to run: [coordination] event_id = {:?} has no event_hash. Re-derive this config \
                    with `pulse-cutover await` (rc.29+), which records the accepted event's payload hash",
                    co.event_id.as_deref().unwrap_or("")));
            }
        }
        if self.resumed
            && self.reached_ignited
            && !self.unhalted
            && matches!(
                self.state,
                State::Armed | State::Frozen | State::Snapshotted | State::Verified
            )
        {
            // The previous run journaled `ignite_started` and died before IGNITED: the target may
            // be running. Continuing (re-igniting) or rolling back are both unsafe to decide locally.
            self.halt(
                "resumed after ignition may have started (ignite_started journaled, no IGNITED)",
                json!({"recovered_state": self.state.as_str()}),
            )?;
        }
        if self.resumed
            && self.create_chain_started
            && self.target_blockchain_id.is_none()
            && !self.unhalted
            && matches!(
                self.state,
                State::Armed | State::Frozen | State::Snapshotted | State::Verified
            )
        {
            // create_chain_cmd started and no blockchain id was journaled: a chain may exist (and be
            // starting on validators that already track the subnet). Neither creating another nor
            // resuming the source can be decided locally.
            self.halt(
                "resumed after create_chain_cmd started without a journaled blockchain id: a target chain may exist",
                json!({"recovered_state": self.state.as_str(),
                       "fix": "find the chain on the P-Chain by its genesis hash; a fleet-wide decision either journals its id and continues, or retires it and rolls back with --force-after-ignite"}),
            )?;
        }
        if self.resumed && !matches!(self.state, State::Live | State::Aborted | State::Stranded) {
            // A recovered run gets the same invariant checks as a fresh one (minus the ones
            // that are legitimately stale mid-ceremony, like "H is in the future").
            let info = self.ops.source_info();
            match info {
                Ok(info) => self.preflight(&info, true)?,
                Err(e)
                    if self.reached_ignited
                        || matches!(self.state, State::Ignited | State::Flipped) =>
                {
                    // The source may be stopped by design after the flip; that is not a failure.
                    self.journal.evidence(self.state, json!({"resume_preflight": "source unreachable (expected after IGNITED)", "error": e}))?;
                }
                Err(e) => {
                    self.abort(
                        "resume preflight: source chain unreachable",
                        json!({"error": e}),
                    )?;
                    return Ok(self.state);
                }
            }
            if self.state == State::Aborted {
                return Ok(self.state);
            }
        }
        if !self.resumed {
            // Fresh ceremony: journal the arming evidence once.
            let info = self.ops.source_info()?;
            self.chain_id = Some(info.chain_id.clone());
            // Resolve H: explicit, or LIB-at-ARM + margin (simulated freeze /
            // loop harness — in a real event H is exact because BPs freeze).
            let resolved_h = if self.cfg.ceremony.freeze_height > 0 {
                self.cfg.ceremony.freeze_height
            } else {
                info.last_irreversible_block_num + self.cfg.ceremony.freeze_margin.unwrap_or(0)
            };
            self.resolved_h = Some(resolved_h);
            // rc.31 round 5 (review MEDIUM-2): the early abort is on for this ceremony only when the config says so
            // AND the relay's signed event (verified here) says so; journaled in the ARMED record for every later run.
            let early_abort = self
                .cfg
                .coordination
                .as_ref()
                .is_some_and(|c| c.early_abort)
                && self.cfg.ceremony.mode == Mode::Producer
                && self.cfg.coordination.as_ref().is_some_and(|co| {
                    self.ops
                        .get_json(&format!(
                            "{}/api/coord/{}",
                            co.url.trim_end_matches('/'),
                            co.network
                        ))
                        .ok()
                        .flatten()
                        .is_some_and(|d| crate::coord::signed_early_abort(&d, self.cfg))
                });
            self.early_abort_armed = Some(early_abort);
            self.armed_halt = Some(self.cfg.halt_binding());
            self.journal.transition(
                State::Armed,
                json!({
                    "mode": format!("{:?}", self.cfg.ceremony.mode),
                    "halt_ceremony": self.cfg.halt_binding(),
                    "undo_tracking": true,
                    "pause_ack": true,
                    "freeze_height": self.cfg.ceremony.freeze_height,
                    "resolved_h": resolved_h,
                    // rc.31 (review LOW 6): the RUNNER's version, reported by the beacon as ceremony evidence (the version
                    // gate of the early abort reads this, not the beacon's own version).
                    "agent_version": env!("CARGO_PKG_VERSION"),
                    "early_abort": early_abort,
                    // rc.33: the all-producers gate this ceremony runs under (beacon evidence; peers and mission control
                    // match it before the freeze).
                    "producer_gate_sha256": self.cfg.coordination.as_ref()
                        .and_then(|c| c.producer_gate.as_ref().map(|g| g.sha256.to_lowercase())),
                    "simulate_freeze": self.cfg.ceremony.simulate_freeze,
                    "chain_id": info.chain_id,
                    "head_at_arm": info.head_block_num,
                    "lib_at_arm": info.last_irreversible_block_num,
                    "freeze_strategy": format!("{:?}", self.cfg.ceremony.freeze_strategy),
                    "import_cpu_scale": self.cfg.ceremony.import_cpu_scale,
                    // The upstream backend has no import CPU scale (PulseVM v1.0.0): the value is
                    // journaled for agreement with the event, never as if it took effect.
                    "import_cpu_scale_effective": self.cfg.ceremony.import_backend != ImportBackend::Upstream,
                    "import_backend": format!("{:?}", self.cfg.ceremony.import_backend),
                    "rehearsal_overrides": self.cfg.rehearsal_overrides(),
                    "rehearsal": self.cfg.ceremony.rehearsal,
                    "production_profile": if self.cfg.ceremony.rehearsal { json!(self.cfg.production_problems()) } else { json!("met") },
                    "shadow": crate::shadow::identity(self.cfg),
                }),
            )?;
            if self.cfg.is_shadow() {
                self.journal.evidence(State::Armed, json!({"SHADOW": crate::shadow::label(self.cfg),
                    "note": "SHADOW cutover on a private network (docs/DESIGN-shadow.md): not a cutover; the chain carries the \
                             source chain_id, so never sign on it with a real key"}))?;
                eprintln!(
                    "WARNING: SHADOW ceremony ({}): not a cutover",
                    crate::shadow::label(self.cfg)["label"]
                        .as_str()
                        .unwrap_or("")
                );
            }
            for w in self.cfg.warnings() {
                self.journal
                    .evidence(State::Armed, json!({"config_warning": w}))?;
                eprintln!("WARNING: {w}");
            }
            if self.cfg.ceremony.rehearsal {
                self.journal.evidence(
                    State::Armed,
                    json!({"REHEARSAL": true, "relaxations": self.cfg.production_problems(),
                    "note": "REHEARSAL ceremony (ceremony.rehearsal = true): not a valid cutover"}),
                )?;
                eprintln!(
                    "WARNING: REHEARSAL ceremony; relaxations: {}",
                    self.cfg.production_problems().join("; ")
                );
            }
            if !self.cfg.rehearsal_overrides().is_empty() && self.cfg.is_shadow() {
                self.journal.evidence(State::Armed, json!({"SHADOW_OVERRIDES_ACTIVE": self.cfg.rehearsal_overrides(),
                    "note": "shadow override: gates a real cut depends on are relaxed for this shadow; its result is not a clean shadow"}))?;
            }
            if !self.cfg.rehearsal_overrides().is_empty() {
                self.journal.evidence(State::Armed, json!({"REHEARSAL_OVERRIDES_ACTIVE": self.cfg.rehearsal_overrides(),
                    "note": "REHEARSAL ONLY: gates a real cut depends on are relaxed; this ceremony is not a valid cutover"}))?;
                eprintln!(
                    "WARNING: rehearsal overrides active: {}",
                    self.cfg.rehearsal_overrides().join("; ")
                );
            }
            self.preflight(&info, false)?;
        }
        loop {
            // r30 round 13: between two states nothing is in flight: honour a SIGTERM / SIGINT here.
            if !matches!(
                self.state,
                State::Live | State::Aborted | State::Halted | State::Stranded
            ) {
                self.stop_point()?;
            }
            match self.state {
                State::Armed => self.step_armed()?,
                State::Frozen => self.step_frozen()?,
                State::Snapshotted => self.step_snapshotted()?,
                State::Verified => self.step_verified()?,
                State::Ignited => self.step_ignited()?,
                State::Flipped => self.step_flipped()?,
                State::Live | State::Aborted => return Ok(self.state),
                State::Halted => return Err(format!("HALTED at {}", self.state)),
                State::Stranded => return Err(self.stranded_exit()?),
            }
        }
    }

    fn preflight(&mut self, info: &crate::ops::ChainInfo, resumed: bool) -> Result<(), String> {
        let mut problems = Vec::new();
        let h = self.h();
        let pre_verify = matches!(
            self.state,
            State::Armed | State::Frozen | State::Snapshotted
        );
        // "H is in the future" means different things per mode: a producer
        // freezes at head >= H, an api node proceeds at LIB >= H (H is a
        // FINALITY target there — on a live DPoS chain head runs ~2*21*6
        // blocks ahead of LIB, and head being past H is normal).
        let reference = match self.cfg.ceremony.mode {
            Mode::Producer => info.head_block_num,
            Mode::Api => info.last_irreversible_block_num,
        };
        if !resumed && reference >= h {
            problems.push(format!(
                "freeze height {} is not in the future ({} {})",
                h,
                if self.cfg.ceremony.mode == Mode::Api {
                    "lib"
                } else {
                    "head"
                },
                reference
            ));
        }
        // r30 round 3: hold the drill root's lock for the whole run, so a drill under another journal name in this
        // directory cannot start next to the ceremony (and one that is starting, before it published RUNNING, makes
        // a fresh ARM refuse here). Round 4 (R4-7): a ceremony resumed while still ARMED (nothing frozen yet) is
        // treated like a fresh one; one resumed AFTER the freeze is never refused for a drill (a cut in progress
        // continues) but stops a live drill on this box first (`stop_drill_for_the_cut`).
        // r30 round 9 (review R9-5): an ARMED journal that already holds a write-freeze intent (the agent died after
        // freezing, before FROZEN) is past the freeze: warn, never refuse a cut in progress.
        let pre_freeze = !resumed || (self.state == State::Armed && !self.writes_closed_by_us);
        // r30 round 7 (review F2): a discovered XPR mainnet source needs an explicit lock_dir too (a config that leaves
        // chain_id to discovery passed the load-time rule); elsewhere the default is loud.
        if self.cfg.ceremony.lock_dir.is_none() {
            if crate::config::is_xpr_mainnet(&info.chain_id) {
                if pre_freeze {
                    problems.push(crate::config::MAINNET_LOCK_DIR_REQUIRED.to_string());
                } else {
                    eprintln!(
                        "WARNING: {} (this cut is past its write freeze, so it continues)",
                        crate::config::MAINNET_LOCK_DIR_REQUIRED
                    );
                    self.journal.evidence(
                        self.state,
                        json!({"mainnet_lock_dir_missing": crate::config::MAINNET_LOCK_DIR_REQUIRED,
                        "note": "past the write freeze: the cut continues"}),
                    )?;
                }
            } else if !resumed {
                let eff = crate::drill::lock_dir(self.cfg);
                eprintln!("WARNING: [ceremony] lock_dir is not set: using the default {} (agents, drills and loops on \
                           this box running as other users may use another directory and not exclude each other; set \
                           lock_dir explicitly)", eff.display());
                self.journal.evidence(State::Armed, json!({"producer_lock_dir_default": eff,
                    "note": "[ceremony] lock_dir is not set: processes running as other users may lock another directory"}))?;
            }
        }
        if self.drill_root_lock.is_none() {
            match Journal::lock(&crate::drill::root_lock_base(self.cfg)) {
                Ok(f) => self.drill_root_lock = Some(f),
                Err(e) if pre_freeze => problems.push(format!(
                    "a readiness drill holds this directory's drill lock (it is starting or running): {e}. Wait for \
                     it, or stop it with `pulse-cutover drill --cancel`"
                )),
                Err(_) => {} // past the freeze: handled by stop_drill_for_the_cut below
            }
        }
        // Round 5 (review R5-6): the producer's lock, shared by every config on this producer API whatever its journal
        // directory: a drill elsewhere on the same producer makes a fresh ARM (or one resumed while ARMED) refuse.
        if self.producer_lock.is_none() {
            // Round 6: only "held by another process" refuses (and only before the freeze, touching nothing: see
            // rollback_steps). Any other failure (an unwritable or missing lock_dir) is journaled: this lock is drill
            // hygiene; the fleet gate, not this lock, protects the cut.
            match Journal::try_lock(&crate::drill::producer_lock_base(self.cfg)) {
                Ok(f) => self.producer_lock = Some(f),
                Err(crate::journal::LockError::Held(e)) if pre_freeze => problems.push(format!(
                    "another pulse-cutover process holds this producer's lock (a readiness drill or loop on the same \
                     producer, possibly under another journal directory): {e}. Wait for it, or stop it with \
                     `pulse-cutover drill --cancel` using that drill's config"
                )),
                Err(crate::journal::LockError::Held(_)) => {} // past the freeze: reported by stop_drill_for_the_cut below
                Err(crate::journal::LockError::Io(e)) => {
                    eprintln!("WARNING: cannot take this producer's lock in {} ({e}); continuing without it",
                              crate::drill::lock_dir(self.cfg).display());
                    self.journal.evidence(self.state, json!({"producer_lock_unavailable": e,
                        "lock_dir": crate::drill::lock_dir(self.cfg),
                        "note": "the producer lock could not be taken for a reason other than another holder; the ceremony continues"}))?;
                }
            }
        }
        // Round 6 (review R6-5): a drill under ANOTHER journal directory on this producer whose work survived its
        // process (an export container or pipeline group not verified gone) is named by the producer's work marker.
        if pre_freeze {
            if let Some(why) = crate::drill::foreign_marker_blocker(self.cfg) {
                problems.push(why);
            }
        } else if let Some(why) = crate::drill::foreign_marker_blocker(self.cfg) {
            self.stop_foreign_drill_work(&why)?;
        }
        // A readiness drill running on this box would compete for CPU, RAM and disk in the cut window
        // (docs/DESIGN.md §7): before the freeze the ceremony refuses to ARM next to one; a stale record is only reported.
        match crate::drill::activity(self.cfg) {
            crate::drill::DrillActivity::Running { .. } if pre_freeze => {
                problems.extend(crate::drill::ceremony_blocker(self.cfg));
            }
            crate::drill::DrillActivity::Stale { h: dh } if pre_freeze => {
                self.journal.evidence(self.state, json!({"readiness_drill_stale": {"h": dh,
                    "note": "drill/latest.json says RUNNING but no drill process or pipeline group is alive; not blocking"}}))?;
            }
            _ => {}
        }
        if !pre_freeze {
            self.stop_drill_for_the_cut()?;
        }
        if let Some(expected) = &self.cfg.ceremony.chain_id {
            if expected != &info.chain_id {
                problems.push(format!(
                    "source chain_id {} != ceremony chain_id {expected}",
                    info.chain_id
                ));
            }
        }
        // The halt ceremony: the agreed stop height P sits past the H this journal executes, inside the window.
        if let Some(hc) = &self.cfg.halt_ceremony {
            if let Err(e) =
                crate::halt::check_stop_height(h, hc.stop_height, hc.min_stop_window_blocks)
            {
                problems.push(format!("halt_ceremony.stop_height: {e}"));
            }
            if hc.declaration_digest.is_none() {
                problems.push(
                    "halt_ceremony.declaration_digest is not set (it comes from the signed event)"
                        .into(),
                );
            }
            if hc.ceremony_contract.is_some() && hc.schedule_version.is_none() {
                problems.push(
                    "halt_ceremony.schedule_version is not set (it comes from the signed event)"
                        .into(),
                );
            }
            // Only before the freeze (a fresh ARM, or a resume still ARMED): past it the window is spent.
            if !resumed || self.state == State::Armed {
                // The upstream voter's stop-window rule against the finality lag (it exits before H otherwise): a first
                // sample now; the freeze applies it to the largest lag sampled over at least one schedule round.
                let lag = info
                    .head_block_num
                    .saturating_sub(info.last_irreversible_block_num);
                if resumed {
                    // A restart keeps the samples taken since ARM (journaled `halt_lag`).
                    self.halt_lag_load();
                } else {
                    self.halt_lag = None;
                }
                self.halt_note_lag(info);
                if let Some(why) = crate::halt::stop_window_finality_problem(
                    h,
                    hc.stop_height,
                    lag,
                    hc.lag_margin_blocks,
                ) {
                    problems.push(format!("halt_ceremony.stop_height: {why}"));
                }
                // The lag is sampled from ARM until the freeze: a fresh ARM must come at least one sampling window (plus
                // the tolerance) before it, the same number of blocks `await` requires.
                let needed = hc.arm_lead_blocks(self.cfg.ceremony.freeze_lead_blocks);
                if !resumed && h < info.head_block_num.saturating_add(needed) {
                    problems.push(format!(
                        "halt ceremony: ARM at head {} is only {} blocks before H = {h}; the finality lag must be \
                         sampled for halt_ceremony.lag_window_ms = {} ms before the freeze, so ARM needs at least {needed} \
                         blocks of lead (freeze lead {} + the window + {} blocks of tolerance): ARM earlier (a later H)",
                        info.head_block_num,
                        h.saturating_sub(info.head_block_num),
                        hc.lag_window(),
                        self.cfg.ceremony.freeze_lead_blocks,
                        crate::config::LAG_TOLERANCE_BLOCKS
                    ));
                }
            }
            // The published schedule pin, checked early (at ARM, long before the freeze) and again right before the
            // freeze: this node's live active schedule must still hash to it.
            match hc.schedule_sha256.as_deref() {
                None => problems.push(
                    "halt_ceremony.schedule_sha256 is not set (the published schedule hash comes from the signed event)"
                        .into(),
                ),
                Some(pin) => {
                    if let Some(why) = self.halt_schedule_problem(pin, hc.schedule_version) {
                        problems.push(format!("halt ceremony schedule pin: {why}"));
                    }
                }
            }
        }
        // Rehearsal overrides are refused at config load for a configured mainnet chain_id; a
        // config that leaves chain_id to discovery is caught here, before anything freezes.
        if self.cfg.mainnet_refusals_apply(Some(&info.chain_id))
            && (!self.cfg.rehearsal_overrides().is_empty() || self.cfg.ceremony.rehearsal)
        {
            let mut what = self.cfg.rehearsal_overrides();
            if self.cfg.ceremony.rehearsal {
                what.push("ceremony.rehearsal = true".into());
            }
            problems.push(format!(
                "the source is XPR MAINNET and rehearsal overrides are active ({}): refused",
                what.join("; ")
            ));
        }
        // SHADOW (docs/DESIGN-shadow.md): before anything freezes, prove the target is the configured private
        // network and the source signs only with shadow keys (a shadow config on a real mainnet node refuses here).
        if self.cfg.is_shadow() && pre_verify {
            let ip = crate::shadow::identity_problems(self.cfg, self.ops);
            self.shadow_proven = ip.is_empty();
            for p in ip {
                problems.push(format!("SHADOW identity: {p}"));
            }
        }
        // RISK-REGISTER D-10: a mainnet ceremony is coordinated, whether chain_id was configured (checked at load,
        // section only) or discovered here; at ARM the signed event, roster and quorum must be in place.
        if crate::config::is_xpr_mainnet(&info.chain_id) {
            let missing = self.cfg.mainnet_coordination_problems(true);
            let has_event = self
                .cfg
                .coordination
                .as_ref()
                .is_some_and(|co| co.event_id.is_some());
            // D-10, review: field presence is not authorization. On a fresh ARM the relay must serve the
            // signed event this config was derived from, and its payload must bind this chain, H, roster and
            // quorum. A relay that does not answer refuses (unknown is never yes). On a resume the event was
            // authenticated at the fresh ARM (journaled), and a relay outage must not strand a running cut.
            // Round-2 review: ARMED is journaled before this check, so a crash in between must not let the next run skip
            // it: a resume still at ARMED without the binding authenticates again (later states refuse at run start).
            let authenticate =
                !resumed || (self.mainnet_binding.is_none() && self.state == State::Armed);
            if missing.is_empty() && has_event && authenticate {
                let co = self.cfg.coordination.as_ref().expect("checked above");
                let url = format!("{}/api/coord/{}", co.url.trim_end_matches('/'), co.network);
                let doc = self.ops.get_json(&url).ok().flatten();
                let mut bound =
                    crate::coord::mainnet_event_problems(doc.as_ref(), self.cfg, &info.chain_id);
                // Round-3 review: the authenticated H must be the H this journal executes (recovered on a resume).
                if let Some(h) = self
                    .resolved_h
                    .filter(|h| *h != self.cfg.ceremony.freeze_height)
                {
                    bound.push(format!(
                        "the event and config authorize H = {} but this journal executes H = {h}",
                        self.cfg.ceremony.freeze_height
                    ));
                }
                if bound.is_empty() {
                    // The bindings later runs compare offline (coord::mainnet_binding_problem), journaled before any freeze.
                    let binding = crate::coord::mainnet_binding(self.cfg, &info.chain_id);
                    self.journal
                        .evidence(State::Armed, json!({"mainnet_event_verified": binding}))?;
                    self.mainnet_binding = Some(binding);
                }
                problems.extend(
                    bound
                        .into_iter()
                        .map(|p| format!("XPR MAINNET signed event: {p}")),
                );
            }
            problems.extend(missing);
        }
        match self.read_paused() {
            // api mode: this node does not produce; we only need producer_api
            // reachable for create_snapshot — its paused flag is irrelevant.
            Ok(paused) => {
                // r30 round 8 (review R8-4): a run resumed while still ARMED that never froze writes is a fresh ARM for
                // this purpose: a producer someone else paused is refused before anything freezes.
                let fresh_arm = !resumed
                    || (self.state == State::Armed
                        && !self.writes_closed_by_us
                        && !self.paused_by_us);
                if fresh_arm && paused && self.cfg.ceremony.mode == Mode::Producer {
                    problems.push("producer already paused at arm time".into());
                }
                // rc.31 (review M1): an event this producer already exited without verifying (the relay's durable exit
                // mark) is over for it, on this journal or a fresh one: peers may have stopped on that fact.
                // Round 5 (review MEDIUM-1): exit marks and their ARM refusal belong to the early abort: off = rc.30.
                if fresh_arm && self.cfg.ceremony.mode == Mode::Producer {
                    if self.early_abort_on() {
                        if let Some(why) = self.own_exit_problem() {
                            problems.push(why);
                        }
                    }
                    // rc.31 (review, with the early abort on): the local exit tombstone, and a relay that answers
                    // with complete marks, are required for a fresh ARM.
                    if self.early_abort_on() {
                        problems.extend(self.early_abort_arm_problems());
                    } else if self
                        .cfg
                        .coordination
                        .as_ref()
                        .is_some_and(|c| c.early_abort && c.event_id.is_some())
                    {
                        // Round 5 (LOW-2): the config asks for the early abort but the signed event could not confirm it.
                        // An unanswered relay refuses the ARM; a signed event that says off runs it off (journaled).
                        let co = self.cfg.coordination.as_ref().expect("checked");
                        let url =
                            format!("{}/api/coord/{}", co.url.trim_end_matches('/'), co.network);
                        match self.ops.get_json(&url) {
                            Ok(Some(d)) if d.is_object() => {
                                self.journal.evidence(State::Armed, json!({"early_abort": "off",
                                    "note": "coordination.early_abort is set but the signed event does not turn it on: the ceremony runs without it"}))?;
                            }
                            _ => problems.push("coordination.early_abort is set, but mission control did not answer at ARM, so the \
                                signed event's early-abort setting could not be confirmed: retry when it answers".into()),
                        }
                    }
                }
            }
            Err(e) if !(resumed && self.reached_ignited) => {
                problems.push(format!("producer_api unreachable: {e}"))
            }
            Err(_) => {}
        }
        // api mode: the public URL must be serving the SOURCE chain now —
        // proves the nginx -> nodeos path the ceremony will flip actually
        // works before anything is committed.
        if let Some(flip) = self
            .cfg
            .flip
            .as_ref()
            .filter(|_| !self.flip_ran && !self.reached_ignited)
        {
            match self.ops.public_info(&flip.public_url) {
                Ok(Some(pubinfo)) if pubinfo.chain_id == info.chain_id => {}
                Ok(Some(pubinfo)) => problems.push(format!(
                    "public_url serves chain_id {} != source {}",
                    pubinfo.chain_id, info.chain_id
                )),
                Ok(None) | Err(_) => problems.push(format!(
                    "public_url {} not serving get_info at ARM time",
                    flip.public_url
                )),
            }
        }
        // rc.27: the new chain's protocol upgrade schedule must be valid and keep every activation clear of the
        // cut (checked again at verification, where its hash becomes evidence).
        if let Some(up) =
            self.cfg.upstream.as_ref().filter(|_| {
                pre_verify && self.cfg.ceremony.import_backend == ImportBackend::Upstream
            })
        {
            match upstream::ProtocolSchedule::load(up.protocol_upgrades_file.as_deref())
                .and_then(|s| s.check_against_cut(h, up.protocol_upgrade_margin_blocks))
            {
                Ok(()) => {}
                Err(e) => problems.push(format!("protocol upgrade schedule: {e}")),
            }
        }
        // Producer signing key vs the key the source registers (stage-2 run 1 halt). Checked
        // again before ignition, against the state at the cut.
        let mut producer_key_ok = None;
        if !(resumed && self.reached_ignited) {
            match self.producer_key_check() {
                Some(Ok(ev)) => producer_key_ok = Some(ev),
                Some(Err(problem)) => problems.push(problem),
                None => {}
            }
        }
        // rc.32 (review): the admission lock needs get_whitelist_blacklist / set_whitelist_blacklist on the producer
        // API. Read it here, so a proxy that exposes only part of /v1/producer fails ARM, not the freeze.
        if self.cfg.ceremony.admission_lock
            && self.cfg.ceremony.mode == Mode::Producer
            && !(resumed && self.reached_ignited)
        {
            if let Err(e) = self.ops.actor_whitelist() {
                problems.push(format!(
                    "admission lock: the producer API does not answer get_whitelist_blacklist ({e}); the agent needs \
                     /v1/producer/get_whitelist_blacklist and set_whitelist_blacklist on source.producer_api_url"
                ));
            }
        }
        // rc.33: the all-producers gate, at ARM (and on a run resumed before the freeze): the lock is on, this agent is
        // new enough, and the live schedule is still the one the signed event bound.
        if self.cfg.ceremony.mode == Mode::Producer && pre_freeze {
            if let Some(g) = self
                .cfg
                .coordination
                .as_ref()
                .and_then(|c| c.producer_gate.clone())
            {
                let gp = self.producer_gate_arm_problems(&g);
                if gp.is_empty() {
                    self.journal.evidence(
                        self.state,
                        json!({"producer_gate": {"checked": "ARM", "ok": true, "sha256": g.sha256,
                            "required": g.required.len(), "active_version": g.active.version,
                            "pending_version": g.pending.as_ref().map(|p| p.version),
                            "min_agent_version": g.min_agent_version}}),
                    )?;
                }
                problems.extend(gp.into_iter().map(|p| format!("producer gate: {p}")));
            } else if self
                .cfg
                .coordination
                .as_ref()
                .is_some_and(|c| c.event_id.is_some())
                && !resumed
            {
                self.journal.evidence(State::Armed, json!({"WARNING": "no producer gate in the signed event: a producer \
                    outside the ceremony (no agent, an older one, the lock off) is caught only by the burn-off audit",
                    "check": "producer_gate"}))?;
            }
        }
        if let Some(dir) = self.cfg.snapshot.staged_path.parent() {
            if !dir.exists() {
                problems.push(format!("staged_path dir {} missing", dir.display()));
            }
        }
        if !(resumed && self.reached_ignited) {
            problems.extend(self.signer_material_problems());
        }
        for p in [
            self.cfg.ceremony.boundary_path.as_ref(),
            self.cfg
                .hyperion
                .as_ref()
                .and_then(|h| h.boundary_path.as_ref()),
        ]
        .into_iter()
        .flatten()
        {
            if p.parent()
                .is_some_and(|d| !d.as_os_str().is_empty() && !d.is_dir())
            {
                problems.push(format!(
                    "history boundary_path {}: its directory does not exist",
                    p.display()
                ));
            }
        }
        // Stage-path hygiene (R12): the pre-staged target imports whatever sits
        // at snapshot_path the moment its chain first initializes. A stale file
        // from an earlier ceremony pins the chain to the WRONG cut before this
        // ceremony even freezes — the file must not exist until VERIFIED stages
        // the verified one.
        let staged_is_ours = resumed
            && self.cfg.snapshot.staged_path.exists()
            && self.staged_sha256.as_deref().is_some_and(|want| {
                verify::sha256_file(&self.cfg.snapshot.staged_path)
                    .map(|(got, _)| got.eq_ignore_ascii_case(want))
                    .unwrap_or(false)
            });
        if pre_verify
            && resumed
            && self.cfg.snapshot.staged_path.exists()
            && self.staged_sha256.is_some()
            && !staged_is_ours
        {
            // This ceremony journaled a staging intent and died mid-copy: the file is our own
            // partial artifact (the target only imports it at ignition, which has not started).
            // It is re-staged when the SNAPSHOTTED step re-runs.
            self.journal.evidence(self.state, json!({"resume_preflight_staged": "partial copy of this ceremony's artifact; will be re-staged"}))?;
        } else if staged_is_ours {
            self.journal.evidence(self.state, json!({"resume_preflight_staged": "matches this ceremony's journaled staged_artifact"}))?;
        } else if pre_verify && self.cfg.snapshot.staged_path.exists() {
            problems.push(format!(
                "staged_path {} already exists — stale snapshot from a previous ceremony? \
                 the target would import it prematurely; remove it (and re-create the target \
                 chain if it already initialized from it)",
                self.cfg.snapshot.staged_path.display()
            ));
        }
        if let Some(g) = &self.cfg.snapshot.golden_roots {
            if !g.exists() {
                problems.push(format!("golden_roots {} missing", g.display()));
            }
        }
        if let (true, Some(ev)) = (problems.is_empty(), producer_key_ok) {
            self.journal
                .evidence(self.state, json!({"producer_key_check": ev}))?;
        }
        if problems.is_empty() && resumed {
            self.journal
                .evidence(self.state, json!({"resume_preflight": "ok"}))?;
            return Ok(());
        }
        if problems.is_empty() {
            self.journal
                .evidence(State::Armed, json!({"preflight": "ok"}))?;
            // rc.32 (F4): journaled, never a gate (a drill is not required, and the fleet's slowest member is unknown
            // here).
            if let Some(w) = crate::drill::fleet_timeout_warning(self.cfg) {
                eprintln!("WARNING: {w}");
                self.journal.evidence(
                    State::Armed,
                    json!({"WARNING": w, "check": "fleet_timeout_vs_drill"}),
                )?;
            }
            // Advisory stubbed-intrinsic preflight (never a gate): when the
            // operator staged a rehearsal snapshot, put the at-risk contract
            // table in the journal BEFORE anything freezes.
            if let Some(prescan) = self.cfg.snapshot.prescan_path.clone() {
                if prescan.exists() {
                    self.advisory_scan(&prescan, State::Armed)?;
                } else {
                    self.journal.evidence(
                        State::Armed,
                        json!({"stubbed_intrinsic_prescan_skipped":
                            format!("{} not present (advisory only)", prescan.display())}),
                    )?;
                }
            }
            Ok(())
        } else {
            let what = if resumed {
                "resume preflight failed"
            } else {
                "preflight failed"
            };
            if problems.iter().any(|p| p.starts_with("SHADOW identity:")) {
                // A shadow that cannot prove it is a shadow may be pointed at a REAL node: touch nothing.
                self.shadow_refuse(what, json!({"problems": problems}))?;
                return Err(format!("{what}: {}", problems.join("; ")));
            }
            self.abort(what, json!({"problems": problems}))?;
            Err(format!("{what}: {}", problems.join("; ")))
        }
    }

    /// Run the stubbed-intrinsic contract scan over a snapshot and journal
    /// the result. ADVISORY: prints the at-risk table, persists it beside
    /// the journal for `pulse-cutover report`, and always continues — an
    /// unserved import is a real code path but not necessarily a reachable
    /// one, and gating the ceremony on it would block every chain whose
    /// legacy contracts still reference send_deferred.
    fn advisory_scan(&mut self, snapshot: &std::path::Path, stage: State) -> Result<(), String> {
        let served = scan::parse_served(scan::DEFAULT_SERVED);
        match scan::scan_snapshot_path(snapshot, &served) {
            Ok(report) => {
                let table = scan::format_table(&report);
                eprint!("{table}");
                if let Some(dir) = self.cfg.journal_path.parent() {
                    let _ = std::fs::write(dir.join("scan-contracts.txt"), &table);
                }
                let rows = serde_json::to_value(report.rows.iter().take(100).collect::<Vec<_>>())
                    .unwrap_or(serde_json::Value::Null);
                self.journal.evidence(
                    stage,
                    json!({
                        "stubbed_intrinsic_scan": {
                            "advisory": true,
                            "snapshot": snapshot.display().to_string(),
                            "served_imports": report.served_count,
                            "code_objects": report.code_objects,
                            "clean": report.clean,
                            "at_risk": report.at_risk,
                            "parse_failures": report.parse_failures,
                            "unserved_tally": report.unserved_tally,
                            "at_risk_rows": rows,
                        }
                    }),
                )?;
            }
            Err(e) => {
                // Advisory means advisory: a scan failure is evidence, not
                // an abort.
                self.journal.evidence(
                    stage,
                    json!({"stubbed_intrinsic_scan_error": e, "advisory": true}),
                )?;
            }
        }
        Ok(())
    }

    /// The production profile, re-checked right before the write freeze (the config may have been
    /// edited, or the source discovered to be mainnet, since load). Ok(false) after aborting.
    fn production_gate(&mut self) -> Result<bool, String> {
        let mainnet = self.cfg.mainnet_refusals_apply(self.chain_id.as_deref());
        let problems = self.cfg.production_problems();
        if self.cfg.is_shadow() {
            let shadow_problems = crate::shadow::identity_problems(self.cfg, self.ops);
            if !shadow_problems.is_empty() {
                self.shadow_refuse(
                    "SHADOW identity not verified before the freeze",
                    json!({"problems": shadow_problems}),
                )?;
                return Ok(false);
            }
            self.journal.evidence(
                State::Armed,
                json!({"shadow_identity": "verified before the freeze"}),
            )?;
        }
        if self.cfg.ceremony.rehearsal && !mainnet {
            return Ok(true);
        }
        if self.cfg.ceremony.rehearsal || !problems.is_empty() {
            self.abort(
                "production profile not met before the freeze",
                json!({"problems": problems, "rehearsal": self.cfg.ceremony.rehearsal, "xpr_mainnet": mainnet}),
            )?;
            return Ok(false);
        }
        self.journal.evidence(
            State::Armed,
            json!({"production_profile": "met (checked before the freeze)"}),
        )?;
        Ok(true)
    }

    /// rc.33 (src/producer_gate.rs): what stops ARM under the event's producer gate. Empty = go.
    fn producer_gate_arm_problems(&self, g: &crate::producer_gate::ProducerGate) -> Vec<String> {
        let mut out = vec![];
        if !self.cfg.ceremony.admission_lock {
            out.push("ceremony.admission_lock = false: every member of a producer gate must lock admission".into());
        }
        if !crate::producer_gate::version_at_least(env!("CARGO_PKG_VERSION"), &g.min_agent_version)
        {
            out.push(format!(
                "this agent ({}) is older than the event's min_agent_version {}",
                env!("CARGO_PKG_VERSION"),
                g.min_agent_version
            ));
        }
        match self.ops.source_producer_schedule() {
            Ok(Some(v)) => out.extend(g.schedule_problems(&v)),
            Ok(None) => out.push(
                "the source did not answer get_producer_schedule (unknown is never yes)".into(),
            ),
            Err(e) => out.push(format!(
                "get_producer_schedule failed ({e}): unknown is never yes"
            )),
        }
        out
    }

    /// rc.33: right before the freeze, the live schedule must still be the bound one and every required producer's
    /// agent must report, fresh on the relay, ARMED (or FROZEN) for this event under this gate, at least the minimum
    /// version, with the lock on and its probe green. Reads are retried briefly; unknown is never yes. Ok(false) after
    /// aborting (nothing frozen yet).
    fn producer_gate_before_freeze(&mut self) -> Result<bool, String> {
        if self.cfg.ceremony.mode != Mode::Producer {
            return Ok(true);
        }
        let Some(co) = self.cfg.coordination.clone() else {
            return Ok(true);
        };
        let Some(g) = co.producer_gate.clone() else {
            return Ok(true);
        };
        let event_id = co.event_id.clone().unwrap_or_default();
        let mut problems = vec![];
        let mut sched = Err("no answer".to_string());
        for attempt in 0..3 {
            sched = match self.ops.source_producer_schedule() {
                Ok(Some(v)) => Ok(v),
                Ok(None) => Err("no answer".into()),
                Err(e) => Err(e),
            };
            if sched.is_ok() {
                break;
            }
            if attempt < 2 {
                self.ops.sleep_ms(1000);
            }
        }
        match &sched {
            Ok(v) => {
                problems.extend(g.schedule_problems(v));
                problems.extend(crate::producer_gate::ProducerGate::freeze_schedule_problems(v));
            }
            Err(e) => problems.push(format!(
                "cannot read get_producer_schedule ({e}): unknown is never yes"
            )),
        }
        let url = format!("{}/api/status", co.url.trim_end_matches('/'));
        let mut doc = None;
        for attempt in 0..3 {
            if let Ok(Some(d)) = self.ops.get_json(&url) {
                if d.is_object() {
                    doc = Some(d);
                    break;
                }
            }
            if attempt < 2 {
                self.ops.sleep_ms(1000);
            }
        }
        let missing = match &doc {
            Some(d) => g.relay_problems(
                d,
                &co.network,
                &event_id,
                crate::producer_gate::GATE_MAX_REPORT_AGE_SECS * 1000,
                crate::producer_gate::FREEZE_STATES,
            ),
            None => {
                problems.push("mission control did not answer /api/status: the members' readiness is unknown \
                               (unknown is never yes)"
                    .into());
                vec![]
            }
        };
        // The reads above are retried and can be slow: a check that ends at or past H would freeze after the cut (the
        // producer admitting until then). Abort instead, before anything is frozen.
        if problems.is_empty() && missing.is_empty() {
            let head = self.ops.source_info()?.head_block_num;
            if head >= self.h() {
                problems.push(format!(
                    "the gate check ended at head {head}, at or past H {}: freezing now would admit transactions up to the cut",
                    self.h()
                ));
            }
        }
        if problems.is_empty() && missing.is_empty() {
            self.journal.evidence(
                State::Armed,
                json!({"producer_gate": {"checked": "before the freeze", "ok": true, "sha256": g.sha256,
                    "required": g.required.len(), "members": g.required.iter().map(|n| g.member_of(n)).collect::<std::collections::BTreeSet<_>>().len()}}),
            )?;
            return Ok(true);
        }
        let mut names: Vec<String> = missing
            .iter()
            .filter_map(|m| m["producer"].as_str().map(String::from))
            .collect();
        names.sort();
        let mut why = vec![];
        if !names.is_empty() {
            let shown: Vec<&str> = names.iter().take(12).map(String::as_str).collect();
            why.push(format!(
                "not armed: {}{}",
                shown.join(", "),
                if names.len() > 12 {
                    format!(" (+{} more)", names.len() - 12)
                } else {
                    String::new()
                }
            ));
        }
        why.extend(problems.iter().cloned());
        self.abort(
            &format!(
                "producer gate not met before the freeze ({}): a producer outside the ceremony could add transactions after H",
                why.join("; ")
            ),
            json!({"producer_gate": {"sha256": g.sha256, "missing": missing, "problems": problems,
                "fix": "every producer that can produce before the pause must run an armed agent for this event with the \
                        admission lock on; a schedule change needs a new event"}}),
        )?;
        Ok(false)
    }

    /// Coordinated ceremonies: has the coordinator published a SIGNED abort for this event?
    /// Rate-limited to one poll every 3 s; unreachable mission control = no abort (the
    /// ceremony's own gates still apply). Never consulted after IGNITED.
    fn coordinator_aborted(&mut self, force: bool) -> bool {
        let mut last = self.last_coord_check_ms;
        let out = coordinator_abort_poll(self.cfg, self.ops, &mut last, force);
        self.last_coord_check_ms = last;
        out
    }

    /// rc.31: has the fleet made this event's quorum provably unreachable? Then abort now instead of waiting for the
    /// fleet timeout (`QuorumPoll::Unreachable`), through the ordinary `abort` (resume guard, pause ownership, episodes,
    /// release scoping all unchanged). Ok(true) = aborted. A guard-blocked proof is journaled once and the wait goes on.
    fn quorum_unreachable_abort(&mut self, during: &str, force: bool) -> Result<bool, String> {
        // rc.31: OFF unless the (signed) event turns it on: then the ceremony waits for the fleet timeout as rc.30 did.
        if !self.early_abort_on() {
            return Ok(false);
        }
        // Round 3 (review HIGH-1, 3a): never once this node is VERIFIED (a peer's gate may have counted it).
        if !matches!(
            self.state,
            State::Armed | State::Frozen | State::Snapshotted
        ) {
            return Ok(false);
        }
        let frozen = self.needs_resume_guard();
        let mut last = self.last_quorum_check_ms;
        let doc = quorum_poll(self.cfg, self.ops, self.resolved_h, &mut last, force);
        self.last_quorum_check_ms = last;
        let Some(doc) = doc else {
            return Ok(false);
        };
        let mem = self.note_fleet_view(&doc)?;
        let v = quorum_verdict(self.cfg, self.resolved_h, &doc, frozen, &mem);
        self.act_on_quorum(v, during)
    }

    fn act_on_quorum(&mut self, v: QuorumPoll, during: &str) -> Result<bool, String> {
        match v {
            QuorumPoll::Reachable => Ok(false),
            QuorumPoll::GuardBlocked(proof, why) => {
                if !self.quorum_blocked_noted {
                    self.quorum_blocked_noted = true;
                    self.journal.evidence(self.state, json!({"quorum_unreachable": proof, "early_abort": "deferred",
                        "why": why, "during": during,
                        "note": "the event's quorum is unreachable, but the resume guard would strand this node on this view: \
                                 waiting (fleet timeout and signed aborts still apply)"}))?;
                }
                Ok(false)
            }
            QuorumPoll::Unreachable(proof) => {
                // Review fix 1: the local exit tombstone is written BEFORE the early abort is reported; if it cannot be
                // written, no early abort (the wait goes on as before).
                if let Some(ev) = self
                    .cfg
                    .coordination
                    .as_ref()
                    .and_then(|c| c.event_id.clone())
                {
                    if let Err(e) = crate::coord::record_exit_tombstone(
                        self.cfg,
                        &ev,
                        "early abort: fleet quorum unreachable",
                    ) {
                        self.journal.evidence(self.state, json!({"early_abort": "not taken", "why": format!("exit tombstone not written: {e}")}))?;
                        return Ok(false);
                    }
                }
                self.abort(
                    &format!("fleet quorum unreachable {during}: enough roster members ended the event without verifying"),
                    json!({"quorum_unreachable": proof, "during": during}),
                )?;
                Ok(true)
            }
        }
    }

    /// Positive authorization for a step that cannot be undone (creating the target chain,
    /// ignition): in a coordinated ceremony the relay must ANSWER, and carry no abort. A relay that
    /// cannot be reached is "unknown", never "no abort": retried for up to 30 s, then the step is
    /// refused. Ok(true) = go; Ok(false) = aborted (or halted, past the point of no return) inside.
    fn require_no_abort(&mut self, before: &str) -> Result<bool, String> {
        let event = self
            .cfg
            .coordination
            .as_ref()
            .and_then(|c| c.event_id.clone());
        if event.is_none() {
            return Ok(true);
        }
        let deadline = self.ops.now_ms() + 30_000;
        loop {
            let mut last = self.last_coord_check_ms;
            let st = coordinator_abort_state(self.cfg, self.ops, &mut last, true);
            self.last_coord_check_ms = last;
            match st {
                AbortPoll::Clear => {
                    self.journal.evidence(
                        self.state,
                        json!({"abort_check": "clear", "before": before, "event_id": event}),
                    )?;
                    return Ok(true);
                }
                AbortPoll::Aborted => {
                    self.abort(
                        &format!("coordinator aborted the event (signed) before {before}"),
                        json!({"event_id": event}),
                    )?;
                    return Ok(false);
                }
                AbortPoll::Unknown if self.ops.now_ms() > deadline => {
                    self.abort(
                        &format!("cannot confirm the event is not aborted before {before}: the coordinator relay did not answer"),
                        json!({"event_id": event, "note": "an unreachable relay is not an authorization"}),
                    )?;
                    return Ok(false);
                }
                AbortPoll::Unknown => self.halt_wait(2000)?,
            }
        }
    }

    /// Pre-ignite fleet gate: wait until `fleet_quorum` producers (this one included) report
    /// VERIFIED-or-later with the same snapshot sha256 and fingerprint digest as ours.
    /// Returns Ok(false) after aborting (signed abort or timeout).
    fn fleet_gate(&mut self) -> Result<bool, String> {
        let Some(co) = self.cfg.coordination.clone() else {
            return Ok(true);
        };
        if co.fleet_quorum == 0 && co.event_id.is_none() && co.roster.is_empty() {
            return Ok(true);
        }
        let ours = crate::beacon::journal_summary(&self.cfg.journal_path)["evidence"].clone();
        let deadline = self.ops.now_ms() + co.fleet_timeout_secs * 1000;
        let status_url = format!("{}/api/status", co.url.trim_end_matches('/'));
        let mut last_seen = usize::MAX;
        let mut last_excluded: Vec<serde_json::Value> = vec![json!("none yet")];
        loop {
            if self.coordinator_aborted(true) {
                self.abort(
                    "coordinator aborted the event (signed) before ignition",
                    json!({"event_id": co.event_id}),
                )?;
                return Ok(false);
            }
            // rc.32 (fleet run r3b): every gate tick, the source stays paused and locked (after the abort check, so a
            // signed abort is honoured at once).
            if !self.create_chain_started && !self.reached_ignited {
                self.hold_source_sealed("fleet gate")?;
            }
            if co.fleet_quorum == 0 && co.roster.is_empty() {
                return Ok(true);
            }
            let event_id = co.event_id.clone();
            let upstream_backend = self.cfg.ceremony.import_backend == ImportBackend::Upstream;
            let agrees = |r: &serde_json::Value| {
                let c = &r["ceremony"];
                // Absent evidence never "agrees" (null == null must not count), and with an event
                // the report must be about THIS event.
                let same = |k: &str| {
                    !ours[k].is_null() && !c["evidence"][k].is_null() && c["evidence"][k] == ours[k]
                };
                let event_ok = match &event_id {
                    Some(id) => r["coord"]["event_id"].as_str() == Some(id.as_str()),
                    None => true,
                };
                matches!(c["state"].as_str(), Some("VERIFIED" | "IGNITED" | "FLIPPED" | "LIVE"))
                    // rc.23: a member withdrawing its VERIFIED report before resuming its source never counts.
                    && c["aborting"].as_bool() != Some(true)
                    // rc.29: a node with a pending rollback (journaled before it announces aborting) is going back.
                    && c["rollback_pending"].as_bool() != Some(true)
                    && same("snapshot_sha256")
                    && same("fingerprints_digest")
                    // rc.27: one protocol upgrade schedule for the new chain (a different one splits it at activation).
                    // Only the fork backend has no schedule; on the upstream backend a missing hash (a journal from an
                    // older agent) never agrees (rc.27 review: missing evidence is not agreement).
                    && (if upstream_backend { same("protocol_schedule_hash") } else { true })
                    && event_ok
            };
            let fetched = self.ops.get_json(&status_url);
            // rc.31 round 3 (review HIGH-1, 3a): no early abort at the gate: this node is VERIFIED itself (and may have
            // been counted at a peer's gate), so the fleet timeout path decides, as before rc.31.
            // Review M-b: exit marks seen for this event are journaled; the gate keeps excluding those members even if
            // the relay later forgets them (fail closed: it only ever makes this gate stricter, and journaled marks
            // never trigger an early abort).
            if let (Ok(Some(raw)), Some(_)) = (&fetched, event_id.as_deref()) {
                // Round 4 (review MEDIUM-1 c): the gate's reads also feed the journaled fleet memory.
                if let Some(doc) = prepare_status(self.cfg, self.resolved_h, raw.clone()) {
                    self.note_fleet_view(&doc)?;
                }
            }
            if let (Ok(Some(doc)), Some(ev)) = (&fetched, event_id.as_deref()) {
                if self.exit_marks_seen.is_none() {
                    self.exit_marks_seen = Some(journaled_exit_marks(&self.cfg.journal_path, ev));
                }
                let live: Vec<String> = doc["networks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|n| n["id"].as_str() == Some(co.network.as_str()))
                    .flat_map(|n| n["producers"].as_array().cloned().unwrap_or_default())
                    .filter(|p| crate::fleet::exit_mark(p, ev).exited)
                    .filter_map(|p| p["name"].as_str().map(str::to_string))
                    .collect();
                let known = self.exit_marks_seen.clone().unwrap_or_default();
                let new: Vec<String> = live.into_iter().filter(|p| !known.contains(p)).collect();
                if !new.is_empty() {
                    self.journal.evidence(
                        self.state,
                        json!({"exit_marks_seen": new, "event_id": ev,
                        "note": "the relay marked these members as having exited the event without verifying: this gate never counts them again"}),
                    )?;
                    if let Some(k) = self.exit_marks_seen.as_mut() {
                        k.extend(new);
                    }
                }
            }
            let seen_marks = self.exit_marks_seen.clone().unwrap_or_default();
            let marked = |p: &serde_json::Value| {
                event_id
                    .as_deref()
                    .is_some_and(|e| crate::fleet::exit_mark(p, e).exited)
                    || p["name"].as_str().is_some_and(|n| seen_marks.contains(n))
            };
            let producers = match fetched {
                Ok(Some(st)) => st["networks"]
                    .as_array()
                    .and_then(|nets| {
                        nets.iter()
                            .find(|n| n["id"].as_str() == Some(co.network.as_str()))
                    })
                    .and_then(|n| n["producers"].as_array().cloned())
                    .unwrap_or_default(),
                _ => vec![],
            };
            // Every report the gate may count: per-server beacons (with the relay's identity-conflict
            // flag and age), or the producer-level report of an older relay. A conflicted report (one
            // token reporting from two machines), a stale one, or one with a failing HEALTH check
            // (setup checks such as hooks are ignored: the dashboard's health/setup split) never counts.
            let max_age_ms = co.report_max_age_secs * 1000;
            // Why a report does not count (journaled: an excluded producer costs quorum, and the
            // operator must be able to see why).
            let exclusion =
                |r: &serde_json::Value, age: Option<u64>, conflict: bool| -> Option<String> {
                    // Every applicable reason (review: an early return for conflict/staleness hid an evidence mismatch).
                    let mut reasons: Vec<String> = vec![];
                    if conflict {
                        reasons.push("identity conflict (one token, two machines)".into());
                    }
                    if !age.map(|a| a <= max_age_ms).unwrap_or(false) {
                        // A reason CLASS, not the changing age: the record is journaled only when the set
                        // of (report, reason) changes, not on every poll of a steadily stale report.
                        reasons.push(format!(
                            "stale report (older than {} s)",
                            co.report_max_age_secs
                        ));
                    }
                    let failing: Vec<String> = r["checks"]
                        .as_array()
                        .map(|cs| {
                            cs.iter()
                                .filter(|c| {
                                    c["ok"].as_bool() == Some(false)
                                        && !c["name"]
                                            .as_str()
                                            .map(|n| crate::beacon::SETUP_CHECKS.contains(&n))
                                            .unwrap_or(false)
                                })
                                .map(|c| c["name"].as_str().unwrap_or("?").to_string())
                                .collect()
                        })
                        .unwrap_or_default();
                    // (rc.28, fleet run g1b: a health failure hid the schedule mismatch an operator has to act on.)
                    if !failing.is_empty() {
                        reasons.push(format!("failing health check(s): {}", failing.join("; ")));
                    }
                    // rc.27 review HIGH-2: a verified report for this event whose evidence differs names the key (a peer on
                    // an older agent has no protocol_schedule_hash: that costs quorum, and the operator must see why).
                    let c = &r["ceremony"];
                    let this_event = event_id
                        .as_deref()
                        .is_none_or(|id| r["coord"]["event_id"].as_str() == Some(id));
                    if this_event
                        && matches!(
                            c["state"].as_str(),
                            Some("VERIFIED" | "IGNITED" | "FLIPPED" | "LIVE")
                        )
                    {
                        let diff: Vec<String> = [
                            "snapshot_sha256",
                            "fingerprints_digest",
                            "protocol_schedule_hash",
                        ]
                        .into_iter()
                        .filter(|k| !ours[*k].is_null() && c["evidence"][*k] != ours[*k])
                        .map(|k| {
                            if c["evidence"][k].is_null() {
                                format!("{k} missing (the peer's agent may predate this release)")
                            } else {
                                k.to_string()
                            }
                        })
                        .collect();
                        if !diff.is_empty() {
                            reasons
                                .push(format!("evidence differs from ours: {}", diff.join(", ")));
                        }
                    }
                    (!reasons.is_empty()).then(|| reasons.join("; "))
                };
            let mut excluded: Vec<serde_json::Value> = vec![];
            for p in &producers {
                // Only the event's roster is named (a non-roster producer is simply not counted).
                if !co.roster.is_empty()
                    && !co
                        .roster
                        .iter()
                        .any(|m| p["name"].as_str() == Some(m.producer.as_str()))
                {
                    continue;
                }
                let mut v: Vec<(serde_json::Value, Option<u64>, bool)> = p["beacons"]
                    .as_array()
                    .map(|bs| {
                        bs.iter()
                            .map(|b| {
                                (
                                    b["report"].clone(),
                                    b["age_ms"].as_u64(),
                                    b["conflict"].as_bool().unwrap_or(false),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if v.is_empty() && !p["report"].is_null() {
                    v.push((
                        p["report"].clone(),
                        p["age_ms"].as_u64(),
                        p["conflict"].as_bool().unwrap_or(false),
                    ));
                }
                if marked(p) {
                    excluded.push(json!({"producer": p["name"], "why": "the relay durably marked this member as having exited the event without verifying (rc.31): never counted again for this event"}));
                }
                for (r, age, conflict) in v {
                    if let Some(why) = exclusion(&r, age, conflict) {
                        excluded.push(json!({"producer": p["name"], "instance_id": r["instance_id"], "why": why}));
                    }
                }
            }
            let reports_of = |p: &serde_json::Value| -> Vec<serde_json::Value> {
                let mut v: Vec<(serde_json::Value, Option<u64>, bool)> = p["beacons"]
                    .as_array()
                    .map(|bs| {
                        bs.iter()
                            .map(|b| {
                                (
                                    b["report"].clone(),
                                    b["age_ms"].as_u64(),
                                    b["conflict"].as_bool().unwrap_or(false),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if v.is_empty() && !p["report"].is_null() {
                    v.push((
                        p["report"].clone(),
                        p["age_ms"].as_u64(),
                        p["conflict"].as_bool().unwrap_or(false),
                    ));
                }
                v.into_iter()
                    .filter(|(r, age, conflict)| {
                        !conflict
                            && age.map(|a| a <= max_age_ms).unwrap_or(false)
                            && !crate::beacon::has_failing_health(r)
                    })
                    .map(|(r, _, _)| r)
                    .collect()
            };
            let agreeing = if co.roster.is_empty() {
                // Legacy gate: any producer the relay lists (unbound roster — see coord.rs), one count
                // per producer, only with a fresh, non-conflicted agreeing report.
                producers
                    .iter()
                    .filter(|p| !marked(p))
                    .filter(|p| reports_of(p).iter().any(&agrees))
                    .count()
            } else {
                // Roster gate: only the event's required members.
                co.roster
                    .iter()
                    .filter(|m| {
                        let Some(p) = producers
                            .iter()
                            .find(|p| p["name"].as_str() == Some(m.producer.as_str()))
                        else {
                            return false;
                        };
                        // rc.31 (review M1): a member the relay durably marked as having exited this event without
                        // verifying never counts again, whatever it reports now (a fresh journal under the same event).
                        if marked(p) {
                            return false;
                        }
                        reports_of(p).iter().any(|r| {
                            let id_ok = m
                                .instance_id
                                .as_deref()
                                .map(|id| r["instance_id"].as_str() == Some(id))
                                .unwrap_or(true);
                            id_ok && agrees(r)
                        })
                    })
                    .count()
            };
            let quorum = if co.fleet_quorum > 0 {
                co.fleet_quorum
            } else {
                co.roster.len()
            };
            if agreeing != last_seen || excluded != last_excluded {
                self.journal.evidence(State::Verified, json!({"fleet_gate": {"agreeing": agreeing, "quorum": quorum,
                    "roster": if co.roster.is_empty() { json!("unbound (any producer)") } else { json!(co.roster.len()) }},
                    "fleet_gate_excluded": excluded.clone()}))?;
                last_seen = agreeing;
                last_excluded = excluded;
            }
            if agreeing >= quorum {
                return Ok(true);
            }
            if self.ops.now_ms() > deadline {
                self.abort("fleet did not reach verified agreement before fleet_timeout",
                    json!({"agreeing": agreeing, "quorum": quorum, "fleet_timeout_secs": co.fleet_timeout_secs}))?;
                return Ok(false);
            }
            self.halt_wait(2000)?;
        }
    }

    /// Sealed stop after IGNITED: this node's target is running (and peers' may be producing),
    /// so resuming the source or reverting public routing could create a second writable
    /// history. Journal it, page humans via `on_halt`, change nothing, and return an error
    /// starting with "HALTED" (the run ends; a human decides).
    fn halt(&mut self, reason: &str, detail: serde_json::Value) -> Result<(), String> {
        let from = self.state;
        // ONE durable record: the HALTED transition carries the decision and its reason. (rc.6 wrote
        // an error and then the transition; a crash between the two left a journal that replayed as
        // still-IGNITED and a restart ran on. Replay also still honours that older shape.)
        self.state = State::Halted;
        self.journal.transition(
            State::Halted,
            json!({
            "halted_from": from.as_str(), "reason": reason, "message": format!("HALTED: {reason}"),
            "detail": detail, "sealed": true, "source_resumed": false,
            "public_routing_reverted": false, "writes_reopened": false,
            "why": "ignition may have started; a local failure must not resume the source",
            "clear_with": "pulse-cutover unhalt --config <file> --i-understand"}),
        )?;
        eprintln!("HALTED at {from}: {reason}");
        if let Some(hook) = &self.cfg.hooks.on_halt {
            let result = self.ops.run_hook(hook); // ungated: on_halt only pages a human (shadow gate exempt)
            self.journal.evidence(
                State::Halted,
                json!({"on_halt_hook": format!("{result:?}")}),
            )?;
        }
        if self.halt_froze() {
            // The halt ceremony: HALTED keeps holding the admission lock, like STRANDED, until a signal stops the agent.
            let stopped = self.halt_hold_lock().err().unwrap_or_default();
            return Err(format!("HALTED at {from}: {reason}. {stopped}"));
        }
        Err(format!("HALTED at {from}: {reason}"))
    }

    /// True once this node's target may be running: IGNITED or later, `ignite_started` journaled,
    /// or (upstream backend) `create_chain` journaled: a creation hook can submit a chain that an
    /// already-tracking validator starts, and its outcome may be unknown (lost answer, crash), so
    /// from the moment it starts a local failure halts instead of resuming the source.
    fn past_point_of_no_return(&self) -> bool {
        self.reached_ignited
            || self.create_chain_started
            || matches!(
                self.state,
                State::Ignited | State::Flipped | State::Live | State::Halted
            )
    }

    /// `pulse-cutover rollback` (what `cutover.sh abort` runs), holding the journal lock: undo
    /// this node's changes and resume the source, but ONLY while ignition has provably not started.
    /// After that point it refuses unless `force` (a coordinator-confirmed, fleet-wide rollback),
    /// and even then only after FENCING this box's target (`target.stop_cmd`): a forced rollback
    /// that cannot prove the target stopped does not resume the source. Always performs the
    /// rollback actions (not gated on `target.auto_rollback`: the operator asked for them).
    /// Err = refused/nothing changed (message starts with "refusing") or a journal I/O error.
    pub fn operator_rollback(&mut self, force: bool) -> Result<RollbackOutcome, String> {
        self.operator_rollback_opts(force, false)
    }

    /// `operator_rollback`, plus rc.23's STRANDED rule: a stranded journal is rolled back (the old chain
    /// resumed) only if the resume guard passes now, or with
    /// `force_stranded` (an operator's record of a fleet-wide decision, journaled).
    pub fn operator_rollback_opts(
        &mut self,
        force: bool,
        force_stranded: bool,
    ) -> Result<RollbackOutcome, String> {
        self.ensure_legacy_takeover("roll back")?;
        self.check_shadow_binding()?;
        self.check_halt_binding()?;
        self.check_mainnet_binding()?;
        let mut notes: Vec<String> = vec![];
        // FIRST, on every path (including "already rolled back", and since rc.29 before the fleet guard, whose strand
        // runs on_halt): an agent killed mid-hook or mid pipeline step leaves that process group running (they run in their own group). Stop it
        // before anything below, or e.g. a still-running on_freeze could close writes again after
        // on_abort reopened them, or a late import could re-create the staged artifact. If it cannot
        // be stopped nothing is done: that is a refusal (nothing changed), not an incomplete rollback.
        match self.ops.kill_orphan_hooks() {
            Ok(None) => {}
            Ok(Some(desc)) => {
                self.journal
                    .evidence(self.state, json!({"orphan_hook_killed": desc}))?;
                notes.push(desc);
            }
            Err(e) => {
                self.journal.evidence(
                    self.state,
                    json!({"orphan_hook_kill_error": e, "rollback_blocked": true}),
                )?;
                return Err(format!(
                    "refusing to roll back: a hook left running by a killed agent could not be stopped ({e}). \
                     Nothing was rolled back. Stop that process group by hand, then re-run."
                ));
            }
        }
        if self.shadow_refused {
            // Round-2 review: the journaled shadow refusal stays authoritative, whatever came after it.
            self.finish_shadow_refusal(
                "operator rollback of a shadow journal whose identity was refused",
            )?;
            notes.push("SHADOW identity was refused on this journal: nothing was resumed and no hook ran (the source may be \
                        a real node). Resume it by hand only after checking which chain it belongs to (docs/DESIGN-shadow.md)".into());
            return Ok(RollbackOutcome {
                state: self.state,
                failed: vec![],
                notes,
                already: true,
            });
        }
        // The halt ceremony: past the freeze nothing reopens without the operator's explicit statement that the voter is
        // stopped (it would pause the producer again, or pause it at P into reopened writes).
        if self.halt_froze()
            && !force_stranded
            && !(self.state == State::Aborted && self.aborted_rollback_complete)
        {
            return Err(format!(
                "refusing to roll back a halt ceremony past its freeze: {HALT_STRAND_WHY}. Nothing was changed."
            ));
        }
        self.forced_release = force_stranded;
        // r30 round 7/8: a pause someone else made (a fresh read; not this journal's) is released only by an explicit
        // operator decision, and only matters when this rollback would reopen writes this journal froze.
        // Round 9 (review R9-6): the release itself is journaled only AFTER this rollback's intent (`rollback_requested`),
        // so a crash between them always recovers a pending rollback, never a released pause with no rollback behind it.
        let mut release_pending = false;
        // r30 round 12: a pause whose ownership is UNKNOWN (an interrupted pause or resume of this ceremony, or a resume
        // attempt followed by a paused read) is never resumed and never left in place under a "rolled back" verdict:
        // it needs the same explicit release, whether or not writes would reopen.
        let unknown_pause_held = self.pause_unknown;
        // The halt ceremony: after the operator's explicit release the voter's pause is resumed and the lock lifted
        // whatever hooks are configured (a lock-only setup has no on_abort to reopen).
        let candidate = self.cfg.ceremony.mode == Mode::Producer
            && !self.paused_by_us
            && (unknown_pause_held
                || (self.halt_froze() && force_stranded)
                || (self.writes_closed_by_us
                    && self.cfg.hooks.on_abort.is_some()
                    && !self.step_done("on_abort")))
            && !(self.state == State::Aborted && self.aborted_rollback_complete);
        // r30 round 13 (review R12-F1b): a failed read can never bypass the unknown-pause refusal. The read is retried;
        // for an unknown pause anything but a confirmed "producing" holds it (paused, or unreadable).
        let held = candidate
            && match self.read_paused_retrying(
                PAUSE_READ_RETRY_MS,
                "checking the producer before an operator rollback",
            ) {
                Ok(true) => true,
                Ok(false) => false,
                Err(_) => unknown_pause_held,
            };
        if held {
            if !force_stranded {
                if unknown_pause_held {
                    return Err("refusing to roll back: the source producer is paused (or its state cannot be read) and \
                        whose pause it is is unknown (a pause or resume of this ceremony was interrupted, or a resume was \
                        followed by a paused read). This ceremony never resumes it on its own authority: check the \
                        producer, then release it explicitly with `pulse-cutover rollback --force-stranded \
                        --i-understand`. Nothing was changed.".into());
                }
                return Err(format!(
                    "refusing to roll back: {EXTERNAL_PAUSE_HELD}. Nothing was changed."
                ));
            }
            release_pending = true;
        }
        let guarded = self.operator_rollback_needs_guard();
        if guarded {
            if force_stranded {
                // The fleet view being overridden is journaled with the override (review #10).
                let co = self.cfg.coordination.clone();
                let status = self.fleet_status();
                let me = self.me();
                let view = co.as_ref().map(|co| {
                    let members: Vec<_> = status.as_ref().map(|st| crate::fleet::members(st, co)).unwrap_or_default().into_iter()
                        .map(|m| json!({"producer": m.producer, "state": m.last.as_ref().map(|r| r["ceremony"]["state"].clone()),
                            "fresh": m.report.is_some(), "missing": m.missing, "conflict": m.conflict, "max_past": m.max_past})).collect();
                    let signed = co.event_id.as_deref().is_some_and(|e| crate::coord::is_tombstoned(self.cfg, e));
                    json!({"relay_answered": status.is_some(), "members": members,
                        "guard": match crate::fleet::resume_guard_with(status.as_ref(), co, me.as_ref().map(|(p, i)| (p.as_str(), i.as_str())), signed,
                            &co.event_id.as_deref().map(|e| journaled_fleet_memory(&self.cfg.journal_path, e)).unwrap_or_default()) {
                            Ok(_) => "would pass".to_string(), Err(why) => why }})
                });
                self.journal.evidence(self.state, json!({"resume_guard": "overridden by the operator (--force-stranded --i-understand)",
                    "overridden_fleet_view": view,
                    "by": std::env::var("SUDO_USER").or_else(|_| std::env::var("USER")).unwrap_or_else(|_| "unknown".into())}))?;
            } else if self.state == State::Stranded || self.state == State::Aborted {
                if let Err(why) = self.resume_guard()? {
                    if self.state == State::Stranded && !self.ensure_source_paused()? {
                        return Err(format!("refusing to roll back a STRANDED ceremony: {why}. The source producer could NOT \
                            be confirmed paused (UNSEALED): pause it by hand now. Nothing else was changed."));
                    }
                    return Err(format!(
                        "refusing to roll back a {} ceremony: {why}. Nothing was changed. If the fleet went LIVE, \
                         use `pulse-cutover join`; after a fleet-wide decision to resume the old chain, re-run with \
                         --force-stranded --i-understand.", self.state));
                }
            } else {
                // rc.29: FROZEN..VERIFIED (e.g. `cutover.sh abort` killed the agent mid-ceremony). Same two-pass guard
                // as the agent's own abort: peers of this event may already have created or ignited the target.
                // A failed guard strands the node (sealed, writes stay frozen), as the automatic path does.
                let reason = "operator rollback (pulse-cutover rollback)";
                let detail =
                    json!({"by": "operator_rollback", "state_before": self.state.as_str()});
                if let Err(why) = self.resume_guard()? {
                    self.strand(reason, detail.clone(), &why)?;
                    return Err(self.operator_strand_message(&why));
                }
                self.journal.evidence(
                    self.state,
                    json!({"rollback_requested": true, "by": "operator_rollback"}),
                )?;
                self.rollback_pending = true;
                self.journal.evidence(self.state, json!({"abort_intent": true, "reason": reason,
                    "note": "withdrawing this node's VERIFIED report before resuming the old chain"}))?;
                self.wait_own_report_withdrawn()?;
                if let Err(why) = self.resume_guard()? {
                    self.strand(reason, detail.clone(), &why)?;
                    return Err(self.operator_strand_message(&why));
                }
            }
        }
        let past = self.past_point_of_no_return();
        if self.state == State::Aborted && self.aborted_rollback_complete {
            // Idempotent even here: a staged artifact that appeared after the rollback (e.g. a late
            // pipeline write) is moved aside too.
            let mut failed = vec![];
            self.unstage(true, &mut failed, &mut notes)?;
            notes.push("already rolled back (the journal proves every rollback step completed): nothing done again".into());
            return Ok(RollbackOutcome {
                state: self.state,
                failed,
                notes,
                already: true,
            });
        }
        if past && !force {
            return Err(format!(
                "refusing to roll back: journal state {} and ignition may have started (the target may \
                 be running). Nothing was changed. A fleet-wide rollback confirmed by the coordinator \
                 uses --force-after-ignite.",
                self.state
            ));
        }
        // Round-2 review: a shadow journal's source is resumed only after its identity is proven in this run.
        if self.is_shadow_journal() && !self.shadow_proven {
            let problems = crate::shadow::identity_problems(self.cfg, self.ops);
            if !problems.is_empty() {
                let msg = format!("SHADOW identity not re-proven ({}): the source was NOT resumed and no hook ran",
                                  problems.join("; "));
                if past {
                    return Err(format!("refusing to roll back: {msg}. Nothing was changed"));
                }
                self.shadow_refuse("operator rollback: SHADOW identity not re-proven, so the source is NOT resumed",
                    json!({"identity_problems": problems}))?;
                return Ok(RollbackOutcome {
                    state: self.state,
                    failed: vec![msg],
                    notes,
                    already: false,
                });
            }
            self.shadow_proven = true;
            self.journal.evidence(
                self.state,
                json!({"shadow_identity": "re-proven before an operator rollback"}),
            )?;
        }
        // The halt ceremony: a rollback ends the round, so the voter is stopped first on every rollback path (left
        // running it pauses the producer at P once the declaration finalizes, with no ceremony behind it).
        // Intent first: if this rollback dies before its ABORTED transition, a later `run` must not
        // resume the ceremony (see `rollback_pending`); re-running `rollback` finishes the job.
        // The halt ceremony: the intent is journaled BEFORE the voter stop (a side effect of this rollback), so a crash
        // after the stop replays as a pending rollback, never as a live ceremony.
        self.journal.evidence(
            self.state,
            json!({"rollback_requested": true, "force_after_ignite": force && past}),
        )?;
        self.rollback_pending = true;
        if self.cfg.halt_ceremony.is_some() {
            let (stopped, failure) = self.halt_stop_voter(
                VoterStopIntent::Rollback {
                    by: "operator_rollback",
                },
                json!({}),
            )?;
            if let Some(why) = failure {
                // A required step: nothing else is done (the lock, the pause and the edge freeze stay as they are),
                // and the rollback is not reported done.
                self.journal.evidence(
                    self.state,
                    json!({"rollback_blocked": "the voter could not be confirmed stopped", "error": why}),
                )?;
                return Ok(RollbackOutcome {
                    state: self.state,
                    failed: vec![format!(
                        "the voter could not be confirmed stopped ({why}). Nothing else was changed: the admission \
                         lock, the pause and the edge freeze are as they were, and the rollback is still pending \
                         (`run` refuses). Stop the voter by hand (e.g. `systemctl stop xpr-cutover-voter`, then \
                         check it is inactive), then re-run this `pulse-cutover rollback`. Journal: {}",
                        self.journal.path().display()
                    )],
                    notes,
                    already: false,
                });
            }
            notes.push(format!(
                "halt ceremony: this producer's voter was stopped first ({}); stop the voters on every other host too",
                stopped["halt_voter_stop"]
            ));
        }
        if release_pending {
            let episode = self.current_episode().max(1);
            self.journal.evidence(self.state, json!({"side_effect": "external_pause_release", "episode": episode,
                "note": "the operator releases the external pause: this rollback resumes the producer and reopens writes \
                         only if it then produces",
                "by": std::env::var("SUDO_USER").or_else(|_| std::env::var("USER")).unwrap_or_else(|_| "unknown".into())}))?;
            self.push_pause_event(crate::journal::PauseEvent::Release { live: true });
            self.adopted_released = true;
            notes.push("the external pause was released by the operator (journaled): the producer is resumed, and writes \
                        reopen once it produces".into());
        }
        // The fence runs on EVERY forced attempt: it is a precondition checked now, not a revert that
        // stays done (the target may have been restarted since an earlier attempt).
        if force && past {
            // Local fence FIRST: resuming the source while this box's target still runs would
            // create two writable histories under one chain_id, by our own hand.
            let fence = self.cfg.target.fence_cmd();
            self.journal.evidence(
                self.state,
                json!({"side_effect": "target_fence", "cmd": fence}),
            )?;
            match self.hook(&fence) {
                Ok(out) => {
                    self.journal
                        .evidence(self.state, json!({"target_fenced": true, "output": out}))?;
                    self.mark_step("target_fence")?;
                    notes.push("this box's target was stopped first (local fence only: other producers' targets are unaffected)".into());
                }
                Err(e) => {
                    self.journal.evidence(self.state, json!({"target_fenced": false, "error": e,
                        "forced_rollback_blocked": "the target on this box could not be proven stopped; the source was NOT resumed"}))?;
                    return Ok(RollbackOutcome { state: self.state, notes, already: false,
                        failed: vec![format!("target fence failed ({e}): the source was NOT resumed and routing was NOT reverted")] });
                }
            }
        }
        if force && past {
            // Operator decision: every configured flip revert runs (a flip may have half-applied).
            self.flip_ran = self.flip_ran || self.cfg.flip.is_some();
            self.hyperion_flip_ran = self.hyperion_flip_ran || self.cfg.hyperion.is_some();
        }
        let detail = json!({"by": "operator_rollback", "force_after_ignite": force && past,
                            "ignition_started": past, "state_before": self.state.as_str()});
        let (mut failed, mut more) = self.rollback_steps(
            "operator rollback (pulse-cutover rollback)",
            detail,
            true,
            true,
        )?;
        notes.append(&mut more);
        if self.state == State::Stranded {
            // Round 9 (review R9-4): the rollback could not finish: writes were kept frozen (the source was paused or
            // unreadable, e.g. a released pause whose resume did not take effect). Never reported as "rolled back".
            failed.push(format!("the rollback did NOT finish: the source was not producing when writes would have \
                reopened, so writes stay FROZEN and the journal is now STRANDED (on_halt paged). Check the producer by hand \
                (who paused it, is it producing?), then re-run `pulse-cutover rollback`. Journal: {}", self.journal.path().display()));
        }
        Ok(RollbackOutcome {
            state: self.state,
            failed,
            notes,
            already: false,
        })
    }

    fn step_done(&self, name: &str) -> bool {
        self.rollback_steps_done.iter().any(|s| s == name)
    }

    /// Journal that a rollback step completed (a rollback that dies later redoes only the rest).
    fn mark_step(&mut self, name: &str) -> Result<(), String> {
        self.journal
            .evidence(self.state, json!({"rollback_step": name, "ok": true}))?;
        if !self.step_done(name) {
            self.rollback_steps_done.push(name.to_string());
        }
        Ok(())
    }

    /// Move the staged snapshot aside (never delete it): left in place it makes the next preflight
    /// refuse and, worse, a metalgo restart would import the abandoned cut. `any`: the operator's
    /// rollback moves any staged file; the agent's own abort only the one this ceremony staged.
    fn unstage(
        &mut self,
        any: bool,
        failed: &mut Vec<String>,
        notes: &mut Vec<String>,
    ) -> Result<(), String> {
        let staged = self.cfg.snapshot.staged_path.clone();
        // r30 round 6: undo only what this ceremony did. "Any" file at the staged path is moved aside only for a
        // ceremony that got far enough to stage one (it froze writes); one refused at ARM never staged anything, and
        // the file there may belong to another ceremony on this box.
        if !staged.exists() || !(self.staged_sha256.is_some() || (any && self.writes_closed_by_us))
        {
            return Ok(());
        }
        self.shadow_mutation_gate("moving the staged snapshot aside")?;
        let mut to = staged.as_os_str().to_owned();
        to.push(format!(".rolled-back-{}", self.ops.now_ms()));
        let to = std::path::PathBuf::from(to);
        match std::fs::rename(&staged, &to) {
            Ok(()) => {
                self.journal
                    .evidence(self.state, json!({"unstaged": {"from": staged, "to": to}}))?;
                notes.push(format!("staged snapshot moved aside to {}", to.display()));
            }
            Err(e) => {
                let msg = format!("unstage {} failed: {e}", staged.display());
                self.journal
                    .evidence(self.state, json!({"unstage_error": msg}))?;
                failed.push(msg);
            }
        }
        Ok(())
    }

    fn abort(&mut self, reason: &str, detail: serde_json::Value) -> Result<(), String> {
        if self.past_point_of_no_return() {
            return self.halt(reason, detail);
        }
        // The halt ceremony: stop the voter first (left running it pauses the producer at P once the declaration
        // finalizes, with no ceremony behind it); past the freeze, never an automatic resume or reopen.
        let intent = if self.halt_froze() {
            VoterStopIntent::Strand
        } else {
            VoterStopIntent::Rollback { by: "agent_abort" }
        };
        let (detail, voter_failure) = self.halt_stop_voter(intent, detail)?;
        if self.halt_froze() {
            return self.strand(reason, detail, HALT_STRAND_WHY);
        }
        self.halt_voter_stop_failed = voter_failure;
        // rc.31 (review fix 1, early abort on): ending the event before VERIFIED leaves a local exit tombstone outside the
        // run directory, written before the exit is reported: a fresh journal on this box can never re-ARM the event.
        if self.early_abort_on()
            && matches!(
                self.state,
                State::Armed | State::Frozen | State::Snapshotted
            )
        {
            if let Some(ev) = self
                .cfg
                .coordination
                .as_ref()
                .and_then(|c| c.event_id.clone())
            {
                if let Err(e) = crate::coord::record_exit_tombstone(self.cfg, &ev, reason) {
                    self.journal.evidence(
                        self.state,
                        json!({"exit_tombstone_failed": e, "event_id": ev}),
                    )?;
                    eprintln!("WARNING: the local exit tombstone for {ev} could not be written ({e}): never re-ARM this event on this box");
                }
            }
        }
        // Round-2 review: a shadow refusal is final, and a shadow journal's abort resumes its source only after the
        // identity is proven in this run (a resume preflight failure at VERIFIED, e.g., reaches here first).
        if self.shadow_refused {
            return self.shadow_refuse(reason, detail);
        }
        if !self.shadow_reprove_before_resume(
            "an abort",
            &json!({"reason": reason, "detail": detail}),
        )? {
            return Ok(());
        }
        let perform = self.cfg.target.auto_rollback;
        // rc.23 (fleet run r4): a coordinated producer that froze writes resumes the OLD chain only when the
        // resume guard passes (fleet::resume_guard: nobody past chain creation, and the quorum unreachable
        // without this node, or a signed abort with every member accounted for). Otherwise it is STRANDED:
        // sealed, writes stay frozen. Two phases (review #3): after a first pass, the abort intent is
        // journaled (the beacon then stops presenting this node as VERIFIED), the agent waits until the
        // relay shows that (or until its last VERIFIED report is too old for any peer's gate to count),
        // and only a second pass of the guard lets it resume.
        // rc.29: the guard runs whatever `auto_rollback` says: without it, on_abort would still reopen writes
        // and the ABORTED journal would invite an unguarded manual resume.
        if self.needs_resume_guard() {
            if let Err(why) = self.resume_guard()? {
                return self.strand(reason, detail, &why);
            }
            // rc.29: the decision to go back is journaled before the node tells its peers it is aborting: a crash in
            // the withdrawal wait must not replay as a ceremony still in progress.
            self.journal.evidence(
                self.state,
                json!({"rollback_requested": true, "by": "agent_abort"}),
            )?;
            self.rollback_pending = true;
            self.journal.evidence(
                self.state,
                json!({"abort_intent": true, "reason": reason,
                "note": "withdrawing this node's VERIFIED report before resuming the old chain"}),
            )?;
            self.wait_own_report_withdrawn()?;
            if let Err(why) = self.resume_guard()? {
                return self.strand(reason, detail, &why);
            }
        }
        if perform && !self.rollback_pending {
            // rc.29: intent before the first step, as the operator path does: an agent that dies between resuming
            // the source and the ABORTED transition must not replay as a ceremony still in progress.
            self.journal.evidence(
                self.state,
                json!({"rollback_requested": true, "by": "agent_abort"}),
            )?;
            self.rollback_pending = true;
        }
        let (failed, _notes) = self.rollback_steps(reason, detail, perform, false)?;
        if !failed.is_empty() {
            eprintln!(
                "ABORTED, but the rollback is INCOMPLETE: {}",
                failed.join("; ")
            );
        }
        Ok(())
    }

    /// rc.29: the operator's `rollback` re-checks the fleet before resuming the source of a coordinated producer
    /// whenever the source may still be frozen for this event: STRANDED, FROZEN..VERIFIED (an agent killed
    /// mid-ceremony, e.g. by `cutover.sh abort`), or ABORTED with the resume step not yet done (an abort
    /// that ran with `auto_rollback = false`, or died before resuming). Past the point of no return the
    /// forced path fences the target instead.
    fn operator_rollback_needs_guard(&self) -> bool {
        self.cfg.ceremony.mode == Mode::Producer
            && self
                .cfg
                .coordination
                .as_ref()
                .is_some_and(|c| c.event_id.is_some())
            && !self.past_point_of_no_return()
            && !self.step_done("resume")
            && match self.state {
                State::Stranded | State::Frozen | State::Snapshotted | State::Verified => true,
                // An abort after this ceremony froze (the FROZEN transition is durable; the pause head is only
                // journaled at SNAPSHOTTED, so an abort during quiescence or the burn-off audit has none).
                State::Aborted => {
                    !self.aborted_rollback_complete
                        && (self.frozen_ts_ms.is_some() || self.head_at_pause.is_some())
                }
                _ => false,
            }
    }

    /// The resume guard applies to a coordinated producer whose source this ceremony froze (FROZEN to
    /// VERIFIED): peers of the same event may be creating or igniting the target.
    fn needs_resume_guard(&self) -> bool {
        self.cfg.ceremony.mode == Mode::Producer
            && self
                .cfg
                .coordination
                .as_ref()
                .is_some_and(|c| c.event_id.is_some())
            && matches!(
                self.state,
                State::Frozen | State::Snapshotted | State::Verified
            )
    }

    /// rc.31 round 4 (review MEDIUM-1): fold one relay view into the journaled fleet memory (peers seen VERIFIED-or-later,
    /// the relay's marks state, a regression) and journal what is new. Returns the memory to decide with.
    fn note_fleet_view(
        &mut self,
        doc: &serde_json::Value,
    ) -> Result<crate::fleet::FleetMemory, String> {
        let Some(ev) = self
            .cfg
            .coordination
            .as_ref()
            .and_then(|c| c.event_id.clone())
        else {
            return Ok(crate::fleet::FleetMemory::default());
        };
        if self.fleet_mem.is_none() {
            self.fleet_mem = Some(journaled_fleet_memory(&self.cfg.journal_path, &ev));
        }
        let old = self.fleet_mem.clone().unwrap_or_default();
        let (new, regressed_why) = merged_fleet_memory(self.cfg, doc, &old);
        let added: Vec<String> = new
            .verified_peers
            .difference(&old.verified_peers)
            .cloned()
            .collect();
        if !added.is_empty() {
            self.journal.evidence(self.state, json!({"peers_seen_verified": added, "event_id": ev,
                "note": "seen VERIFIED-or-later: these peers may have been counted at a gate, whatever the relay says later"}))?;
        }
        if let (Some(why), false) = (&regressed_why, old.relay_regressed) {
            self.journal.evidence(
                self.state,
                json!({"relay_marks_regressed": true, "event_id": ev, "why": why}),
            )?;
        }
        if let Some((id, g)) = &new.relay_state {
            let first = old.relay_state.as_ref().is_none_or(|(jid, _)| jid != id);
            let grew = old.relay_state.as_ref().is_some_and(|(_, jg)| g > jg);
            let now = self.ops.now_ms();
            if first || (grew && now.saturating_sub(self.fleet_mem_state_journaled_ms) >= 30_000) {
                self.journal.evidence(
                    self.state,
                    json!({"relay_marks_state": {"state_id": id, "generation": g}, "event_id": ev}),
                )?;
                self.fleet_mem_state_journaled_ms = now;
            }
        }
        // Review LOW 7: the exit marks seen are journaled from EVERY relay read (ARMED and FROZEN polls too, not only
        // the gate's), so the gate keeps excluding those members even if the relay later forgets them.
        if self.exit_marks_seen.is_none() {
            self.exit_marks_seen = Some(journaled_exit_marks(&self.cfg.journal_path, &ev));
        }
        let co_net = self
            .cfg
            .coordination
            .as_ref()
            .map(|c| c.network.clone())
            .unwrap_or_default();
        let known = self.exit_marks_seen.clone().unwrap_or_default();
        let fresh_marks: Vec<String> = doc["networks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|n| n["id"].as_str() == Some(co_net.as_str()))
            .flat_map(|n| n["producers"].as_array().cloned().unwrap_or_default())
            .filter(|p| crate::fleet::exit_mark(p, &ev).exited)
            .filter_map(|p| p["name"].as_str().map(str::to_string))
            .filter(|p| !known.contains(p))
            .collect();
        if !fresh_marks.is_empty() {
            self.journal.evidence(self.state, json!({"exit_marks_seen": fresh_marks, "event_id": ev,
                "note": "the relay marked these members as having exited the event without verifying: no gate of this ceremony counts them again"}))?;
            if let Some(k) = self.exit_marks_seen.as_mut() {
                k.extend(fresh_marks);
            }
        }
        self.fleet_mem = Some(new.clone());
        Ok(new)
    }

    /// rc.31 (review): with the early abort on, a fresh ARM refuses (1) when this box's local exit tombstone says
    /// it already ended the event without verifying (whatever the relay says), (2) unless the relay serves the event's
    /// marks state with `complete: true`, (3) when the relay does not answer at all.
    fn early_abort_arm_problems(&self) -> Vec<String> {
        let mut out = vec![];
        let Some(co) = self.cfg.coordination.as_ref() else {
            return out;
        };
        let Some(event) = co.event_id.as_deref() else {
            return out;
        };
        if let Some(t) = crate::coord::exit_tombstone(self.cfg, event) {
            out.push(format!("this box already ended event {event} without verifying (local exit tombstone {}: {}): \
                the event is over for this producer; a new attempt needs a NEW event id", crate::coord::exit_tombstone_path(self.cfg, event).display(),
                t["reason"].as_str().unwrap_or("?")));
        }
        let url = format!("{}/api/status", co.url.trim_end_matches('/'));
        match self.ops.get_json(&url) {
            Ok(Some(doc)) if doc.is_object() => {
                match crate::fleet::marks_state(&doc, co) {
                    Some(m) if m["complete"].as_bool() == Some(true) => {}
                    Some(_) => out.push(format!("mission control reports event {event}'s marks as INCOMPLETE (its state was lost or \
                        restored): with the early abort on, nobody may ARM this event again; the coordinator must sign an abort and a new event")),
                    None => out.push(format!("mission control does not serve event {event}'s marks state (an older relay?): \
                        the early abort needs an rc.31+ relay")),
                }
            }
            _ => out.push("mission control did not answer at ARM: with the early abort on, an ARM needs the relay's view \
                (exit marks, marks state) first; retry when it answers".into()),
        }
        out
    }

    /// rc.31: is the early abort on for this ceremony (`[coordination] early_abort`, from the signed event)?
    fn early_abort_on(&self) -> bool {
        if !(self
            .cfg
            .coordination
            .as_ref()
            .is_some_and(|c| c.early_abort && c.event_id.is_some())
            && self.cfg.ceremony.mode == Mode::Producer)
        {
            return false;
        }
        // Round 5: bound at ARM to the signed event (the ARMED record); a journal without it (older agent) = off.
        match self.early_abort_armed {
            Some(v) => v,
            None => std::fs::read_to_string(&self.cfg.journal_path)
                .ok()
                .and_then(|t| {
                    t.lines()
                        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                        .find(|v| v["kind"] == "transition" && v["state"] == "ARMED")
                        .map(|v| v["data"]["early_abort"].as_bool() == Some(true))
                })
                .unwrap_or(false),
        }
    }

    /// rc.31 (review M1): Some(problem) when the relay shows this node's producer durably exited this event without
    /// verifying. One read; an unanswered relay is no evidence either way (rc.31 gates still never count a marked
    /// member, and the relay alarms on a re-entry).
    fn own_exit_problem(&self) -> Option<String> {
        let co = self.cfg.coordination.as_ref()?;
        let event = co.event_id.as_deref()?;
        let producer = self.cfg.beacon.as_ref().map(|b| b.producer.clone())?;
        let url = format!("{}/api/status", co.url.trim_end_matches('/'));
        let doc = self.ops.get_json(&url).ok().flatten()?;
        crate::fleet::own_exit_marked(&doc, co, &producer).then(|| {
            format!("producer {producer} already exited event {event} without verifying (mission control's durable exit \
                     mark): this event is over for it, on any journal; a new attempt needs a NEW event id from the coordinator")
        })
    }

    /// This node as the relay knows it: (beacon producer, beacon instance id).
    fn me(&self) -> Option<(String, String)> {
        self.cfg
            .beacon
            .as_ref()
            .map(|b| (b.producer.clone(), crate::beacon::instance_id(self.cfg)))
    }

    /// The relay's `/api/status`, retried for up to ~10 s (None = it did not answer).
    fn fleet_status(&self) -> Option<serde_json::Value> {
        let co = self.cfg.coordination.as_ref()?;
        let url = format!("{}/api/status", co.url.trim_end_matches('/'));
        for i in 0..5 {
            if let Ok(Some(mut doc)) = self.ops.get_json(&url) {
                if doc.is_object() {
                    // A report whose journal was armed for another H is not evidence for this event (rc.24 fleet
                    // rehearsal: a stale journal under the current event id).
                    // Compared with the event's H as this journal resolved it at ARM (what the beacon reports as
                    // `evidence.h`), not the cut height (an inexact rehearsal cut would drop every peer).
                    if let Some(h) = self.resolved_h {
                        crate::fleet::drop_foreign_ceremonies(&mut doc, &co.network, h);
                        crate::fleet::annotate_evidence(
                            &mut doc,
                            &co.network,
                            co.event_id.as_deref(),
                            h,
                        );
                    }
                    return Some(doc);
                }
            }
            if i < 4 {
                self.ops.sleep_ms(2000);
            }
        }
        None
    }

    /// Phase 2 of a guarded resume: wait until the relay shows this node's own report as no longer
    /// VERIFIED (state moved on, or `aborting`), at most `report_max_age_secs` (after that no peer's gate
    /// counts the old report anyway: it is stale).
    fn wait_own_report_withdrawn(&mut self) -> Result<(), String> {
        let co = self
            .cfg
            .coordination
            .clone()
            .expect("checked by needs_resume_guard");
        let me = self.me();
        let event = co.event_id.clone().unwrap_or_default();
        let deadline = self.ops.now_ms() + co.report_max_age_secs * 1000;
        let url = format!("{}/api/status", co.url.trim_end_matches('/'));
        loop {
            if let (Some((prod, inst)), Ok(Some(doc))) = (me.as_ref(), self.ops.get_json(&url)) {
                let mine = doc["networks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|n| n["id"].as_str() == Some(co.network.as_str()))
                    .flat_map(|n| n["producers"].as_array().cloned().unwrap_or_default())
                    .filter(|p| p["name"].as_str() == Some(prod.as_str()))
                    .flat_map(|p| p["beacons"].as_array().cloned().unwrap_or_default())
                    .map(|b| b["report"].clone())
                    .filter(|r| {
                        r["coord"]["event_id"].as_str() == Some(event.as_str())
                            && r["instance_id"].as_str().is_none_or(|i| i == inst)
                    })
                    .collect::<Vec<_>>();
                if !mine.is_empty()
                    && mine.iter().all(|r| {
                        r["ceremony"]["state"].as_str() != Some("VERIFIED")
                            || r["ceremony"]["aborting"].as_bool() == Some(true)
                            || r["ceremony"]["rollback_pending"].as_bool() == Some(true)
                    })
                {
                    self.journal.evidence(
                        self.state,
                        json!({"own_report_withdrawn": "the relay shows this node aborting"}),
                    )?;
                    // Re-check #2: a peer that journaled create_chain just before may not have REPORTED it yet.
                    // Wait one beacon cycle (its interval, at least 10 s) before the second guard pass.
                    let interval = self
                        .cfg
                        .beacon
                        .as_ref()
                        .map(|b| b.interval_secs)
                        .unwrap_or(5);
                    let settle_ms = interval.max(10) * 1000;
                    let until = self.ops.now_ms() + settle_ms;
                    while self.ops.now_ms() < until {
                        self.ops.sleep_ms(1000);
                    }
                    self.journal.evidence(
                        self.state,
                        json!({"settle_before_second_guard_ms": settle_ms}),
                    )?;
                    return Ok(());
                }
            }
            if self.ops.now_ms() > deadline {
                self.journal.evidence(self.state, json!({"own_report_withdrawn": format!(
                    "not seen on the relay; waited report_max_age_secs ({} s): the last VERIFIED report is now too old for any gate", co.report_max_age_secs)}))?;
                return Ok(());
            }
            self.ops.sleep_ms(2000);
        }
    }

    /// rc.27: compare the target's `getInfo` protocol fields with this event's schedule. Ok(Ok(note)) = matches or
    /// not reported (an older PulseVM; noted), Ok(Err(detail)) = mismatch.
    fn target_protocol_problem(
        &mut self,
    ) -> Result<Result<serde_json::Value, serde_json::Value>, String> {
        let up = match self.cfg.upstream.as_ref() {
            Some(up) if self.cfg.ceremony.import_backend == ImportBackend::Upstream => up,
            _ => return Ok(Ok(json!("not applicable (not the upstream backend)"))),
        };
        // What the fleet compared (VERIFIED evidence) is authoritative: hash, entries, maximum version, emptiness. The
        // file on disk is only noted if it changed since.
        let sched = match journaled_protocol_schedule(&self.cfg.journal_path) {
            Some(Ok(s)) => s,
            Some(Err(e)) => return Ok(Err(json!({"error": e}))),
            None => {
                return Ok(Err(
                    json!({"error": "no protocol upgrade schedule journaled at VERIFIED (a journal from an agent before rc.27)"}),
                ))
            }
        };
        let _ = up;
        let want = sched.hash.clone();
        // Review HIGH-1: a transport failure is retried, then unknown; a getInfo WITHOUT the protocol fields means a
        // binary older than protocol schedules, which cannot run any scheduled version > 1.
        let mut reported = None;
        let mut last_err = None;
        for i in 0..5 {
            match self.ops.target_protocol() {
                Ok(v) => {
                    reported = Some(v);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
            if i < 4 {
                self.ops.sleep_ms(2000);
            }
        }
        let t = match reported {
            Some(Some(t)) => t,
            Some(None) if sched.max_version() <= 1 => {
                return Ok(Ok(json!("UNVERIFIED: the target does not report protocol fields (empty schedule: nothing to activate)")));
            }
            Some(None) => {
                return Ok(Err(json!({"max_scheduled_version": sched.max_version(),
                "fix": "the target's PulseVM does not report protocol fields, so it predates protocol schedules and cannot run the scheduled version: upgrade it"})))
            }
            None if sched.max_version() <= 1 => {
                return Ok(Ok(
                    json!({"UNVERIFIED": "the target's getInfo could not be read", "error": last_err}),
                ));
            }
            None => {
                return Ok(Err(
                    json!({"error": last_err, "fix": "the target's getInfo could not be read: its protocol schedule is unknown"}),
                ))
            }
        };
        let theirs = t["protocol_upgrade_schedule_hash"].as_str().unwrap_or("");
        let supported = t["supported_protocol_version"].as_u64().unwrap_or(0);
        if !theirs.eq_ignore_ascii_case(&want) {
            return Ok(Err(json!({"expected_schedule_hash": want, "target": t,
                "fix": format!("the validator loaded another upgrade.json than this event's (expected {} entries)", sched.entries.len())})));
        }
        if supported < sched.max_version() as u64 {
            return Ok(Err(
                json!({"max_scheduled_version": sched.max_version(), "target": t,
                "fix": "this PulseVM binary cannot execute the scheduled protocol version: upgrade it before the activation height"}),
            ));
        }
        Ok(Ok(
            json!({"schedule_hash": want, "supported_protocol_version": supported, "verified": true}),
        ))
    }

    /// rc.27: install the new chain's protocol upgrade schedule as `<chain_config_dir>/<bid>/upgrade.json` (MetalGo
    /// hands it to PulseVM as upgrade_bytes). The file must still hash to what VERIFIED journaled (the fleet
    /// compared that); an empty schedule installs nothing, and refuses a stale upgrade.json already there.
    fn install_protocol_schedule(
        &mut self,
        dir: &std::path::Path,
        bid: &str,
    ) -> Result<Result<(), serde_json::Value>, String> {
        let up = match self.cfg.upstream.as_ref() {
            Some(up) if self.cfg.ceremony.import_backend == ImportBackend::Upstream => up,
            _ => return Ok(Ok(())),
        };
        let sched = match journaled_protocol_schedule(&self.cfg.journal_path) {
            Some(Ok(s)) => s,
            Some(Err(e)) => return Ok(Err(json!({"error": e}))),
            None => {
                return Ok(Err(
                    json!({"error": "no protocol upgrade schedule journaled at VERIFIED (a journal from an agent before rc.27): \
                                          the fleet never compared this node's schedule"}),
                ))
            }
        };
        // The file must still be what was verified (an edit after VERIFIED is refused, not silently installed).
        match upstream::ProtocolSchedule::load(up.protocol_upgrades_file.as_deref()) {
            Ok(now) if now.hash == sched.hash => {}
            Ok(now) => {
                return Ok(Err(
                    json!({"error": "upstream.protocol_upgrades_file changed since VERIFIED", "verified": sched.hash, "now": now.hash}),
                ))
            }
            Err(e) => return Ok(Err(json!({"error": e}))),
        }
        let dest = dir.join(bid).join("upgrade.json");
        if sched.entries.is_empty() {
            if dest.exists() {
                return Ok(Err(
                    json!({"error": format!("{} exists but this event's schedule is empty: remove it", dest.display())}),
                ));
            }
            self.journal.evidence(self.state, json!({"protocol_schedule_installed": "empty (protocol version 1)", "hash": sched.hash}))?;
            return Ok(Ok(()));
        }
        let bytes = serde_json::to_vec_pretty(&sched.to_json()).expect("json");
        // Atomic (review LOW-3): a crash mid-write must not leave a truncated schedule for metalgo to load.
        let tmp = dest.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, &bytes).and_then(|_| std::fs::rename(&tmp, &dest)) {
            return Ok(Err(
                json!({"error": format!("write {}: {e}", dest.display())}),
            ));
        }
        self.journal.evidence(
            self.state,
            json!({"protocol_schedule_installed": dest.display().to_string(), "hash": sched.hash,
            "protocol_upgrades": sched.to_json()["protocol_upgrades"]}),
        )?;
        Ok(Ok(()))
    }

    /// May the old chain be resumed? Ok(Ok(())) after journaling why; Ok(Err(why)) = no (fleet::resume_guard).
    fn resume_guard(&mut self) -> Result<Result<(), String>, String> {
        let co = self
            .cfg
            .coordination
            .clone()
            .expect("checked by needs_resume_guard");
        let event = co.event_id.clone().unwrap_or_default();
        let status = self.fleet_status();
        let signed_abort = crate::coord::is_tombstoned(self.cfg, &event)
            || self
                .ops
                .get_json(&format!(
                    "{}/api/coord/{}",
                    co.url.trim_end_matches('/'),
                    co.network
                ))
                .ok()
                .flatten()
                .is_some_and(|d| {
                    crate::coord::aborted(&d, &co.coordinator_keys, &co.network, &event)
                });
        let mem = match status.as_ref() {
            Some(doc) => self.note_fleet_view(doc)?,
            None => self
                .fleet_mem
                .clone()
                .unwrap_or_else(|| journaled_fleet_memory(&self.cfg.journal_path, &event)),
        };
        let me = self.me();
        let me_ref = me.as_ref().map(|(p, i)| (p.as_str(), i.as_str()));
        match crate::fleet::resume_guard_with(status.as_ref(), &co, me_ref, signed_abort, &mem) {
            Ok(ev) => {
                self.journal.evidence(
                    self.state,
                    json!({"resume_guard": "clear", "signed_abort": signed_abort, "fleet": ev}),
                )?;
                Ok(Ok(()))
            }
            Err(why) => {
                self.journal.evidence(
                    self.state,
                    json!({"resume_guard": "refused", "signed_abort": signed_abort, "why": why}),
                )?;
                Ok(Err(why))
            }
        }
    }

    /// rc.29: a producer-mode node that must not produce old-chain blocks: confirm the pause, pausing if needed.
    /// Ok(true) = confirmed paused (or not a producer); Ok(false) = could not confirm (journaled).
    fn ensure_source_paused(&mut self) -> Result<bool, String> {
        if self.cfg.ceremony.mode != Mode::Producer {
            return Ok(true);
        }
        if matches!(self.read_paused(), Ok(true)) {
            if self.state == State::Stranded {
                // Record the confirmation: an UNSEALED strand paused by hand is reported sealed again.
                self.journal.evidence(
                    self.state,
                    json!({"source_pause_enforced": true, "result": "already paused"}),
                )?;
            }
            self.relock_stranded()?;
            return Ok(true);
        }
        let r = match self.src_pause() {
            Ok(()) => self.read_paused(),
            Err(e) => Err(e),
        };
        let ok = matches!(r, Ok(true));
        self.journal.evidence(
            self.state,
            json!({"source_pause_enforced": ok, "result": format!("{r:?}")}),
        )?;
        self.relock_stranded()?;
        Ok(ok)
    }

    /// rc.32 (review): a stranded (or stranding) source keeps its admission lock on: a nodeos restart drops it and a
    /// restarted node may produce until it is paused again. Best effort: a failure is journaled, never fatal.
    fn relock_stranded(&mut self) -> Result<(), String> {
        if let Err(e) = self.check_admission_lock("stranded", None, true) {
            self.journal
                .evidence(self.state, json!({"admission_lock_check_failed": e}))?;
        }
        Ok(())
    }

    /// rc.29: before chain creation and ignition the old chain must still be sealed at the cut: the producer
    /// confirmed paused and its head not past the journaled pause head (a restarted agent, or an operator, may
    /// have resumed it; the target would then be igniting from a cut the old chain has moved past).
    fn source_sealed_problem(&mut self) -> Result<Option<String>, String> {
        if self.cfg.ceremony.mode != Mode::Producer || self.joining {
            return Ok(None);
        }
        // The halt ceremony: a producer found unpaused after P is re-locked and given time for its voter to re-pause it
        // (a nodeos restart clears the runtime pause), never taken as a reason to abort and reopen.
        if self.halt_froze() && self.pause_adopted && matches!(self.read_paused(), Ok(false)) {
            let timeout = self
                .cfg
                .halt_ceremony
                .as_ref()
                .map(|hc| hc.pause_timeout_secs)
                .unwrap_or(0);
            let deadline = self
                .ops
                .now_ms()
                .saturating_add(timeout.saturating_mul(1000));
            self.journal.evidence(self.state, json!({"halt_awaiting_voter_repause": {"pause_timeout_secs": timeout,
                "note": "the producer is not paused before chain creation or ignition: re-locked, waiting for its voter"}}))?;
            loop {
                self.check_admission_lock(
                    "waiting for the voter to re-pause the producer",
                    None,
                    true,
                )?;
                if matches!(self.read_paused(), Ok(true)) || self.ops.now_ms() > deadline {
                    break;
                }
                self.stop_point()?;
                self.halt_wait(self.cfg.poll_ms.max(1))?;
            }
        }
        match self.read_paused() {
            Ok(true) => {}
            Ok(false) => return Ok(Some("the source producer is not paused".into())),
            Err(e) => {
                return Ok(Some(format!(
                    "cannot confirm the source producer is paused ({e})"
                )))
            }
        }
        // The halt ceremony: the head id against the audited branch (a same-height replacement is not "the same").
        if self.halt_froze() && self.pause_adopted {
            return Ok(self
                .halt_branch_settled("the sealed-source check")?
                .map(|(reason, detail)| format!("{reason}: {detail}")));
        }
        let Some(paused) = self.head_at_pause else {
            return Ok(Some(
                "no journaled pause head (the cut was not audited by this journal)".into(),
            ));
        };
        // Strict: even an empty block from a peer after the audited quiescence window refuses (conservative; the
        // fleet's pause should have stopped every producer).
        match self.ops.source_info() {
            Ok(i) if i.head_block_num > paused => Ok(Some(format!(
                "the source head moved past the pause head ({} > {paused})",
                i.head_block_num
            ))),
            Ok(_) => Ok(None),
            Err(e) => Ok(Some(format!("cannot read the source head ({e})"))),
        }
    }

    /// The operator rollback's refusal after it stranded the node: sealed only if the pause is confirmed.
    fn operator_strand_message(&self, why: &str) -> String {
        let sealed = self.cfg.ceremony.mode != Mode::Producer
            || matches!(self.ops.producer_paused(), Ok(true));
        format!("refusing to resume the old chain: {why}. The node is now STRANDED ({}). If the fleet went LIVE, use \
            `pulse-cutover join`; after a fleet-wide decision to resume the old chain, re-run with --force-stranded --i-understand.",
            if sealed { "sealed: producer paused, writes stay frozen" }
            else { "UNSEALED: the source producer could NOT be confirmed paused; pause it by hand now. Writes stay frozen" })
    }

    fn stranded_message(&self) -> String {
        if self.halt_froze() {
            return format!(
                "STRANDED (journaled): {HALT_STRAND_WHY}. Journal: {}",
                self.journal.path().display()
            );
        }
        format!(
            "STRANDED (journaled): this producer stopped before its own chain creation but could not prove that no \
             other roster member had started creation or ignition, so the old chain was NOT resumed and writes stay \
             frozen. If the fleet went LIVE: `pulse-cutover join --config <file> --event <id>`. Otherwise: \
             `pulse-cutover rollback --config <file>` (re-runs the resume guard; `--force-stranded --i-understand` only \
             after a fleet-wide decision). Journal: {}",
            self.journal.path().display()
        )
    }

    /// The halt ceremony is on and this journal started the freeze (the edge freeze or the admission lock).
    fn halt_froze(&self) -> bool {
        self.armed_halt.as_ref().is_some_and(|b| !b.is_null())
            && (self.writes_closed_by_us || self.admission_lock.is_some())
    }

    /// The end of a run on a STRANDED journal: the error to return. Default: confirm the source paused (pausing it if
    /// needed). The halt ceremony: hold the admission lock instead (never pause, never resume) until the agent is stopped
    /// by a signal at a safe stop point.
    fn stranded_exit(&mut self) -> Result<String, String> {
        if self.halt_froze() {
            self.halt_hold_lock()?;
        } else if !self.ensure_source_paused()? {
            eprintln!("UNSEALED: the source producer could NOT be confirmed paused; pause it by hand now.");
        }
        Ok(self.stranded_message())
    }

    /// The halt ceremony, STRANDED: re-assert the admission lock on every poll (a nodeos restart drops it) until a signal
    /// stops this agent (`cutover.sh abort`, SIGTERM; it returns `STOPPED` at a safe stop point). Nothing else is done:
    /// the voter owns the pause, and only the operator's `rollback --force-stranded` reopens anything.
    fn halt_hold_lock(&mut self) -> Result<(), String> {
        if self.state == State::Halted {
            eprintln!("HALTED (halt ceremony): the admission lock is HELD and re-asserted until this agent is stopped. \
                {HALT_STRAND_WHY}");
        } else {
            eprintln!("{}", self.stranded_message());
        }
        self.journal.evidence(
            self.state,
            json!({"halt_holding_lock": true, "note": HALT_STRAND_WHY}),
        )?;
        loop {
            self.stop_point()?;
            let _ = self.ops.source_info(); // keeps the node's view current; nothing is decided on it
            if let Err(e) = self.check_admission_lock(
                "stranded (halt ceremony): holding the lock until the operator rolls back",
                None,
                true,
            ) {
                self.journal
                    .evidence(self.state, json!({"admission_lock_check_failed": e}))?;
            }
            self.ops.sleep_ms(self.cfg.poll_ms.max(1000));
        }
    }

    /// STRANDED: like HALTED, nothing is rolled back (source paused, writes frozen, staged files kept);
    /// `on_halt` pages a human.
    fn strand(&mut self, reason: &str, detail: serde_json::Value, why: &str) -> Result<(), String> {
        let from = self.state;
        // r30 round 9 (review R9-F3): the abort path's own observation decides the text (read once); a strand from
        // elsewhere reads now.
        let observed = match self.observed_paused.take() {
            Some(v) => Some(v),
            None if self.cfg.ceremony.mode == Mode::Producer => self.read_paused().ok(),
            None => None,
        };
        let writes_kept_frozen = self.strand_intent;
        let external = self.cfg.ceremony.mode == Mode::Producer
            && !self.paused_by_us
            && observed == Some(true);
        self.journal.error(self.state, reason, detail.clone())?;
        // rc.29: sealed means not producing old-chain blocks either (a strand before the pause, e.g. an operator
        // rollback from FROZEN, would otherwise keep producing past H and trip every peer's quiescence window).
        // The halt ceremony: the voter owns the pause (this agent never pauses); the lock is re-asserted instead.
        let source_paused = if self.halt_froze() {
            self.relock_stranded()?;
            matches!(self.read_paused(), Ok(true))
        } else {
            self.ensure_source_paused()?
        };
        self.rollback_pending = false;
        self.state = State::Stranded;
        self.journal.transition(State::Stranded, json!({
            "stranded_from": from.as_str(), "reason": reason, "detail": detail,
            "message": if external || writes_kept_frozen || self.halt_froze() {
                format!("STRANDED: {reason}; {why}")
            } else if source_paused {
                format!("STRANDED: {reason}; peers may have ignited ({why}): refusing to resume the source")
            } else {
                format!("STRANDED but UNSEALED: {reason}; peers may have ignited ({why}); the source producer could NOT be \
                    confirmed paused: pause it by hand now")
            },
            "guard": why, "sealed": source_paused, "source_paused": source_paused, "source_resumed": false, "writes_reopened": false,
            "external_pause_held": external,
            "clear_with": "pulse-cutover join --config <file> --event <id> (fleet LIVE) | pulse-cutover rollback --config <file> [--force-stranded]"}))?;
        // r30 round 9 (review R9-1): the STRANDED transition satisfies a strand intent; a later join must not re-strand.
        self.strand_intent = false;
        if external || writes_kept_frozen || self.halt_froze() {
            eprintln!("STRANDED at {from}: {reason}; {why}");
        } else {
            eprintln!("STRANDED at {from}: {reason}; peers may have ignited ({why}); refusing to resume the source");
        }
        if !source_paused && !self.halt_froze() {
            eprintln!("UNSEALED: the source producer could NOT be confirmed paused. Pause it by hand now \
                (POST /v1/producer/pause); every `run`/`rollback` on this journal retries the pause.");
        }
        if let Some(hook) = &self.cfg.hooks.on_halt {
            let result = self.ops.run_hook(hook); // ungated: on_halt only pages a human (shadow gate exempt)
            self.journal.evidence(
                State::Stranded,
                json!({"on_halt_hook": format!("{result:?}")}),
            )?;
        }
        Ok(())
    }

    /// Journal the abort and (if `perform`) undo this node's changes, step by step: each step that
    /// succeeds is journaled (`rollback_step`) and skipped if the rollback is re-run, and the
    /// rollback is only recorded as finished (`rollback_done`) AFTER every step, on_abort and the
    /// unstage included, succeeded. Returns (failed steps, notes). `unstage_any`: see `unstage`.
    fn rollback_steps(
        &mut self,
        reason: &str,
        detail: serde_json::Value,
        perform: bool,
        unstage_any: bool,
    ) -> Result<(Vec<String>, Vec<String>), String> {
        self.journal.error(self.state, reason, detail.clone())?;
        let mut failed: Vec<String> = vec![];
        if let Some(why) = self.halt_voter_stop_failed.take() {
            failed.push(format!(
                "the voter could not be confirmed stopped ({why}): stop it by hand (and check it is stopped), then \
                 re-run `pulse-cutover rollback`; left running it pauses this producer at P"
            ));
        }
        let mut notes: Vec<String> = vec![];
        let mut rollback = json!({"reason": reason, "auto_rollback": self.cfg.target.auto_rollback, "rollback_performed": perform});
        if let Some(obj) = detail.as_object() {
            for k in ["by", "force_after_ignite", "ignition_started"] {
                if let Some(v) = obj.get(k) {
                    rollback[k] = v.clone();
                }
            }
        }
        if !self.rollback_steps_done.is_empty() {
            rollback["steps_already_done"] = json!(self.rollback_steps_done.clone());
        }
        let mut resumed_now = false;
        if perform {
            match self.cfg.ceremony.mode {
                // Producer mode: un-pausing nodeos IS the entire rollback.
                Mode::Producer => {
                    // r30 round 8, the resume invariant (R1): resume only a pause this journal durably recorded as its
                    // own (`side_effect: source_pause` written before the RPC, or an operator's journaled release).
                    // Round 9 (review R9-2): "ours" means the LATEST open pause episode is ours; a resume journaled
                    // earlier closed its episode and never authorizes resuming a later pause.
                    if !self.paused_by_us {
                        // It never paused the producer (a preflight refusal, a pause someone else made or adopted), or
                        // its own pause was already resumed: resuming now would undo another process's pause.
                        // r30 round 11: or a resume of ours was started and never settled (ownership unknown).
                        rollback["source_producer_resumed"] = if self.step_done("resume") {
                            json!("earlier (journaled)")
                        } else if self.pause_unknown {
                            json!("ownership of the current pause is unknown (a pause or resume of this ceremony was \
                                   interrupted before its outcome was journaled): not resumed")
                        } else {
                            json!("not paused by this ceremony: nothing to resume")
                        };
                    } else {
                        let episode = self.current_episode();
                        match self.src_resume("rollback") {
                            Ok(()) => {
                                rollback["source_producer_resumed"] = json!(true);
                                self.journal.evidence(self.state, json!({"rollback_step": "resume", "ok": true, "episode": episode}))?;
                                if !self.step_done("resume") {
                                    self.rollback_steps_done.push("resume".into());
                                }
                                self.push_pause_event(crate::journal::PauseEvent::Resume);
                                resumed_now = true;
                            }
                            Err(e) => {
                                failed.push(format!("resume the source producer: {e}"));
                                rollback["source_producer_resume_error"] = json!(e);
                            }
                        }
                    }
                }
                // api mode: nodeos was never paused (it isn't ours to pause).
                // Undo whatever user-visible steps already happened, in
                // reverse order: restart the source if we stopped it, then
                // swap the public URL back to it.
                Mode::Api => {
                    if self.source_stopped && !self.step_done("source_restart") {
                        if let Some(cmd) = self.cfg.source.start_cmd.clone() {
                            match self.hook(&cmd) {
                                Ok(o) => {
                                    rollback["source_restarted"] = json!(o);
                                    self.mark_step("source_restart")?;
                                }
                                Err(e) => {
                                    failed.push(format!("restart the source: {e}"));
                                    rollback["source_restart_error"] = json!(e);
                                }
                            }
                        } else {
                            failed.push("the source was stopped and no source.start_cmd is configured: restart it by hand".into());
                            rollback["source_stopped_no_start_cmd"] = json!(true);
                        }
                    }
                    if self.hyperion_flip_ran && !self.step_done("hyperion_revert") {
                        if let Some(cmd) = self
                            .cfg
                            .hyperion
                            .as_ref()
                            .and_then(|h| h.revert_cmd.clone())
                        {
                            match self.hook(&cmd) {
                                Ok(o) => {
                                    rollback["hyperion_flip_reverted"] = json!(o);
                                    self.mark_step("hyperion_revert")?;
                                }
                                Err(e) => {
                                    failed.push(format!("revert the /v2 flip: {e}"));
                                    rollback["hyperion_flip_revert_error"] = json!(e);
                                }
                            }
                        }
                    }
                    if self.flip_ran && !self.step_done("flip_revert") {
                        if let Some(cmd) = self.cfg.flip.as_ref().and_then(|f| f.revert_cmd.clone())
                        {
                            match self.hook(&cmd) {
                                Ok(o) => {
                                    rollback["flip_reverted"] = json!(o);
                                    self.mark_step("flip_revert")?;
                                }
                                Err(e) => {
                                    failed.push(format!("revert the public flip: {e}"));
                                    rollback["flip_revert_error"] = json!(e);
                                }
                            }
                        }
                    }
                    rollback["source_chain_untouched"] = json!(!self.source_stopped);
                }
            }
        }
        // r30 round 8, the reopen invariant (R2): writes this journal froze reopen only into a producing chain, read
        // fresh right here (after the resume above). If the producer is paused (someone else's pause, or ours left
        // paused) or unreadable, a performed rollback keeps writes frozen and seals: STRANDED, on_halt pages. The
        // intent is journaled first, so a crash before the transition completes the strand on the next run.
        let reopen_pending = self.cfg.hooks.on_abort.is_some()
            && self.writes_closed_by_us
            && !self.step_done("on_abort");
        let resume_failed = rollback.get("source_producer_resume_error").is_some();
        // r30 round 13 (review R12-F1): a producer rollback that resumed, or that met a pause whose ownership is unknown,
        // is confirmed by a fresh "producing" read whatever hooks are configured: without it, a config with no on_abort
        // ended ABORTED + rollback_done with the producer still paused.
        // r30 round 14 (model F1-A): writes this journal froze (its on_freeze ran or started, even if it failed) are
        // never left behind a rollback that reports completion while the producer is paused or unreadable, whatever
        // hooks are configured: without an on_abort hook nothing reopens them, so a paused producer seals instead.
        let froze_writes =
            perform && self.cfg.ceremony.mode == Mode::Producer && self.writes_closed_by_us;
        let must_confirm = perform
            && self.cfg.ceremony.mode == Mode::Producer
            && (resumed_now || self.pause_unknown || froze_writes);
        let keep_frozen = if reopen_pending || must_confirm {
            self.writes_may_reopen(resumed_now || froze_writes)?
        } else {
            None
        };
        // A resume that answered ok while the producer stays paused seals (it did not take effect, or someone else paused
        // it since); a resume RPC that failed stays an INCOMPLETE rollback (exit 4), as before.
        let resume_ignored = rollback
            .get("source_producer_resume_error")
            .and_then(|v| v.as_str())
            .is_some_and(|e| e.starts_with(RESUME_IGNORED));
        let seal =
            perform && (!resume_failed || (resume_ignored && self.observed_paused == Some(true)));
        if let (true, Some(why)) = (seal, keep_frozen.as_ref()) {
            self.journal.evidence(self.state, json!({"strand_intent": true, "writes_kept_frozen": why, "reason": reason,
                "note": "writes are not reopened into a chain that is not producing; sealing instead"}))?;
            self.strand_intent = true;
            let msg = format!("writes were not reopened because the source is not producing ({why}); the producer is \
                left as it is. If someone else paused it, resolve that by hand, then `pulse-cutover rollback --force-stranded \
                --i-understand` resumes it and reopens writes (journaled)");
            self.strand(reason, detail, &msg)?;
            return Ok((vec![], notes));
        }
        // The reverts' result only: completion of the WHOLE rollback is `rollback_done`, below.
        rollback["reverts_ok"] = json!(perform && failed.is_empty());
        self.state = State::Aborted;
        self.journal.transition(State::Aborted, rollback)?;
        // rc.29 / r30 round 8: a producer's writes reopen only into a producing chain (R2, a fresh read; auto_rollback =
        // false or a failed resume leave it paused); the operator's `rollback` reopens them later.
        let source_back =
            keep_frozen.is_none() && (self.cfg.ceremony.mode != Mode::Producer || !resume_failed);
        // r30 round 6: writes are reopened only if this ceremony closed them (its on_freeze ran or started).
        if self.cfg.hooks.on_abort.is_some()
            && !self.writes_closed_by_us
            && !self.step_done("on_abort")
        {
            self.journal.evidence(State::Aborted, json!({"on_abort_skipped": "writes were not closed by this ceremony: nothing to reopen"}))?;
        }
        if self.cfg.hooks.on_abort.is_some() && !source_back && !self.step_done("on_abort") {
            self.journal.evidence(State::Aborted, json!({"on_abort_deferred": "the source producer was not resumed: writes stay frozen until `pulse-cutover rollback`"}))?;
        }
        // rc.32 (F1): the producer's own admission (the lock this journal set at the freeze) reopens together with the
        // writes, under the same rule: only into a producing source, read fresh right before (one read serves both).
        let reopen_hook = self
            .cfg
            .hooks
            .on_abort
            .clone()
            .filter(|_| source_back && self.writes_closed_by_us && !self.step_done("on_abort"));
        let lock_never_applied = self.admission_lock.is_some() && !self.admission_lock_applied;
        let unlock_pending = source_back
            && self.cfg.ceremony.mode == Mode::Producer
            && self.admission_lock.is_some()
            && !self.step_done("admission_unlock");
        if reopen_hook.is_some() || unlock_pending {
            {
                // r30 round 13 (review R12-F2): read again immediately before reopening, after the ABORTED record, to
                // narrow the window in which someone else pauses the producer between the R2 read and the reopen. A
                // pause or an unreadable producer here withholds the reopen (the rollback stays incomplete; a later
                // `rollback` applies R2 again). The window cannot be closed completely: pause / resume by another
                // process is not something this agent controls (docs/RISK-REGISTER.md A-20).
                if self.cfg.ceremony.mode == Mode::Producer {
                    let last = self.read_paused();
                    if !matches!(last, Ok(false)) {
                        let why = match &last {
                            Ok(_) => "producer paused".to_string(),
                            Err(e) => format!("producer state unknown ({e})"),
                        };
                        self.journal.evidence(State::Aborted, json!({"on_abort_withheld": why,
                            "note": "the source stopped producing between the reopen check and the reopen: writes stay frozen"}))?;
                        failed.push(format!("on_abort withheld: {why} right before reopening writes; re-run \
                            `pulse-cutover rollback` once the producer produces (or release a pause someone else made with \
                            --force-stranded --i-understand)"));
                        self.unstage(unstage_any, &mut failed, &mut notes)?;
                        self.journal.evidence(
                            State::Aborted,
                            json!({"rollback_incomplete": failed, "rollback_complete": false}),
                        )?;
                        return Ok((failed, notes));
                    }
                }
                if unlock_pending {
                    if let Err(e) = self.release_admission() {
                        failed.push(format!(
                            "restore the producer's transaction admission (actor whitelist): {e}"
                        ));
                    }
                }
                if let Some(hook) = reopen_hook {
                    let result = self.hook(&hook);
                    self.journal.evidence(
                        State::Aborted,
                        json!({"on_abort_hook": format!("{result:?}")}),
                    )?;
                    match result {
                        Ok(_) => self.mark_step("on_abort")?,
                        Err(e) => failed.push(format!("on_abort hook: {e}")),
                    }
                }
            }
        }
        self.unstage(unstage_any, &mut failed, &mut notes)?;
        // Nothing this ceremony did needs undoing (no pause, no freeze): the rollback is complete as it stands,
        // whatever auto_rollback says, so a later `rollback` is a no-op instead of resuming someone else's producer.
        let nothing_to_undo =
            !self.ever_paused_by_us && !self.writes_closed_by_us && self.admission_lock.is_none();
        if nothing_to_undo {
            let note = if lock_never_applied {
                "this ceremony neither paused the producer nor froze writes, and its admission lock was never applied \
                 (setting it failed): nothing was resumed, reopened or restored"
            } else {
                "this ceremony neither paused the producer nor froze writes: nothing was resumed or reopened"
            };
            self.journal.evidence(
                State::Aborted,
                json!({"nothing_to_undo": true, "note": note}),
            )?;
        }
        if failed.is_empty() {
            if perform || nothing_to_undo {
                self.journal.evidence(
                    State::Aborted,
                    json!({"rollback_done": true, "rollback_complete": true}),
                )?;
                self.aborted_rollback_complete = true;
            }
        } else {
            self.journal.evidence(
                State::Aborted,
                json!({"rollback_incomplete": failed, "rollback_complete": false}),
            )?;
        }
        Ok((failed, notes))
    }

    /// ARMED: watch head until H, then FREEZE WRITES (hook) — production
    /// keeps running so the snapshot block can finalize (finding R1; a
    /// paused chain never finalizes its head, verified empirically on Leap
    /// 5.0.3: create_snapshot hangs). The cut is pinned in the FROZEN step.
    fn step_armed(&mut self) -> Result<(), String> {
        if self.cfg.ceremony.mode == Mode::Api {
            return self.step_armed_api();
        }
        if self.cfg.ceremony.freeze_strategy == FreezeStrategy::ScheduleAtH {
            // Multi-BP mode: pin the snapshot to exactly H up front; nodeos
            // writes it when H becomes irreversible. (Falls back to the
            // immediate create_snapshot path if the scheduler is missing.)
            self.check_mainnet_h()?;
            match self.ops.schedule_snapshot(self.h()) {
                // ungated: source snapshot request (writes a file at H, no chain-state change); shadow identity proven at ARM and before the freeze
                Ok(()) => {
                    self.scheduled = true;
                    self.journal
                        .evidence(State::Armed, json!({"snapshot_scheduled_at": self.h()}))?;
                }
                Err(e) => {
                    // No fallback: an immediate snapshot would cut at whatever head is current,
                    // not at H, and different producers would cut at different blocks.
                    self.abort(
                        "schedule_snapshot(H) failed: exact-H cut cannot be guaranteed",
                        json!({"error": e, "h": self.h(),
                               "fix": "enable the producer_api snapshot scheduler (Leap 4+) and re-run"}),
                    )?;
                    return Ok(());
                }
            }
        }
        // Multi-BP: close writes `freeze_lead_blocks` before H so in-flight
        // transactions land at or before the cut, not in H+1.. (the cut
        // itself stays pinned to exactly H by the scheduled snapshot).
        let freeze_at = if self.scheduled {
            self.h()
                .saturating_sub(self.cfg.ceremony.freeze_lead_blocks)
        } else {
            self.h()
        };
        let mut last_heartbeat = 0u64;
        let info = loop {
            let info = self.ops.source_info()?;
            self.halt_note_lag(&info);
            if info.head_block_num >= freeze_at {
                break info;
            }
            if self.coordinator_aborted(false) {
                self.abort(
                    "coordinator aborted the event (signed) before the freeze",
                    json!({"head": info.head_block_num}),
                )?;
                return Ok(());
            }
            // rc.31: a roster member that refused ARM or aborted before verifying can make the quorum unreachable:
            // then this node never freezes writes at all.
            if self.quorum_unreachable_abort("before the freeze", false)? {
                return Ok(());
            }
            let now = self.ops.now_ms();
            if now.saturating_sub(last_heartbeat) >= 30_000 {
                self.journal.evidence(
                    State::Armed,
                    json!({"head": info.head_block_num, "lib": info.last_irreversible_block_num,
                           "blocks_to_h": self.h().saturating_sub(info.head_block_num),
                           "blocks_to_freeze": freeze_at.saturating_sub(info.head_block_num)}),
                )?;
                last_heartbeat = now;
            }
            self.stop_point()?; // r30 round 13: a safe stop point (nothing frozen or paused by this wait)
            self.ops.sleep_ms(self.cfg.poll_ms);
        };

        // rc.31: one forced look right before the freeze (the wait above polls every 10 s).
        if self.quorum_unreachable_abort("before the freeze", true)? {
            return Ok(());
        }
        if !self.production_gate()? {
            return Ok(());
        }
        // rc.33: every producer that could produce before the pause is armed with the lock on, and the schedule is still
        // the bound one; otherwise abort before anything is frozen.
        if !self.producer_gate_before_freeze()? {
            return Ok(());
        }
        // The halt ceremony: the declaration must have its quorum before the lock refuses its votes.
        if !self.halt_declaration_gate(&info.chain_id)? {
            return Ok(());
        }
        // The write freeze — the moment the write gap starts (R2: an
        // explicit reject at the API edge, never just a producer pause).
        self.check_mainnet_h()?;
        // rc.32 (F1): the producer itself refuses transactions from here on (its unapplied queue included, whatever
        // the expiry), before the edge closes: a transaction admitted before the freeze can no longer land after H
        // from this node's blocks.
        let admission = if self.cfg.ceremony.admission_lock {
            match self.lock_admission() {
                Ok(r) => r["admission_lock_ack"].clone(),
                Err(e) => {
                    self.abort(
                        "admission lock failed: this producer could not be made to refuse transactions before the cut",
                        json!({"error": e, "fix": "check the producer API (producer_api_plugin with set_whitelist_blacklist) is \
                               reachable on source.producer_api_url, then re-run"}),
                    )?;
                    return Ok(());
                }
            }
        } else {
            json!("off (ceremony.admission_lock = false: rehearsal only)")
        };
        let freeze_hook = if let Some(hook) = self.cfg.hooks.on_freeze.clone() {
            let result = self.freeze_writes(&hook);
            if let Err(e) = &result {
                self.abort("write-freeze hook failed", json!({"error": e}))?;
                return Ok(());
            }
            format!("{result:?}")
        } else {
            "none configured (rehearsal traffic stops via pause visibility)".into()
        };
        self.chain_id = Some(info.chain_id.clone());
        self.frozen_ts_ms = Some(self.ops.now_ms());
        self.state = State::Frozen;
        self.journal.transition(
            State::Frozen,
            json!({
                "declared_h": self.h(),
                "freeze_at": freeze_at,
                "head_at_freeze": info.head_block_num,
                "lib_at_freeze": info.last_irreversible_block_num,
                "chain_id": info.chain_id,
                "on_freeze_hook": freeze_hook,
                "admission_lock": admission,
                "note": "writes frozen; production continues so the cut can finalize (R1)",
            }),
        )?;
        Ok(())
    }

    /// ARMED (api mode): this node cannot freeze the chain — it observes the
    /// declared H. Gate on LIB >= H (snapshot-at-finality, R1): in a real
    /// ceremony the BPs produce empty blocks through H until it finalizes and
    /// LIB reaches H; under `simulate_freeze` the live chain simply advances
    /// past H and we proceed as if frozen, journaling the actual cut later.
    fn step_armed_api(&mut self) -> Result<(), String> {
        // Exact H: unless rehearsing against a live chain (simulate_freeze), the API node pins
        // its snapshot to H with the scheduler — never "whatever head is when LIB passes H".
        if !self.cfg.ceremony.simulate_freeze && !self.scheduled {
            self.check_mainnet_h()?;
            match self.ops.schedule_snapshot(self.h()) {
                // ungated: source snapshot request (writes a file at H, no chain-state change); shadow identity proven at ARM and before the freeze
                Ok(()) => {
                    self.scheduled = true;
                    self.journal
                        .evidence(State::Armed, json!({"snapshot_scheduled_at": self.h()}))?;
                }
                Err(e) => {
                    self.abort(
                        "schedule_snapshot(H) failed: api mode cannot cut at exactly H",
                        json!({"error": e, "h": self.h()}),
                    )?;
                    return Ok(());
                }
            }
        }
        let mut last_heartbeat = 0u64;
        let info = loop {
            let info = self.ops.source_info()?;
            if info.last_irreversible_block_num >= self.h() {
                break info;
            }
            let now = self.ops.now_ms();
            if now.saturating_sub(last_heartbeat) >= 30_000 {
                self.journal.evidence(
                    State::Armed,
                    json!({"head": info.head_block_num, "lib": info.last_irreversible_block_num,
                           "blocks_to_h_final": self.h().saturating_sub(info.last_irreversible_block_num)}),
                )?;
                last_heartbeat = now;
            }
            self.stop_point()?; // r30 round 13: a safe stop point (nothing frozen or paused by this wait)
            self.ops.sleep_ms(self.cfg.poll_ms);
        };
        if !self.production_gate()? {
            return Ok(());
        }
        // Optional write-freeze hook (e.g. a local gateway starts rejecting
        // writes with a clear "cutover in progress" error — R2). An API node
        // cannot freeze the network's writes; that happened (or is simulated
        // to have happened) at the BP edge.
        self.check_mainnet_h()?;
        let freeze_hook = if let Some(hook) = self.cfg.hooks.on_freeze.clone() {
            // Required hook: a failed write-freeze must not be shrugged off (run-5 lesson).
            match self.freeze_writes(&hook) {
                Ok(o) => o,
                Err(e) => {
                    self.abort("write-freeze hook failed", json!({"error": e}))?;
                    return Ok(());
                }
            }
        } else {
            "none configured".into()
        };
        self.chain_id = Some(info.chain_id.clone());
        self.frozen_ts_ms = Some(self.ops.now_ms());
        self.state = State::Frozen;
        self.journal.transition(
            State::Frozen,
            json!({
                "declared_h": self.h(),
                "simulate_freeze": self.cfg.ceremony.simulate_freeze,
                "head_at_freeze": info.head_block_num,
                "lib_at_freeze": info.last_irreversible_block_num,
                "chain_id": info.chain_id,
                "on_freeze_hook": freeze_hook,
                "note": if self.cfg.ceremony.simulate_freeze {
                    "SIMULATED freeze: live chain keeps advancing; cut lands at ~finality near H"
                } else {
                    "observed freeze: H final on the source chain (BP-side freeze)"
                },
            }),
        )?;
        Ok(())
    }

    /// FROZEN (api mode): snapshot via this node's own producer_api —
    /// create_snapshot works read-only on non-producers; Leap returns once
    /// the snapshot block is irreversible (live chain => LIB advances on its
    /// own). No pause, no quiescence: the chain is not ours to stop. The cut
    /// is pinned by the snapshot's own block id, cross-checked against the
    /// chain's view of that height.
    fn step_frozen_api(&mut self) -> Result<(), String> {
        let started = self.ops.now_ms();
        let snap = if self.scheduled {
            match self.await_scheduled_snapshot()? {
                Some(s) => s,
                None => return Ok(()), // aborted inside, with evidence
            }
        } else {
            // simulate_freeze only (validated): a live chain, an inexact cut, journaled as such.
            match self.ops.create_snapshot() {
                // ungated: source snapshot file only (no chain-state change); shadow identity proven at ARM and before the freeze
                Ok(s) => s,
                Err(e) => {
                    self.abort("create_snapshot failed", json!({"error": e}))?;
                    return Ok(());
                }
            }
        };
        let snapshot_wall_ms = self.ops.now_ms().saturating_sub(started);
        let cut_height = snap.head_block_num;
        if !self.cut_is_exact(cut_height)? {
            return Ok(()); // aborted inside
        }
        let (chain_view_id, cut_block_time) = self.ops.source_block_id(cut_height)?;
        if !snap.head_block_id.eq_ignore_ascii_case(&chain_view_id) {
            self.abort(
                "snapshot block id != chain block id at cut height (fork at the cut?)",
                json!({"snapshot_block_id": snap.head_block_id, "chain_block_id": chain_view_id}),
            )?;
            return Ok(());
        }
        let info = self.ops.source_info()?;
        if let Some(expected) = &self.cfg.ceremony.chain_id {
            if !info.chain_id.eq_ignore_ascii_case(expected) {
                self.abort(
                    "source chain_id changed mid-ceremony",
                    json!({"seen": info.chain_id, "expected": expected}),
                )?;
                return Ok(());
            }
        }
        let host_path = self.cfg.map_snapshot_path(&snap.snapshot_name);
        if !host_path.exists() {
            self.abort(
                "snapshot file not found on host",
                json!({"reported": snap.snapshot_name, "mapped": host_path.display().to_string()}),
            )?;
            return Ok(());
        }
        let size = std::fs::metadata(&host_path).map(|m| m.len()).unwrap_or(0);
        self.cut_height = Some(cut_height);
        self.cut_block_id = Some(snap.head_block_id.clone());
        self.last_source_block_time = Some(cut_block_time.clone());
        self.snapshot_file = Some(host_path.display().to_string());
        self.state = State::Snapshotted;
        self.journal.transition(
            State::Snapshotted,
            json!({
                "snapshot_file": host_path.display().to_string(),
                "reported_name": snap.snapshot_name,
                "size_bytes": size,
                "snapshot_wall_ms": snapshot_wall_ms,
                "cut_height": cut_height,
                "cut_block_id": snap.head_block_id,
                "cut_vs_declared_h": cut_height as i64 - self.h() as i64,
                "last_source_block_time": cut_block_time,
                "head_after_snapshot": info.head_block_num,
                "note": "api mode: cut pinned by the snapshot's own finalized block; source keeps serving reads",
            }),
        )?;
        Ok(())
    }

    /// Exact-H rule: the cut must be H. Only `allow_inexact_cut` (single-producer pause_at_h
    /// rehearsals) or `simulate_freeze` (live-chain API rehearsals) may accept another height,
    /// and then it is journaled loudly. Returns Ok(false) after aborting.
    fn cut_is_exact(&mut self, cut: u64) -> Result<bool, String> {
        let h = self.h();
        if cut == h {
            return Ok(true);
        }
        if self.cfg.ceremony.allow_inexact_cut || self.cfg.ceremony.simulate_freeze {
            self.journal.evidence(
                State::Frozen,
                json!({"inexact_cut": {"h": h, "cut": cut, "offset": cut as i64 - h as i64,
                       "allowed_by": if self.cfg.ceremony.simulate_freeze { "simulate_freeze" } else { "allow_inexact_cut" },
                       "note": "REHEARSAL ONLY: producers cutting at different heights would diverge"}}),
            )?;
            return Ok(true);
        }
        self.abort(
            "snapshot is not at H: the cut must be exactly the event's H",
            json!({"h": h, "snapshot_height": cut}),
        )?;
        Ok(false)
    }

    /// `schedule_at_h` (producer mode): the snapshot was scheduled at ARM to
    /// land at exactly H. Wait for H to finalize (LIB >= H — empty blocks
    /// keep coming per R1), pin H's block id from the chain, and pick up the
    /// file nodeos writes as `snapshot-<block_id_at_H>.bin` in snapshot.dir.
    /// Returns Ok(None) after aborting (deadline expiry).
    fn await_scheduled_snapshot(&mut self) -> Result<Option<crate::ops::SnapshotResult>, String> {
        let h = self.h();
        let deadline = self.ops.now_ms() + self.cfg.source.snapshot_timeout_secs * 1000;
        let mut last_heartbeat = 0u64;
        let mut first_look = true;
        loop {
            // rc.32 (review): every tick from the lock to the pause, so a nodeos restart (which drops the runtime lock)
            // is closed again within one tick, not minutes later at the pause. One deadline for the whole tick.
            let tick = self.with_tick(|m| {
                let Some(info) = m.src_or_abort("get_info", |o| o.source_info())? else {
                    return Ok(None);
                };
                m.check_admission_lock("freeze window", Some(info.head_block_num), true)?;
                Ok(Some(info))
            })?;
            let Some(info) = tick else {
                return Ok(None);
            };
            if info.last_irreversible_block_num >= h {
                break;
            }
            if self.coordinator_aborted(false) {
                self.abort(
                    "coordinator aborted the event (signed) while waiting for H to finalize",
                    json!({"h": h, "lib": info.last_irreversible_block_num}),
                )?;
                return Ok(None);
            }
            // A fresh look on entering the wait (the freeze just happened), then every 10 s.
            if self.quorum_unreachable_abort("while waiting for H to finalize", first_look)? {
                return Ok(None);
            }
            first_look = false;
            let now = self.ops.now_ms();
            if now > deadline {
                self.abort(
                    "scheduled snapshot: H did not finalize before snapshot_timeout",
                    json!({"h": h, "lib": info.last_irreversible_block_num}),
                )?;
                return Ok(None);
            }
            if now.saturating_sub(last_heartbeat) >= 30_000 {
                self.journal.evidence(
                    State::Frozen,
                    json!({"awaiting_h_final": h, "lib": info.last_irreversible_block_num}),
                )?;
                last_heartbeat = now;
            }
            self.stop_point()?; // r30 round 13: a safe stop point (waiting for H to finalize; no pause in flight)
            self.halt_wait(self.cfg.poll_ms)?;
        }
        let Some((id_h, _ts)) = self.src_or_abort("get_block(H)", |o| o.source_block_id(h))? else {
            return Ok(None);
        };
        let dir = self
            .cfg
            .snapshot
            .dir
            .clone()
            .expect("schedule_at_h validated snapshot.dir");
        let expected = dir.join(format!("snapshot-{id_h}.bin"));
        let waited_from = self.ops.now_ms();
        while !expected.exists() {
            self.check_admission_lock("freeze window", None, true)?;
            if self.ops.now_ms() > deadline {
                self.abort(
                    "scheduled snapshot file did not appear before snapshot_timeout",
                    json!({"expected": expected.display().to_string()}),
                )?;
                return Ok(None);
            }
            self.stop_point()?; // r30 round 13: a safe stop point (waiting for the snapshot file)
            self.halt_wait(self.cfg.poll_ms)?;
        }
        self.journal.evidence(
            State::Frozen,
            json!({
                "scheduled_snapshot_file": expected.display().to_string(),
                "file_wait_ms": self.ops.now_ms().saturating_sub(waited_from),
                "pinned_to_h": h,
            }),
        )?;
        Ok(Some(crate::ops::SnapshotResult {
            snapshot_name: expected.display().to_string(),
            head_block_num: h,
            head_block_id: id_h,
        }))
    }

    /// FROZEN, after the cut snapshot landed (everything but the halt ceremony): pause the producer, then require
    /// quiescence. Ok(None) after aborting.
    fn pause_and_quiesce(&mut self) -> Result<Option<crate::ops::ChainInfo>, String> {
        // Stop production and require quiescence (R4: catches producers that
        // ignored the pause and late blocks arriving over p2p).
        // r30 round 8 (review R8-1): src_pause decides by a fresh read: a pause someone else made (also during the
        // snapshot wait above) is adopted, never paused again or recorded as ours.
        // rc.32: the producer builds blocks until the pause takes effect: its admission lock must still be in place.
        self.check_admission_lock("before the pause", None, true)?;
        let streaks_before = self.rpc_retry_streaks;
        let paused = self.src_pause();
        if self.frozen_rpc(paused, "the pause")?.is_none() {
            return Ok(None);
        }
        let window = self.pause_read_window_ms();
        let confirm = self.read_paused_retrying(window, "confirming the source producer paused");
        let Some(confirmed) = self.frozen_rpc(confirm, "confirming the pause")? else {
            return Ok(None);
        };
        // A nodeos restart around the pause (the pause or its read needed retries) dropped the lock: put it back (the
        // producer is paused, so this is evidence and belt and braces for a later resume).
        if self.rpc_retry_streaks > streaks_before {
            self.check_admission_lock("after the pause", None, true)?;
        }
        if !confirmed {
            self.abort("pause did not take effect", json!({}))?;
            return Ok(None);
        }
        // Stand-in rehearsals: emulate "every producer paused" (e.g. sever
        // p2p on a live-syncing replica) so the quiescence window can pass.
        if let Some(cmd) = &self.cfg.source.quiesce_cmd {
            match self.hook(cmd) {
                Ok(o) => self
                    .journal
                    .evidence(State::Frozen, json!({"quiesce_cmd": o}))?,
                Err(e) => {
                    self.abort("quiesce_cmd failed", json!({"error": e}))?;
                    return Ok(None);
                }
            }
        }
        let mut stable = 0u32;
        let mut head = 0u64;
        let mut late = 0u64;
        let quiesce_from = self.ops.now_ms();
        let quiesce_deadline = quiesce_from.saturating_add(
            self.cfg
                .ceremony
                .quiescence_timeout_secs
                .saturating_mul(1000),
        );
        let at_pause = loop {
            self.ops.sleep_ms(self.cfg.poll_ms);
            // rc.32 (fleet run r3b): a restart right after the pause clears it and the lock: re-pause, re-lock.
            let tick = self.with_tick(|m| {
                m.hold_source_sealed("quiescence")?;
                m.src_or_abort("get_info", |o| o.source_info())
            })?;
            let Some(i) = tick else {
                return Ok(None);
            };
            if i.head_block_num == head {
                stable += 1;
                if stable >= self.cfg.ceremony.quiescence_polls {
                    break i;
                }
            } else {
                if head != 0 {
                    late += 1;
                    // r30 round 14 (R13-A): a late block while this ceremony's own pause holds may mean someone
                    // un-paused the producer: read it (closes the episode if so).
                    // This read only narrows A-21: an unreadable producer here must not end the run mid-FROZEN
                    // (R9-F2). It is journaled and the run goes on; the fail-closed reads at the action points stay.
                    if self.paused_by_us {
                        if let Err(e) = self.read_paused() {
                            if late <= 10 {
                                self.journal.evidence(State::Frozen, json!({"producer_state_read_failed": e,
                                    "during": "a late block while this ceremony's pause holds", "run_continues": true}))?;
                            }
                        }
                    }
                    // Journal the first few; a producer that never stops would
                    // otherwise write one line per poll until the deadline.
                    if late <= 10 {
                        self.journal.evidence(
                            State::Frozen,
                            json!({"late_block_after_pause": i.head_block_num}),
                        )?;
                    }
                }
                stable = 0;
                head = i.head_block_num;
            }
            if self.ops.now_ms() > quiesce_deadline {
                self.abort(
                    "source did not stop producing after the pause (quiescence_timeout_secs)",
                    json!({"head": i.head_block_num, "late_blocks": late,
                           "waited_ms": self.ops.now_ms().saturating_sub(quiesce_from),
                           "quiescence_timeout_secs": self.cfg.ceremony.quiescence_timeout_secs}),
                )?;
                return Ok(None);
            }
        };
        Ok(Some(at_pause))
    }

    /// The halt ceremony (docs/HALT-CEREMONY.md), right before the freeze: the declaration for H must be FINALIZED on the
    /// ceremony contract. The admission lock refuses every transaction from here on, the remaining declaration votes
    /// included, and the voters pause their producers only after a finalized declaration: locking first would leave a
    /// ceremony that can never stop. Nothing is frozen yet, so a refusal aborts cleanly. Ok(false) after aborting.
    fn halt_declaration_gate(&mut self, source_chain_id: &str) -> Result<bool, String> {
        let Some(hc) = self.cfg.halt_ceremony.clone() else {
            return Ok(true);
        };
        // The published schedule pin, again, right before the freeze: a schedule change since the event aborts here,
        // with nothing frozen, rather than in the converter after it.
        let pin = hc.schedule_sha256.clone().unwrap_or_default();
        if let Some(why) = self.halt_schedule_problem(&pin, hc.schedule_version) {
            self.abort(
                "halt ceremony: the source's active schedule is not the published one the signed event pins; nothing \
                 was frozen",
                json!({"problem": why, "schedule_sha256": hc.schedule_sha256,
                       "fix": "the schedule changed after the pin was published: publish the new schedule's hash \
                               (xpr_snapshot_schedule on a current snapshot), then a new init and declaration, a new \
                               migration genesis pin and a new signed event with a new H"}),
            )?;
            return Ok(false);
        }
        // The stop window against the finality lag, again right before the freeze: the largest lag sampled since ARM
        // (one more sample now), over at least the sampling window.
        self.halt_lag_load();
        let window = match self.ops.source_info() {
            Ok(i) => {
                self.halt_note_lag(&i);
                let now = self.ops.now_ms();
                let (first, max_lag, samples) = self.halt_lag.unwrap_or((now, 0, 0));
                self.journal.evidence(
                    State::Armed,
                    json!({"halt_lag_samples": {"samples": samples,
                        "span_ms": now.saturating_sub(first), "max_lag": max_lag,
                        "margin": hc.lag_margin_blocks, "window_ms": hc.lag_window()}}),
                )?;
                let tolerance = crate::config::LAG_TOLERANCE_BLOCKS * 500;
                if now.saturating_sub(first).saturating_add(tolerance) < hc.lag_window() {
                    Some(format!(
                        "the finality lag was sampled over only {} ms, less than the sampling window ({} ms): the \
                         largest lag over a schedule round is not known (an agent restarted shortly before the \
                         freeze, or ARM too late)",
                        now.saturating_sub(first),
                        hc.lag_window()
                    ))
                } else {
                    crate::halt::stop_window_finality_problem(
                        self.h(),
                        hc.stop_height,
                        max_lag,
                        hc.lag_margin_blocks,
                    )
                }
            }
            Err(e) => Some(format!("cannot read the finality lag (get_info): {e}")),
        };
        if let Some(why) = window {
            self.abort(
                "halt ceremony: the stop window does not cover the source's finality lag; nothing was frozen",
                json!({"problem": why, "stop_height": hc.stop_height}),
            )?;
            return Ok(false);
        }
        self.journal.evidence(
            State::Armed,
            json!({"halt_schedule_check": {"schedule_sha256": pin, "schedule_version": hc.schedule_version,
                "note": "the live active schedule hashes to the published pin, nothing staged"}}),
        )?;
        let Some(contract) = hc.ceremony_contract else {
            self.journal.evidence(
                State::Armed,
                json!({"halt_declaration_check": "skipped: halt_ceremony.ceremony_contract \
                is not set (rehearsal only)"}),
            )?;
            return Ok(true);
        };
        let h = self.h();
        let problem = match (hc.declaration_digest.clone(), hc.schedule_version) {
            (Some(declaration_digest), Some(schedule_version)) => {
                let want = crate::halt::DeclarationExpect {
                    h,
                    source_chain_id: source_chain_id.to_string(),
                    declaration_digest,
                    schedule_version,
                };
                match self.ops.source_table_rows(&contract, "ceremony") {
                    Ok(rows) => crate::halt::declaration_problem(&rows, &want),
                    Err(e) => Some(format!("cannot read {contract}/ceremony: {e}")),
                }
            }
            _ => Some("halt_ceremony.declaration_digest and schedule_version (from the signed event) are needed to check the declaration".into()),
        };
        match problem {
            None => {
                self.journal.evidence(
                    State::Armed,
                    json!({"halt_declaration_check": {"contract": contract, "h": h, "finalized": true, "declaration_digest": hc.declaration_digest, "schedule_version": hc.schedule_version}}),
                )?;
                Ok(true)
            }
            Some(why) => {
                self.abort(
                    "halt ceremony: the declaration is not finalized before the freeze; the admission lock would refuse \
                     the remaining votes",
                    json!({"problem": why, "contract": contract, "h": h,
                           "fix": "the declaration must reach its quorum before H - freeze_lead_blocks: choose the \
                                   declaration window (H - K) well ahead of the freeze, then run a new event"}),
                )?;
                Ok(false)
            }
        }
    }

    /// The halt ceremony's emptiness audit: walk ONE branch from the source's head down to the cut block. The head
    /// (number and id) is read first; each block from the head down must carry the id the block above names as its
    /// `previous` (the head's own id at the top), the walk ends at a block `known` already audited (the fork point) or
    /// at H+1, whose `previous` must be the cut block's id; the head id is read again after the walk, and a head that
    /// changed meanwhile restarts it (up to five times). Every newly walked block must be empty. Ok(Ok(record)) = the
    /// branch, as `halt_window_record`; Ok(Err((reason, detail))) = the caller aborts (a transaction, an unreadable
    /// block, a replaced cut block, a branch that kept changing).
    #[allow(clippy::type_complexity)]
    fn halt_branch_audit(
        &mut self,
        cut: u64,
        cut_id: &str,
        known: Option<&serde_json::Value>,
    ) -> Result<Result<serde_json::Value, (String, serde_json::Value)>, String> {
        let p = self
            .cfg
            .halt_ceremony
            .as_ref()
            .map(|hc| hc.stop_height)
            .unwrap_or(0);
        let cut_id = cut_id.to_lowercase();
        let mut last = json!(null);
        // The whole walk is bounded (every read is retried within source.rpc_retry_secs; a stop request lands between
        // blocks, in the lock-holding stop path).
        let limit_ms = self.cfg.rpc_retry_ms().max(HALT_WALK_MIN_MS);
        let deadline = self.ops.now_ms().saturating_add(limit_ms);
        for attempt in 0..5 {
            let before =
                match self.halt_read("get_info (halt emptiness audit)", |o| o.source_info())? {
                    Ok(i) => i,
                    Err(e) => {
                        return Ok(Err((
                            format!("burn-off audit could not read the source head ({e})"),
                            json!({"cut_height": cut, "error": e, "unreadable": true}),
                        )))
                    }
                };
            let head = before.head_block_num;
            if head <= cut {
                return Ok(Err((
                    "burn-off audit: the source head is not past the cut".into(),
                    json!({"cut_height": cut, "head": head}),
                )));
            }
            let mut expect = before.head_block_id.to_lowercase();
            let mut fresh: Vec<(u64, String, u64)> = vec![]; // (height, id, transactions), from the head down
            let mut fork = None; // the height the walk joined known blocks (cut = the cut block)
            let mut broken = None;
            let mut n = head;
            while n > cut {
                self.stop_point()?;
                if self.ops.now_ms() > deadline {
                    return Ok(Err((
                        format!(
                            "halt ceremony: the emptiness audit walk did not finish within {} s",
                            limit_ms / 1000
                        ),
                        json!({"cut_height": cut, "at_block": n, "head": head}),
                    )));
                }
                if let Some(k) = known.and_then(|k| branch_id_at(k, n)) {
                    if k == expect {
                        fork = Some(n);
                        break;
                    }
                }
                let b = match self.halt_read("get_block (halt emptiness audit)", |o| {
                    o.source_block(n, None)
                })? {
                    Ok(b) => b,
                    Err(e) => {
                        return Ok(Err((
                            format!("burn-off audit could not read a post-cut block ({e})"),
                            json!({"block": n, "cut_height": cut, "error": e, "unreadable": true}),
                        )))
                    }
                };
                let id = b["id"].as_str().unwrap_or_default().to_lowercase();
                if id != expect || crate::halt::block_num_of_id(&id) != Some(n) {
                    broken = Some(json!({"block": n, "expected": expect, "read": id}));
                    break;
                }
                // Fail closed: an answer without its transactions list and merkle root cannot prove the block empty.
                let (Some(list), Some(_)) = (
                    b["transactions"].as_array(),
                    b["transaction_mroot"].as_str(),
                ) else {
                    return Ok(Err((
                        "burn-off audit: a post-cut block cannot be proven empty (its get_block answer has no \
                         transactions list or transaction_mroot)"
                            .into(),
                        json!({"block": n, "cut_height": cut}),
                    )));
                };
                let txs = if crate::halt::block_is_empty(&b) {
                    0
                } else {
                    (list.len() as u64).max(1)
                };
                fresh.push((n, id, txs));
                expect = b["previous"].as_str().unwrap_or_default().to_lowercase();
                n -= 1;
            }
            if broken.is_none() && fork.is_none() {
                if expect == cut_id {
                    fork = Some(cut);
                } else {
                    broken = Some(
                        json!({"block": cut, "expected_cut_block": cut_id, "linked_to": expect}),
                    );
                }
            }
            let after =
                match self.halt_read("get_info (halt emptiness audit)", |o| o.source_info())? {
                    Ok(i) => Some(i),
                    Err(e) => {
                        return Ok(Err((
                            format!(
                            "burn-off audit could not read the source head after the walk ({e})"
                        ),
                            json!({"cut_height": cut, "error": e, "unreadable": true}),
                        )))
                    }
                };
            let steady = after
                .as_ref()
                .is_some_and(|a| a.head_block_id.eq_ignore_ascii_case(&before.head_block_id));
            if !steady || broken.is_some() {
                last = json!({"attempt": attempt + 1, "head_before": before.head_block_id,
                    "head_after": after.map(|a| a.head_block_id), "broken": broken});
                if steady {
                    // A stable head whose branch does not descend from the cut block: not a race.
                    return Ok(Err((
                        "halt ceremony: the source's branch does not descend from this ceremony's cut block".into(),
                        last,
                    )));
                }
                continue;
            }
            let nonempty: Vec<serde_json::Value> = fresh
                .iter()
                .rev()
                .filter(|(_, _, t)| *t > 0)
                .map(|(n, id, t)| json!({"block": n, "id": id, "transactions": t}))
                .collect();
            if !nonempty.is_empty() {
                return Ok(Err((
                    "transactions landed after the cut and would be missing from the migrated state".into(),
                    json!({"cut_height": cut, "blocks": nonempty, "audited_through": head,
                        "burnoff_transactions": fresh.iter().map(|(_, _, t)| t).sum::<u64>(),
                        "head_id": before.head_block_id,
                        "found_by": if known.is_some() {
                            "the halt ceremony's re-audit (the head id changed after the audit)"
                        } else {
                            "the halt ceremony's emptiness audit"
                        }}),
                )));
            }
            let fork = fork.unwrap_or(cut);
            let mut ids: Vec<String> = (cut + 1..=fork)
                .map(|m| known.and_then(|k| branch_id_at(k, m)).unwrap_or_default())
                .collect();
            ids.extend(fresh.into_iter().rev().map(|(_, id, _)| id));
            let mut rec = halt_window_record(
                cut,
                head,
                p,
                &before.head_block_id,
                before.last_irreversible_block_num,
                &ids,
            );
            rec["fork"] = json!(fork);
            return Ok(Ok(rec));
        }
        Ok(Err((
            "halt ceremony: the blocks after the cut kept changing while they were audited".into(),
            json!({"cut_height": cut, "last": last}),
        )))
    }

    /// A source read with the agent's bounded retry (`src_retry`), on its OWN deadline (never a share of an enclosing
    /// tick's): transient errors are retried for up to `halt_read_bound_ms`, a stop request lands in the stop path.
    /// Ok(Err(e)) = not read, labelled for what happened: an error answer (not retried), or no answer after retrying.
    /// A stop is the outer Err.
    fn halt_read<T>(
        &mut self,
        what: &str,
        f: impl Fn(&O) -> Result<T, String>,
    ) -> Result<Result<T, String>, String> {
        let bound = self.halt_read_bound_ms();
        let outer = self
            .tick_deadline
            .replace(self.ops.now_ms().saturating_add(bound));
        let r = self.src_retry(what, f);
        self.tick_deadline = outer;
        match r {
            Ok(v) => Ok(Ok(v)),
            Err(e) if e.starts_with(crate::stop::STOPPED) => Err(e),
            Err(e) if e.starts_with(SOURCE_UNREACHABLE) => Ok(Err(format!(
                "no answer after retrying for up to {} s: {e}",
                bound / 1000
            ))),
            Err(e) => Ok(Err(format!(
                "the source answered with an error (not retried): {e}"
            ))),
        }
    }

    /// How long one halt-ceremony source read may retry: `source.rpc_retry_secs`, and after ignition at most a quarter
    /// of `target.live_max_gap_secs` (at least one second), so the source side never eats the target's progress budget.
    fn halt_read_bound_ms(&self) -> u64 {
        let base = self.cfg.rpc_retry_ms();
        if self.state == State::Ignited {
            base.min((self.cfg.target.live_max_gap_secs.saturating_mul(1000) / 4).max(1000))
        } else {
            base
        }
    }

    /// The halt ceremony, after the emptiness audit, at every later guard (before VERIFIED, chain creation, the manifest
    /// step and ignition, on every seal-keeping wait tick, and after ignition until LIVE). A block id commits to its
    /// whole branch, so the source's head id equal to the audited one is the same branch. Evaluated on every call:
    /// - LIB going backwards is refused (a correct node never regresses LIB);
    /// - continuous production past the pause (an open `halt_production_episode`, journaled, surviving a restart) is
    ///   refused once it lasted `pause_timeout_secs`; the episode closes once the producer reports paused and the head
    ///   has been still for one quiescence window;
    /// - a head below P (a node resyncing after a crash) is WAITED for, with the lock held, up to `pause_timeout_secs`
    ///   (Pending), then refused;
    /// - a source that cannot be read is Pending until it has been unreadable for `source.rpc_retry_secs`, then
    ///   refused (each read on its own bounded retry);
    /// - any other difference re-audits from the fork point (journaling `halt_window_changed` and the delta), and
    ///   refuses a transaction on the new branch or a block P other than the audited one (P's audited id is kept for
    ///   good: the capture and the confirmations bind it).
    ///
    /// Every refusal names its finding (`detail.finding`: `transaction` with the blocks, `p_replaced` with the new id,
    /// `unreadable`, `lib_back`, `below_p`, `producing`, ...). After ignition a finding the operator accepted
    /// (`unhalt --accept-source-finding`, journaled) is not refused again.
    fn halt_branch_check(&mut self, at: &str) -> Result<HaltBranch, String> {
        if self.cfg.halt_ceremony.is_none() || !self.halt_froze() || !self.pause_adopted {
            return Ok(HaltBranch::Same);
        }
        let (Some(cut), Some(cut_id)) = (self.cut_height, self.cut_block_id.clone()) else {
            return Ok(HaltBranch::Same); // not audited yet (before SNAPSHOTTED)
        };
        let hc = self.cfg.halt_ceremony.clone().expect("halt ceremony");
        let timeout_ms = hc.pause_timeout_secs.saturating_mul(1000);
        let refuse = |reason: &str, detail: serde_json::Value| {
            Ok(HaltBranch::Refuse(reason.to_string(), detail))
        };
        let known = match self
            .halt_branch
            .clone()
            .or_else(|| journaled_halt_window(&self.cfg.journal_path))
        {
            Some(k) => k,
            None => {
                return refuse(
                    "halt ceremony: no audited branch is journaled for this cut",
                    json!({"at": at, "finding": "no_branch"}),
                )
            }
        };
        let Some(audited_p) = known["p_block_id"].as_str().map(str::to_lowercase) else {
            return refuse(
                "halt ceremony: the audited branch has no block P",
                json!({"at": at, "finding": "no_branch", "audited_through": known["through"]}),
            );
        };
        let now = self.ops.now_ms();
        let info = match self.halt_read("get_info (halt branch guard)", |o| o.source_info())? {
            Ok(i) => {
                self.halt_unreadable_since = None;
                i
            }
            Err(e) => {
                let since = *self.halt_unreadable_since.get_or_insert(now);
                if now.saturating_sub(since) < self.cfg.rpc_retry_ms() {
                    return Ok(HaltBranch::Pending(format!(
                        "the source head cannot be read ({e})"
                    )));
                }
                return self.halt_unless_accepted(
                    "halt ceremony: the source could not be read to compare it with the audited branch",
                    json!({"at": at, "finding": "unreadable", "error": e,
                        "unreadable_for_ms": now.saturating_sub(since)}),
                );
            }
        };
        let audited_lib = known["lib"].as_u64().unwrap_or(0);
        if info.last_irreversible_block_num < audited_lib {
            return refuse(
                "halt ceremony: the source's LIB went backwards since the emptiness audit (a correct node never \
                 regresses LIB)",
                json!({"at": at, "finding": "lib_back", "audited_lib": audited_lib,
                    "lib": info.last_irreversible_block_num, "head": info.head_block_num}),
            );
        }
        if let Some(r) = self.halt_production_tick(&info, timeout_ms, at)? {
            return Ok(r);
        }
        let same_head = known["head_id"]
            .as_str()
            .is_some_and(|h| h.eq_ignore_ascii_case(&info.head_block_id));
        if same_head && known["ids"].is_array() {
            self.halt_below_p_since = None;
            if info.last_irreversible_block_num != audited_lib {
                let mut k = known;
                k["lib"] = json!(info.last_irreversible_block_num);
                self.halt_branch = Some(k);
            } else {
                self.halt_branch = Some(known);
            }
            return Ok(HaltBranch::Same);
        }
        let p = known["p"].as_u64().unwrap_or(0);
        if info.head_block_num < p {
            // A node resyncing from its peers after a crash reads below P for a while: wait, with the lock held.
            let since = *self.halt_below_p_since.get_or_insert(now);
            self.check_admission_lock(
                "the source head is below P (halt branch guard)",
                None,
                true,
            )?;
            if now.saturating_sub(since) <= timeout_ms {
                return Ok(HaltBranch::Pending(format!(
                    "the source head {} is below P = {p} (resyncing?): waiting for it to return",
                    info.head_block_num
                )));
            }
            return refuse(
                "halt ceremony: the source head stayed below P after the emptiness audit for \
                 halt_ceremony.pause_timeout_secs (a branch without the audited block P)",
                json!({"at": at, "finding": "below_p", "head": info.head_block_num, "head_id": info.head_block_id,
                    "p": p, "audited_p_block_id": audited_p, "below_for_ms": now.saturating_sub(since)}),
            );
        }
        self.halt_below_p_since = None;
        self.journal.evidence(
            self.state,
            json!({"halt_window_changed": {"at": at, "audited_head": known["head_id"], "audited_through": known["through"],
                "audited_lib": known["lib"], "head": info.head_block_num, "head_id": info.head_block_id,
                "lib": info.last_irreversible_block_num,
                "note": "the source's head id is not the audited branch's: auditing again from the fork point"}}),
        )?;
        let known_ids = known["ids"].is_array().then_some(&known);
        let rec = match self.halt_branch_audit(cut, &cut_id, known_ids)? {
            Ok(r) => r,
            Err((reason, mut detail)) => {
                detail["at"] = json!(at);
                if detail["unreadable"].as_bool() == Some(true) {
                    let since = *self.halt_unreadable_since.get_or_insert(now);
                    if now.saturating_sub(since) < self.cfg.rpc_retry_ms() {
                        return Ok(HaltBranch::Pending(reason));
                    }
                    detail["finding"] = json!("unreadable");
                    return self.halt_unless_accepted(&reason, detail);
                }
                if detail["blocks"].is_array() {
                    detail["finding"] = json!("transaction");
                    return self.halt_unless_accepted(&reason, detail);
                }
                return refuse(&reason, detail);
            }
        };
        if rec["p_block_id"].as_str().map(str::to_lowercase).as_deref() != Some(audited_p.as_str())
        {
            return self.halt_unless_accepted(
                "halt ceremony: block P was replaced after the emptiness audit (the capture and the confirmations bind \
                 its audited id)",
                json!({"at": at, "finding": "p_replaced", "audited_p_block_id": audited_p, "now": rec["p_block_id"]}),
            );
        }
        // Blocks past the audited head: the source is producing after the pause should hold. Re-locked at once; an
        // episode opens (journaled), and `halt_production_tick` bounds it on every later call.
        let through = known["through"].as_u64().unwrap_or(0);
        if rec["through"].as_u64().unwrap_or(0) > through {
            self.check_admission_lock(
                "the source produces after the pause (halt branch guard)",
                None,
                true,
            )?;
            if self.halt_production_since()?.is_none() {
                self.halt_producing_since = Some(Some(now));
                self.journal.evidence(
                    self.state,
                    json!({"halt_production_episode": {"started_ms": now, "head": rec["through"],
                        "note": "the source produces past the audited head: re-locked, left to its voter"}}),
                )?;
            }
        }
        // Journal the delta only: the fork point, the new head and the ids above the fork.
        let fork = rec["fork"].as_u64().unwrap_or(cut);
        let above: Vec<serde_json::Value> = (fork + 1..=rec["through"].as_u64().unwrap_or(fork))
            .filter_map(|n| branch_id_at(&rec, n).map(serde_json::Value::from))
            .collect();
        let mut delta = rec.clone();
        if let Some(o) = delta.as_object_mut() {
            o.remove("ids");
            o.insert("ids_above_fork".into(), json!(above));
        }
        self.journal
            .evidence(self.state, json!({"halt_window_audit": delta}))?;
        self.halt_branch = Some(rec);
        Ok(HaltBranch::Same)
    }

    /// The open production episode's start (journaled `halt_production_episode`, closed by `halt_production_closed`),
    /// loaded from the journal once so an agent restart keeps it. None = no open episode.
    fn halt_production_since(&mut self) -> Result<Option<u64>, String> {
        if self.halt_producing_since.is_none() {
            let text = std::fs::read_to_string(&self.cfg.journal_path).unwrap_or_default();
            let mut open = None;
            for v in text
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            {
                if let Some(t) = v["data"]["halt_production_episode"]["started_ms"].as_u64() {
                    open = Some(t);
                }
                if !v["data"]["halt_production_closed"].is_null() {
                    open = None;
                }
            }
            self.halt_producing_since = Some(open);
        }
        Ok(self.halt_producing_since.flatten())
    }

    /// Every guard call: an open production episode is refused once it lasted `pause_timeout_secs`; it closes (journaled)
    /// once the producer reports paused and the head has been still for one quiescence window.
    fn halt_production_tick(
        &mut self,
        info: &crate::ops::ChainInfo,
        timeout_ms: u64,
        at: &str,
    ) -> Result<Option<HaltBranch>, String> {
        let Some(since) = self.halt_production_since()? else {
            return Ok(None);
        };
        let now = self.ops.now_ms();
        let still_since = match &self.halt_head_still {
            Some((id, t)) if id.eq_ignore_ascii_case(&info.head_block_id) => *t,
            _ => {
                self.halt_head_still = Some((info.head_block_id.clone(), now));
                now
            }
        };
        let quiet_ms = self
            .cfg
            .halt_ceremony
            .as_ref()
            .map(|hc| hc.quiescence_ms())
            .unwrap_or(0);
        if now.saturating_sub(still_since) >= quiet_ms && matches!(self.read_paused(), Ok(true)) {
            self.journal.evidence(
                self.state,
                json!({"halt_production_closed": {"started_ms": since, "closed_ms": now, "head": info.head_block_num,
                    "note": "paused again and the head still for one quiescence window"}}),
            )?;
            self.halt_producing_since = Some(None);
            return Ok(None);
        }
        if now.saturating_sub(since) > timeout_ms {
            return Ok(Some(HaltBranch::Refuse(
                "halt ceremony: the source kept producing past the pause continuously for \
                 halt_ceremony.pause_timeout_secs (its voter did not re-pause it)"
                    .into(),
                json!({"at": at, "finding": "producing", "producing_for_ms": now.saturating_sub(since),
                    "head": info.head_block_num}),
            )));
        }
        Ok(None)
    }

    /// After ignition a source-side finding the operator accepted (`unhalt --accept-source-finding`) is not refused
    /// again; any other finding, or one before ignition, is.
    fn halt_unless_accepted(
        &mut self,
        reason: &str,
        detail: serde_json::Value,
    ) -> Result<HaltBranch, String> {
        if self.state == State::Ignited {
            if let Some(accepted) = journaled_accepted_finding(&self.cfg.journal_path) {
                if finding_matches(&accepted, &detail) {
                    if !self.halt_finding_noted {
                        self.journal.evidence(self.state, json!({"halt_source_finding_accepted_applies": {
                            "finding": detail, "accepted": accepted,
                            "note": "accepted by the operator after ignition: not refused again; the lock stays held"}}))?;
                        self.halt_finding_noted = true;
                    }
                    return Ok(HaltBranch::Same);
                }
            }
        }
        Ok(HaltBranch::Refuse(reason.to_string(), detail))
    }

    /// A seal-keeping tick's view of the branch: a refusal, or None (on the audited branch, or still pending).
    #[allow(clippy::type_complexity)]
    fn halt_branch_guard(
        &mut self,
        at: &str,
    ) -> Result<Option<(String, serde_json::Value)>, String> {
        Ok(match self.halt_branch_check(at)? {
            HaltBranch::Refuse(r, d) => Some((r, d)),
            HaltBranch::Same | HaltBranch::Pending(_) => None,
        })
    }

    /// The branch at a decision point (before VERIFIED, chain creation, the manifest step, ignition, on_live): pending
    /// conditions are waited out with the lock held (each bounded inside `halt_branch_check`); a refusal is returned.
    #[allow(clippy::type_complexity)]
    fn halt_branch_settled(
        &mut self,
        at: &str,
    ) -> Result<Option<(String, serde_json::Value)>, String> {
        let mut noted = false;
        loop {
            match self.halt_branch_check(at)? {
                HaltBranch::Same => return Ok(None),
                HaltBranch::Refuse(r, d) => return Ok(Some((r, d))),
                HaltBranch::Pending(why) => {
                    if !noted {
                        self.journal.evidence(
                            self.state,
                            json!({"halt_branch_pending": {"at": at, "why": why}}),
                        )?;
                        noted = true;
                    }
                    self.check_admission_lock(at, None, true)?;
                    self.stop_point()?;
                    self.ops.sleep_ms(self.cfg.poll_ms.max(1));
                }
            }
        }
    }

    /// The halt ceremony's schedule pin against this node's live schedule (`get_producer_schedule`, read up to three
    /// times): None = the active schedule still hashes to `pin` (and carries `schedule_version`), nothing is staged.
    /// Unknown is never yes.
    fn halt_schedule_problem(&self, pin: &str, schedule_version: Option<u64>) -> Option<String> {
        let mut last = String::new();
        for attempt in 0..3 {
            match self.ops.source_producer_schedule() {
                Ok(Some(live)) => {
                    return crate::halt::schedule_pin_problem(&live, pin, schedule_version)
                }
                Ok(None) => last = "the source did not answer get_producer_schedule".into(),
                Err(e) => last = format!("get_producer_schedule failed: {e}"),
            }
            if attempt < 2 {
                self.ops.sleep_ms(1000);
            }
        }
        Some(format!("{last} (unknown is never yes)"))
    }

    /// The halt ceremony: one finality-lag sample (head − LIB) from a head read between ARM and the freeze.
    fn halt_note_lag(&mut self, info: &crate::ops::ChainInfo) {
        if self.cfg.halt_ceremony.is_some() {
            let lag = info
                .head_block_num
                .saturating_sub(info.last_irreversible_block_num);
            let now = self.ops.now_ms();
            let (first, max, n) = self.halt_lag.unwrap_or((now, 0, 0));
            self.halt_lag = Some((first, max.max(lag), n + 1));
            // Journaled when it starts and whenever the largest lag grows, so a restart keeps the samples.
            if n == 0 || lag > max {
                let _ = self.journal.evidence(
                    self.state,
                    json!({"halt_lag": {"first_ms": first, "max_lag": max.max(lag), "samples": n + 1}}),
                );
            }
        }
    }

    /// The finality-lag samples journaled since ARM (`halt_lag`), when this process has none yet.
    fn halt_lag_load(&mut self) {
        if self.halt_lag.is_some() {
            return;
        }
        let text = std::fs::read_to_string(&self.cfg.journal_path).unwrap_or_default();
        self.halt_lag = text
            .lines()
            .rev()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find_map(|v| {
                let r = &v["data"]["halt_lag"];
                Some((
                    r["first_ms"].as_u64()?,
                    r["max_lag"].as_u64()?,
                    r["samples"].as_u64()?,
                ))
            });
    }

    /// The halt ceremony after ignition, until LIVE: every wait tick keeps the seal (the lock re-asserted after a nodeos
    /// restart) and holds the source to the audited branch; a refused finding HALTS before `on_live`, with the lock
    /// held. Returns how long the source-side work took (not the sleep), so the target's progress clock can leave it
    /// out. Without the halt ceremony (or before the pause was adopted): a plain sleep, and 0.
    fn halt_post_ignite_wait(&mut self, ms: u64) -> Result<u64, String> {
        let mut spent = 0;
        if self.halt_froze() && self.pause_adopted {
            let t0 = self.ops.now_ms();
            self.hold_source_sealed("after ignition, before LIVE")?;
            spent = self.ops.now_ms().saturating_sub(t0);
        }
        self.ops.sleep_ms(ms);
        Ok(spent)
    }

    /// A branch-guard refusal's reason, with what it means once the target has been ignited: the three source-side
    /// findings the operator may accept (`unhalt --accept-source-finding`), and the others.
    fn halt_guard_reason(&self, reason: &str, detail: &serde_json::Value) -> String {
        if self.state != State::Ignited {
            return reason.to_string();
        }
        let what = match detail["finding"].as_str() {
            Some("transaction") => format!(
                "a TRANSACTION on the old chain after H (blocks {}): it is not in the migrated state",
                detail["blocks"]
            ),
            Some("p_replaced") => format!(
                "block P was REPLACED on the old chain (audited {}, now {})",
                detail["audited_p_block_id"], detail["now"]
            ),
            Some("unreadable") => "the old chain's node could NOT BE READ (stopped, restarted or repointed?)".to_string(),
            _ => "an old-chain finding that cannot be accepted".to_string(),
        };
        let acceptable = matches!(
            detail["finding"].as_str(),
            Some("transaction" | "p_replaced" | "unreadable")
        );
        format!(
            "{reason}. AFTER IGNITION ({what}): the target already runs from H's state and nothing was rolled back; writes \
             stay frozen and the old chain locked. {} Otherwise the documented fleet-wide forced path: stop the voter, \
             then `./cutover.sh abort --force-after-ignite --force-stranded --i-understand`",
            if acceptable {
                "The operator decides with the fleet. To accept exactly this finding and go LIVE (the lock stays held on \
                 the old chain): `pulse-cutover unhalt --config <file> --accept-source-finding --i-understand`, then \
                 `pulse-cutover run`."
            } else {
                "This finding cannot be accepted."
            }
        )
    }

    /// `halt_branch_guard` at a decision point: Ok(false) after aborting (a strand before chain creation, a halt after).
    fn halt_branch_ok(&mut self, at: &str) -> Result<bool, String> {
        match self.halt_branch_settled(at)? {
            None => Ok(true),
            Some((reason, detail)) => {
                let reason = self.halt_guard_reason(&reason, &detail);
                self.abort(&reason, detail)?;
                Ok(false)
            }
        }
    }

    /// The halt ceremony, FROZEN, after the H snapshot landed. This agent never pauses the producer here: the producer's
    /// voter pauses it once the head reaches the agreed stop height P. The agent keeps its admission lock (re-read and
    /// re-applied every tick; the edge freeze stays closed) and waits until the local head is at or past P, the producer
    /// reports paused, and the head has been still for `quiescence_polls` polls. That pause is then adopted (journaled
    /// as someone else's, never resumed by this ceremony). Bounded by `halt_ceremony.pause_timeout_secs`: past it the
    /// ceremony aborts (the abort path reopens writes and lifts the lock only into a producing chain; a producer the
    /// voter holds paused strands, docs/HALT-CEREMONY.md). Ok(None) after aborting.
    fn await_voter_pause(&mut self) -> Result<Option<crate::ops::ChainInfo>, String> {
        let hc = self
            .cfg
            .halt_ceremony
            .clone()
            .expect("halt ceremony configured");
        let p = hc.stop_height;
        let started = self.ops.now_ms();
        let deadline = started.saturating_add(hc.pause_timeout_secs.saturating_mul(1000));
        self.journal.evidence(
            State::Frozen,
            json!({"halt_awaiting_voter_pause": {"stop_height": p, "pause_timeout_secs": hc.pause_timeout_secs,
                "note": "the halt ceremony: the producer's voter pauses it at P; this agent keeps the lock and waits"}}),
        )?;
        let mut last_heartbeat = 0u64;
        let mut stable = 0u32;
        let mut last_head = 0u64;
        let mut moved_while_paused = 0u64;
        // At least one full producer turn of stillness (a producer whose slot comes next and has not paused yet).
        let quiescence_polls = halt_quiescence_polls(
            self.cfg.ceremony.quiescence_polls,
            self.cfg.poll_ms,
            hc.quiescence_ms(),
        );
        loop {
            let tick = self.with_tick(|m| {
                let Some(info) = m.src_or_abort("get_info", |o| o.source_info())? else {
                    return Ok(None);
                };
                m.check_admission_lock(
                    "halt ceremony: waiting for the voter's pause at P",
                    Some(info.head_block_num),
                    true,
                )?;
                Ok(Some(info))
            })?;
            let Some(info) = tick else {
                return Ok(None);
            };
            let paused = if info.head_block_num >= p {
                let window = self.pause_read_window_ms();
                let r = self
                    .read_paused_retrying(window, "checking the voter paused the producer at P");
                match self.frozen_rpc(r, "the producer-paused read at P")? {
                    Some(v) => v,
                    None => return Ok(None),
                }
            } else {
                false
            };
            if paused && info.head_block_num == last_head {
                stable += 1;
            } else {
                if paused && last_head >= p && info.head_block_num != last_head {
                    moved_while_paused += 1;
                    if moved_while_paused <= 10 {
                        self.journal.evidence(
                            State::Frozen,
                            json!({"late_block_after_pause": info.head_block_num, "stop_height": p}),
                        )?;
                    }
                }
                stable = 0;
            }
            last_head = info.head_block_num;
            if paused && stable >= quiescence_polls && self.adopt_external_pause()? {
                self.journal.evidence(
                    State::Frozen,
                    json!({"halt_voter_pause": {"stop_height": p, "head": info.head_block_num,
                        "overshoot": info.head_block_num.saturating_sub(p), "waited_ms": self.ops.now_ms().saturating_sub(started),
                        "note": "paused by the voter at or past P and quiescent: adopted for the cut (never resumed by \
                                 this ceremony)"}}),
                )?;
                return Ok(Some(info));
            }
            if self.coordinator_aborted(false) {
                self.abort(
                    "coordinator aborted the event (signed) while waiting for the voter's pause at P",
                    json!({"stop_height": p, "head": info.head_block_num}),
                )?;
                return Ok(None);
            }
            let now = self.ops.now_ms();
            if now > deadline {
                self.abort(
                    "halt ceremony: the producer was not paused at the agreed stop height P before \
                     halt_ceremony.pause_timeout_secs",
                    json!({"stop_height": p, "head": info.head_block_num, "lib": info.last_irreversible_block_num,
                           "paused": paused, "pause_timeout_secs": hc.pause_timeout_secs,
                           "abort_path": HALT_STRAND_WHY}),
                )?;
                return Ok(None);
            }
            if now.saturating_sub(last_heartbeat) >= 30_000 {
                self.journal.evidence(
                    State::Frozen,
                    json!({"awaiting_halt_stop": {"stop_height": p, "head": info.head_block_num,
                        "lib": info.last_irreversible_block_num, "paused": paused}}),
                )?;
                last_heartbeat = now;
            }
            self.stop_point()?; // a safe stop point: this agent made no pause, nothing is half-done
            self.halt_wait(self.cfg.poll_ms)?;
        }
    }

    /// FROZEN: snapshot while still producing (nodeos writes it when the cut
    /// block finalizes), THEN pause, then quiescence, then pin + audit.
    fn step_frozen(&mut self) -> Result<(), String> {
        if self.cfg.ceremony.mode == Mode::Api {
            return self.step_frozen_api();
        }
        // rc.32 (fleet run r3): a resumed agent (a crash or a restart by its unit) checks the admission lock before
        // anything else: the nodeos restart that may have caused the crash also dropped the lock.
        if self.resumed {
            self.check_admission_lock("resumed in FROZEN", None, true)?;
            // Our own pause existed (so H was final when it was made): a restart that cleared it is closed first.
            if self.ever_paused_by_us {
                self.hold_source_sealed("resumed in FROZEN")?;
            }
        }
        // Idempotent resume: if a crashed run left the producer paused, the
        // chain cannot finalize a snapshot block — unpause first (writes are
        // still frozen by the hook, so re-produced blocks stay empty).
        // r30 round 9 (review R9-F2): this read decides ownership; a transient error is retried (bounded), never the
        // end of the run mid-FROZEN.
        let window = self.pause_read_window_ms();
        let first = self.read_paused_retrying(
            window,
            "checking the source producer at the start of FROZEN",
        );
        let Some(paused_at_start) =
            self.frozen_rpc(first, "the producer-paused read at the start of FROZEN")?
        else {
            return Ok(());
        };
        if paused_at_start {
            // r30 round 7/8: ownership is decided FIRST, whether or not H is already final. A pause this journal did
            // not record as its own, found after this ceremony froze writes (an operator pausing by hand near H, a
            // hook, a scheduler), is ADOPTED for the cut: journaled as evidence, never re-paused (which would turn it
            // into ours), never resumed by this ceremony, and the cut carries on.
            // rc.29: with a scheduled snapshot whose H is already final, the snapshot does not need this node's
            // blocks: a crash after the pause keeps it paused (re-producing old-chain blocks after H would trip
            // every peer's quiescence window and abort the whole event).
            if self.adopt_external_pause()? {
                // Adopted: stays paused (the scheduled snapshot finalizes on the other producers' blocks).
            } else if self.scheduled
                && self.ops.source_info()?.last_irreversible_block_num >= self.h()
            {
                self.journal.evidence(State::Frozen, json!({"kept_paused_on_resume": true,
                    "note": "H is already final: the scheduled snapshot needs no more blocks from this producer"}))?;
            } else if self.halt_froze() {
                // The halt ceremony never resumes the producer on its own (its voter is armed): seal instead.
                self.abort(
                    "halt ceremony: the producer is paused at the start of FROZEN before H is final, by a pause this \
                     journal records as its own; this agent never resumes it",
                    json!({"h": self.h()}),
                )?;
                return Ok(());
            } else {
                // r30 round 11 (review R10-2): this resume closes the episode like any other (intent before the RPC,
                // closing record after a confirming read): the next pause needs a fresh intent and ack, and a pause
                // someone else makes later is adopted, never taken for ours.
                let episode = self.current_episode();
                self.src_resume("resuming production for the snapshot")?;
                if self.read_paused_retrying(
                    PAUSE_READ_RETRY_MS,
                    "confirming the resume for the snapshot",
                )? {
                    // r30 round 12 (model R10-2): the RPC answered but the producer is paused. That is either our resume
                    // not applying or someone else pausing right after it; ownership is unknown (the episode stays
                    // closing). A re-run adopts the pause for the cut; a rollback never resumes it on its own authority.
                    self.journal.evidence(
                        State::Frozen,
                        json!({"source_resume_outcome_unknown": episode,
                        "producer_paused": true,
                        "error": "the resume RPC succeeded but the producer is paused"}),
                    )?;
                    return Err("resuming production for the snapshot: the producer is still paused after the resume, and \
                                whose pause that is is now unknown (a re-run adopts it for the cut and never resumes it)".into());
                }
                self.journal.evidence(
                    State::Frozen,
                    json!({"resumed_production_for_snapshot": true, "episode": episode}),
                )?;
                self.push_pause_event(crate::journal::PauseEvent::Resume);
            }
        }
        let started = self.ops.now_ms();
        let snap = if self.scheduled {
            match self.await_scheduled_snapshot()? {
                Some(s) => s,
                None => return Ok(()), // aborted inside, with evidence
            }
        } else {
            match self.ops.create_snapshot() {
                // ungated: source snapshot file only (no chain-state change); shadow identity proven at ARM and before the freeze
                Ok(s) => s,
                Err(e) => {
                    self.abort("create_snapshot failed", json!({"error": e}))?;
                    return Ok(());
                }
            }
        };
        let snapshot_wall_ms = self.ops.now_ms().saturating_sub(started);
        if !self.cut_is_exact(snap.head_block_num)? {
            return Ok(()); // aborted inside (production never paused)
        }

        let at_pause = if self.cfg.halt_ceremony.is_some() {
            // The halt ceremony: the producer's own voter pauses it at the agreed stop height P; this agent never does.
            match self.await_voter_pause()? {
                Some(i) => i,
                None => return Ok(()), // aborted inside, with evidence
            }
        } else {
            match self.pause_and_quiesce()? {
                Some(i) => i,
                None => return Ok(()), // aborted inside, with evidence
            }
        };

        // Pin the cut to the snapshot's block and cross-check it against the
        // chain's view of that height (fork-at-the-cut detection, R4).
        let cut_height = snap.head_block_num;
        let (chain_view_id, cut_block_time) = self.ops.source_block_id(cut_height)?;
        if !snap.head_block_id.eq_ignore_ascii_case(&chain_view_id) {
            self.abort(
                "snapshot block id != chain block id at cut height (fork at the cut?)",
                json!({"snapshot_block_id": snap.head_block_id, "chain_block_id": chain_view_id}),
            )?;
            return Ok(());
        }
        if let Some(expected) = &self.cfg.ceremony.chain_id {
            if !at_pause.chain_id.eq_ignore_ascii_case(expected) {
                self.abort(
                    "source chain_id changed mid-ceremony",
                    json!({"seen": at_pause.chain_id, "expected": expected}),
                )?;
                return Ok(());
            }
        }

        // Burn-off audit (R2): blocks after the cut, up to the pause head,
        // are outside the migrated state. With writes frozen they must be
        // empty. Fail closed: a transaction here would be accepted on the
        // source chain and missing from the migrated state, and a block we
        // cannot read is not evidence that it was empty.
        // The halt ceremony: the audit is a walk of ONE branch, read only after the voter's pause was confirmed and the
        // head stayed still: from the head (its id read before and after the walk) down through `previous` links to the
        // cut block, every block empty (`halt_branch_audit`). A block that arrived after the last pause read is covered,
        // and every later guard compares the head id with this branch (`halt_branch_guard`).
        let halt_on = self.cfg.halt_ceremony.is_some();
        let mut audit_through = at_pause.head_block_num;
        let mut halt_branch = None;
        if halt_on {
            self.check_admission_lock("before the burn-off audit", Some(audit_through), true)?;
            match self.halt_branch_audit(cut_height, &snap.head_block_id, None)? {
                Ok(rec)
                    if rec["through"].as_u64().unwrap_or(0)
                        >= rec["p"].as_u64().unwrap_or(u64::MAX)
                        && rec["p_block_id"].is_string() =>
                {
                    audit_through = rec["through"].as_u64().unwrap_or(audit_through);
                    halt_branch = Some(rec);
                }
                Ok(rec) => {
                    self.abort(
                        "halt ceremony: the emptiness audit's branch does not reach block P (its head is below P, or P's \
                         id is missing)",
                        json!({"through": rec["through"], "p": rec["p"], "p_block_id": rec["p_block_id"]}),
                    )?;
                    return Ok(());
                }
                Err((reason, detail)) => {
                    self.abort(&reason, detail)?;
                    return Ok(());
                }
            }
        } else {
            self.check_admission_lock("before the burn-off audit", Some(audit_through), true)?;
        }
        let mut burnoff_txs = 0u64;
        let mut burnoff_nonempty: Vec<serde_json::Value> = Vec::new();
        let walk_from = if halt_on {
            audit_through + 1
        } else {
            cut_height + 1
        };
        for n in walk_from..=audit_through {
            match self.ops.source_block_tx_count(n) {
                Ok(0) => {}
                Ok(count) => {
                    burnoff_txs += count;
                    burnoff_nonempty.push(json!({"block": n, "transactions": count}));
                }
                Err(e) => {
                    self.abort(
                        "burn-off audit could not read a post-cut block",
                        json!({"block": n, "cut_height": cut_height, "error": e}),
                    )?;
                    return Ok(());
                }
            }
        }
        if burnoff_txs > 0 {
            // rc.32 (F1): name the producer that signed each offending block (best effort). With the admission lock on
            // every participating producer, a transaction after H comes from a producer that did not lock (an agent
            // that froze late or with `admission_lock = false`, an older agent, or a producer outside the ceremony).
            for b in burnoff_nonempty.iter_mut() {
                if let Some(n) = b["block"].as_u64() {
                    if let Ok(v) = self.ops.source_block(n, None) {
                        if let Some(p) = v.get("producer").and_then(|p| p.as_str()) {
                            b["producer"] = json!(p);
                        }
                    }
                }
            }
            self.abort(
                "transactions landed after the cut and would be missing from the migrated state",
                json!({"cut_height": cut_height, "burnoff_transactions": burnoff_txs,
                       "blocks": burnoff_nonempty,
                       "admission_lock": self.cfg.ceremony.admission_lock,
                       "admission_lock_lost": self.admission_lock_losses,
                       "fix": "every producer that produces between the freeze and the pause must refuse transactions \
                               (ceremony.admission_lock, rc.32) and every admission path (API edge, p2p) must be closed; \
                               find the producer named on the offending block, then re-run with a new event"}),
            )?;
            return Ok(());
        }

        if let Some(rec) = halt_branch {
            self.journal
                .evidence(State::Frozen, json!({"halt_window_audit": rec.clone()}))?;
            self.halt_branch = Some(rec);
        }
        let host_path = self.cfg.map_snapshot_path(&snap.snapshot_name);
        if !host_path.exists() {
            self.abort(
                "snapshot file not found on host",
                json!({"reported": snap.snapshot_name, "mapped": host_path.display().to_string()}),
            )?;
            return Ok(());
        }
        let size = std::fs::metadata(&host_path).map(|m| m.len()).unwrap_or(0);
        self.cut_height = Some(cut_height);
        self.cut_block_id = Some(snap.head_block_id.clone());
        self.last_source_block_time = Some(cut_block_time.clone());
        self.snapshot_file = Some(host_path.display().to_string());
        self.head_at_pause = Some(at_pause.head_block_num);
        self.state = State::Snapshotted;
        self.journal.transition(
            State::Snapshotted,
            json!({
                "snapshot_file": host_path.display().to_string(),
                "reported_name": snap.snapshot_name,
                "size_bytes": size,
                "snapshot_wall_ms": snapshot_wall_ms,
                "cut_height": cut_height,
                "cut_block_id": snap.head_block_id,
                "last_source_block_time": cut_block_time,
                "head_at_pause": at_pause.head_block_num,
                "burnoff_blocks": audit_through - cut_height,
                "burnoff_transactions": burnoff_txs,
                "quiescence_polls": self.cfg.ceremony.quiescence_polls,
                "halt_stop_height": self.cfg.halt_ceremony.as_ref().map(|hc| hc.stop_height),
                "paused_by": if self.cfg.halt_ceremony.is_some() { "the producer's voter (halt ceremony; adopted)" } else { "this agent" },
            }),
        )?;
        Ok(())
    }

    /// SNAPSHOTTED (upstream backend): drive the official #61 pipeline —
    /// export.sh (pinned Leap -> SHiP full-state log) -> xpr_import_check
    /// (-> Arena checkpoint) — and verify with upstream's OWN tools:
    /// xpr_19_table_compare (the gate) + xpr_state_fingerprint (the
    /// journaled, golden-comparable whole-state root). Every artifact is
    /// bound back to the ceremony's pinned cut (snapshot sha256, cut block
    /// id, cut height). The fork importer is not part of verification here;
    /// `[upstream] fork_audit = true` may journal it as a labeled dev extra.
    /// The upstream verification of the journaled cut snapshot: sha256, the #61 pipeline, the advisory scan, the fork
    /// audit and the boot artifacts, journaled as evidence under `stage`. `Ok(Err((reason, detail)))` changed no state:
    /// the caller aborts (SNAPSHOTTED) or refuses (`join --reverify`, rc.25 F5). Outer Err = journal failure.
    fn upstream_verify(
        &mut self,
        stage: State,
    ) -> Result<Result<UpstreamVerified, (String, serde_json::Value)>, String> {
        let Some(file) = self.snapshot_file.clone() else {
            return Ok(Err(("no cut snapshot journaled".into(), json!({}))));
        };
        let path = std::path::PathBuf::from(file);
        let up = self
            .cfg
            .upstream
            .clone()
            .expect("validated: upstream section");
        let started = self.ops.now_ms();
        let (sha256, file_size) = match verify::sha256_file(&path) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Err((
                    "cannot hash cut snapshot".into(),
                    json!({"error": e}),
                )))
            }
        };
        if let Some(expected) = &self.cfg.snapshot.expected_sha256 {
            if !sha256.eq_ignore_ascii_case(expected) {
                return Ok(Err((
                    "snapshot sha256 mismatch vs ceremony manifest".into(),
                    json!({"computed": sha256, "expected": expected}),
                )));
            }
        }
        let (Some(cut_height), Some(cut_block_id)) = (self.cut_height, self.cut_block_id.clone())
        else {
            return Ok(Err((
                "no cut height / cut block id journaled".into(),
                json!({}),
            )));
        };
        let chain_id = self.chain_id.clone().unwrap_or_default();
        let early =
            stage == State::Snapshotted && self.needs_resume_guard() && self.early_abort_on();
        let mem_snapshot = match self
            .cfg
            .coordination
            .as_ref()
            .and_then(|c| c.event_id.clone())
        {
            Some(ev) if early => self
                .fleet_mem
                .clone()
                .unwrap_or_else(|| journaled_fleet_memory(&self.cfg.journal_path, &ev)),
            _ => crate::fleet::FleetMemory::default(),
        };
        let resolved_h = self.resolved_h;
        let mut last_quorum = self.last_quorum_check_ms;
        // rc.32 (fleet run r3b): while the pipeline's tools run (minutes), re-assert this ceremony's own open pause and
        // the admission lock on every tick (a nodeos restart clears both). Our pause episode stays ours: the producer is
        // paused again by the ceremony that paused it. Not on a shadow journal (its pause goes through the shadow gate)
        // and not for a pause this ceremony did not make.
        let reassert = stage == State::Snapshotted
            && self.cfg.ceremony.mode == Mode::Producer
            && !self.joining
            && self.paused_by_us
            && !self.is_shadow_journal();
        // The halt ceremony: the pause is the voter's (adopted, never re-paused by this agent), but the admission lock is
        // this ceremony's own and is re-asserted the same way.
        let halt_on = self.cfg.halt_ceremony.is_some();
        // The halt ceremony converts with the published schedule pin; without it the converter would refuse anyway.
        let halt_pin = self
            .cfg
            .halt_ceremony
            .as_ref()
            .and_then(|hc| hc.schedule_sha256.clone());
        if halt_on && halt_pin.is_none() {
            return Ok(Err((
                "halt ceremony: no published schedule hash (halt_ceremony.schedule_sha256) to convert with".into(),
                json!({"fix": "it comes from the signed event (coord.mjs event --schedule-sha256)"}),
            )));
        }
        let halt_lock = halt_on
            && stage == State::Snapshotted
            && !self.joining
            && self.pause_adopted
            && !self.is_shadow_journal();
        let lock_on = (reassert || halt_lock)
            && self.cfg.ceremony.admission_lock
            && self.admission_lock.is_some();
        let tick_ms = self.cfg.poll_ms.max(250);
        let mut last_seal = 0u64;
        let mut seal_records = 0u32;
        let acks_tracked = self.acks_tracked;
        let mut seal_episode = self.current_episode();
        let mut seal_events: Vec<crate::journal::PauseEvent> = vec![];
        let outcome = {
            let journal = std::cell::RefCell::new(&mut self.journal);
            let (cfg, ops) = (self.cfg, self.ops);
            let mut last_coord = self.last_coord_check_ms;
            // rc.31: during the ceremony's own verification (not `join --reverify`), a provably unreachable quorum
            // stops the pipeline like a signed abort does (guard-blocked proofs are left to the fleet gate to journal).
            let quorum_proof: std::cell::RefCell<Option<serde_json::Value>> =
                std::cell::RefCell::new(None);
            let out = upstream::run_pipeline(
                &up,
                self.ops,
                &path,
                &sha256,
                cut_height,
                &cut_block_id,
                &chain_id,
                halt_pin.as_deref(),
                |evidence| {
                    let _ = journal.borrow_mut().evidence(stage, evidence);
                },
                // A signed abort is honoured between steps and while each tool runs (it kills
                // the tool), not only at the fleet gate after VERIFIED.
                |force| {
                    if (reassert || halt_lock) && ops.now_ms().saturating_sub(last_seal) >= tick_ms
                    {
                        last_seal = ops.now_ms();
                        reassert_seal(
                            ops,
                            &mut journal.borrow_mut(),
                            stage,
                            reassert,
                            lock_on,
                            acks_tracked,
                            &mut seal_episode,
                            &mut seal_events,
                            &mut seal_records,
                        );
                    }
                    if coordinator_abort_poll(cfg, ops, &mut last_coord, force) {
                        return true;
                    }
                    if !early {
                        return false;
                    }
                    // The journaled memory as of the pipeline's start, plus this view (journaled at the next machine read).
                    let Some(doc) = quorum_poll(cfg, ops, resolved_h, &mut last_quorum, false)
                    else {
                        return false;
                    };
                    let (m, _) = merged_fleet_memory(cfg, &doc, &mem_snapshot);
                    match quorum_verdict(cfg, resolved_h, &doc, true, &m) {
                        QuorumPoll::Unreachable(p) => {
                            *quorum_proof.borrow_mut() = Some(p);
                            true
                        }
                        _ => false,
                    }
                },
            );
            self.last_coord_check_ms = last_coord;
            self.last_quorum_check_ms = last_quorum;
            (out, quorum_proof.into_inner())
        };
        // rc.32 (review): the pipeline callback's re-pauses were journaled with full episode bookkeeping; replay them
        // into memory so ownership here matches what a recovery would derive from the journal.
        for e in seal_events {
            self.push_pause_event(e);
        }
        let (outcome, quorum_proof) = outcome;
        if let (Err(upstream::PipelineError::Aborted { during }), Some(proof)) =
            (&outcome, &quorum_proof)
        {
            return Ok(Err((
                "fleet quorum unreachable during upstream verification: enough roster members ended the event without verifying".into(),
                json!({"quorum_unreachable": proof, "during": format!("upstream verification ({during})"),
                       "verify_wall_ms": self.ops.now_ms().saturating_sub(started)}),
            )));
        }
        let outcome = match outcome {
            Ok(o) => o,
            Err(upstream::PipelineError::Aborted { during }) => {
                let event_id = self
                    .cfg
                    .coordination
                    .as_ref()
                    .and_then(|c| c.event_id.clone());
                return Ok(Err((
                    "coordinator aborted the event (signed) before ignition".into(),
                    json!({"event_id": event_id, "during": format!("upstream verification ({during})"),
                           "verify_wall_ms": self.ops.now_ms().saturating_sub(started)}),
                )));
            }
            Err(upstream::PipelineError::Failed(e)) => {
                return Ok(Err((
                    "upstream verification failed".into(),
                    json!({"error": e}),
                )));
            }
        };
        // rc.27: the protocol upgrade schedule the new chain will run under (its hash is fleet evidence).
        let protocol = match upstream::ProtocolSchedule::load(up.protocol_upgrades_file.as_deref())
            .and_then(|s| {
                s.check_against_cut(cut_height, up.protocol_upgrade_margin_blocks)
                    .map(|_| s)
            }) {
            Ok(p) => p,
            Err(e) => {
                return Ok(Err((
                    "protocol upgrade schedule refused".into(),
                    json!({"error": e}),
                )))
            }
        };
        // Advisory stubbed-intrinsic scan of the actual cut (read-only audit
        // over the deployed code objects; backend-independent).
        self.advisory_scan(&path, stage)?;
        // Dev/audit extra, clearly labeled and NEVER a gate: the fork
        // importer's dual-arena fingerprints over the same cut.
        if up.fork_audit {
            match verify::verify_snapshot(&path, self.cfg.ceremony.import_cpu_scale) {
                Ok(o) => {
                    let roots: serde_json::Map<String, serde_json::Value> = o
                        .roots
                        .iter()
                        .map(|(n, r)| (n.clone(), json!(format!("{r:016x}"))))
                        .collect();
                    self.journal.evidence(
                        stage,
                        json!({"fork_audit": {
                            "note": "release-validation audit only — not an operator step, not a gate",
                            "fingerprints": roots,
                        }}),
                    )?;
                }
                Err(e) => self
                    .journal
                    .evidence(stage, json!({"fork_audit_error": e, "advisory": true}))?,
            }
        }
        // Boot artifacts for ignition from the checkpoint (only when ignition is configured; a
        // verify-only run stops after VERIFIED). Built and bound to the cut BEFORE VERIFIED, while
        // the source still serves the cut block: any failure here aborts and resumes the source.
        let mut boot = serde_json::Value::Null;
        let mut boot_hashes = (None, None, None);
        if up.ignite_configured(&self.cfg.target) {
            let rpc = up.source_block_rpc_url.as_deref();
            let block = match self.ops.source_block(cut_height, rpc) {
                Ok(b) => b,
                Err(e) => {
                    return Ok(Err((
                        "cannot fetch the full source cut block for the boot manifest anchor"
                            .into(),
                        json!({"error": e, "cut_height": cut_height,
                               "fix": "the source RPC (or upstream.source_block_rpc_url) must serve get_block at the cut"}),
                    )));
                }
            };
            match upstream::build_boot_artifacts(
                &up,
                &outcome,
                &block,
                cut_height,
                &cut_block_id,
                &chain_id,
                self.cfg
                    .halt_ceremony
                    .as_ref()
                    .and_then(|hc| hc.schedule_sha256.as_deref()),
                self.cfg.producer_identity.as_ref(),
            ) {
                Ok(a) => {
                    boot = json!({
                        "manifest": a.manifest.display().to_string(),
                        "genesis": a.genesis.display().to_string(),
                        "chain_config": a.chain_config.display().to_string(),
                        "producer_identity": self.cfg.producer_identity.as_ref().map(|p| p.mode.as_str()).unwrap_or("shared (legacy)"),
                        "own_chain_config": a.own_chain_config.as_ref().map(|(p, sha)| json!({"path": p.display().to_string(), "sha256": sha})),
                        "source_block_bytes": a.source_block_bytes,
                        "source_block_receipts": a.source_block_receipts,
                        "anchor": "full packed source cut block (all receipts); computed id == cut block id",
                    });
                    boot_hashes = (
                        Some(a.manifest_sha256),
                        Some(a.genesis_sha256),
                        Some(a.chain_config_sha256),
                    );
                }
                Err(e) => {
                    return Ok(Err((
                        "cannot build the upstream boot artifacts".into(),
                        json!({"error": e}),
                    )))
                }
            }
        }
        self.boot_hashes = boot_hashes.clone();
        let table_compare = match (&outcome.compare_stdout, outcome.compare_allowed_mismatch.is_empty()) {
            (None, _) => "not configured".to_string(),
            (Some(_), true) => "MATCH".to_string(),
            (Some(_), false) => format!(
                "MISMATCH ALLOWED BY REHEARSAL OVERRIDE ({}) — not a valid verification for a real cut",
                outcome.compare_allowed_mismatch.join(", ")
            ),
        };
        Ok(Ok(UpstreamVerified {
            sha256,
            file_size,
            outcome,
            boot,
            boot_hashes,
            table_compare,
            cut_height,
            cut_block_id,
            chain_id,
            started,
            protocol,
        }))
    }

    fn step_snapshotted_upstream(&mut self) -> Result<(), String> {
        let v = match self.upstream_verify(State::Snapshotted)? {
            Ok(v) => v,
            Err((reason, detail)) => {
                self.abort(&reason, detail)?;
                return Ok(());
            }
        };
        let UpstreamVerified {
            sha256,
            file_size,
            outcome,
            boot,
            boot_hashes,
            table_compare,
            cut_height,
            cut_block_id,
            chain_id,
            started,
            protocol,
        } = v;
        if self.coordinator_aborted(true) {
            let event_id = self
                .cfg
                .coordination
                .as_ref()
                .and_then(|c| c.event_id.clone());
            self.abort(
                "coordinator aborted the event (signed) before ignition",
                json!({"event_id": event_id, "during": "upstream verification (boot artifacts)"}),
            )?;
            return Ok(());
        }
        // The halt ceremony: the audited branch still holds now that the conversion is done (same head id, LIB not
        // back), or it is audited again from the fork point.
        if !self.halt_branch_ok("before VERIFIED")? {
            return Ok(()); // aborted inside
        }
        self.sha256 = Some(sha256.clone());
        self.checkpoint_sha256 = Some(outcome.checkpoint_sha256.clone());
        self.state = State::Verified;
        self.journal.transition(
            State::Verified,
            json!({
                "boot": boot,
                "boot_manifest_sha256": boot_hashes.0,
                "boot_genesis_sha256": boot_hashes.1,
                "boot_chain_config_sha256": boot_hashes.2,
                "compare_allowed_mismatch": outcome.compare_allowed_mismatch,
                "rehearsal_overrides": self.cfg.rehearsal_overrides(),
                // What the fleet gate compares across producers (beacon fingerprints_digest).
                "fingerprints": outcome.state_root.as_ref().map(|r| json!({"upstream_state_root": r})),
                "verify_backend": "upstream (#61: export.sh -> xpr_import_check; gates: \
                                   xpr_19_table_compare + manifest bindings)",
                "sha256": sha256,
                "size_bytes": file_size,
                "chain_id": chain_id,
                "cut_height": cut_height,
                "cut_block_id": cut_block_id,
                "ship_log": outcome.ship_log.display().to_string(),
                "export_manifest": outcome.manifest_env,
                "export_reused": outcome.export_reused,
                "checkpoint": outcome.checkpoint_path.display().to_string(),
                "checkpoint_sha256": outcome.checkpoint_sha256,
                "checkpoint_revision": outcome.checkpoint_revision,
                "table_compare": table_compare,
                "state_root": outcome.state_root,
                "protocol_schedule_hash": protocol.hash,
                "protocol_upgrades": protocol.to_json()["protocol_upgrades"],
                "verify_wall_ms": self.ops.now_ms().saturating_sub(started),
            }),
        )?;
        Ok(())
    }

    /// SNAPSHOTTED: verify — sha256, dual-import fingerprints, goldens.
    fn step_snapshotted(&mut self) -> Result<(), String> {
        // rc.32 (fleet run r3b): the source must stay paused and locked through verification.
        self.hold_source_sealed("verification")?;
        if self.cfg.ceremony.import_backend == ImportBackend::Upstream {
            return self.step_snapshotted_upstream();
        }
        let path =
            std::path::PathBuf::from(self.snapshot_file.clone().expect("snapshot file recorded"));
        let started = self.ops.now_ms();
        let outcome = match verify::verify_snapshot(&path, self.cfg.ceremony.import_cpu_scale) {
            Ok(o) => o,
            Err(e) => {
                self.abort("verification failed", json!({"error": e}))?;
                return Ok(());
            }
        };
        // File-level golden (strict; nodeos-version-pinned — finding R3).
        if let Some(expected) = &self.cfg.snapshot.expected_sha256 {
            if !outcome.sha256.eq_ignore_ascii_case(expected) {
                self.abort(
                    "snapshot sha256 mismatch vs ceremony manifest",
                    json!({"computed": outcome.sha256, "expected": expected}),
                )?;
                return Ok(());
            }
        }
        // The snapshot must be OF the pinned cut and OF the source chain.
        let cut_height = self.cut_height.expect("cut pinned");
        if outcome.head_block_num != cut_height {
            self.abort(
                "imported head != pinned cut height",
                json!({"imported": outcome.head_block_num, "cut_height": cut_height}),
            )?;
            return Ok(());
        }
        if let Some(chain_id) = &self.chain_id {
            if !outcome.chain_id.eq_ignore_ascii_case(chain_id) {
                self.abort(
                    "imported chain_id != source chain_id",
                    json!({"imported": outcome.chain_id, "source": chain_id}),
                )?;
                return Ok(());
            }
        }
        if let Some(cut_id) = &self.cut_block_id {
            if !outcome.head_block_id.eq_ignore_ascii_case(cut_id) {
                self.abort(
                    "imported head block id != pinned cut block id",
                    json!({"imported": outcome.head_block_id, "cut_block_id": cut_id}),
                )?;
                return Ok(());
            }
        }
        // State-level goldens: verify (multi-BP) or capture (first node).
        let mut golden_mode = "none";
        if let Some(golden_path) = &self.cfg.snapshot.golden_roots {
            let text =
                std::fs::read_to_string(golden_path).map_err(|e| format!("read goldens: {e}"))?;
            let goldens = verify::parse_goldens(&text)?;
            if let Err(e) = verify::compare_goldens(&outcome.roots, &goldens) {
                self.abort("fingerprints do not match goldens", json!({"diff": e}))?;
                return Ok(());
            }
            golden_mode = "verified";
        } else if let Some(capture_path) = &self.cfg.snapshot.capture_roots {
            std::fs::write(
                capture_path,
                verify::format_goldens(&outcome, self.cfg.ceremony.import_cpu_scale),
            )
            .map_err(|e| format!("write captured goldens: {e}"))?;
            golden_mode = "captured";
        }
        // Stage the verified file where the pulsevm chain config expects it. The artifact's
        // identity is journaled FIRST, so a crash mid-copy is recognizable as our own file.
        self.journal.evidence(
            State::Snapshotted,
            json!({"staged_artifact": {
            "sha256": outcome.sha256, "cut_height": outcome.head_block_num,
            "path": self.cfg.snapshot.staged_path.display().to_string()}}),
        )?;
        self.staged_sha256 = Some(outcome.sha256.clone());
        if path != self.cfg.snapshot.staged_path {
            std::fs::copy(&path, &self.cfg.snapshot.staged_path)
                .map_err(|e| format!("stage snapshot: {e}"))?;
            let (staged_sha, _) = verify::sha256_file(&self.cfg.snapshot.staged_path)?;
            if staged_sha != outcome.sha256 {
                self.abort("staged copy sha256 mismatch", json!({"staged": staged_sha}))?;
                return Ok(());
            }
        }
        // Advisory stubbed-intrinsic scan of the ACTUAL cut snapshot: which
        // contracts reference host functions PulseVM stubs. Journaled table,
        // never a gate.
        self.advisory_scan(&path, State::Snapshotted)?;
        // Upstream alignment (MetalBlockchain/pulsevm#61): if the official
        // `xpr_state_fingerprint` tool is staged on this box, run it alongside
        // our 19-table check and journal its report verbatim next to ours.
        // Advisory, never a gate; a missing binary is a journaled no-op.
        let upstream_fingerprint = self
            .cfg
            .snapshot
            .upstream_fingerprint_bin
            .as_ref()
            .map(|bin| {
                verify::run_upstream_fingerprint(
                    bin,
                    &self.cfg.snapshot.upstream_fingerprint_args,
                    &path,
                    &self.cfg.snapshot.staged_path,
                )
            });
        self.sha256 = Some(outcome.sha256.clone());
        self.state = State::Verified;
        let roots: serde_json::Map<String, serde_json::Value> = outcome
            .roots
            .iter()
            .map(|(n, r)| (n.clone(), json!(format!("{r:016x}"))))
            .collect();
        let mut verified_payload = json!({
                "sha256": outcome.sha256,
                "size_bytes": outcome.file_size,
                "chain_id": outcome.chain_id,
                "cut_height": outcome.head_block_num,
                "cut_block_id": outcome.head_block_id,
                "import_cpu_scale": self.cfg.ceremony.import_cpu_scale,
                "fingerprints": roots,
                "golden_mode": golden_mode,
                "dual_import": "identical",
                "verify_wall_ms": self.ops.now_ms().saturating_sub(started),
                "staged_path": self.cfg.snapshot.staged_path.display().to_string(),
                "accounts": outcome.report.accounts,
                "code_objects": outcome.report.code_objects,
                "permissions": outcome.report.permissions.written,
        });
        if let Some(upstream) = &upstream_fingerprint {
            verified_payload["upstream_fingerprint"] = serde_json::to_value(upstream)
                .unwrap_or_else(|_| json!({"status": "serialize_error"}));
        }
        self.journal.transition(State::Verified, verified_payload)?;
        Ok(())
    }

    /// The `{name}` placeholders the upstream ignition binds once the chain exists.
    fn bind_target_vars(&mut self) {
        let (Some(bid), Some(up), Some(h)) = (
            self.target_blockchain_id.clone(),
            self.cfg.upstream.as_ref(),
            self.cut_height,
        ) else {
            return;
        };
        let (manifest, genesis, chain_config) = upstream::boot_paths(up, h);
        let checkpoint = up.work_dir.join(format!("checkpoint-{h}.bin"));
        if let Some(sid) = self.target_subnet_id.clone() {
            self.ops.bind_target(&[("subnet_id".into(), sid)]);
        }
        self.ops.bind_target(&[
            ("blockchain_id".into(), bid),
            ("chain_config".into(), chain_config.display().to_string()),
            ("genesis".into(), genesis.display().to_string()),
            ("manifest".into(), manifest.display().to_string()),
            ("checkpoint".into(), checkpoint.display().to_string()),
            ("cut_height".into(), h.to_string()),
        ]);
    }

    /// Producer mode, upstream ignition: can the key the target will sign with actually produce
    /// once the migrated system contract re-elects the schedule from `eosio/producers`? The
    /// signing key is the chain config base's `producer_key` (its public key; the private key is
    /// never journaled), which must also be the genesis `initial_key` (schedule v0); the producer
    /// is the chain config's `producer_name`. Ok(Ok(evidence)) / Ok(Err(problem)); None = not
    /// applicable (api mode, fork backend, verify-only).
    fn producer_key_check(&self) -> Option<Result<serde_json::Value, String>> {
        let up = self.cfg.upstream.as_ref()?;
        if self.cfg.ceremony.mode != Mode::Producer
            || self.cfg.ceremony.import_backend != ImportBackend::Upstream
            || !up.ignite_configured(&self.cfg.target)
        {
            return None;
        }
        let read = |p: &std::path::Path, what: &str| -> Result<serde_json::Value, String> {
            let t = std::fs::read_to_string(p)
                .map_err(|e| format!("read {what} {}: {e}", p.display()))?;
            serde_json::from_str(&t).map_err(|e| format!("{what} {} is not JSON: {e}", p.display()))
        };
        Some((|| {
            let genesis = read(
                up.genesis_base.as_ref().expect("ignite configured"),
                "upstream.genesis_base",
            )?;
            let initial = genesis["initial_key"]
                .as_str()
                .ok_or("upstream.genesis_base has no initial_key")?;
            let initial = crate::keys::parse_public_k1(initial)
                .map_err(|e| format!("upstream.genesis_base initial_key: {e}"))?;
            let cc = match &up.chain_config_base {
                Some(p) => read(p, "upstream.chain_config_base")?,
                None => json!({}),
            };
            if let Some(pi) = self
                .cfg
                .producer_identity
                .as_ref()
                .filter(|p| p.mode == crate::identity::IdentityMode::PerNode)
            {
                return self.per_node_identity_check(pi, &initial, &cc);
            }
            let producer = cc["producer_name"].as_str().ok_or(
                "upstream.chain_config_base has no producer_name: cannot tell which producer this node signs as                  (the migrated chain re-elects producers from eosio/producers at the first onblock)")?;
            let signing = match cc["producer_key"].as_str() {
                Some(k) => {
                    let p = crate::keys::public_of_private_k1(k)
                        .map_err(|e| format!("upstream.chain_config_base producer_key: {e}"))?;
                    if p != initial {
                        return Err(format!(
                            "the chain config producer_key (public {}) is not the genesis initial_key {}: PulseVM seeds                              schedule v0 with initial_key and signs with producer_key, so it could not produce at all",
                            crate::keys::format_public_k1(&p), crate::keys::format_public_k1(&initial)));
                    }
                    p
                }
                // No producer_key in the base (installed another way): the node signs for
                // schedule v0 with the genesis initial key, so that is what must be registered.
                None => initial,
            };
            let row = self.ops.source_producer(producer).map_err(|e| {
                format!("cannot read eosio/producers for {producer} on the source: {e}")
            })?;
            crate::keys::check_registered_producer_key(row.as_ref(), producer, &signing)
        })())
    }

    /// Per-node identity (src/identity.rs) at ARM and before ignition: the genesis key is the genesis producer's, the
    /// chain config base is this node's own identity, the source's active schedule maps one-to-one onto the fleet's
    /// nodes with the scheduled keys, and the source registers both this node's key and the genesis key.
    fn per_node_identity_check(
        &self,
        pi: &crate::identity::ProducerIdentity,
        initial: &[u8; 33],
        cc: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        pi.check_genesis_key(initial)?;
        let base = cc.as_object().cloned().unwrap_or_default();
        pi.check_base(&base)?;
        let sched = self
            .ops
            .source_producer_schedule()
            .map_err(|e| format!("per-node identity: cannot read the source's get_producer_schedule: {e}"))?
            .ok_or("per-node identity: the source did not answer get_producer_schedule")?;
        let active = crate::halt::PinnedSchedule::from_active(&sched["active"])
            .map_err(|e| format!("per-node identity: source active schedule: {e}"))?;
        let coverage = pi
            .check_schedule(&active.producers)
            .map_err(|e| format!("per-node identity vs the source's active schedule v{}: {e}", active.version))?;
        let registered = |producer: &str, key: &[u8; 33]| -> Result<serde_json::Value, String> {
            let row = self.ops.source_producer(producer).map_err(|e| {
                format!("cannot read eosio/producers for {producer} on the source: {e}")
            })?;
            crate::keys::check_registered_producer_key(row.as_ref(), producer, key)
        };
        let genesis = registered(&pi.genesis_producer, initial)?;
        let me = pi.this().ok_or("producer_identity.this_node is not in producer_identity.nodes")?;
        let own = match (me.producer.as_deref(), me.signing_key.as_deref()) {
            (Some(p), Some(k)) if p != pi.genesis_producer => {
                Some(registered(p, &crate::keys::parse_public_k1(k)?)?)
            }
            _ => None,
        };
        Ok(json!({"identity": "per-node", "node": me.node, "producer": me.producer,
                  "genesis_producer": pi.genesis_producer, "genesis_registered": genesis, "own_registered": own,
                  "source_schedule_version": active.version, "coverage": coverage}))
    }

    /// Where the upstream ignition will put this node's signing key (the chain config built from
    /// `chain_config_base`) must be private, and the SHARED boot inputs (genesis base) must hold
    /// none. Checked at ARM, before anything freezes.
    fn signer_material_problems(&self) -> Vec<String> {
        let mut out = vec![];
        let Some(up) = self
            .cfg
            .upstream
            .as_ref()
            .filter(|u| u.ignite_configured(&self.cfg.target))
        else {
            return out;
        };
        let read = |p: &std::path::Path| {
            std::fs::read_to_string(p)
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        };
        if let Some(g) = up.genesis_base.as_ref().and_then(|p| read(p)) {
            if crate::secrets::has_private_key(&g) {
                out.push("upstream.genesis_base contains a private key: the migration genesis is shared with every validator and chain creation (initial_key must be a PUBLIC key)".into());
            }
        }
        let holds_key = up
            .chain_config_base
            .as_ref()
            .and_then(|p| read(p))
            .map(|v| crate::secrets::has_private_key(&v))
            .unwrap_or(false);
        if holds_key {
            for dir in [
                Some(up.work_dir.clone()),
                self.cfg.target.chain_config_dir.clone(),
            ]
            .into_iter()
            .flatten()
            {
                if dir.exists() {
                    if let Err(e) = crate::secrets::check_private_dir(&dir) {
                        out.push(format!(
                            "the chain config will hold this node's signing key: {e}"
                        ));
                    }
                }
            }
        }
        out
    }

    /// Upstream backend, before the fleet gate: refuse what cannot be ignited safely, journal what
    /// stays unsolved for mainnet, and re-check the boot artifacts against their VERIFIED hashes.
    /// Ok(false) after aborting (pre-ignition: the source is resumed).
    fn upstream_ignite_preflight(&mut self) -> Result<bool, String> {
        let up = self
            .cfg
            .upstream
            .clone()
            .expect("validated: upstream section");
        let source_chain = self.chain_id.clone().unwrap_or_default();
        let pending = upstream::ignite_pending_reasons();
        if crate::config::is_xpr_mainnet(&source_chain)
            && !pending.is_empty()
            && self.cfg.is_shadow()
            && self.shadow_verified
        {
            self.journal.evidence(self.state, json!({"shadow_ignite_pending": pending,
                "note": "SHADOW: a real mainnet ignition is refused for these; the shadow goes on to find out what happens"}))?;
        } else if crate::config::is_xpr_mainnet(&source_chain) && !pending.is_empty() {
            self.abort(
                "upstream ignite refused for XPR MAINNET: a mainnet cutover still has unsolved \
                 prerequisites (verification completed with the official #61 tools)",
                json!({"remaining": pending}),
            )?;
            return Ok(false);
        }
        if !up.ignite_configured(&self.cfg.target) {
            self.abort(
                "upstream ignite not configured — verification completed with the official #61 tools; \
                 set upstream.genesis_base and target.create_chain_cmd to boot the target from the checkpoint",
                json!({"verify_only": true, "remaining_for_mainnet": pending}),
            )?;
            return Ok(false);
        }
        match self.producer_key_check() {
            Some(Ok(ev)) => self
                .journal
                .evidence(State::Verified, json!({"producer_key_check": ev}))?,
            Some(Err(problem)) => {
                self.abort(
                    "producer signing key check failed (pre-ignition)",
                    json!({"problem": problem}),
                )?;
                return Ok(false);
            }
            None => {}
        }
        self.journal.evidence(
            State::Verified,
            json!({
                "upstream_ignite_warnings": pending,
                "note": "unsolved for a MAINNET cutover; acceptable only on a rehearsal/test chain",
                "rehearsal_overrides": self.cfg.rehearsal_overrides(),
            }),
        )?;
        eprintln!(
            "WARNING (upstream ignite, not mainnet-ready): {}",
            pending.join(" | ")
        );
        // The artifacts the target boots from must be exactly the ones verification produced.
        let h = self.cut_height.expect("cut pinned");
        let (manifest, genesis, chain_config) = upstream::boot_paths(&up, h);
        let mut changed = vec![];
        for (what, path, want) in [
            ("boot manifest", &manifest, &self.boot_hashes.0),
            ("migration genesis", &genesis, &self.boot_hashes.1),
            ("chain config", &chain_config, &self.boot_hashes.2),
        ] {
            let got = verify::sha256_file(path).map(|(h, _)| h).ok();
            // The halt ceremony replaces the boot manifest (after chain creation) with one that carries the halt pair:
            // the one this journal built (`halt_manifest_built`) is accepted too, a resumed run must not refuse it.
            let halt_built = what == "boot manifest"
                && got.is_some()
                && got.as_deref() == self.halt_manifest_sha256.as_deref();
            if !halt_built && (want.is_none() || got.as_deref() != want.as_deref()) {
                changed.push(json!({"artifact": what, "path": path.display().to_string(), "verified": want, "now": got}));
            }
        }
        if !changed.is_empty() {
            self.abort(
                "upstream boot artifacts missing or changed since VERIFIED",
                json!({"artifacts": changed}),
            )?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Every command the halt ceremony runs (voter restart, check and stop, the successor id, chain creation, the
    /// manifest commands): one path that keeps the seal. Past the freeze the admission lock is re-asserted on every poll
    /// tick while the command runs and once more right after it (a mock or a fast command may never poll). `timeout_ms`:
    /// killed past it (Ok(Err("timed out ..."))). `stop_cancels`: a SIGTERM kills it, the lock is re-asserted and the run
    /// stops at that safe point (Err(STOPPED)); commands that cannot be cut short safely (chain creation, the voter's
    /// restart) pass false and the stop lands at the next stop point. Ok(Err(e)) = the command failed.
    fn halt_cmd(
        &mut self,
        cmd: &str,
        timeout_ms: Option<u64>,
        stop_cancels: bool,
    ) -> Result<Result<String, String>, String> {
        self.shadow_mutation_gate(&format!("halt ceremony command `{cmd}`"))?;
        let sealed = self.halt_froze();
        let lock_on = sealed && self.cfg.ceremony.admission_lock && self.admission_lock.is_some();
        let tick_ms = self.cfg.poll_ms.max(250);
        let stage = self.state;
        let acks = self.acks_tracked;
        let mut episode = self.current_episode();
        let mut events = vec![];
        let mut records = 0u32;
        let mut last = 0u64;
        let started = self.ops.now_ms();
        let deadline = timeout_ms.map(|t| started.saturating_add(t));
        let stopped = std::cell::Cell::new(false);
        let timed_out = std::cell::Cell::new(false);
        let journal = std::cell::RefCell::new(&mut self.journal);
        let ops = self.ops;
        let out = ops.run_long_cancellable(cmd, &mut || {
            if lock_on && ops.now_ms().saturating_sub(last) >= tick_ms {
                last = ops.now_ms();
                reassert_seal(
                    ops,
                    &mut journal.borrow_mut(),
                    stage,
                    false,
                    lock_on,
                    acks,
                    &mut episode,
                    &mut events,
                    &mut records,
                );
            }
            if stop_cancels && crate::stop::requested() {
                stopped.set(true);
                return true;
            }
            if deadline.is_some_and(|d| ops.now_ms() > d) {
                timed_out.set(true);
                return true;
            }
            false
        });
        if sealed {
            self.check_admission_lock("after a halt ceremony command", None, true)?;
        }
        match out {
            Ok(Some(o)) => Ok(Ok(o)),
            Ok(None) if stopped.get() => {
                self.stop_point()?;
                Ok(Err("cancelled by a stop request".into()))
            }
            Ok(None) if timed_out.get() => Ok(Err(format!(
                "timed out after {} s",
                timeout_ms.unwrap_or(0) / 1000
            ))),
            Ok(None) => Ok(Err("cancelled".into())),
            Err(e) => Ok(Err(e)),
        }
    }

    /// One wait tick after the freeze: in the halt ceremony the seal is kept (the lock re-asserted; an unpaused producer
    /// after the adopted pause re-locked and journaled) and a stop request lands here; otherwise just the sleep.
    fn halt_wait(&mut self, ms: u64) -> Result<(), String> {
        if self.halt_froze() {
            if self.pause_adopted {
                self.hold_source_sealed("waiting")?;
            } else {
                self.check_admission_lock("waiting", None, true)?;
            }
            self.stop_point()?;
        }
        self.ops.sleep_ms(ms);
        Ok(())
    }

    /// The hook deadline, for halt ceremony commands that should not hang.
    fn hook_timeout_ms(&self) -> Option<u64> {
        Some(self.cfg.hooks.timeout_secs.saturating_mul(1000))
    }

    /// The halt ceremony: restart the voter after a config write (`voter_restart_cmd`, or the operator by hand with
    /// `voter_manual_restart`) and poll `voter_check_cmd` until it passes or `voter_check_timeout_secs` runs out, keeping
    /// the lock in place meanwhile. Ok(Err(why)) = the voter is not known to run with the new values (the caller stops).
    fn halt_restart_and_check(
        &mut self,
        vars: &[(String, String)],
    ) -> Result<Result<serde_json::Value, String>, String> {
        let hc = self
            .cfg
            .halt_ceremony
            .clone()
            .expect("halt ceremony configured");
        let restart = match hc.voter_restart_cmd.as_deref() {
            Some(cmd) => match self.halt_cmd(cmd, self.hook_timeout_ms(), false)? {
                Ok(o) => json!(o),
                Err(e) => return Ok(Err(format!("the voter restart command failed: {e}"))),
            },
            None if hc.voter_manual_restart => {
                eprintln!("halt ceremony: restart this producer's voter by hand now (voter_manual_restart); the agent \
                           waits for voter_check_cmd");
                self.journal.evidence(
                    self.state,
                    json!({"halt_voter_manual_restart_awaited": true}),
                )?;
                json!("by the operator (voter_manual_restart)")
            }
            None => return Ok(Err(
                "no voter_restart_cmd and voter_manual_restart is off: the voter would keep the \
                               config it started with"
                    .into(),
            )),
        };
        let check = match hc.voter_check_cmd.as_deref() {
            None => json!(
                "not configured (halt_ceremony.voter_check_cmd): not verified (rehearsal only)"
            ),
            Some(template) => {
                let cmd = crate::ops::expand_placeholders(template, vars);
                let deadline = self
                    .ops
                    .now_ms()
                    .saturating_add(hc.voter_check_timeout_secs.saturating_mul(1000));
                loop {
                    match self.halt_cmd(&cmd, self.hook_timeout_ms(), true)? {
                        Ok(o) => break json!({"cmd": cmd, "output": o}),
                        Err(e) if self.ops.now_ms() > deadline => {
                            return Ok(Err(format!(
                                "voter_check_cmd did not pass within {} s: {e}",
                                hc.voter_check_timeout_secs
                            )))
                        }
                        Err(_) => {}
                    }
                    self.halt_wait(self.cfg.poll_ms.max(1))?;
                }
            }
        };
        Ok(Ok(json!({"restart": restart, "check": check})))
    }

    /// The successor chain id the confirmations bind, from this node's own migration genesis: `successor_id_cmd`, its
    /// last 64-hex output line. Err((cmd, why)) = it failed (or the command is not configured).
    fn halt_successor_id(
        &mut self,
        genesis: &std::path::Path,
    ) -> Result<Result<String, (String, String)>, String> {
        let Some(template) = self
            .cfg
            .halt_ceremony
            .as_ref()
            .and_then(|hc| hc.successor_id_cmd.clone())
        else {
            return Ok(Err((
                String::new(),
                "halt_ceremony.successor_id_cmd is not set".into(),
            )));
        };
        let cmd = crate::ops::expand_placeholders(
            &template,
            &[("genesis".into(), genesis.display().to_string())],
        );
        // The successor id is only compared once the genesis carries both pins (the published schedule hash is part of
        // the ceremony chain id upstream computes; a genesis without it would yield another id, and is refused there).
        let pins = std::fs::read_to_string(genesis)
            .map_err(|e| format!("read {}: {e}", genesis.display()))
            .and_then(|t| {
                serde_json::from_str::<serde_json::Value>(&t)
                    .map_err(|e| format!("{} is not JSON: {e}", genesis.display()))
            });
        let want_schedule = self
            .cfg
            .halt_ceremony
            .as_ref()
            .and_then(|hc| hc.schedule_sha256.clone())
            .unwrap_or_default();
        let want_checkpoint = self.checkpoint_sha256.clone().unwrap_or_default();
        let pinned = |g: &serde_json::Value, k: &str, want: &str| {
            !want.is_empty() && g[k].as_str().is_some_and(|v| v.eq_ignore_ascii_case(want))
        };
        match pins {
            Ok(g)
                if pinned(&g, "migration_schedule_sha256", &want_schedule)
                    && pinned(&g, "migration_checkpoint_sha256", &want_checkpoint) => {}
            Ok(g) => {
                return Ok(Err((
                    cmd,
                    format!(
                        "the migration genesis {} does not carry this ceremony's pins (migration_schedule_sha256 {} \
                         want {want_schedule}; migration_checkpoint_sha256 {} want {want_checkpoint})",
                        genesis.display(),
                        g["migration_schedule_sha256"],
                        g["migration_checkpoint_sha256"]
                    ),
                )))
            }
            Err(e) => return Ok(Err((cmd, e))),
        }
        let r = self
            .halt_cmd(&cmd, self.hook_timeout_ms(), true)?
            .and_then(|out| {
                out.lines()
                    .rev()
                    .find_map(|l| crate::halt::hex64(l.trim()))
                    .ok_or_else(|| format!("its output has no 64-hex line: {out}"))
            });
        Ok(r.map_err(|e| (cmd, e)))
    }

    /// The frozen schedule to check this node's own voter signature against: H's captured header state, or (not
    /// captured yet) the source's live active schedule. Err = neither is readable.
    fn halt_signature_roster(&self) -> Result<(crate::halt::Roster, &'static str), String> {
        let hc = self
            .cfg
            .halt_ceremony
            .as_ref()
            .ok_or("no [halt_ceremony]")?;
        let h = self.cut_height.ok_or("no cut height")?;
        let captured = std::fs::read_to_string(crate::halt::state_path(&hc.capture_dir, h))
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).map_err(|e| e.to_string()))
            .and_then(|v| crate::halt::roster_from_header_state(&v));
        match captured {
            Ok(r) => Ok((r, "H's captured header state")),
            Err(captured_err) => match self.ops.source_producer_schedule() {
                Ok(Some(live)) => crate::halt::roster_from_header_state(
                    &json!({"active_schedule": live["active"]}),
                )
                .map(|r| (r, "the source's live active schedule")),
                Ok(None) => Err(format!(
                    "H's header state is not captured ({captured_err}) and the source did not answer \
                     get_producer_schedule"
                )),
                Err(e) => Err(format!(
                    "H's header state is not captured ({captured_err}) and get_producer_schedule failed: {e}"
                )),
            },
        }
    }

    /// The halt ceremony, after the second voter feed: wait (up to `voter_check_timeout_secs`, keeping the seal) for the
    /// voter's `confirmation.out_file` to hold THIS node's own signed confirmation: every field of the body equal to this
    /// node's expectations (H, P, the ids of H and P as journaled by the cut and the emptiness audit, the declaration
    /// digest, the successor id from its own genesis, its own platform id, its own checkpoint), journaled first as
    /// `halt_voter_signature_expect`, and a signature by the voter's `producer` that verifies against the frozen
    /// schedule (`halt::own_confirmation_problem`). A file from an earlier round, or one without a verifying signature,
    /// never passes. A voter that runs but cannot sign (the known upstream defect, its log repeating "producer pause
    /// unverified: true") fails here instead of waiting out the whole confirmation timeout. Ok(Err(why)) = not signed.
    /// A relative or missing out_file cannot be watched: journaled, not waited for.
    fn halt_await_voter_signature(
        &mut self,
        voter_config: &std::path::Path,
        platform: &str,
    ) -> Result<Result<serde_json::Value, String>, String> {
        let hc = self
            .cfg
            .halt_ceremony
            .clone()
            .expect("halt ceremony configured");
        let voter = std::fs::read_to_string(voter_config)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .unwrap_or_default();
        let out_file = voter["confirmation"]["out_file"]
            .as_str()
            .map(std::path::PathBuf::from);
        let Some(out_file) = out_file.filter(|p| p.is_absolute()) else {
            return Ok(Ok(json!(
                "not watched: the voter config has no absolute confirmation.out_file"
            )));
        };
        let Some(producer) = voter["producer"].as_str().map(str::to_string) else {
            return Ok(Err(format!(
                "the voter config {} names no producer: cannot tell whose signature to check",
                voter_config.display()
            )));
        };
        // This node's own expectations, all of them, never from the file.
        let h = self.cut_height.unwrap_or(0);
        let audit = journaled_halt_window(&self.cfg.journal_path);
        let genesis = self
            .cfg
            .upstream
            .as_ref()
            .map(|up| upstream::boot_paths(up, h).1)
            .unwrap_or_default();
        let successor = match self.halt_successor_id(&genesis)? {
            Ok(id) => Some(id),
            Err((cmd, e)) => {
                return Ok(Err(format!(
                    "the successor id could not be computed from this node's genesis (`{cmd}`): {e}"
                )))
            }
        };
        let expect = crate::halt::ConfirmationExpect {
            halt_height: Some(h).filter(|h| *h > 0),
            pause_height: Some(hc.stop_height),
            halt_block_id: self.cut_block_id.clone(),
            pause_block_id: audit
                .as_ref()
                .and_then(|a| a["p_block_id"].as_str().map(str::to_string)),
            checkpoint_sha256: self.checkpoint_sha256.clone(),
            declaration_digest: hc.declaration_digest.clone(),
            new_chain_id: successor,
            platform_chain_id: Some(platform.to_string()),
        };
        let (roster, roster_from) = match self.halt_signature_roster() {
            Ok(r) => r,
            Err(e) => return Ok(Err(format!("the frozen schedule cannot be read: {e}"))),
        };
        self.journal.evidence(
            self.state,
            json!({"halt_voter_signature_expect": {"producer": producer, "out_file": out_file,
                "h": expect.halt_height, "p": expect.pause_height, "halt_block_id": expect.halt_block_id,
                "pause_block_id": expect.pause_block_id, "checkpoint_sha256": expect.checkpoint_sha256,
                "declaration_digest": expect.declaration_digest, "new_chain_id": expect.new_chain_id,
                "platform_chain_id": platform, "roster_from": roster_from}}),
        )?;
        let deadline = self
            .ops
            .now_ms()
            .saturating_add(hc.voter_check_timeout_secs.saturating_mul(1000));
        loop {
            let doc = std::fs::read_to_string(&out_file)
                .map_err(|e| format!("unreadable: {e}"))
                .and_then(|t| {
                    serde_json::from_str::<serde_json::Value>(&t)
                        .map_err(|e| format!("not (yet) JSON: {e}"))
                });
            let last_problem = match doc {
                Ok(d) => {
                    match crate::halt::own_confirmation_problem(&d, &expect, &producer, &roster) {
                        None => {
                            return Ok(Ok(json!({"out_file": out_file, "producer": producer,
                            "checked": "every field and the producer's signature"})))
                        }
                        Some(why) => why,
                    }
                }
                Err(e) => e,
            };
            if self.ops.now_ms() > deadline {
                return Ok(Err(format!(
                    "no confirmation of this node's ceremony signed by {producer} in {} within {} s (last: \
                     {last_problem}). If the voter's log repeats `producer pause unverified: true`, it is the known \
                     upstream voter defect (it expects {{\"paused\": true}} from /v1/producer/paused, Leap 5.0.3 \
                     answers a bare boolean) and it will never sign (docs/HALT-CEREMONY.md, known upstream defects)",
                    out_file.display(),
                    hc.voter_check_timeout_secs
                )));
            }
            self.halt_wait(self.cfg.poll_ms.max(1))?;
        }
    }

    /// The halt ceremony, on every abort and rollback: stop this producer's voter before anything else
    /// (`voter_stop_cmd`, then `voter_stopped_cmd` when set). The outcome is added to the detail and journaled; the
    /// second value is why the voter is NOT known stopped (the stop command or the stopped check failed), None when it
    /// is, or when no stop command is configured (the outcome then says to stop it by hand). The caller decides: a
    /// rollback refuses to go on, an abort records its rollback as incomplete, a strand names it.
    ///
    /// The ONLY way the voter is stopped: the decision it belongs to is journaled first (`intent`), so an agent that dies
    /// right after the stop replays as that decision (a pending rollback, or a strand to complete), never as a live
    /// ceremony whose voter is already gone.
    fn halt_stop_voter(
        &mut self,
        intent: VoterStopIntent,
        mut detail: serde_json::Value,
    ) -> Result<(serde_json::Value, Option<String>), String> {
        let Some(hc) = self.cfg.halt_ceremony.clone() else {
            return Ok((detail, None));
        };
        match intent {
            VoterStopIntent::Rollback { by } => {
                if !self.rollback_pending {
                    self.journal.evidence(
                        self.state,
                        json!({"rollback_requested": true, "by": by,
                            "note": "journaled before the voter is stopped"}),
                    )?;
                    self.rollback_pending = true;
                }
                // From here on the voter may be stopped: the intent can no longer be cancelled, only finished.
                self.mark_step("halt_voter_stop_started")?;
            }
            VoterStopIntent::Strand => {
                self.journal.evidence(
                    self.state,
                    json!({"strand_intent": true, "by": "agent_abort",
                        "note": "the halt ceremony past its freeze: journaled before the voter is stopped; the strand \
                                 holds the lock"}),
                )?;
                self.strand_intent = true;
            }
        }
        let mut failure = None;
        let outcome = match hc.voter_stop_cmd.as_deref() {
            None => {
                json!({"stopped": "not configured (halt_ceremony.voter_stop_cmd): STOP THE VOTER BY HAND, or it \
                pauses this producer at P once the declaration finalizes"})
            }
            Some(cmd) => {
                self.journal.evidence(
                    self.state,
                    json!({"side_effect": "halt_voter_stop", "cmd": cmd}),
                )?;
                let stop = self.halt_cmd(cmd, self.hook_timeout_ms(), false)?;
                let verified = match hc.voter_stopped_cmd.as_deref() {
                    Some(check) if stop.is_ok() => {
                        let checked = self.halt_cmd(check, self.hook_timeout_ms(), false)?;
                        if let Err(e) = &checked {
                            failure = Some(format!("voter_stopped_cmd `{check}` failed: {e}"));
                        }
                        json!(format!("{checked:?}"))
                    }
                    Some(_) => json!("not checked: the stop command failed"),
                    None => json!("not checked (no voter_stopped_cmd)"),
                };
                if let Err(e) = &stop {
                    failure = Some(format!("voter_stop_cmd `{cmd}` failed: {e}"));
                }
                json!({"stop": format!("{stop:?}"), "verified_stopped": verified})
            }
        };
        self.journal
            .evidence(self.state, json!({"halt_voter_stop": outcome.clone()}))?;
        if let Some(o) = detail.as_object_mut() {
            o.insert("halt_voter_stop".into(), outcome);
        } else {
            detail = json!({"detail": detail, "halt_voter_stop": outcome});
        }
        Ok((detail, failure))
    }

    /// The halt ceremony, after VERIFIED: write this node's OWN checkpoint sha256 (journaled at VERIFIED) and the
    /// migration genesis it built (re-hashed against its VERIFIED hash, and pinning that checkpoint) into the voter's
    /// config, then restart the voter. Never from a coordinator or a peer: a voter that signs another node's checkpoint
    /// attests a state it never derived. Journaled intent first (`side_effect: halt_voter_feed`) and completion after
    /// (`halt_voter_fed`); a run that finds both the record and the values in the file does nothing. Ok(false) after
    /// aborting.
    fn halt_feed_voter(&mut self) -> Result<bool, String> {
        let Some(hc) = self.cfg.halt_ceremony.clone() else {
            return Ok(true);
        };
        let Some(path) = hc.voter_config.clone() else {
            if self.halt_voter_fed.is_none() {
                self.journal.evidence(State::Verified, json!({"halt_voter_feed": "not configured (halt_ceremony.voter_config \
                    is unset): set the voter's confirmation.checkpoint_sha256 and confirmation.migration_genesis by hand \
                    from this journal's VERIFIED record"}))?;
            }
            return Ok(true);
        };
        let up = self
            .cfg
            .upstream
            .clone()
            .expect("validated: upstream section");
        let h = self.cut_height.expect("cut pinned");
        let (_, genesis, _) = upstream::boot_paths(&up, h);
        let Some(checkpoint) = self.checkpoint_sha256.clone() else {
            self.abort(
                "halt ceremony: no checkpoint sha256 of this node's own conversion is journaled",
                json!({"note": "the voter is fed only from this node's VERIFIED record"}),
            )?;
            return Ok(false);
        };
        let genesis_hash = verify::sha256_file(&genesis).map(|(h, _)| h).ok();
        let pinned = std::fs::read_to_string(&genesis)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|g| {
                g["migration_checkpoint_sha256"]
                    .as_str()
                    .map(str::to_lowercase)
            });
        if genesis_hash.is_none()
            || genesis_hash != self.boot_hashes.1
            || pinned.as_deref() != Some(checkpoint.to_lowercase().as_str())
        {
            self.abort(
                "halt ceremony: the migration genesis is not the one this node built for its own checkpoint",
                json!({"genesis": genesis, "sha256": genesis_hash, "verified_sha256": self.boot_hashes.1,
                       "pins": pinned, "checkpoint_sha256": checkpoint}),
            )?;
            return Ok(false);
        }
        let feed = crate::halt::VoterFeed {
            checkpoint_sha256: checkpoint,
            migration_genesis: genesis,
        };
        let want = feed.to_json();
        if self.halt_voter_fed.as_ref() == Some(&want)
            && crate::halt::voter_config_holds(&path, &feed) == Ok(true)
        {
            return Ok(true);
        }
        self.shadow_mutation_gate("feeding the halt ceremony voter")?;
        self.journal.evidence(
            State::Verified,
            json!({"side_effect": "halt_voter_feed", "voter_config": path, "feed": want}),
        )?;
        let changed = match crate::halt::write_voter_config(&path, &feed) {
            Ok(c) => c,
            Err(e) => {
                self.abort(
                    "halt ceremony: could not write the voter config",
                    json!({"voter_config": path, "error": e}),
                )?;
                return Ok(false);
            }
        };
        let vars = vec![
            ("voter_config".to_string(), path.display().to_string()),
            (
                "checkpoint_sha256".to_string(),
                feed.checkpoint_sha256.clone(),
            ),
            (
                "migration_genesis".to_string(),
                feed.migration_genesis.display().to_string(),
            ),
            ("platform_chain_id".to_string(), String::new()),
            ("phase".to_string(), "checkpoint".to_string()),
        ];
        let restart = match self.halt_restart_and_check(&vars)? {
            Ok(v) => v,
            Err(why) => {
                self.abort(
                    "halt ceremony: the voter did not restart with this node's checkpoint and genesis",
                    json!({"voter_config": path, "error": why}),
                )?;
                return Ok(false);
            }
        };
        self.journal.evidence(
            State::Verified,
            json!({"halt_voter_fed": want, "voter_config": path, "changed": changed, "voter_restart": restart}),
        )?;
        self.halt_voter_fed = Some(want);
        Ok(true)
    }

    /// The halt ceremony, after chain creation: write this node's OWN blockchain id (journaled by its own chain creation,
    /// as 64 hex, the form the voter binds) into the voter config as `confirmation.platform_chain_id` and restart the
    /// voter: the voter reads its config only at start and refuses to sign a confirmation without a platform id. Never a
    /// peer's id. Every host must create or join the same chain, or the confirmation bodies differ (the manifest step
    /// names that case). Journaled intent and completion (`halt_voter_platform_fed`); skipped when already done.
    /// Ok(false) after halting.
    fn halt_feed_voter_platform(&mut self) -> Result<bool, String> {
        let Some(hc) = self.cfg.halt_ceremony.clone() else {
            return Ok(true);
        };
        let Some(path) = hc.voter_config.clone() else {
            return Ok(true); // journaled by halt_feed_voter: the voter is configured by hand
        };
        let platform = match self
            .target_blockchain_id
            .as_deref()
            .ok_or_else(|| "no blockchain id journaled".to_string())
            .and_then(crate::halt::platform_id_hex)
        {
            Ok(x) => x,
            Err(e) => {
                self.abort(
                    "halt ceremony: this node's own blockchain id is not usable as the platform chain id",
                    json!({"error": e, "blockchain_id": self.target_blockchain_id}),
                )?;
                return Ok(false);
            }
        };
        let fields = [("platform_chain_id", platform.clone())];
        if self.halt_voter_platform_fed.as_deref() == Some(platform.as_str())
            && crate::halt::voter_fields_hold(&path, &fields) == Ok(true)
        {
            return Ok(true);
        }
        self.shadow_mutation_gate("feeding the halt ceremony voter its platform chain id")?;
        self.journal.evidence(
            State::Verified,
            json!({"side_effect": "halt_voter_platform_feed", "voter_config": path, "platform_chain_id": platform,
                   "blockchain_id": self.target_blockchain_id}),
        )?;
        let changed = match crate::halt::write_voter_platform(&path, &platform) {
            Ok(c) => c,
            Err(e) => {
                self.abort(
                    "halt ceremony: could not write the platform chain id into the voter config",
                    json!({"voter_config": path, "error": e}),
                )?;
                return Ok(false);
            }
        };
        let vars = vec![
            ("voter_config".to_string(), path.display().to_string()),
            (
                "checkpoint_sha256".to_string(),
                self.checkpoint_sha256.clone().unwrap_or_default(),
            ),
            (
                "migration_genesis".to_string(),
                self.cfg
                    .upstream
                    .as_ref()
                    .zip(self.cut_height)
                    .map(|(up, h)| upstream::boot_paths(up, h).1.display().to_string())
                    .unwrap_or_default(),
            ),
            ("platform_chain_id".to_string(), platform.clone()),
            ("phase".to_string(), "platform".to_string()),
        ];
        let restart = match self.halt_restart_and_check(&vars)? {
            Ok(v) => v,
            Err(why) => {
                self.abort(
                    "halt ceremony: the voter did not restart with this node's platform chain id",
                    json!({"voter_config": path, "error": why}),
                )?;
                return Ok(false);
            }
        };
        // Running is not signing: the voter must now write its confirmation (P is past and the declaration final).
        let signed = match self.halt_await_voter_signature(&path, &platform)? {
            Ok(v) => v,
            Err(why) => {
                self.abort(
                    "halt ceremony: the voter runs but did not sign its confirmation",
                    json!({"voter_config": path, "error": why}),
                )?;
                return Ok(false);
            }
        };
        self.journal.evidence(
            State::Verified,
            json!({"halt_voter_platform_fed": platform, "voter_config": path, "changed": changed, "voter_restart": restart,
                   "voter_signed": signed}),
        )?;
        self.halt_voter_platform_fed = Some(platform);
        Ok(true)
    }

    /// The halt ceremony, after chain creation and before ignition: build the boot manifest the target accepts. The
    /// capture of H..P must be complete and start at this cut's block; a quorum of confirmations (file drop) must
    /// confirm THIS node's H, P, block ids and checkpoint; then `manifest_cmds` run in order (scan the contract votes,
    /// attach the source blocks and the pair, verify the manifest). Any failure stops here: past chain creation an abort
    /// halts, and ignition never starts. The verified result is journaled (`halt_manifest_built`, its sha256) BEFORE it
    /// replaces the boot manifest, then `halt_manifest_installed` carries it as the new `boot_manifest_sha256` (what the
    /// ignite preflight re-checks on a resumed run). Idempotent: a boot manifest that already is this journal's halt
    /// manifest is kept. Ok(false) after halting.
    fn halt_manifest_step(&mut self) -> Result<bool, String> {
        let Some(hc) = self.cfg.halt_ceremony.clone() else {
            return Ok(true);
        };
        let up = self
            .cfg
            .upstream
            .clone()
            .expect("validated: upstream section");
        let h = self.cut_height.expect("cut pinned");
        let p = hc.stop_height;
        let (manifest, genesis, chain_config) = upstream::boot_paths(&up, h);
        let current = verify::sha256_file(&manifest).map(|(h, _)| h).ok();
        if let Some(built) = self.halt_manifest_sha256.clone() {
            if current.as_deref() == Some(built.as_str()) {
                if self.boot_hashes.0.as_deref() != Some(built.as_str()) {
                    // Installed, but the installation record was lost (a crash between the rename and the record).
                    self.journal.evidence(State::Verified, json!({"halt_manifest_installed": {"path": manifest,
                        "previous_sha256": self.boot_hashes.0, "recovered": true}, "boot_manifest_sha256": built}))?;
                    self.boot_hashes.0 = Some(built);
                }
                return Ok(true);
            }
        }
        if hc.manifest_cmds.is_empty() {
            self.journal.evidence(State::Verified, json!({"halt_manifest": "no halt_ceremony.manifest_cmds: the boot \
                manifest carries no halt pair and the upstream restore gate will refuse it (rehearsal only)"}))?;
            return Ok(true);
        }
        let cut_block_id = self.cut_block_id.clone().unwrap_or_default();
        // 0. The source is still on the audited branch (or the new one was audited from the fork point).
        if !self.halt_branch_ok("before the manifest step")? {
            return Ok(false);
        }
        let audited_p = self
            .halt_branch
            .as_ref()
            .and_then(|b| b["p_block_id"].as_str().map(str::to_lowercase));
        // 1. The capture of H..P: complete, linked, H+1..P empty, H is this ceremony's cut block, and P is still the
        //    chain's block P (a capture stopped before P went irreversible may hold a block a micro-fork replaced).
        let capture = match crate::halt::check_capture(&hc.capture_dir, h, p) {
            Ok(r)
                if r.h_block_id.eq_ignore_ascii_case(&cut_block_id)
                    && audited_p.as_deref() != Some(r.p_block_id.as_str()) =>
            {
                self.abort(
                    "halt ceremony: the captured block P is not the block P of the audited branch (the capture, the \
                     audit and the confirmations must describe one branch)",
                    json!({"captured": r.p_block_id, "audited": audited_p}),
                )?;
                return Ok(false);
            }
            Ok(r) if r.h_block_id.eq_ignore_ascii_case(&cut_block_id) => r,
            Ok(r) => {
                self.abort(
                    "halt ceremony: the captured block H is not this ceremony's cut block",
                    json!({"captured": r.h_block_id, "cut_block_id": cut_block_id}),
                )?;
                return Ok(false);
            }
            Err(e) => {
                self.abort(
                    "halt ceremony: the header capture of H..P is not complete",
                    json!({"error": e, "capture_dir": hc.capture_dir,
                           "fix": "`pulse-cutover halt-capture` must run from before H until P is irreversible"}),
                )?;
                return Ok(false);
            }
        };
        match self.ops.source_block_id(p) {
            Ok((id, _)) if !id.eq_ignore_ascii_case(&capture.p_block_id) => {
                self.abort(
                    "halt ceremony: the captured block P is not the chain's block P (replaced by a micro-fork after \
                     the capture stopped)",
                    json!({"captured": capture.p_block_id, "chain": id,
                           "fix": "re-run `pulse-cutover halt-capture` (it keeps watching until P is irreversible)"}),
                )?;
                return Ok(false);
            }
            Ok(_) => {}
            Err(e) => {
                self.abort(
                    "halt ceremony: block P could not be re-read from the source to confirm the capture",
                    json!({"error": e, "p": p}),
                )?;
                return Ok(false);
            }
        }
        // The frozen schedule, from H's own header state: the keys every counted confirmation signature must recover to.
        let roster = match std::fs::read_to_string(crate::halt::state_path(&hc.capture_dir, h))
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).map_err(|e| e.to_string()))
            .and_then(|v| crate::halt::roster_from_header_state(&v))
        {
            Ok(r) if r.len() == hc.committee_size => r,
            Ok(r) => {
                self.abort(
                    "halt ceremony: halt_ceremony.committee_size is not the size of the frozen schedule at H",
                    json!({"committee_size": hc.committee_size, "schedule_at_h": r.keys().collect::<Vec<_>>()}),
                )?;
                return Ok(false);
            }
            Err(e) => {
                self.abort(
                    "halt ceremony: the frozen schedule cannot be read from H's captured header state",
                    json!({"error": e}),
                )?;
                return Ok(false);
            }
        };
        self.journal.evidence(
            State::Verified,
            json!({"halt_capture": {"h": h, "p": p, "pairs": capture.pairs,
                "h_block_id": capture.h_block_id, "p_block_id": capture.p_block_id}}),
        )?;
        // 2. A quorum of confirmations of THIS ceremony (file drop; a network coordinator is not implemented). Every
        //    expectation is this node's own: nothing is taken from the files.
        let platform = match self
            .target_blockchain_id
            .as_deref()
            .ok_or_else(|| "no blockchain id journaled".to_string())
            .and_then(crate::halt::platform_id_hex)
        {
            Ok(x) => x,
            Err(e) => {
                self.abort(
                    "halt ceremony: this node's own blockchain id is not usable as the platform chain id",
                    json!({"error": e, "blockchain_id": self.target_blockchain_id}),
                )?;
                return Ok(false);
            }
        };
        let (Some(declaration_digest), Some(checkpoint_sha256)) = (
            hc.declaration_digest.clone(),
            self.checkpoint_sha256.clone(),
        ) else {
            self.abort(
                "halt ceremony: the declaration digest (signed event) or this node's checkpoint sha256 is missing",
                json!({"declaration_digest": hc.declaration_digest, "checkpoint_sha256": self.checkpoint_sha256}),
            )?;
            return Ok(false);
        };
        let new_chain_id = match hc.successor_id_cmd.as_deref() {
            Some(_) => match self.halt_successor_id(&genesis)? {
                Ok(id) => Some(id),
                Err((cmd, e)) => {
                    self.abort(
                        "halt ceremony: halt_ceremony.successor_id_cmd failed",
                        json!({"cmd": cmd, "error": e}),
                    )?;
                    return Ok(false);
                }
            },
            None => None,
        };
        let expect = crate::halt::ConfirmationExpect {
            halt_height: Some(h),
            pause_height: Some(p),
            halt_block_id: Some(cut_block_id.clone()),
            pause_block_id: Some(capture.p_block_id.clone()),
            checkpoint_sha256: Some(checkpoint_sha256),
            declaration_digest: Some(declaration_digest),
            new_chain_id,
            platform_chain_id: Some(platform.clone()),
        };
        self.journal.evidence(
            State::Verified,
            json!({"halt_confirmation_expect": {"h": h, "p": p, "halt_block_id": expect.halt_block_id,
                "pause_block_id": expect.pause_block_id, "checkpoint_sha256": expect.checkpoint_sha256,
                "declaration_digest": expect.declaration_digest, "platform_chain_id": platform,
                "new_chain_id": expect.new_chain_id.clone().map(serde_json::Value::from).unwrap_or_else(|| json!(
                    "not checked here (halt_ceremony.successor_id_cmd unset): left to the verify command"))}}),
        )?;
        let source = crate::halt::ConfirmationSource::FileDrop(hc.confirmations_dir.clone());
        let deadline = self
            .ops
            .now_ms()
            .saturating_add(hc.confirmations_timeout_secs.saturating_mul(1000));
        let mut last_heartbeat = 0u64;
        let mut reported: std::collections::BTreeSet<String> = Default::default();
        let merged = loop {
            // The seal is maintained throughout: a nodeos restart clears the lock and the pause.
            self.hold_source_sealed("collecting confirmations")?;
            let collected = match source.read_all() {
                Ok((files, skipped)) => {
                    for name in skipped {
                        if reported.insert(format!("skipped:{name}")) && reported.len() <= 200 {
                            self.journal.evidence(State::Verified, json!({"halt_confirmation_skipped_name": name,
                                "note": "not read: the name starts with `.` or does not end in `.json`"}))?;
                        }
                    }
                    crate::halt::collect_confirmations(
                        &files,
                        hc.committee_size,
                        &expect,
                        Some(&roster),
                    )
                }
                Err(e) => crate::halt::Collected {
                    pending: vec![(hc.confirmations_dir.display().to_string(), e)],
                    ..Default::default()
                },
            };
            // Every ignored file or signature is journaled once (with its reason); it never counts and never vetoes.
            for i in &collected.ignored {
                if reported.insert(i.to_string()) && reported.len() <= 200 {
                    self.journal
                        .evidence(State::Verified, json!({"halt_confirmation_ignored": i}))?;
                }
            }
            if let Some(m) = collected.merged.clone().filter(|m| m.quorum) {
                break (m, collected);
            }
            let summary = collected.summary(hc.committee_size);
            let now = self.ops.now_ms();
            if now > deadline {
                let others = collected.other_platform_ids(&platform);
                let reason = if !others.is_empty() {
                    format!(
                        "halt ceremony: no quorum of confirmations before halt_ceremony.confirmations_timeout_secs; \
                         some confirm another platform chain id ({}) than this node's own blockchain id ({platform}): \
                         every host must create or join the SAME chain",
                        others.join(", ")
                    )
                } else {
                    "halt ceremony: no quorum of confirmations before halt_ceremony.confirmations_timeout_secs".into()
                };
                self.abort(
                    &reason,
                    json!({"confirmations": summary, "confirmations_dir": hc.confirmations_dir}),
                )?;
                return Ok(false);
            }
            if now.saturating_sub(last_heartbeat) >= 30_000 {
                self.journal.evidence(
                    State::Verified,
                    json!({"awaiting_halt_confirmations": summary}),
                )?;
                last_heartbeat = now;
            }
            self.stop_point()?;
            self.halt_wait(self.cfg.poll_ms.max(1))?;
        };
        let (merged, collected) = merged;
        let confirmation = up.work_dir.join(format!("halt-confirmation-{h}.json"));
        std::fs::write(
            &confirmation,
            serde_json::to_string_pretty(&merged.confirmation).expect("json") + "\n",
        )
        .map_err(|e| format!("write {}: {e}", confirmation.display()))?;
        self.journal.evidence(
            State::Verified,
            json!({"halt_confirmations": collected.summary(hc.committee_size), "confirmation": confirmation}),
        )?;
        // 3. The manifest commands, in order.
        let checkpoint = up.work_dir.join(format!("checkpoint-{h}.bin"));
        let manifest_out = up.work_dir.join(format!("boot-{h}.halt.manifest.json"));
        let _ = std::fs::remove_file(&manifest_out);
        let sidecar = upstream::find_file(
            &up.work_dir.join(format!("export-{h}")),
            "deferred-transactions.json",
        )
        .unwrap_or_default();
        let s = |x: &std::path::Path| x.display().to_string();
        let vars: Vec<(String, String)> = vec![
            (
                "checkpoint_manifest".into(),
                s(&upstream::manifest_json_path(&checkpoint)),
            ),
            ("checkpoint".into(), s(&checkpoint)),
            ("manifest_out".into(), s(&manifest_out)),
            ("genesis".into(), s(&genesis)),
            ("chain_config".into(), s(&chain_config)),
            (
                "block_h".into(),
                s(&crate::halt::block_path(&hc.capture_dir, h)),
            ),
            (
                "halt_state".into(),
                s(&crate::halt::state_path(&hc.capture_dir, h)),
            ),
            (
                "post_pairs".into(),
                crate::halt::post_pair_args(&hc.capture_dir, h, p),
            ),
            ("confirmation".into(), s(&confirmation)),
            (
                "fragment".into(),
                s(&up.work_dir.join(format!("halt-fragment-{h}.json"))),
            ),
            ("sidecar".into(), s(&sidecar)),
            ("h".into(), h.to_string()),
            ("p".into(), p.to_string()),
            ("source_rpc".into(), self.cfg.source.rpc_url.clone()),
            (
                "contract".into(),
                hc.ceremony_contract.clone().unwrap_or_default(),
            ),
            (
                "blockchain_id".into(),
                self.target_blockchain_id.clone().unwrap_or_default(),
            ),
            ("capture_dir".into(), s(&hc.capture_dir)),
            ("platform_chain_id".into(), platform.clone()),
            (
                "declaration".into(),
                s(&up.work_dir.join(format!("halt-declaration-{h}.json"))),
            ),
            ("decl_to".into(), h.saturating_sub(1).to_string()),
            ("singleton_block".into(), h.saturating_sub(1).to_string()),
        ];
        let mut vars = vars;
        if let Some(k) = hc.declaration_window_blocks {
            // K < H is checked at load; never wrapped or clamped here: a window reaching below block 1 halts.
            let Some(from) = h.checked_sub(k).filter(|f| *f >= 1) else {
                self.abort(
                    "halt ceremony: halt_ceremony.declaration_window_blocks reaches below block 1",
                    json!({"h": h, "declaration_window_blocks": k}),
                )?;
                return Ok(false);
            };
            vars.push(("decl_from".into(), from.to_string()));
            vars.push(("max_declaration_lag".into(), k.to_string()));
        }
        if let Some(j) = hc.confirmation_lag_blocks {
            vars.push(("max_confirmation_lag".into(), j.to_string()));
        }
        if let Some(v) = hc.schedule_version {
            vars.push(("schedule_version".into(), v.to_string()));
        }
        for (i, template) in hc.manifest_cmds.iter().enumerate() {
            let cmd = crate::ops::expand_placeholders(template, &vars);
            // Nothing is left for hand editing: a placeholder without a value stops here, before the command runs.
            let unfilled: Vec<String> = crate::halt::template_placeholders(&cmd)
                .into_iter()
                .filter(|p| crate::halt::MANIFEST_PLACEHOLDERS.contains(&p.as_str()))
                .collect();
            if !unfilled.is_empty() {
                self.abort(
                    "halt ceremony: a manifest command has placeholders without a value",
                    json!({"index": i, "cmd": cmd, "unfilled": unfilled}),
                )?;
                return Ok(false);
            }
            self.shadow_mutation_gate("building the halt ceremony boot manifest")?;
            self.journal.evidence(
                State::Verified,
                json!({"halt_manifest_cmd": {"index": i, "cmd": cmd}}),
            )?;
            // Long-running (the verify step restores the checkpoint): no hook deadline; the lock is re-asserted while it
            // runs (the voter holds the pause).
            match self.halt_cmd(&cmd, None, true)? {
                Ok(out) => self.journal.evidence(
                    State::Verified,
                    json!({"halt_manifest_cmd_ok": {"index": i,
                        "output_tail": out.chars().rev().take(400).collect::<String>().chars().rev().collect::<String>()}}),
                )?,
                Err(e) => {
                    self.abort(
                        &format!(
                            "halt ceremony: manifest command {} of {} failed: no boot manifest with the halt pair, no ignition",
                            i + 1,
                            hc.manifest_cmds.len()
                        ),
                        json!({"cmd": cmd, "error": e}),
                    )?;
                    return Ok(false);
                }
            }
        }
        // 4. The result binds this node's checkpoint; journaled, then installed over the boot manifest.
        let built = std::fs::read_to_string(&manifest_out)
            .map_err(|e| format!("read {}: {e}", manifest_out.display()))
            .and_then(|t| {
                serde_json::from_str::<serde_json::Value>(&t)
                    .map_err(|e| format!("{} is not JSON: {e}", manifest_out.display()))
            });
        let problem = match &built {
            Err(e) => Some(e.clone()),
            Ok(v) if !v.is_object() => Some("not a JSON object".into()),
            Ok(v) if crate::secrets::has_private_key(v) => {
                Some("it contains something that looks like a private key".into())
            }
            Ok(v) => match v.get("checkpoint_sha256").and_then(|c| c.as_str()) {
                Some(c)
                    if self
                        .checkpoint_sha256
                        .as_deref()
                        .is_some_and(|own| own.eq_ignore_ascii_case(c)) =>
                {
                    None
                }
                other => Some(format!(
                    "its checkpoint_sha256 {other:?} is not this node's own {:?}",
                    self.checkpoint_sha256
                )),
            },
        };
        if let Some(problem) = problem {
            self.abort(
                "halt ceremony: the manifest the commands built is not usable",
                json!({"manifest_out": manifest_out, "problem": problem}),
            )?;
            return Ok(false);
        }
        let (sha, _) = verify::sha256_file(&manifest_out)?;
        self.journal.evidence(
            State::Verified,
            json!({"halt_manifest_built": {"sha256": sha, "path": manifest_out}}),
        )?;
        self.halt_manifest_sha256 = Some(sha.clone());
        let mut tmp = manifest.as_os_str().to_owned();
        tmp.push(".halt.tmp");
        let tmp = std::path::PathBuf::from(tmp);
        std::fs::copy(&manifest_out, &tmp)
            .and_then(|_| std::fs::rename(&tmp, &manifest))
            .map_err(|e| {
                format!(
                    "install {} as {}: {e}",
                    manifest_out.display(),
                    manifest.display()
                )
            })?;
        let installed = verify::sha256_file(&manifest).map(|(h, _)| h).ok();
        if installed.as_deref() != Some(sha.as_str()) {
            self.abort(
                "halt ceremony: the installed boot manifest does not hash to the one built",
                json!({"manifest": manifest, "sha256": installed, "built": sha}),
            )?;
            return Ok(false);
        }
        self.journal.evidence(
            State::Verified,
            json!({"halt_manifest_installed": {"path": manifest, "previous_sha256": self.boot_hashes.0},
                   "boot_manifest_sha256": sha}),
        )?;
        self.boot_hashes.0 = Some(sha);
        Ok(true)
    }

    /// Upstream backend, after the fleet gate and BEFORE `ignite_started`: create the target chain
    /// on Metal (once: its id is journaled the moment it is known), bind the placeholders and
    /// install the chain config. Ok(false) after aborting (pre-ignition).
    fn upstream_create_chain(&mut self) -> Result<bool, String> {
        let up = self
            .cfg
            .upstream
            .clone()
            .expect("validated: upstream section");
        let h = self.cut_height.expect("cut pinned");
        let (manifest, genesis, chain_config) = upstream::boot_paths(&up, h);
        if let Some(bid) = self.target_blockchain_id.clone() {
            self.journal.evidence(State::Verified, json!({"create_chain": "reused (journaled by a previous run)", "blockchain_id": bid}))?;
        } else if self.create_chain_started {
            // Past the point of no return (abort() halts): never create a second chain.
            self.abort(
                "create_chain_cmd was started by a previous run but no blockchain id was journaled: a chain may \
                 exist on Metal. Refusing to create a second one",
                json!({"fix": "find the chain on the P-Chain (by its genesis hash); retire it or journal its id by hand, then start a new ceremony"}),
            )?;
            return Ok(false);
        } else {
            // Last pre-boundary check: a signed abort (or an unreachable relay) stops here, while
            // resuming the source is still safe.
            if !self.require_no_abort("chain creation")? {
                return Ok(false);
            }
            // rc.29: the old chain must still be sealed at the cut at the creation boundary itself (the fleet gate and
            // the authorization wait before it can take minutes).
            if let Some(why) = self.source_sealed_problem()? {
                self.abort(
                    &format!("refusing to create the target: {why}"),
                    json!({"head_at_pause": self.head_at_pause}),
                )?;
                return Ok(false);
            }
            let cmd = self
                .cfg
                .target
                .create_chain_cmd
                .clone()
                .expect("validated: ignite configured");
            let cmd = crate::ops::expand_placeholders(
                &cmd,
                &[
                    ("genesis".into(), genesis.display().to_string()),
                    (
                        "genesis_sha256".into(),
                        self.boot_hashes.1.clone().unwrap_or_default(),
                    ),
                    ("chain_config".into(), chain_config.display().to_string()),
                    ("manifest".into(), manifest.display().to_string()),
                    (
                        "checkpoint".into(),
                        up.work_dir
                            .join(format!("checkpoint-{h}.bin"))
                            .display()
                            .to_string(),
                    ),
                    ("cut_height".into(), h.to_string()),
                ],
            );
            // Intent FIRST, and it is the point of no return: from here every outcome (failure, an
            // answer without an id, a lost answer, a crash) halts for an operator decision.
            self.journal.evidence(State::Verified, json!({"side_effect": "create_chain", "cmd": cmd,
                "point_of_no_return": "chain creation may activate a target; any outcome from here halts instead of resuming the source"}))?;
            self.create_chain_started = true;
            // The halt ceremony keeps the seal while the chain is created (never cut short: creation may be under way).
            let out = if self.halt_froze() {
                self.halt_cmd(&cmd, self.hook_timeout_ms(), false)?
            } else {
                self.hook(&cmd)
            };
            let out = match out {
                Ok(o) => o,
                Err(e) => {
                    self.abort("create_chain_cmd failed after it started", json!({"error": e,
                        "note": "the chain may nevertheless exist on Metal (and start on validators tracking its subnet): operator decision"}))?;
                    return Ok(false);
                }
            };
            let (bid, subnet) = match upstream::parse_create_chain_output(&out) {
                Ok(v) => v,
                Err(e) => {
                    self.abort(
                        "create_chain_cmd output has no blockchain id",
                        json!({"error": e, "output": out}),
                    )?;
                    return Ok(false);
                }
            };
            self.journal.evidence(
                State::Verified,
                json!({"target_blockchain_id": bid, "target_subnet_id": subnet,
                "create_chain_output": out}),
            )?;
            self.target_blockchain_id = Some(bid);
            self.target_subnet_id = subnet;
        }
        self.bind_target_vars();
        let bid = self.target_blockchain_id.clone().expect("set above");
        if let Some(dir) = self.cfg.target.chain_config_dir.clone() {
            let dest = dir.join(&bid).join("config.json");
            // The chain config may hold this node's signing key: installed 0600 from creation, into
            // a directory nobody else can write (a fresh per-chain dir is created 0700).
            let installed = std::fs::read(&chain_config)
                .map_err(|e| format!("read {}: {e}", chain_config.display()))
                .and_then(|bytes| {
                    let private = serde_json::from_slice::<serde_json::Value>(&bytes)
                        .map(|v| crate::secrets::has_private_key(&v))
                        .unwrap_or(true);
                    let parent = dest.parent().expect("has parent");
                    let mut b = std::fs::DirBuilder::new();
                    b.recursive(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::DirBuilderExt;
                        if private {
                            b.mode(0o700);
                        }
                    }
                    b.create(parent)
                        .map_err(|e| format!("create {}: {e}", parent.display()))?;
                    crate::secrets::write_file(&dest, &bytes, private)
                })
                .and_then(|_| verify::sha256_file(&dest).map(|(h, _)| h));
            match installed {
                Ok(h) if Some(&h) == self.boot_hashes.2.as_ref() => {
                    self.journal.evidence(
                        State::Verified,
                        json!({"chain_config_installed": dest.display().to_string(), "sha256": h}),
                    )?;
                    if let Err(e) = self.install_protocol_schedule(&dir, &bid)? {
                        self.abort(
                            "could not install the protocol upgrade schedule for the target",
                            e,
                        )?;
                        return Ok(false);
                    }
                }
                other => {
                    self.abort(
                        "could not install the chain config for the target",
                        json!({
                        "dest": dest.display().to_string(), "result": format!("{other:?}")}),
                    )?;
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// rc.23 `pulse-cutover join --event <id>`: a producer that is STRANDED or ABORTED while a quorum of
    /// the event's roster went LIVE on target chain X tracks and ignites X (no chain creation) and goes
    /// through post_ignite / LIVE like any producer. Refused unless: the upstream backend in producer
    /// mode, this event, this node reached VERIFIED with the same snapshot hash, fingerprints and
    /// migration genesis the LIVE quorum reports, its boot artifacts are unchanged, and its source did
    /// not produce past its journaled pause head nor carry any transaction after H. Everything checked
    /// is journaled; from the `join` record on, a failure HALTS (never resumes the old chain).
    pub fn join(&mut self, event_id: &str) -> Result<State, String> {
        self.join_with(event_id, false)
    }

    /// `join`, optionally re-verifying first (rc.25 F5, `join --reverify`): a producer whose own verification failed
    /// or never finished (no VERIFIED evidence) re-runs the upstream verification on its journaled cut snapshot, and
    /// joins only if the result (snapshot sha256, state fingerprints, migration genesis — all three required) equals
    /// the LIVE quorum's. A failed re-verification changes nothing on either chain.
    pub fn join_with(&mut self, event_id: &str, reverify: bool) -> Result<State, String> {
        self.ensure_legacy_takeover("join")?;
        self.check_shadow_binding()?;
        self.check_halt_binding()?;
        self.check_mainnet_binding()?;
        if self.shadow_refused {
            return Err(format!("refusing to join: this SHADOW journal recorded an identity refusal (the source may be a \
                real node); a new shadow starts on a fresh journal. Journal: {}", self.journal.path().display()));
        }
        self.cfg.ensure_ceremony_profile()?;
        if self.cfg.halt_ceremony.is_some() {
            return Err("refusing to join: `join` is not supported with [halt_ceremony] (a joining node would need its \
                own voter feeds and boot manifest with the halt pair). Nothing was changed."
                .into());
        }
        let co = self
            .cfg
            .coordination
            .clone()
            .ok_or("join needs the event's [coordination] config (the one `await` derived)")?;
        if co.event_id.as_deref() != Some(event_id) {
            return Err(format!(
                "this config is for event {:?}, not {event_id}",
                co.event_id
            ));
        }
        if self.cfg.ceremony.import_backend != ImportBackend::Upstream
            || self.cfg.ceremony.mode != Mode::Producer
            || !self
                .cfg
                .upstream
                .as_ref()
                .is_some_and(|u| u.ignite_configured(&self.cfg.target))
        {
            return Err(
                "join supports producer mode on the upstream backend with ignition configured \
                        (upstream.genesis_base + target.create_chain_cmd)"
                    .into(),
            );
        }
        if self.rollback_pending {
            return Err("an operator rollback is pending on this journal: finish it first".into());
        }
        if self.joining {
            // A join was committed (its `join` record is journaled) and the process died: finish it
            // instead of refusing (review #5). Its checks passed when it committed.
            return self.resume_join(event_id);
        }
        if !matches!(self.state, State::Stranded | State::Aborted) {
            return Err(format!("join is for a STRANDED or ABORTED ceremony; this journal is {} (HALTED: use unhalt)", self.state));
        }
        // rc.26 review M1: the mainnet refusal of rehearsal configs runs at load (configured chain_id) and at ARM; a
        // config edited after ARM must not bring one into a join either. The journal knows the source chain.
        if self.cfg.mainnet_refusals_apply(self.chain_id.as_deref())
            && (self.cfg.ceremony.rehearsal || !self.cfg.rehearsal_overrides().is_empty())
        {
            return Err("join refused: this journal's source is XPR MAINNET and the config is a rehearsal or carries rehearsal \
                        overrides: refused for mainnet. Nothing was changed.".into());
        }
        if self.reached_ignited || self.target_blockchain_id.is_some() {
            return Err("this node already started its own ignition or chain creation: not a join (operator decision)".into());
        }
        let verified = self.sha256.is_some()
            && self.boot_hashes.0.is_some()
            && self.boot_hashes.1.is_some()
            && self.boot_hashes.2.is_some();
        // rc.27 review (review #3): a VERIFIED journal from an agent before rc.27 carries no protocol schedule hash, so it
        // cannot prove the same schedule as the LIVE quorum: it must re-verify (which records one) before joining.
        let legacy = verified
            && crate::beacon::journal_summary(&self.cfg.journal_path)["evidence"]
                ["protocol_schedule_hash"]
                .is_null();
        if legacy && !reverify {
            return Err("join refused: this ceremony VERIFIED with an agent before rc.27 (no protocol upgrade schedule hash \
                        journaled), so it cannot prove the LIVE quorum's schedule: run `join --reverify`".into());
        }
        let verified = verified && !legacy;
        let (mut ours_override, mut reverified) = (None, None);
        if verified && reverify {
            // rc.25 review #3: a re-verification rewrites the boot artifacts in place; on a node that verified they
            // are what its VERIFIED record binds. Same snapshot, same result: a plain join is the path.
            return Err("join --reverify is for a ceremony WITHOUT VERIFIED evidence; this one verified: use `join` without \
                        --reverify (its artifacts are checked against the LIVE quorum's)".into());
        }
        if !verified {
            if !reverify {
                return Err("this ceremony never reached VERIFIED (no snapshot hash / boot artifacts journaled): nothing to join with. \
                            If it took the cut snapshot (SNAPSHOTTED), `join --reverify` re-runs the verification on it first".into());
            }
            let (ours, record) = self.join_reverify()?;
            ours_override = Some(ours);
            reverified = Some(record);
        }
        // Until the `reverified` record is journaled (only after the LIVE quorum accepts the evidence), a refusal
        // leaves the journal as it was: the in-memory evidence is dropped again (rc.25 review #3).
        let forget = |m: &mut Self, e: String| -> String {
            if reverified.is_some() {
                m.sha256 = None;
                m.boot_hashes = (None, None, None);
            }
            e
        };
        let (Some(h), Some(cut_id), Some(sha)) = (
            self.cut_height,
            self.cut_block_id.clone(),
            self.sha256.clone(),
        ) else {
            return Err("this ceremony never reached VERIFIED (no cut / snapshot hash journaled): nothing to join with".into());
        };
        if self.boot_hashes.0.is_none()
            || self.boot_hashes.1.is_none()
            || self.boot_hashes.2.is_none()
        {
            return Err(forget(
                self,
                "no boot artifacts journaled at VERIFIED: nothing to join with".into(),
            ));
        }
        // 0. Writes frozen again (review #4): an ABORTED ceremony's on_abort reopened them on the old chain.
        //    on_freeze is re-run (it must be idempotent, like every hook) before any other join step;
        //    without it a join from ABORTED is refused. A STRANDED ceremony never reopened them.
        let refrozen = self.state == State::Aborted;
        if refrozen {
            let Some(hook) = self.cfg.hooks.on_freeze.clone() else {
                return Err(forget(self, "join refused: this ceremony ABORTED (on_abort reopened writes) and has no hooks.on_freeze to close \
                            them again first. Nothing was changed on either chain.".into()));
            };
            // r30 round 9 (review R9-3): a new journal segment BEFORE the join's first side effect, so the earlier
            // segment's completed rollback can never cover this freeze (or a pause the join makes).
            self.start_segment("join")?;
            match self.freeze_writes(&hook) {
                Ok(o) => self.journal.evidence(
                    self.state,
                    json!({"join_refreeze": o, "note": "writes frozen again before the join"}),
                )?,
                Err(e) => {
                    self.journal
                        .evidence(self.state, json!({"join_refreeze_error": e}))?;
                    let e = forget(
                        self,
                        format!("join refused: re-running on_freeze to close writes failed: {e}"),
                    );
                    return Err(self.join_refused_after_refreeze(e)?);
                }
            }
        }
        let (bid, sid, members, info, paused_head, paused, ours) =
            match self.join_checks(&co, h, ours_override) {
                Ok(x) => x,
                Err(e) if refrozen => {
                    let e = forget(self, e);
                    return Err(self.join_refused_after_refreeze(e)?);
                }
                Err(e) => return Err(forget(self, e)),
            };
        if let Some(record) = reverified {
            self.journal.evidence(self.state, record)?;
        }
        // 4. Commit to the join (point of no return), then continue as a producer that verified. The segment starts
        // before the commit and before any pause the join makes (r30 round 9).
        self.start_segment("join")?;
        let from = self.state;
        self.journal.evidence(self.state, json!({"join": {"event_id": event_id, "blockchain_id": bid, "subnet_id": sid,
            "live_members": members, "source_head": info.head_block_num, "head_at_pause": paused_head,
            "burnoff_transactions": 0, "source_paused": paused, "evidence": ours}}))?;
        if !paused {
            self.src_pause()?;
            self.journal
                .evidence(self.state, json!({"join_paused_source": true}))?;
        }
        self.journal.evidence(
            self.state,
            json!({"side_effect": "join",
            "point_of_no_return": "joining an existing target chain: any failure from here halts"}),
        )?;
        self.joining = true;
        self.create_chain_started = true;
        self.journal.evidence(
            self.state,
            json!({"target_blockchain_id": bid, "target_subnet_id": sid}),
        )?;
        self.target_blockchain_id = Some(bid);
        self.target_subnet_id = sid;
        let _ = (sha, cut_id);
        self.join_to_verified(event_id, from)?;
        self.bind_target_vars();
        self.resumed = true;
        self.run()
    }

    /// `join --reverify` (rc.25 F5): the upstream verification again, on this node's journaled cut snapshot (only for a
    /// ceremony without VERIFIED evidence). Ok = the fleet evidence it produced (every field present) and the
    /// `reverified` record the caller journals once the LIVE quorum's evidence matches; Err = refused, nothing changed
    /// on either chain (only this node's verification work files were rewritten; no record binds them).
    fn join_reverify(&mut self) -> Result<(serde_json::Value, serde_json::Value), String> {
        if self.cut_height.is_none() || self.cut_block_id.is_none() {
            return Err("join --reverify: this ceremony never took the cut (no cut height / block id journaled): nothing to verify".into());
        }
        // Cheap first (rc.25 review #4): a source that produced past its pause head can never join; say so before
        // minutes of pipeline (and, from ABORTED, before writes are frozen again).
        if let (Some(paused), Ok(info)) = (self.head_at_pause, self.ops.source_info()) {
            if info.head_block_num > paused {
                return Err(format!("join refused: the source produced {} block(s) past the journaled pause head {paused} (head now {}): \
                    this node's old chain continued after H. Operator decision. Nothing was changed.", info.head_block_num - paused, info.head_block_num));
            }
        }
        match self.snapshot_file.as_deref() {
            Some(f) if std::path::Path::new(f).is_file() => {}
            Some(f) => return Err(format!("join --reverify: the journaled cut snapshot {f} is gone: nothing to verify")),
            None => return Err("join --reverify: no cut snapshot journaled (the ceremony stopped before SNAPSHOTTED)".into()),
        }
        self.journal.evidence(self.state, json!({"reverify_started": {"snapshot_file": self.snapshot_file, "cut_height": self.cut_height}}))?;
        let v = match self.upstream_verify(self.state)? {
            Ok(v) => v,
            Err((reason, detail)) => {
                self.journal.evidence(
                    self.state,
                    json!({"reverify_failed": {"reason": reason, "detail": detail}}),
                )?;
                self.boot_hashes = (None, None, None);
                return Err(format!("join refused: re-verification failed: {reason} ({detail}). Nothing was changed on either chain \
                                    (only this node's verification work files were rewritten)."));
            }
        };
        // rc.26 F7 (fleet run d1): on PulseVM v1.0.0 every node's VERIFIED needs the rehearsal compare allowlist (#109),
        // so refusing it outright left a rehearsal with no route onto the LIVE chain. In a REHEARSAL ceremony it is
        // accepted when the LIVE quorum verified under the SAME set (compare_allowed_digest is part of the evidence the
        // join compares); outside one it refuses, and `join_with` refuses rehearsal configs on a mainnet journal.
        let allowed = json!(v.outcome.compare_allowed_mismatch);
        if !v.outcome.compare_allowed_mismatch.is_empty() && !self.cfg.ceremony.rehearsal {
            self.journal.evidence(self.state, json!({"reverify_failed": {"reason": "table compare mismatch allowed by a rehearsal override",
                "allowed": allowed}}))?;
            self.boot_hashes = (None, None, None);
            return Err("join refused: the re-verification's table compare only passed under a rehearsal override \
                        (compare_allowed_mismatch) and this is not a rehearsal ceremony: not a verification to join with".into());
        }
        let mut ours = v.fleet_evidence();
        if let Some(dg) = crate::beacon::compare_allowed_digest(&allowed) {
            ours["compare_allowed_digest"] = json!(dg);
        }
        if [
            "snapshot_sha256",
            "fingerprints_digest",
            "boot_genesis_sha256",
        ]
        .iter()
        .any(|k| ours[*k].is_null())
        {
            self.journal.evidence(
                self.state,
                json!({"reverify_failed": {"reason": "incomplete evidence", "evidence": ours}}),
            )?;
            self.boot_hashes = (None, None, None);
            return Err(format!("join refused: the re-verification did not produce all of snapshot sha256, state fingerprints and \
                                migration genesis ({ours}): the LIVE quorum's state cannot be matched. Nothing was changed on either chain."));
        }
        self.sha256 = Some(v.sha256.clone());
        // Journaled by the caller only once the LIVE quorum's evidence matched (review #3).
        let record = json!({"reverified": true, "evidence": ours, "compare_allowed_mismatch": allowed,
            "protocol_schedule_hash": v.protocol.hash, "protocol_upgrades": v.protocol.to_json()["protocol_upgrades"],
            "rehearsal_overrides": self.cfg.rehearsal_overrides(),
            "sha256": v.sha256, "size_bytes": v.file_size, "cut_height": v.cut_height, "cut_block_id": v.cut_block_id, "chain_id": v.chain_id,
            "fingerprints": v.outcome.state_root.as_ref().map(|r| json!({"upstream_state_root": r})), "state_root": v.outcome.state_root,
            "table_compare": v.table_compare, "boot": v.boot, "boot_manifest_sha256": v.boot_hashes.0,
            "boot_genesis_sha256": v.boot_hashes.1, "boot_chain_config_sha256": v.boot_hashes.2,
            "checkpoint_sha256": v.outcome.checkpoint_sha256, "verify_wall_ms": self.ops.now_ms().saturating_sub(v.started)});
        Ok((ours, record))
    }

    /// Steps 1-3 of a join: unchanged boot artifacts, a unique LIVE quorum with our evidence, a source
    /// that did not move on after H. Changes nothing.
    #[allow(clippy::type_complexity)]
    fn join_checks(
        &mut self,
        co: &crate::config::Coordination,
        h: u64,
        ours_override: Option<serde_json::Value>,
    ) -> Result<
        (
            String,
            Option<String>,
            Vec<String>,
            crate::ops::ChainInfo,
            u64,
            bool,
            serde_json::Value,
        ),
        String,
    > {
        let up = self.cfg.upstream.clone().expect("checked");
        let (manifest, genesis, chain_config) = upstream::boot_paths(&up, h);
        for (what, path, want) in [
            ("boot manifest", &manifest, &self.boot_hashes.0),
            ("migration genesis", &genesis, &self.boot_hashes.1),
            ("chain config", &chain_config, &self.boot_hashes.2),
        ] {
            let got = verify::sha256_file(path).map(|(x, _)| x).ok();
            if got.as_deref() != want.as_deref() {
                return Err(format!(
                    "join refused: the {what} ({}) changed since VERIFIED",
                    path.display()
                ));
            }
        }
        let ours = ours_override.unwrap_or_else(|| {
            crate::beacon::journal_summary(&self.cfg.journal_path)["evidence"].clone()
        });
        // Review LOW-1: the comparison only checks keys WE have; every one of the three that bind the state must be ours.
        if let Some(k) = [
            "snapshot_sha256",
            "fingerprints_digest",
            "boot_genesis_sha256",
            "protocol_schedule_hash",
        ]
        .into_iter()
        .find(|k| ours[*k].is_null())
        {
            return Err(format!("join refused: this node's verified evidence lacks {k}: the LIVE quorum's state cannot be matched"));
        }
        let status = self.fleet_status();
        let (bid, sid, members) = crate::fleet::join_view(status.as_ref(), co, &ours)
            .map_err(|e| format!("join refused: {e}"))?;
        // rc.33: a pinned new chain_id: a LIVE member that reports its target with another id is not the agreed chain.
        if let Some(pin) = &self.cfg.ceremony.target_chain_id {
            let other: Vec<String> = status
                .as_ref()
                .and_then(|d| d["networks"].as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter(|n| n["id"].as_str() == Some(co.network.as_str()))
                .flat_map(|n| n["producers"].as_array().cloned().unwrap_or_default())
                .filter(|p| {
                    p["name"]
                        .as_str()
                        .is_some_and(|x| members.iter().any(|m| m == x))
                })
                .flat_map(|p| {
                    p["beacons"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|b| b["report"].clone())
                        .chain(std::iter::once(p["report"].clone()))
                        .collect::<Vec<_>>()
                })
                .filter_map(|r| {
                    r["ceremony"]["target"]["chain_id"]
                        .as_str()
                        .map(String::from)
                })
                .filter(|c| !c.eq_ignore_ascii_case(pin))
                .collect();
            if !other.is_empty() {
                return Err(format!(
                    "join refused: the LIVE quorum reports target chain_id {} but the signed event pins {pin}",
                    other[0]
                ));
            }
        }
        let info = self
            .ops
            .source_info()
            .map_err(|e| format!("join refused: cannot read the source chain: {e}"))?;
        let paused_head = self.head_at_pause.ok_or(
            "join refused: no journaled pause head (the source was never paused at the cut)",
        )?;
        if info.head_block_num > paused_head {
            return Err(format!(
                "join refused: the source produced {} block(s) past the journaled pause head {paused_head} (head now {}): this node's \
                 old chain continued after H (it may carry writes the new chain does not have). Operator decision.",
                info.head_block_num - paused_head, info.head_block_num));
        }
        let mut txs = 0u64;
        for n in (h + 1)..=info.head_block_num {
            match self.ops.source_block_tx_count(n) {
                Ok(c) => txs += c,
                Err(e) => {
                    return Err(format!(
                        "join refused: the burn-off audit cannot read block {n}: {e}"
                    ))
                }
            }
        }
        if txs > 0 {
            return Err(format!(
                "join refused: {txs} transaction(s) on the source after H {h}"
            ));
        }
        let paused = self
            .read_paused()
            .map_err(|e| format!("join refused: producer API: {e}"))?;
        Ok((bid, sid, members, info, paused_head, paused, ours))
    }

    /// A join from ABORTED that re-ran on_freeze and was then refused (re-check #3): writes are now FROZEN on
    /// the old chain. Journaled as an incomplete rollback whose on_abort must run again, so `pulse-cutover
    /// rollback` reopens them; the message says so.
    fn join_refused_after_refreeze(&mut self, why: String) -> Result<String, String> {
        self.journal.evidence(
            self.state,
            json!({"join_refused_after_refreeze": why, "writes_frozen": true}),
        )?;
        self.journal.evidence(self.state, json!({"rollback_incomplete": [
            "a refused join froze writes on the old chain again (on_freeze): `pulse-cutover rollback` reopens them (re-runs on_abort)"],
            "rollback_complete": false}))?;
        Ok(format!(
            "{why}\nWrites are now FROZEN on the old chain (the join re-ran on_freeze before its checks); the source \
             producer was not touched. Either fix the cause and run `pulse-cutover join --config <file> --event <id>` \
             again, or reopen writes on the old chain with `pulse-cutover rollback --config <file>` (it re-runs on_abort)."))
    }

    /// r30 round 9 (review R9-1/R9-3): start a new journal segment (idempotent within a run), journaled before the
    /// re-entry's first side effect. Undo bookkeeping restarts: earlier rollback steps, a completed rollback and a
    /// strand intent belong to the earlier segment; writes it froze and never reopened stay ours to reopen.
    fn start_segment(&mut self, by: &str) -> Result<(), String> {
        if self.segment_started {
            return Ok(());
        }
        let next = self.segment + 1;
        self.journal.evidence(self.state, json!({"segment_start": next, "by": by,
            "note": "a new journal segment: undo bookkeeping (rollback steps, rollback_done, strand intent) restarts here"}))?;
        let reopened = self.step_done("on_abort");
        self.writes_closed_by_us = self.writes_closed_by_us && !reopened;
        self.rollback_steps_done.clear();
        self.aborted_rollback_complete = false;
        self.strand_intent = false;
        self.segment = next;
        self.segment_started = true;
        Ok(())
    }

    /// The VERIFIED transition a join continues from (carrying the verified evidence forward).
    fn join_to_verified(&mut self, event_id: &str, from: State) -> Result<(), String> {
        self.state = State::Verified;
        self.journal.transition(State::Verified, json!({"joined": true, "joined_from": from.as_str(), "event_id": event_id,
            "sha256": self.sha256, "cut_height": self.cut_height, "cut_block_id": self.cut_block_id, "chain_id": self.chain_id,
            "boot_manifest_sha256": self.boot_hashes.0, "boot_genesis_sha256": self.boot_hashes.1,
            "boot_chain_config_sha256": self.boot_hashes.2}))
    }

    /// Finish a join whose `join` record is journaled (crash-resume). If the process died before the
    /// target chain's id was journaled, the id is read again from the fleet (the same LIVE-quorum rule);
    /// then the VERIFIED transition (if missing) and the run continue. Never resumes the old chain.
    fn resume_join(&mut self, event_id: &str) -> Result<State, String> {
        self.journal.evidence(
            self.state,
            json!({"join_resumed": true, "state": self.state.as_str()}),
        )?;
        if self.target_blockchain_id.is_none() {
            // The `join` record (journaled before the point of no return) names the chain: use it (re-check #3).
            if let Some((bid, sid)) = journaled_join_ids(self.journal.path()) {
                self.journal.evidence(
                    self.state,
                    json!({"join_resumed_ids_from": "the journaled join record"}),
                )?;
                self.journal.evidence(
                    self.state,
                    json!({"target_blockchain_id": bid, "target_subnet_id": sid}),
                )?;
                self.target_blockchain_id = Some(bid);
                self.target_subnet_id = sid;
            }
        }
        if self.target_blockchain_id.is_none() {
            let co = self.cfg.coordination.clone().expect("checked by join");
            let ours = crate::beacon::journal_summary(&self.cfg.journal_path)["evidence"].clone();
            let status = self.fleet_status();
            let (bid, sid, members) = crate::fleet::join_view(status.as_ref(), &co, &ours)
                .map_err(|e| format!("join resume: the target chain id was not journaled and cannot be re-read from the fleet ({e}); \
                                      this ceremony is past its join (it will not resume the old chain): retry when the relay shows the LIVE quorum"))?;
            self.journal
                .evidence(self.state, json!({"join_resumed_ids_from": members}))?;
            self.journal.evidence(
                self.state,
                json!({"target_blockchain_id": bid, "target_subnet_id": sid}),
            )?;
            self.target_blockchain_id = Some(bid);
            self.target_subnet_id = sid;
        }
        if matches!(self.state, State::Stranded | State::Aborted) {
            let from = self.state;
            self.join_to_verified(event_id, from)?;
        }
        self.bind_target_vars();
        self.resumed = true;
        self.run()
    }

    /// VERIFIED: ignite the target and wait for it to present the source
    /// chain at the cut height.
    fn step_verified(&mut self) -> Result<(), String> {
        let upstream_backend = self.cfg.ceremony.import_backend == ImportBackend::Upstream;
        // rc.32 (fleet run r3b): before chain creation the source must stay paused and locked (re-paused and re-locked
        // after a restart; the sealed-at-the-cut refusals below still decide whether the cut can go on).
        if !self.create_chain_started && !self.reached_ignited {
            self.hold_source_sealed("VERIFIED")?;
        }
        // SHADOW: re-prove the identity right before chain creation / ignition (and on every resume or join that comes
        // through here). Only this run's positive proof lets a shadow past the mainnet ignite refusal.
        self.shadow_verified = false;
        if self.cfg.is_shadow() {
            let problems = crate::shadow::identity_problems(self.cfg, self.ops);
            if !problems.is_empty() {
                // shadow_refuse() halts instead when chain creation or ignition already started.
                self.shadow_refuse(
                    "SHADOW identity not verified before chain creation / ignition",
                    json!({"problems": problems}),
                )?;
                return Ok(());
            }
            self.shadow_verified = true;
            self.shadow_proven = true;
            self.journal.evidence(
                self.state,
                json!({"shadow_identity": "verified before chain creation / ignition"}),
            )?;
        }
        if upstream_backend && !self.upstream_ignite_preflight()? {
            return Ok(()); // aborted inside, with evidence
        }
        // The halt ceremony: this node's voter signs only this node's own checkpoint and genesis.
        if !self.halt_feed_voter()? {
            return Ok(()); // aborted inside, with evidence
        }
        if !upstream_backend {
            // The mainnet gaps are PulseVM's, whatever imported the state: the fork backend
            // gets the same hard XPR-mainnet refusal as the upstream one.
            let pending = upstream::ignite_pending_reasons();
            if self
                .chain_id
                .as_deref()
                .is_some_and(crate::config::is_xpr_mainnet)
                && !pending.is_empty()
                && self.cfg.is_shadow()
                && self.shadow_verified
            {
                self.journal
                    .evidence(self.state, json!({"shadow_ignite_pending": pending}))?;
            } else if self
                .chain_id
                .as_deref()
                .is_some_and(crate::config::is_xpr_mainnet)
                && !pending.is_empty()
            {
                self.abort("ignite refused for XPR MAINNET (fork backend): a mainnet cutover still has unsolved prerequisites",
                    json!({"remaining": pending}))?;
                return Ok(());
            }
        }
        if let Some(why) = self.source_sealed_problem()? {
            self.abort(
                &format!("refusing to create or ignite the target: {why}"),
                json!({"head_at_pause": self.head_at_pause}),
            )?;
            return Ok(());
        }
        if !self.joining && !self.fleet_gate()? {
            return Ok(()); // aborted inside, with evidence
        }
        if upstream_backend && !self.upstream_create_chain()? {
            return Ok(()); // aborted inside, with evidence
        }
        // The halt ceremony: the boot manifest must carry the halt pair before the target may start (it refuses to boot
        // without it). After chain creation: a failure halts, and ignition never starts.
        // The voters can sign only once they know the chain's platform id: this node's own, never a peer's.
        if !self.joining && !self.halt_feed_voter_platform()? {
            return Ok(()); // halted inside, with evidence
        }
        if !self.joining && !self.halt_manifest_step()? {
            return Ok(()); // halted inside, with evidence
        }
        // Positive authorization right before ignition (fork backend: still pre-boundary, an abort
        // resumes the source; upstream: after chain creation, an abort here halts).
        // A join tracks a chain a quorum already runs LIVE: an abort is not honoured after ignition, and
        // the join checked the fleet itself.
        if !self.joining && !self.require_no_abort("ignition")? {
            return Ok(());
        }
        if let Some(why) = self.source_sealed_problem()? {
            self.abort(
                &format!("refusing to ignite the target: {why}"),
                json!({"head_at_pause": self.head_at_pause}),
            )?;
            return Ok(());
        }
        if !upstream_backend {
            // rc.29: the fork backend's target imports whatever sits at staged_path when it ignites: re-hash it
            // against the staged artifact this ceremony verified (a crash at VERIFIED, then a late copy or another
            // ceremony's file, would otherwise be imported unchecked).
            let path = self.cfg.snapshot.staged_path.clone();
            let got = verify::sha256_file(&path).map(|(h, _)| h);
            let ok = match (&got, self.staged_sha256.as_deref()) {
                (Ok(g), Some(want)) => g.eq_ignore_ascii_case(want),
                _ => false,
            };
            if !ok {
                self.abort("staged snapshot does not match the artifact this ceremony verified",
                    json!({"staged_path": path, "sha256": got.as_ref().ok(), "error": got.as_ref().err(),
                           "expected": self.staged_sha256}))?;
                return Ok(());
            }
        }
        if self.cfg.is_shadow() {
            // Round-2 review (N5): the chain about to be ignited must exist on the PROVEN private metalgo, not merely on
            // whatever create_chain_cmd talked to (upstream: after creation, so a failure halts).
            let problems = crate::shadow::target_chain_problems(
                self.cfg,
                self.ops,
                self.target_blockchain_id.as_deref(),
            );
            if !problems.is_empty() {
                self.shadow_refuse(
                    "SHADOW: the target chain is not on the proven private network",
                    json!({"problems": problems}),
                )?;
                return Ok(());
            }
            self.journal.evidence(
                self.state,
                json!({"shadow_target_chain": "exists on the proven private metalgo"}),
            )?;
        }
        // A stop requested at any point before here (a manifest command, the confirmation wait) lands before ignition.
        self.stop_point()?;
        let started = self.ops.now_ms();
        // Point of no return (locally): journaled BEFORE the command runs. From here any failure
        // (ignite error, timeout, wrong or unverifiable lineage) seals instead of resuming the
        // source, because the target may already be running; recovery reads this record too.
        self.journal
            .evidence(State::Verified, json!({"side_effect": "ignite_started"}))?;
        self.reached_ignited = true;
        let output = match self.ops.ignite() {
            // ungated: TARGET side; on a shadow journal reachable only after step_verified set shadow_verified (fresh in-run proof)
            Ok(o) => o,
            Err(e) => {
                self.abort("ignition command failed", json!({"error": e}))?;
                return Ok(());
            }
        };
        let deadline = started + self.cfg.target.quorum_timeout_secs * 1000;
        let cut_height = self.cut_height.expect("cut pinned");
        let mut observed_at_cut: Option<String> = None;
        let info = loop {
            if self.ops.now_ms() > deadline {
                self.abort(
                    "target chain did not come up before quorum timeout",
                    json!({"quorum_timeout_secs": self.cfg.target.quorum_timeout_secs}),
                )?;
                return Ok(());
            }
            if let Some(info) = self.ops.target_info()? {
                if info.head_block_num == cut_height {
                    observed_at_cut = Some(info.head_block_id.clone());
                }
                if info.head_block_num >= cut_height {
                    break info;
                }
                self.journal.evidence(
                    State::Verified,
                    json!({"target_head_below_cut": info.head_block_num}),
                )?;
            }
            self.halt_wait(self.cfg.poll_ms)?;
        };
        // rc.33 (decision 2026-10-19): the cutover moves to a NEW chain_id, pinned in the signed event. The target this
        // agent created or joined must have exactly that id; an unpinned target on XPR mainnet is refused.
        if let Some(pin) = self.cfg.ceremony.target_chain_id.clone() {
            if !info.chain_id.eq_ignore_ascii_case(&pin) {
                self.abort(
                    "target chain_id != the event's pinned target_chain_id",
                    json!({"target": info.chain_id, "pinned": pin, "source": self.chain_id,
                           "note": "the signed event names the new chain's id; a target with any other id is not the agreed chain"}),
                )?;
                return Ok(());
            }
            if self
                .chain_id
                .as_deref()
                .is_some_and(|c| !c.eq_ignore_ascii_case(&info.chain_id))
            {
                self.journal.evidence(
                    State::Verified,
                    json!({"accepted_target_chain_id": info.chain_id,
                        "target_chain_id_pinned": {"source_chain_id": self.chain_id, "target_chain_id": info.chain_id,
                            "pinned_by": "the signed event (ceremony.target_chain_id)",
                            "note": "a NEW chain_id: transactions must be signed for it from LIVE on"}}),
                )?;
                self.accepted_target_chain_id = Some(info.chain_id.clone());
            }
        } else if self
            .chain_id
            .as_deref()
            .is_some_and(crate::config::is_xpr_mainnet)
            && !self.cfg.is_shadow()
        {
            self.abort(
                "XPR MAINNET target without a pinned target_chain_id",
                json!({"target": info.chain_id, "note": "a mainnet cutover moves to the NEW chain_id named in the signed event"}),
            )?;
            return Ok(());
        } else if let Some(chain_id) = self.chain_id.clone() {
            if !info.chain_id.eq_ignore_ascii_case(&chain_id) {
                if self.cfg.ceremony.rehearsal_allow_chain_id_change {
                    // REHEARSAL ONLY (refused for mainnet at load and at ARM): PulseVM v1.0.0 signs
                    // with metalgo's blockchain id. Both ids are journaled; LIVE carries them too.
                    self.journal.evidence(State::Verified, json!({
                        "accepted_target_chain_id": info.chain_id,
                        "rehearsal_chain_id_change": {
                            "source_chain_id": chain_id, "target_chain_id": info.chain_id,
                            "allowed_by": "ceremony.rehearsal_allow_chain_id_change",
                            "REHEARSAL_ONLY": "transactions must be signed for the TARGET chain_id; a real cut uses the event's pinned target_chain_id",
                        }}))?;
                    eprintln!(
                        "WARNING (rehearsal override): target chain_id {} != source {chain_id}",
                        info.chain_id
                    );
                    self.accepted_target_chain_id = Some(info.chain_id.clone());
                } else {
                    self.abort(
                        "target chain_id != source chain_id",
                        json!({"target": info.chain_id, "source": chain_id,
                               "note": "a rehearsal on PulseVM v1.0.0 (signs with metalgo's blockchain id) needs ceremony.rehearsal_allow_chain_id_change = true"}),
                    )?;
                    return Ok(());
                }
            }
        }
        // Lineage at H: the target's block AT the cut must be the source's block at the cut
        // (height + chain_id alone would accept a target imported from a different fork/cut).
        let target_id_at_cut = match self.ops.target_block_id(cut_height)? {
            Some(id) => Some(id),
            None => observed_at_cut,
        };
        let cut_block_id = self.cut_block_id.clone().unwrap_or_default();
        let lineage = match &target_id_at_cut {
            Some(id) if id.eq_ignore_ascii_case(&cut_block_id) => "verified",
            Some(id) => {
                self.abort(
                    "target block id at the cut != source block id at the cut (wrong lineage)",
                    json!({"cut_height": cut_height, "target_block_id": id, "source_block_id": cut_block_id}),
                )?;
                return Ok(());
            }
            None if self.cfg.target.require_lineage_check => {
                self.abort(
                    "cannot verify the target's block id at the cut height (target RPC did not show block H)",
                    json!({"cut_height": cut_height,
                           "fix": "target RPC must answer pulsevm.getBlock(H), or set target.require_lineage_check = false (rehearsals only)"}),
                )?;
                return Ok(());
            }
            None => "UNVERIFIED (require_lineage_check = false)",
        };
        // rc.27: the running target must have loaded THIS event's protocol schedule and support its highest version
        // (a validator with another schedule, or an older binary, splits or stops the chain at activation).
        let protocol_check = match self.target_protocol_problem()? {
            Ok(v) => v,
            Err(detail) => {
                self.abort("the target's protocol upgrade schedule or supported version does not match this event", detail)?;
                return Ok(());
            }
        };
        if self.cfg.is_shadow() {
            let problems = crate::shadow::target_network_problems(self.cfg, self.ops);
            if !problems.is_empty() {
                self.shadow_refuse("SHADOW: after ignition the target metalgo is not the configured private network", json!({"problems": problems}))?;
                return Ok(());
            }
        }
        self.reached_ignited = true;
        self.state = State::Ignited;
        self.journal.transition(
            State::Ignited,
            json!({
                "ignite_output": output,
                "target_chain_id": info.chain_id,
                "target_head": info.head_block_num,
                "target_head_id": info.head_block_id,
                "cut_height": cut_height,
                "target_block_id_at_cut": target_id_at_cut,
                "lineage_at_cut": lineage,
                "protocol_check": protocol_check,
                "ignite_wall_ms": self.ops.now_ms().saturating_sub(started),
            }),
        )?;
        Ok(())
    }

    /// rc.23, after ignition: a LOCAL liveness symptom (a gap in the sustained-LIVE window, the head
    /// not past the cut in time, a failing post_ignite / on_live hook) halted each BP on its own view
    /// in every fleet rehearsal run, leaving LIVE and HALTED BPs on one target chain. With a coordinated
    /// event this asks the fleet first: Ok(true) = keep waiting ("degraded", journaled and reported by
    /// the beacon) because a quorum of the roster reports the SAME target chain (common block after
    /// the cut, heads past it, the fleet's head still moving within `fleet_stall_secs`); Ok(false) =
    /// halt now: no coordinated event, the fleet view does not show that (or the relay did not
    /// answer), `degraded_patience_secs` since the first symptom ran out, or an operator created
    /// `operator-halt` next to the journal (the explicit decision). Never reopens anything itself.
    fn degraded_continue(&mut self, site: &str, symptom: &str) -> Result<bool, String> {
        let Some(co) = self
            .cfg
            .coordination
            .clone()
            .filter(|c| c.event_id.is_some())
        else {
            return Ok(false);
        };
        let state = self.state;
        let end = |m: &mut Self, why: String| -> Result<bool, String> {
            m.journal.evidence(
                state,
                json!({"degraded_end": why, "site": site, "symptom": symptom}),
            )?;
            Ok(false)
        };
        let halt_file = self
            .cfg
            .journal_path
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .join("operator-halt");
        if halt_file.exists() {
            return end(
                self,
                format!("operator decision ({} exists)", halt_file.display()),
            );
        }
        let now = self.ops.now_ms();
        let since = match self.degraded_since_ms {
            Some(t) => t,
            None => {
                // Journaled: a crash and resume does not restart the patience (review #7).
                self.journal
                    .evidence(state, json!({"degraded_since_ms": now}))?;
                self.degraded_since_ms = Some(now);
                now
            }
        };
        if now.saturating_sub(since) > co.degraded_patience_secs * 1000 {
            return end(
                self,
                format!(
                    "patience exhausted ({} s since the first symptom)",
                    co.degraded_patience_secs
                ),
            );
        }
        let Some(cut) = self.cut_height else {
            return Ok(false);
        };
        // Retried like every other fleet read: one transient relay error is not "the fleet does not vouch".
        let status = self.fleet_status();
        let ours = self.ops.target_block_id(cut + 1).ok().flatten();
        let v = crate::fleet::live_view(
            status.as_ref(),
            &co,
            cut,
            self.target_blockchain_id.as_deref(),
            ours.as_deref(),
        );
        if !v.healthy {
            // rc.24 fleet rehearsal (c2): one peer's node still at the cut, or one beacon missing a slow target read,
            // ended the wait at once and halted. A view that is merely short of a quorum gets the same grace as a
            // stalled fleet head (`fleet_stall_secs`, at most 120 s); a split or this node on a fork never does.
            let grace = co.fleet_stall_secs.min(120) * 1000;
            if v.is_hard() || grace == 0 {
                return end(
                    self,
                    format!("the fleet view does not vouch for the chain: {}", v.why),
                );
            }
            let short_since = match self.fleet_unhealthy_since {
                Some(t) => t,
                None => {
                    self.fleet_unhealthy_since = Some(now);
                    self.journal.evidence(
                        state,
                        json!({"degraded_fleet_short": v.why, "grace_secs": grace / 1000}),
                    )?;
                    now
                }
            };
            if now.saturating_sub(short_since) > grace {
                return end(
                    self,
                    format!(
                        "the fleet view does not vouch for the chain ({} s): {}",
                        grace / 1000,
                        v.why
                    ),
                );
            }
            return Ok(true);
        }
        self.fleet_unhealthy_since = None;
        if v.max_head > self.fleet_head.0 {
            self.fleet_head = (v.max_head, now);
        } else if self.fleet_head.1 == 0 {
            self.fleet_head.1 = now;
        }
        if now.saturating_sub(self.fleet_head.1) > co.fleet_stall_secs * 1000 {
            return end(
                self,
                format!(
                    "the fleet's target head has not moved for {} s (head {})",
                    co.fleet_stall_secs, v.max_head
                ),
            );
        }
        let note = format!("{site}: {symptom}");
        if note != self.degraded_note {
            self.journal.evidence(state, json!({"degraded": {"site": site, "symptom": note, "fleet": {"members": v.members,
                "max_head": v.max_head, "after_cut_id": v.after_cut_id, "why": v.why},
                "patience_left_secs": (co.degraded_patience_secs * 1000).saturating_sub(now.saturating_sub(since)) / 1000,
                "note": "a quorum of the roster is on the same target chain: waiting out a local symptom instead of halting"}}))?;
            eprintln!(
                "DEGRADED ({site}): {symptom}; the fleet is live ({}): waiting",
                v.why
            );
            self.degraded_note = note;
        }
        Ok(true)
    }

    /// A degraded wait ended well (the symptom cleared): journaled once.
    fn degraded_cleared(&mut self, site: &str) -> Result<(), String> {
        if !self.degraded_note.is_empty() {
            self.journal
                .evidence(self.state, json!({"degraded_cleared": true, "site": site}))?;
            self.degraded_note.clear();
        }
        Ok(())
    }

    /// Retry delay while degraded: `degraded_retry_secs`, doubling per attempt, at most 120 s.
    fn degraded_backoff_ms(&self, attempt: u32) -> u64 {
        let base = self
            .cfg
            .coordination
            .as_ref()
            .map(|c| c.degraded_retry_secs)
            .unwrap_or(10)
            .max(1);
        base.saturating_mul(1u64 << attempt.min(6)).min(120) * 1000
    }

    /// Run a required post-ignition hook; while degraded it is retried with backoff (hooks must be safe
    /// to re-run: they already are re-run on resume). Ok(Some(output)), or Ok(None) after halting.
    fn run_required_hook(&mut self, site: &str, hook: &str) -> Result<Option<String>, String> {
        let mut attempt = 0u32;
        loop {
            match self.hook(hook) {
                Ok(o) => {
                    if attempt > 0 {
                        self.journal.evidence(
                            self.state,
                            json!({"hook_retry_succeeded": site, "attempts": attempt + 1}),
                        )?;
                        self.degraded_cleared(site)?;
                    }
                    return Ok(Some(o));
                }
                Err(e) => {
                    if self.degraded_continue(site, &format!("{site} hook failed: {e}"))? {
                        self.ops.sleep_ms(self.degraded_backoff_ms(attempt));
                        attempt += 1;
                        continue;
                    }
                    let reason = if site == "on_live" {
                        "on_live hook failed (writes may not be open on the new chain)"
                    } else {
                        "post_ignite hook failed"
                    };
                    self.abort(reason, json!({"error": e, "attempts": attempt + 1}))?;
                    return Ok(None);
                }
            }
        }
    }

    /// Required post-ignite hook. After IGNITED a failure halts (sealed) — never "journaled and
    /// carried on" (run 5: a non-executable hook let the ceremony continue without its checks).
    /// rc.23: while the fleet is live on this chain, retried with backoff first (degraded).
    fn run_post_ignite(&mut self) -> Result<bool, String> {
        let Some(hook) = self.cfg.hooks.post_ignite.clone() else {
            return Ok(true);
        };
        match self.run_required_hook("post_ignite", &hook)? {
            Some(o) => {
                self.journal
                    .evidence(State::Ignited, json!({"post_ignite_hook": o}))?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Sustained LIVE gate: after the head passed `cut + live_blocks`, the target must keep
    /// producing for `live_sustain_secs` with no gap longer than `live_max_gap_secs`. A stall
    /// is journaled (the ~50 s post-LIVE stall of runs 4-6) and halts the ceremony.
    fn sustain_live(&mut self, state: State) -> Result<serde_json::Value, String> {
        let sustain_ms = self.cfg.target.live_sustain_secs * 1000;
        if sustain_ms == 0 {
            return Ok(json!({"sustain_secs": 0}));
        }
        let max_gap_ms = self.cfg.target.live_max_gap_secs * 1000;
        let mut start = self.ops.now_ms();
        let (mut last_head, mut last_change, mut worst_gap) = (0u64, start, 0u64);
        loop {
            // A gap is measured between OBSERVATIONS of progress, including RPC latency: a poll
            // that itself took longer than max_gap is a gap, and progress seen after a long gap
            // is checked against the limit BEFORE it resets the clock.
            let t0 = self.ops.now_ms();
            let info = self.ops.target_info()?;
            let t1 = self.ops.now_ms();
            let poll_ms = t1.saturating_sub(t0);
            let mut gap = t1.saturating_sub(last_change);
            let advanced = info.as_ref().is_some_and(|i| i.head_block_num > last_head);
            if poll_ms > max_gap_ms {
                gap = gap.max(poll_ms);
            }
            if gap > max_gap_ms {
                self.journal.evidence(
                    state,
                    json!({"live_stall": {"head": last_head, "gap_ms": gap,
                    "poll_ms": poll_ms, "max_gap_ms": max_gap_ms, "into_sustain_ms": t1 - start}}),
                )?;
                if self.degraded_continue(
                    "sustain",
                    &format!(
                        "no new target block for {} s (head {last_head})",
                        gap / 1000
                    ),
                )? {
                    // The fleet is live on this chain: start the sustained window over.
                    start = t1;
                    last_change = t1;
                    if advanced {
                        last_head = info.map(|i| i.head_block_num).unwrap_or(last_head);
                    }
                    let spent = self.halt_post_ignite_wait(self.cfg.poll_ms)?;
                    start = start.saturating_add(spent);
                    last_change = last_change.saturating_add(spent);
                    continue;
                }
                self.abort(
                    "target stalled during the sustained LIVE window",
                    json!({"head": last_head, "gap_ms": gap, "live_max_gap_secs": self.cfg.target.live_max_gap_secs}),
                )?;
                return Ok(serde_json::Value::Null); // unreachable: abort after ignition halts
            }
            if advanced {
                if last_head != 0 {
                    worst_gap = worst_gap.max(gap);
                }
                last_head = info.map(|i| i.head_block_num).unwrap_or(last_head);
                last_change = t1;
            }
            if t1 - start >= sustain_ms {
                self.degraded_cleared("sustain")?;
                return Ok(json!({"sustain_secs": self.cfg.target.live_sustain_secs,
                                 "worst_gap_ms": worst_gap.max(t1.saturating_sub(last_change)), "head_at_end": last_head}));
            }
            // The source side's time (the seal and the branch guard) is not a target gap: the target's progress clock
            // leaves it out.
            let spent = self.halt_post_ignite_wait(self.cfg.poll_ms)?;
            start = start.saturating_add(spent);
            last_change = last_change.saturating_add(spent);
        }
    }

    /// on_live is part of going live (producer mode: it re-opens writes on the new chain), so it
    /// runs BEFORE LIVE is journaled; a failure halts (sealed) instead of recording a LIVE that
    /// never reached users.
    fn run_on_live(&mut self, state: State) -> Result<Option<serde_json::Value>, String> {
        let Some(hook) = self.cfg.hooks.on_live.clone() else {
            return Ok(Some(serde_json::Value::Null));
        };
        match self.run_required_hook("on_live", &hook)? {
            Some(o) => {
                self.journal.evidence(state, json!({"on_live_hook": o}))?;
                Ok(Some(json!(o)))
            }
            None => Ok(None),
        }
    }

    /// Poll the PUBLIC URL until it demonstrably serves the TARGET chain, `health_polls`
    /// consecutive times. chain_id cannot discriminate (an unpinned rehearsal keeps the source's) and
    /// a nearby head height cannot either (a leftover source has heights past the cut too), so the
    /// proof is a COMMON BLOCK ID above the cut: at min(target head, public head) > cut, the block
    /// the public endpoint serves must be the target's block (the source's block at that height,
    /// if any, is a discarded burn-off block with another id). Heads within `head_tolerance`.
    fn public_serves_target(&mut self) -> Result<Option<serde_json::Value>, String> {
        let flip = self.cfg.flip.clone().expect("api mode validated flip");
        let cut = self.cut_height.expect("cut pinned");
        let deadline = self.ops.now_ms() + flip.health_timeout_secs * 1000;
        let mut consecutive = 0u32;
        let mut last_why = String::from("no poll yet");
        loop {
            if self.ops.now_ms() > deadline {
                self.journal
                    .evidence(self.state, json!({"public_route_check_last": last_why}))?;
                return Ok(None);
            }
            let target = self.ops.target_info()?;
            let public = self.ops.public_info(&flip.public_url)?;
            let proof = match (&target, &public) {
                (Some(t), Some(p)) => {
                    // rc.33: a pinned new chain_id first; the public edge and the target must both serve it.
                    let want = self
                        .cfg
                        .ceremony
                        .target_chain_id
                        .as_ref()
                        .or(self.accepted_target_chain_id.as_ref())
                        .or(self.chain_id.as_ref());
                    let chain_ok = want
                        .map(|c| {
                            p.chain_id.eq_ignore_ascii_case(c)
                                && (self.cfg.ceremony.target_chain_id.is_none()
                                    || t.chain_id.eq_ignore_ascii_case(c))
                        })
                        .unwrap_or(false);
                    let common = t.head_block_num.min(p.head_block_num);
                    if !chain_ok {
                        last_why = format!("public chain_id {}", p.chain_id);
                        None
                    } else if t.head_block_num.abs_diff(p.head_block_num) > flip.head_tolerance {
                        last_why = format!(
                            "heads apart: target {} public {}",
                            t.head_block_num, p.head_block_num
                        );
                        None
                    } else if common <= cut {
                        last_why = format!(
                            "no block above the cut on both yet (target {}, public {})",
                            t.head_block_num, p.head_block_num
                        );
                        None
                    } else {
                        let tid = if common == t.head_block_num {
                            Some(t.head_block_id.clone())
                        } else {
                            self.ops.target_block_id(common)?
                        };
                        let pid = if common == p.head_block_num {
                            Some(p.head_block_id.clone())
                        } else {
                            self.ops.public_block_id(&flip.public_url, common)?
                        };
                        match (tid, pid) {
                            (Some(a), Some(b)) if a.eq_ignore_ascii_case(&b) => Some((common, a)),
                            (a, b) => {
                                last_why = format!("block {common}: target {a:?} public {b:?}");
                                None
                            }
                        }
                    }
                }
                _ => {
                    last_why = "target or public endpoint not answering".into();
                    None
                }
            };
            if let Some((height, id)) = proof {
                consecutive += 1;
                if consecutive >= flip.health_polls {
                    let (t, p) = (target.unwrap(), public.unwrap());
                    return Ok(Some(json!({
                        "public_head": p.head_block_num,
                        "public_chain_id": p.chain_id,
                        "target_head": t.head_block_num,
                        "common_block": {"height": height, "id": id, "above_cut": cut},
                        "consecutive_ok_polls": consecutive,
                    })));
                }
            } else {
                consecutive = 0;
            }
            self.ops.sleep_ms(self.cfg.poll_ms);
        }
    }

    /// IGNITED (api mode): swap the public /v1 URL from nodeos to the
    /// PulseVM gateway (`flip.cmd`), health-check that the public URL now
    /// serves the target, and only then move to FLIPPED. The source nodeos
    /// is STILL RUNNING — reads never gap; it stops in the FLIPPED step.
    fn step_ignited_api(&mut self) -> Result<(), String> {
        if !self.run_post_ignite()? {
            return Ok(());
        }
        // hyperion mode: stand up hyperion-rs against the new chain's SHiP,
        // stage the history boundary for the federating router, and gate on
        // hydration BEFORE anything user-visible flips. All of this is
        // abortable — the ratchet (nothing public before FLIPPED) holds.
        if self.cfg.hyperion.is_some() && !self.hyperion_hydrate()? {
            return Ok(()); // aborted inside, with evidence
        }
        if let Some(path) = self.cfg.ceremony.boundary_path.clone() {
            if !self.write_boundary(&path, "history_boundary_staged")? {
                return Ok(());
            }
        }
        let started = self.ops.now_ms();
        let flip_cmd = self.cfg.flip.as_ref().expect("validated").cmd.clone();
        self.journal
            .evidence(State::Ignited, json!({"side_effect": "flip_cmd"}))?;
        self.flip_ran = true; // even a failing cmd may have half-applied
        let flip_out = match self.hook(&flip_cmd) {
            Ok(o) => o,
            Err(e) => {
                self.abort("flip command failed", json!({"error": e}))?;
                return Ok(());
            }
        };
        // hyperion mode: the SAME flip stage also swaps /v2 to the
        // federating router — one user-visible moment for both surfaces.
        let mut v2_flip_out = serde_json::Value::Null;
        if let Some(hyp) = self.cfg.hyperion.clone() {
            self.journal
                .evidence(State::Ignited, json!({"side_effect": "hyperion_flip_cmd"}))?;
            self.hyperion_flip_ran = true;
            match self.hook(&hyp.flip_cmd) {
                Ok(o) => v2_flip_out = json!(o),
                Err(e) => {
                    self.abort("hyperion /v2 flip command failed", json!({"error": e}))?;
                    return Ok(());
                }
            }
        }
        match self.public_serves_target()? {
            Some(evidence) => {
                // /v2 public gate: the flipped edge must serve the federating
                // router with a live local (post-cut) source behind it.
                let v2_health = match self.hyperion_public_gate()? {
                    Ok(h) => h,
                    Err(reason) => {
                        self.abort(&reason, json!({}))?;
                        return Ok(());
                    }
                };
                self.state = State::Flipped;
                self.journal.transition(
                    State::Flipped,
                    json!({
                        "flip_cmd_output": flip_out,
                        "hyperion_flip_cmd_output": v2_flip_out,
                        "health": evidence,
                        "v2_health": v2_health,
                        "flip_wall_ms": self.ops.now_ms().saturating_sub(started),
                        "note": "public /v1 now serves PulseVM; source nodeos still running (reads never gapped)",
                    }),
                )?;
            }
            None => {
                self.abort(
                    "public URL did not serve the target after flip (health timeout)",
                    json!({"timeout_secs": self.cfg.flip.as_ref().unwrap().health_timeout_secs}),
                )?;
            }
        }
        Ok(())
    }

    /// Write the history boundary for the federating router (atomically: the router re-reads it
    /// on change and must never see half a file). It names the source chain AND the chain the
    /// target serves (they differ only in a rehearsal), so the router can check both. A failure
    /// after ignition halts (abort() decides). Ok(false) after that.
    fn write_boundary(&mut self, path: &std::path::Path, key: &str) -> Result<bool, String> {
        let boundary = json!({
            "cut_block": self.cut_height,
            "cut_block_id": self.cut_block_id,
            "cut_time": self.last_source_block_time,
            "chain_id": self.chain_id,
            "target_chain_id": self.accepted_target_chain_id.clone().or(self.chain_id.clone()),
            "written_at_ms": self.ops.now_ms(),
        });
        let text = serde_json::to_string_pretty(&boundary).expect("boundary json") + "\n";
        if let Err(e) = crate::secrets::write_file(path, text.as_bytes(), false) {
            self.abort(
                "could not write history boundary file",
                json!({"path": path.display().to_string(), "error": e}),
            )?;
            return Ok(false);
        }
        self.journal.evidence(
            State::Ignited,
            json!({key: path.display().to_string(), "boundary": boundary}),
        )?;
        Ok(true)
    }

    /// hyperion mode, post-IGNITED: start hyperion-rs, write the boundary
    /// file, and hold until the indexer is hydrated against the new chain.
    /// Returns Ok(false) after aborting (start failure / hydration timeout).
    fn hyperion_hydrate(&mut self) -> Result<bool, String> {
        let hyp = self.cfg.hyperion.clone().expect("caller checked");
        let cut = self.cut_height.expect("cut pinned");
        // Boundary FIRST (the router must know the cut before its local
        // source comes alive), then start.
        if let Some(path) = hyp.boundary_path.clone() {
            if !self.write_boundary(&path, "hyperion_boundary_staged")? {
                return Ok(false);
            }
        }
        if let Some(cmd) = &hyp.start_cmd {
            // Placeholder substitution: the ceremony discovers the cut, and
            // hyperion-rs on an imported chain MUST index from the first
            // post-cut block. `start_block = 0` asks SHiP for the stream
            // from block 1 — which this chain cannot serve (no pre-cut
            // blocks exist) — and the stream stays SILENT forever while
            // /v2/health shows the same signature as a healthy idle chain
            // (found live: hyperion rehearsal run 2, R21).
            let cmd = cmd
                .replace("{first_post_cut_block}", &(cut + 1).to_string())
                .replace("{cut_height}", &cut.to_string());
            match self.hook(&cmd) {
                Ok(o) => self
                    .journal
                    .evidence(State::Ignited, json!({"hyperion_start": o, "cmd": cmd}))?,
                Err(e) => {
                    self.abort("hyperion start_cmd failed", json!({"error": e}))?;
                    return Ok(false);
                }
            }
        }
        let started = self.ops.now_ms();
        let deadline = started + hyp.hydration_timeout_secs * 1000;
        let mut last_heartbeat = 0u64;
        loop {
            let now = self.ops.now_ms();
            if now > deadline {
                self.abort(
                    "hyperion did not hydrate before hydration_timeout",
                    json!({"health_url": hyp.health_url,
                           "hydration_timeout_secs": hyp.hydration_timeout_secs}),
                )?;
                return Ok(false);
            }
            if let Some(health) = self.ops.get_json(&hyp.health_url)? {
                if let Some(evidence) = hyperion_hydrated(&health, cut, hyp.max_lag_blocks) {
                    self.journal.evidence(
                        State::Ignited,
                        json!({"hyperion_hydrated": evidence, "hydration_wall_ms": now - started}),
                    )?;
                    return Ok(true);
                }
                if now.saturating_sub(last_heartbeat) >= 30_000 {
                    self.journal.evidence(
                        State::Ignited,
                        json!({"hyperion_hydrating":
                            health.get("health").cloned().unwrap_or(serde_json::Value::Null)}),
                    )?;
                    last_heartbeat = now;
                }
            }
            self.ops.sleep_ms(self.cfg.poll_ms);
        }
    }

    /// The /v2 side of the FLIPPED health gate: the PUBLIC /v2/health must
    /// answer through the flipped edge with `federation.local.ok == true`.
    /// Ok(Ok(health)) on success; Ok(Err(reason)) when the gate fails.
    #[allow(clippy::type_complexity)]
    fn hyperion_public_gate(&mut self) -> Result<Result<serde_json::Value, String>, String> {
        let Some(hyp) = self.cfg.hyperion.clone() else {
            return Ok(Ok(serde_json::Value::Null));
        };
        let Some(url) = hyp.public_health_url.clone() else {
            return Ok(Ok(serde_json::Value::Null));
        };
        let timeout = self
            .cfg
            .flip
            .as_ref()
            .expect("validated")
            .health_timeout_secs;
        let deadline = self.ops.now_ms() + timeout * 1000;
        loop {
            if self.ops.now_ms() > deadline {
                return Ok(Err(format!(
                    "public /v2 did not serve the federating router with a live \
                     local source after flip (health timeout; url {url})"
                )));
            }
            if let Some(health) = self.ops.get_json(&url)? {
                let flag = |p: &str| health.pointer(p).and_then(|v| v.as_bool()).unwrap_or(false);
                // The router must have a live local source AND a boundary it validated against the
                // chain and the legacy archive (it serves no history otherwise).
                if flag("/federation/local/ok") && flag("/federation/boundary/valid") {
                    return Ok(Ok(health));
                }
            }
            self.ops.sleep_ms(self.cfg.poll_ms);
        }
    }

    /// FLIPPED (api mode only): traffic is on PulseVM; NOW stop the source
    /// nodeos via the operator's own stop command, re-verify the public URL
    /// is still healthy, and declare LIVE.
    fn step_flipped(&mut self) -> Result<(), String> {
        if self.cfg.ceremony.mode != Mode::Api {
            return Err("FLIPPED state reached in producer mode (journal corrupt?)".into());
        }
        let stop_cmd = self.cfg.source.stop_cmd.clone().expect("validated");
        let started = self.ops.now_ms();
        self.journal
            .evidence(State::Flipped, json!({"side_effect": "source_stop_cmd"}))?;
        self.source_stopped = true; // even a failing stop may have half-applied
        let stop_out = match self.hook(&stop_cmd) {
            Ok(o) => o,
            Err(e) => {
                self.abort("source stop command failed", json!({"error": e}))?;
                return Ok(());
            }
        };
        // The reads must have survived the source's death: re-run the same
        // public health gate before declaring LIVE.
        let health = match self.public_serves_target()? {
            Some(h) => h,
            None => {
                self.abort(
                    "public URL unhealthy after source stop",
                    json!({"source_stop_output": stop_out}),
                )?;
                return Ok(());
            }
        };
        // hyperion mode: /v2 must also have survived the source's death (the
        // federator's legacy upstream is remote — nodeos going away must not
        // matter — but the gate PROVES it rather than assuming).
        let v2_health = match self.hyperion_public_gate()? {
            Ok(h) => h,
            Err(reason) => {
                self.abort(&reason, json!({"source_stop_output": stop_out}))?;
                return Ok(());
            }
        };
        let sustained = self.sustain_live(State::Flipped)?;
        let Some(on_live) = self.run_on_live(State::Flipped)? else {
            return Ok(());
        };
        let live_ts = self.ops.now_ms();
        let write_gap_ms = self.frozen_ts_ms.map(|f| live_ts.saturating_sub(f));
        self.state = State::Live;
        self.journal.transition(
            State::Live,
            json!({
                "sustained": sustained,
                "source_stop_output": stop_out,
                "stop_wall_ms": self.ops.now_ms().saturating_sub(started),
                "public_health": health,
                "v2_health": v2_health,
                "cut_height": self.cut_height,
                "last_source_block_time": self.last_source_block_time,
                "ceremony_gap_ms_wallclock": write_gap_ms,
                "on_live_hook": on_live,
                "rehearsal_overrides": self.cfg.rehearsal_overrides(),
                "target_chain_id": self.accepted_target_chain_id.clone().or(self.chain_id.clone()),
                "source_chain_id_changed": self.accepted_target_chain_id.is_some(),
                "note": "api-node cutover complete: same URL and state, PulseVM serving; nodeos stopped LAST; the gap includes the sustain window and on_live",
            }),
        )?;
        Ok(())
    }

    /// IGNITED: run the traffic hook, then hold at the LIVE gate until the
    /// target head advances past the cut (quorum is actually producing).
    fn step_ignited(&mut self) -> Result<(), String> {
        if self.cfg.ceremony.mode == Mode::Api {
            return self.step_ignited_api();
        }
        if !self.run_post_ignite()? {
            return Ok(());
        }
        // Producer mode: the federating router on this operator's API/history boxes needs the cut
        // too (dapp rehearsal: only hyperion mode wrote it). Before LIVE, so the router is valid the
        // moment on_live reopens writes.
        if let Some(path) = self.cfg.ceremony.boundary_path.clone() {
            if !self.write_boundary(&path, "history_boundary_staged")? {
                return Ok(());
            }
        }
        let started = self.ops.now_ms();
        let mut deadline = started + self.cfg.target.quorum_timeout_secs * 1000;
        let cut_height = self.cut_height.expect("cut pinned");
        let goal = cut_height + self.cfg.target.live_blocks;
        let mut waits = 0u32;
        let info = loop {
            if self.ops.now_ms() > deadline {
                if self.degraded_continue(
                    "live_gate",
                    &format!(
                        "head not past {goal} within {} s",
                        self.cfg.target.quorum_timeout_secs
                    ),
                )? {
                    deadline = self.ops.now_ms() + self.degraded_backoff_ms(waits);
                    waits += 1;
                    continue;
                }
                self.abort(
                    "target head did not advance past the cut (no quorum / no activity)",
                    json!({"goal": goal, "quorum_timeout_secs": self.cfg.target.quorum_timeout_secs}),
                )?;
                return Ok(());
            }
            if let Some(info) = self.ops.target_info()? {
                if info.head_block_num >= goal {
                    break info;
                }
            }
            // The source side's time is not the target's: it does not count against the quorum deadline.
            let spent = self.halt_post_ignite_wait(self.cfg.poll_ms)?;
            deadline = deadline.saturating_add(spent);
        };
        self.degraded_cleared("live_gate")?;
        let reached_goal_ts = self.ops.now_ms();
        let sustained = self.sustain_live(State::Ignited)?;
        // The halt ceremony: the old chain is still the audited branch right before on_live reopens writes.
        if !self.halt_branch_ok("before on_live")? {
            return Ok(()); // halted inside, the lock held
        }
        let Some(on_live) = self.run_on_live(State::Ignited)? else {
            return Ok(());
        };
        let live_ts = self.ops.now_ms();
        // Outage = freeze to LIVE declared (after the sustain window and on_live). The older
        // "first progress" figure is kept for comparison with runs 1-6.
        let write_gap_ms = self.frozen_ts_ms.map(|f| live_ts.saturating_sub(f));
        let first_progress_gap_ms = self.frozen_ts_ms.map(|f| reached_goal_ts.saturating_sub(f));
        self.state = State::Live;
        self.journal.transition(
            State::Live,
            json!({
                "sustained": sustained,
                "live_declared_after_sustain_ms": live_ts.saturating_sub(reached_goal_ts),
                "target_head": info.head_block_num,
                "target_head_id": info.head_block_id,
                "first_post_cut_block_time": info.head_block_time,
                "last_source_block_time": self.last_source_block_time,
                "cut_height": cut_height,
                "write_gap_ms_wallclock": write_gap_ms,
                "first_progress_gap_ms_wallclock": first_progress_gap_ms,
                "on_live_hook": on_live,
                "rehearsal_overrides": self.cfg.rehearsal_overrides(),
                "target_chain_id": self.accepted_target_chain_id.clone().or(self.chain_id.clone()),
                "source_chain_id_changed": self.accepted_target_chain_id.is_some(),
            }),
        )?;
        Ok(())
    }
}
