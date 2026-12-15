//! The halt ceremony glue (`[halt_ceremony]`, docs/HALT-CEREMONY.md), driven end to end through the REAL state machine.
//!
//! The world: one producer node on a chain with LIB two blocks behind the head. The producer's voter (upstream's
//! `xpr_cutover_voter`, modelled here) pauses it once the head reaches the agreed stop height P; the rest of the network
//! stops `overshoot` blocks later. A header capture (the `halt-capture` loop) runs on every head poll, reading block and
//! header-state pairs that are served only while reversible. The upstream tools are shell fakes that record their
//! arguments; the manifest commands are fakes that build and check a manifest file.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use pulse_cutover::{
    config::{Config, ADMISSION_LOCK_SENTINEL},
    halt,
    journal::Journal,
    machine::Machine,
    ops::{ChainInfo, ChainOps, SnapshotResult},
    state::State,
};
use pulsevm_snapshot::testing::{MiniSnapshot, TestAccount};
use serde_json::{json, Value};

const CHAIN_ID: [u8; 32] = [0xAB; 32];
const H: u64 = 120;
const P: u64 = 180;
const LIB_LAG: u64 = 2;
const PRODUCER_SECRET: [u8; 32] = [5u8; 32];

fn mini(head: u32) -> MiniSnapshot {
    MiniSnapshot {
        chain_id: CHAIN_ID,
        head_block_num: head,
        head_slot: 1_514_764_800,
        head_producer: "eosio".parse().unwrap(),
        accounts: vec![TestAccount {
            name: "cutdemo1".parse().unwrap(),
            key: [2u8; 33],
        }],
    }
}

/// The stage-2 fixture block re-numbered to `h` (a packable block whose id the real packer computes).
fn fixture_block(h: u64) -> Value {
    let mut b: Value =
        serde_json::from_str(include_str!("fixtures/xpr-testnet-block-408461570.json")).unwrap();
    let prev = b["previous"].as_str().unwrap().to_string();
    b["previous"] = json!(format!("{:08x}{}", h - 1, &prev[8..]));
    let id = pulse_cutover::upstream::pack_signed_block(&b).unwrap().id;
    b["id"] = json!(id);
    b["block_num"] = json!(h);
    b
}

fn producer_pub() -> [u8; 33] {
    pulse_cutover::keys::public_of_private_k1(&pulse_cutover::keys::format_private_k1(
        &PRODUCER_SECRET,
    ))
    .unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(bytes))
}

/// The checkpoint the fake import writes holds these bytes: its sha256 is this node's own checkpoint hash.
const CHECKPOINT_BYTES: &[u8] = b"CKPT";
/// The blockchain id the fake create-chain prints (CB58), and the same id as the voter binds it (hex).
const BLOCKCHAIN_ID: &str = "2YXVy2NWHZJphNuvWry8So8TpQodhSb7ZVJPxhwhtKS6Z6JjpV";
const PLATFORM_HEX: &str = "cb4786adfd7ddff2c1ae87db4e406a13d208fd3015e56ccddaf105ac9ba85c01";
/// The declaration digest and schedule version the signed event names, and the successor id the fake chain-id tool
/// prints.
const DECL_DIGEST: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const SUCCESSOR: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

/// The frozen schedule: four producers, each with its own block-signing key (`PRODUCERS[i]` signs with secret i+11).
const PRODUCERS: [&str; 4] = ["bp1", "bp2", "bp3", "bp4"];
fn producer_secret(producer: &str) -> [u8; 32] {
    let i = PRODUCERS
        .iter()
        .position(|p| *p == producer)
        .map(|i| i as u8)
        .unwrap_or(90);
    [11 + i; 32]
}
fn producer_key(producer: &str) -> String {
    pulse_cutover::keys::format_public_k1(
        &pulse_cutover::keys::public_of_private_k1(&pulse_cutover::keys::format_private_k1(
            &producer_secret(producer),
        ))
        .unwrap(),
    )
}
/// H's active schedule as Leap's get_block_header_state prints it.
fn schedule_json() -> Value {
    let producers: Vec<Value> = PRODUCERS
        .iter()
        .map(|p| json!({"producer_name": p, "authority": [0, {"threshold": 1, "keys": [{"key": producer_key(p), "weight": 1}]}]}))
        .collect();
    json!({"version": 7, "producers": producers})
}

/// The published hash of that schedule (what `xpr_snapshot_schedule` prints and the signed event pins).
fn schedule_pin() -> String {
    halt::PinnedSchedule::from_active(&schedule_json())
        .unwrap()
        .sha256_hex()
        .unwrap()
}

/// The ceremony contract row of this event (finalized).
fn ceremony_row() -> Value {
    json!({"h": H, "source_chain_id": hex::encode(CHAIN_ID), "schedule_version": 7,
        "declaration_digest": DECL_DIGEST, "finalized": 1, "init_time": "1"})
}

struct World {
    dir: PathBuf,
    head: Cell<u64>,
    paused: Cell<bool>,
    /// The voter runs and pauses this producer at `voter_at` (false: it never does).
    voter_on: Cell<bool>,
    /// Where the voter pauses (P; later for a late voter).
    voter_at: Cell<u64>,
    /// A nodeos restart: at this head the whitelist is reset and the agent is killed (0 = never).
    crash_at: Cell<u64>,
    /// A nodeos restart that only drops the lock (and the pause) at this head (0 = never).
    restart_at: Cell<u64>,
    /// After this many source_info calls the test stops the agent (a SIGTERM at its next safe stop point; 0 = never).
    stop_after_infos: Cell<u64>,
    infos: Cell<u64>,
    /// Stop the agent (SIGTERM at its next safe point) once it journaled that it holds the lock (STRANDED or HALTED in
    /// the halt ceremony): default on, so every hold ends; off where a test watches the hold itself.
    stop_on_hold: Cell<bool>,
    /// Mutations in order: "lock:<list>", "hook:<cmd>", "pause", "resume", "crash", "restart".
    events: RefCell<Vec<String>>,
    /// The voter runs but never signs (the upstream voter's unverifiable pause on Leap 5.0.3).
    voter_never_signs: Cell<bool>,
    /// Every halt ceremony command starts with a nodeos restart that drops the lock.
    drop_lock_on_cmd: Cell<bool>,
    /// `stop-voter`: 0 = stops the voter, 1 = fails (the voter keeps running), 2 = stops it and the agent dies.
    voter_stop: Cell<u8>,
    /// One more block, carrying a transaction, lands right after the agent adopted the voter's pause.
    block_after_adoption: Cell<bool>,
    /// Right after the agent's emptiness audit, the blocks above P are replaced by a fork (P keeps its id) whose first
    /// block carries a transaction.
    reorg_after_audit: Cell<bool>,
    /// Blocks above this height are the fork's (0 = no fork).
    fork_above: Cell<u64>,
    /// Once the journal contains `.0`: the blocks above `.1` are replaced by a fork of the same height (the head keeps
    /// its height, its id changes), with a transaction in block `.2` when given.
    reorg_at: RefCell<Option<(&'static str, u64, Option<u64>)>>,
    /// get_block for this height answers without `transactions` and `transaction_mroot` (0 = never).
    bare_block_at: Cell<u64>,
    /// Once the journal contains `.0`: the next `.1` get_info calls fail with a transient error.
    info_outage: RefCell<Option<(&'static str, u32)>>,
    /// Once the journal contains `.0`: the next `.1` get_block calls (above H) fail with a transient error.
    block_outage: RefCell<Option<(&'static str, u32)>>,
    /// Once the journal contains `.0`: a stop is requested at the `.1`-th get_block call (above H).
    stop_on_block: RefCell<Option<(&'static str, u32)>>,
    /// Each get_block call (above H) takes this long on the simulated clock.
    block_cost_ms: Cell<u64>,
    /// Once the journal contains `.0`: the head is set to `.1` (and the network stops there) and the blocks above `.2`
    /// are another fork's.
    rewind_at: RefCell<Option<(&'static str, u64, u64)>>,
    /// Once the journal contains this: the network keeps producing (empty blocks) past the pause, one block every
    /// tenth head read.
    keep_producing_at: RefCell<Option<&'static str>>,
    slow_production: Cell<bool>,
    /// Once the journal contains this: a nodeos restart clears the whitelist (and the pause) once.
    drop_lock_at: RefCell<Option<&'static str>>,
    /// Once the journal contains `.0`: every other get_info reports LIB `.1` blocks further behind (a lag that varies
    /// across a producer round).
    lag_wobble: RefCell<Option<(&'static str, u64, u64)>>,
    /// Once the journal contains `.0`: every get_info takes `.1` ms of the simulated clock (a slow source).
    info_cost_after: RefCell<Option<(&'static str, u64)>>,
    /// Once the journal contains `.0`: at each listed time (simulated ms after the marker was first seen) the producer is
    /// unpaused for 3 head reads and makes one block (a nodeos restart the voter re-pauses).
    unpause_bursts: RefCell<Option<(&'static str, Vec<u64>)>>,
    /// Written once the bursts' clock passes `.0` ms: the file `.1` with `.2` (a confirmation that arrives late).
    write_after_bursts: RefCell<Option<(u64, PathBuf, String)>>,
    burst_base: Cell<u64>,
    reunpause_at: Cell<u64>,
    /// Once the journal contains `.0`: get_info reports LIB `.1` blocks further behind (LIB going backwards).
    lib_drop_at: RefCell<Option<(&'static str, u64)>>,
    /// Once the journal contains `.0`: every get_info fails with this (non-transient) error.
    info_error_after: RefCell<Option<(&'static str, &'static str)>>,
    /// Once the journal contains `.0`: the head reads P - 1 for `.1` head reads (a node resyncing), then is back.
    resync_at: RefCell<Option<(&'static str, u64)>>,
    resync_left: Cell<u64>,
    /// A stop is requested once the journal contains this (once).
    stop_on_marker: RefCell<Option<&'static str>>,
    /// `stop_on_hold` fires once the journal holds more lock holds than this (a re-run on a journal that held before).
    hold_baseline: Cell<usize>,
    /// What the voter writes to its out_file once restarted with a platform id (None: its own good confirmation).
    voter_writes: RefCell<Option<Value>>,
    /// The source's get_producer_schedule answer (None: H's schedule active, nothing staged). The `Value` is set
    /// when the test changes it.
    live_schedule: RefCell<Option<Value>>,
    /// From this head on, the source's schedule is `live_schedule` (0: from the start).
    schedule_change_at: Cell<u64>,
    /// From head `.0` on, get_info's LIB trails the head by `.1` more blocks (a growing finality lag).
    extra_lag: Cell<(u64, u64)>,
    /// A SIGTERM arrives while this command runs.
    stop_during_cmd: RefCell<Option<&'static str>>,
    /// After chain creation, the N-th sleep is a nodeos restart: the lock and the pause are gone (0 = never).
    restart_after_creation: Cell<u32>,
    /// After chain creation, the N-th sleep rewrites this file with these contents (a confirmation finished writing).
    fix_file: RefCell<Option<(u32, PathBuf, String)>>,
    /// Blocks the network produces after this producer's voter paused it (other producers' pause latency).
    overshoot: Cell<u64>,
    scheduled_h: Cell<u64>,
    whitelist: RefCell<Vec<String>>,
    /// (head, paused, list) at every whitelist change.
    lock_log: RefCell<Vec<(u64, bool, Vec<String>)>>,
    /// The agent's own pause() calls (the halt ceremony must make none).
    agent_pauses: Cell<u32>,
    resumes: Cell<u32>,
    tx_at: RefCell<BTreeMap<u64, u64>>,
    ceremony_rows: RefCell<Vec<Value>>,
    /// The `halt-capture` loop runs alongside the agent.
    capture_on: Cell<bool>,
    capture_err: RefCell<Option<String>>,
    hooks: RefCell<Vec<String>>,
    /// Hooks that had run when the voter paused the producer.
    hooks_at_pause: RefCell<Option<Vec<String>>>,
    ignited: Cell<bool>,
    target_polls: Cell<u64>,
    now: Cell<u64>,
}

impl World {
    fn new(dir: &Path) -> Self {
        std::fs::create_dir_all(dir.join("snapshots")).unwrap();
        World {
            dir: dir.to_path_buf(),
            head: Cell::new(60),
            paused: Cell::new(false),
            voter_on: Cell::new(true),
            voter_at: Cell::new(P),
            crash_at: Cell::new(0),
            restart_at: Cell::new(0),
            stop_after_infos: Cell::new(0),
            infos: Cell::new(0),
            stop_on_hold: Cell::new(true),
            events: RefCell::new(vec![]),
            fix_file: RefCell::new(None),
            restart_after_creation: Cell::new(0),
            voter_never_signs: Cell::new(false),
            drop_lock_on_cmd: Cell::new(false),
            voter_stop: Cell::new(0),
            block_after_adoption: Cell::new(false),
            reorg_after_audit: Cell::new(false),
            fork_above: Cell::new(0),
            reorg_at: RefCell::new(None),
            bare_block_at: Cell::new(0),
            info_outage: RefCell::new(None),
            block_outage: RefCell::new(None),
            stop_on_block: RefCell::new(None),
            block_cost_ms: Cell::new(0),
            rewind_at: RefCell::new(None),
            keep_producing_at: RefCell::new(None),
            slow_production: Cell::new(false),
            drop_lock_at: RefCell::new(None),
            lag_wobble: RefCell::new(None),
            info_cost_after: RefCell::new(None),
            unpause_bursts: RefCell::new(None),
            write_after_bursts: RefCell::new(None),
            burst_base: Cell::new(0),
            reunpause_at: Cell::new(0),
            lib_drop_at: RefCell::new(None),
            info_error_after: RefCell::new(None),
            resync_at: RefCell::new(None),
            resync_left: Cell::new(0),
            stop_on_marker: RefCell::new(None),
            hold_baseline: Cell::new(0),
            voter_writes: RefCell::new(None),
            live_schedule: RefCell::new(None),
            schedule_change_at: Cell::new(0),
            extra_lag: Cell::new((0, 0)),
            stop_during_cmd: RefCell::new(None),
            overshoot: Cell::new(0),
            scheduled_h: Cell::new(0),
            whitelist: RefCell::new(vec![]),
            lock_log: RefCell::new(vec![]),
            agent_pauses: Cell::new(0),
            resumes: Cell::new(0),
            tx_at: RefCell::new(BTreeMap::new()),
            ceremony_rows: RefCell::new(vec![ceremony_row()]),
            capture_on: Cell::new(true),
            capture_err: RefCell::new(None),
            hooks: RefCell::new(vec![]),
            hooks_at_pause: RefCell::new(None),
            ignited: Cell::new(false),
            target_polls: Cell::new(0),
            now: Cell::new(1_000_000),
        }
    }

    fn journal_has(&self, marker: &str) -> bool {
        std::fs::read_to_string(self.dir.join("journal.jsonl")).is_ok_and(|j| j.contains(marker))
    }

    /// Counts down a (marker, n) knob once its marker is journaled: true while it still fires.
    fn fires(&self, knob: &RefCell<Option<(&'static str, u32)>>) -> bool {
        let cur = *knob.borrow();
        match cur {
            Some((marker, n)) if n > 0 && self.journal_has(marker) => {
                *knob.borrow_mut() = Some((marker, n - 1));
                true
            }
            _ => false,
        }
    }

    fn block_id(&self, n: u64) -> String {
        let mut b = fixture_block(n);
        if self.fork_above.get() > 0 && n > self.fork_above.get() {
            // Another block at the same height (a different header, so a different id).
            b["confirmed"] = json!(7);
            return pulse_cutover::upstream::pack_signed_block(&b).unwrap().id;
        }
        b["id"].as_str().unwrap().to_string()
    }

    /// The source's get_info as the node answers it: a resync reads below P, a LIB drop reads LIB lower.
    fn source_view(&self, head: u64) -> ChainInfo {
        let head = if self.resync_left.get() > 0 {
            self.resync_left.set(self.resync_left.get() - 1);
            P - 1
        } else {
            let due = self.resync_at.borrow().filter(|(m, _)| self.journal_has(m));
            if let Some((_, n)) = due {
                *self.resync_at.borrow_mut() = None;
                self.resync_left.set(n);
                P - 1
            } else {
                head
            }
        };
        let resyncing = head != self.head.get();
        let mut i = self.info(head);
        if resyncing {
            // A restarted node keeps its LIB (P - 2 here, as audited with no overshoot).
            i.last_irreversible_block_num = P - 2;
        }
        if let Some((m, d)) = *self.lib_drop_at.borrow() {
            if self.journal_has(m) {
                i.last_irreversible_block_num = i.last_irreversible_block_num.saturating_sub(d);
            }
        }
        i
    }

    fn info(&self, head: u64) -> ChainInfo {
        ChainInfo {
            chain_id: hex::encode(CHAIN_ID),
            head_block_num: head,
            head_block_id: self.block_id(head),
            head_block_time: "2024-01-01T00:00:00.000".into(),
            last_irreversible_block_num: {
                let (from, more) = self.extra_lag.get();
                let more = if head >= from { more } else { 0 };
                let wobble = match *self.lag_wobble.borrow() {
                    Some((marker, w, until))
                        if head < until
                            && !self.infos.get().is_multiple_of(2)
                            && self.journal_has(marker) =>
                    {
                        w
                    }
                    _ => 0,
                };
                head.saturating_sub(LIB_LAG + more + wobble)
            },
        }
    }

    /// With the voter, the network stops `overshoot` blocks after P. Without it (the agent pauses the producer itself,
    /// as without the halt ceremony), that pause stands in for every producer's.
    fn network_stopped(&self) -> bool {
        if self.voter_on.get() {
            self.head.get() >= self.voter_at.get() + self.overshoot.get()
        } else {
            self.paused.get()
        }
    }

    fn produce(&self) {
        if self.network_stopped()
            || (self.slow_production.get() && !self.infos.get().is_multiple_of(10))
        {
            return;
        }
        let b = self.head.get() + 1;
        self.head.set(b);
        // The scheduler writes the snapshot of H once H is irreversible.
        let h = self.scheduled_h.get();
        if h > 0 && b.saturating_sub(LIB_LAG) >= h {
            let file = self
                .dir
                .join("snapshots")
                .join(format!("snapshot-{}.bin", self.block_id(h)));
            if !file.exists() {
                std::fs::write(&file, mini(h as u32).build()).unwrap();
            }
        }
        // The voter: pause at the agreed stop height.
        if self.restart_at.get() == b {
            self.whitelist.borrow_mut().clear();
            self.paused.set(false);
            self.events.borrow_mut().push("restart".into());
        }
        if self.crash_at.get() == b {
            self.crash_at.set(0);
            self.whitelist.borrow_mut().clear();
            self.events.borrow_mut().push("crash".into());
            panic!("CRASH-INJECTED: nodeos restarted and the agent died between H and P");
        }
        if self.voter_on.get() && b >= self.voter_at.get() && !self.paused.get() {
            self.paused.set(true);
            *self.hooks_at_pause.borrow_mut() = Some(self.hooks.borrow().clone());
        }
    }
}

impl halt::PairSource for World {
    fn head_lib(&self) -> Result<(u64, u64), String> {
        let h = self.head.get();
        Ok((h, h.saturating_sub(LIB_LAG)))
    }
    fn block(&self, n: u64) -> Result<Value, String> {
        let mut b = json!({"id": self.block_id(n), "previous": self.block_id(n - 1), "block_num": n,
            "transactions": [], "transaction_mroot": "0".repeat(64)});
        if let Some(c) = self.tx_at.borrow().get(&n) {
            b["transactions"] = json!(vec![json!({"status": "executed"}); *c as usize]);
            b["transaction_mroot"] = json!("ab".repeat(32));
        }
        Ok(b)
    }
    fn header_state(&self, n: u64) -> Result<Value, String> {
        if n + LIB_LAG <= self.head.get() {
            return Err("HTTP 400: unknown_block (irreversible)".into());
        }
        Ok(json!({"id": self.block_id(n), "block_num": n, "active_schedule": schedule_json()}))
    }
}

impl ChainOps for World {
    fn source_info(&self) -> Result<ChainInfo, String> {
        let stop_due = self.stop_on_marker.borrow().filter(|m| self.journal_has(m));
        if stop_due.is_some() {
            *self.stop_on_marker.borrow_mut() = None;
            pulse_cutover::stop::request_for_this_thread();
        }
        if let Some((m, ms)) = *self.info_cost_after.borrow() {
            if self.journal_has(m) {
                self.now.set(self.now.get() + ms);
            }
        }
        // Unpause bursts: a restart clears the pause, the producer makes one block, the voter re-pauses it.
        let bursts = self.unpause_bursts.borrow().clone();
        if let Some((m, at)) = bursts {
            if self.journal_has(m) {
                if self.burst_base.get() == 0 {
                    self.burst_base.set(self.now.get().max(1));
                }
                let k = self.now.get().saturating_sub(self.burst_base.get());
                let due = at.iter().position(|t| k >= *t);
                let late = self.write_after_bursts.borrow().clone();
                if let Some((t, path, text)) = late {
                    if k >= t {
                        std::fs::write(&path, text).unwrap();
                        *self.write_after_bursts.borrow_mut() = None;
                    }
                }
                if let Some(i) = due {
                    let mut rest = at.clone();
                    rest.remove(i);
                    *self.unpause_bursts.borrow_mut() = Some((m, rest));
                    self.paused.set(false);
                    self.head.set(self.head.get() + 1);
                    self.reunpause_at.set(self.infos.get() + 3);
                } else if self.reunpause_at.get() != 0
                    && self.infos.get() >= self.reunpause_at.get()
                {
                    self.paused.set(true);
                    self.reunpause_at.set(0);
                }
            }
        }
        if self.fires(&self.info_outage) {
            return Err("http://mock/v1/chain/get_info: connection refused".into());
        }
        let n = self.infos.get() + 1;
        self.infos.set(n);
        self.events.borrow_mut().push("info".into());
        if self.stop_after_infos.get() > 0 && n >= self.stop_after_infos.get() {
            pulse_cutover::stop::request_for_this_thread();
        }
        if self.stop_on_hold.get()
            && std::fs::read_to_string(self.dir.join("journal.jsonl"))
                .is_ok_and(|j| j.matches("halt_holding_lock").count() > self.hold_baseline.get())
        {
            pulse_cutover::stop::request_for_this_thread();
        }
        if let Some((m, e)) = *self.info_error_after.borrow() {
            if self.journal_has(m) {
                return Err(format!("http://mock/v1/chain/get_info: {e}"));
            }
        }
        self.produce();
        let journal = std::fs::read_to_string(self.dir.join("journal.jsonl")).unwrap_or_default();
        if self.block_after_adoption.get() && journal.contains("halt_voter_pause") {
            self.block_after_adoption.set(false);
            let b = self.head.get() + 1;
            self.head.set(b);
            self.tx_at.borrow_mut().insert(b, 1);
        }
        let due = self
            .reorg_at
            .borrow()
            .filter(|(marker, _, _)| journal.contains(marker));
        if let Some((_, above, tx)) = due {
            *self.reorg_at.borrow_mut() = None;
            self.fork_above.set(above);
            if let Some(n) = tx {
                self.tx_at.borrow_mut().insert(n, 1);
            }
        }
        let rewind = self
            .rewind_at
            .borrow()
            .filter(|(m, _, _)| journal.contains(m));
        if let Some((_, head, above)) = rewind {
            *self.rewind_at.borrow_mut() = None;
            self.head.set(head);
            self.fork_above.set(above);
            self.voter_at.set(head.saturating_sub(self.overshoot.get()));
        }
        let drop_lock = self.drop_lock_at.borrow().filter(|m| journal.contains(m));
        if drop_lock.is_some() {
            *self.drop_lock_at.borrow_mut() = None;
            self.whitelist.borrow_mut().clear();
            self.events.borrow_mut().push("restart".into());
        }
        let keep = self
            .keep_producing_at
            .borrow()
            .filter(|m| journal.contains(m));
        if keep.is_some() {
            *self.keep_producing_at.borrow_mut() = None;
            self.overshoot.set(1_000_000);
            self.slow_production.set(true);
            // A nodeos restart cleared the pause and the voter does not re-pause it.
            self.voter_on.set(false);
            self.paused.set(false);
        }
        if self.reorg_after_audit.get() && journal.contains("halt_window_audit") {
            self.reorg_after_audit.set(false);
            self.fork_above.set(P);
            self.tx_at.borrow_mut().insert(P + 1, 1);
        }
        if self.capture_on.get() && self.capture_err.borrow().is_none() {
            if let Err(e) = halt::capture_tick(self, &self.dir.join("capture"), H, P) {
                *self.capture_err.borrow_mut() = Some(e);
            }
        }
        Ok(self.source_view(self.head.get()))
    }
    fn source_block_id(&self, block_num: u64) -> Result<(String, String), String> {
        Ok((self.block_id(block_num), "2024-01-01T00:00:00.000".into()))
    }
    fn source_block_tx_count(&self, block_num: u64) -> Result<u64, String> {
        Ok(*self.tx_at.borrow().get(&block_num).unwrap_or(&0))
    }
    fn source_block(&self, block_num: u64, _rpc: Option<&str>) -> Result<Value, String> {
        // The cut block is a real packable block (the boot manifest anchor); every other block is the linked chain the
        // header capture sees.
        if block_num == H {
            return Ok(fixture_block(block_num));
        }
        self.now.set(self.now.get() + self.block_cost_ms.get());
        let stop_now = matches!(*self.stop_on_block.borrow(), Some((m, 1)) if self.journal_has(m));
        if self.fires(&self.stop_on_block) && stop_now {
            pulse_cutover::stop::request_for_this_thread();
        }
        if self.fires(&self.block_outage) {
            return Err("http://mock/v1/chain/get_block: connection reset".into());
        }
        let mut b = halt::PairSource::block(self, block_num)?;
        if block_num == self.bare_block_at.get() {
            let o = b.as_object_mut().unwrap();
            o.remove("transactions");
            o.remove("transaction_mroot");
        }
        Ok(b)
    }
    fn source_producer(&self, producer: &str) -> Result<Option<Value>, String> {
        if producer == "bp1" {
            return Ok(Some(json!({"owner": "bp1", "is_active": 1, "total_votes": "1.0",
                "producer_key": pulse_cutover::keys::format_legacy_public(&producer_pub()), "url": "", "location": 0})));
        }
        // Per-node identity tests: bp2..bp4 are registered with their schedule keys.
        Ok(PRODUCERS[1..].contains(&producer).then(|| {
            json!({"owner": producer, "is_active": 1, "total_votes": "1.0", "producer_key": producer_key(producer),
                "url": "", "location": 0})
        }))
    }
    fn source_table_rows(&self, code: &str, table: &str) -> Result<Vec<Value>, String> {
        assert_eq!((code, table), ("cutover", "ceremony"));
        Ok(self.ceremony_rows.borrow().clone())
    }
    fn producer_paused(&self) -> Result<bool, String> {
        Ok(self.paused.get())
    }
    fn source_producer_schedule(&self) -> Result<Option<Value>, String> {
        let original = json!({"active": schedule_json(), "pending": null, "proposed": null});
        if self.head.get() < self.schedule_change_at.get() {
            return Ok(Some(original));
        }
        Ok(Some(
            self.live_schedule.borrow().clone().unwrap_or(original),
        ))
    }
    fn pause(&self) -> Result<(), String> {
        self.events.borrow_mut().push("pause".into());
        self.agent_pauses.set(self.agent_pauses.get() + 1);
        self.paused.set(true);
        Ok(())
    }
    fn resume(&self) -> Result<(), String> {
        self.events.borrow_mut().push("resume".into());
        self.resumes.set(self.resumes.get() + 1);
        self.paused.set(false);
        Ok(())
    }
    fn create_snapshot(&self) -> Result<SnapshotResult, String> {
        Err("this world only schedules snapshots".into())
    }
    fn schedule_snapshot(&self, height: u64) -> Result<(), String> {
        self.scheduled_h.set(height);
        std::fs::write(
            self.dir.join("cut-facts.env"),
            format!(
                "CUT_HEIGHT={height}\nCUT_BLOCK_ID={}\nCHAIN_ID={}\n",
                self.block_id(height),
                hex::encode(CHAIN_ID)
            ),
        )
        .unwrap();
        Ok(())
    }
    fn actor_whitelist(&self) -> Result<Option<Vec<String>>, String> {
        self.events.borrow_mut().push("read:whitelist".into());
        Ok(Some(self.whitelist.borrow().clone()))
    }
    fn set_actor_whitelist(&self, actors: &[String]) -> Result<(), String> {
        *self.whitelist.borrow_mut() = actors.to_vec();
        self.events
            .borrow_mut()
            .push(format!("lock:{}", actors.join(",")));
        self.lock_log
            .borrow_mut()
            .push((self.head.get(), self.paused.get(), actors.to_vec()));
        Ok(())
    }
    fn target_info(&self) -> Result<Option<ChainInfo>, String> {
        if !self.ignited.get() {
            return Ok(None);
        }
        let traffic = self.hooks.borrow().iter().any(|h| h == "resume-traffic");
        let polls = self.target_polls.get() + 1;
        self.target_polls.set(polls);
        Ok(Some(self.info(if traffic { H + polls } else { H })))
    }
    fn public_info(&self, _public_url: &str) -> Result<Option<ChainInfo>, String> {
        Ok(Some(self.info(self.head.get())))
    }
    fn ignite(&self) -> Result<String, String> {
        self.hooks.borrow_mut().push("IGNITE".into());
        self.ignited.set(true);
        Ok("ignited".into())
    }
    fn run_hook(&self, cmd: &str) -> Result<String, String> {
        self.hooks.borrow_mut().push(cmd.to_string());
        self.events.borrow_mut().push(format!("hook:{cmd}"));
        let halt_cmd = [
            "restart-voter",
            "fake-voter-check",
            "fake-chain-id",
            "fake-scan",
            "fake-attach",
            "fake-verify",
            "fake-create-chain",
        ]
        .iter()
        .any(|c| cmd.contains(c));
        if halt_cmd && self.drop_lock_on_cmd.get() && *self.whitelist.borrow() == sentinel() {
            self.whitelist.borrow_mut().clear();
            self.events.borrow_mut().push("restart".into());
        }
        if self
            .stop_during_cmd
            .borrow()
            .is_some_and(|c| cmd.contains(c))
        {
            pulse_cutover::stop::request_for_this_thread();
        }
        // The voter: once restarted with a platform id it signs and writes its out_file (unless it cannot sign).
        if cmd == "restart-voter" && !self.voter_never_signs.get() {
            let v: Value = serde_json::from_str(
                &std::fs::read_to_string(self.dir.join("voter.json")).unwrap(),
            )
            .unwrap();
            if v["confirmation"]["platform_chain_id"].is_string() {
                let doc = self
                    .voter_writes
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| confirmation(self, "bp1"));
                std::fs::write(self.dir.join("voter-out.json"), doc.to_string()).unwrap();
            }
        }
        if cmd == "stop-voter" {
            match self.voter_stop.get() {
                1 => return Err("exit status 1: Failed to stop xpr-cutover-voter.service".into()),
                2 => {
                    self.events.borrow_mut().push("crash".into());
                    panic!("CRASH-INJECTED: the agent died right after the voter stopped");
                }
                _ => {}
            }
        }
        if cmd.contains("fake-") {
            return pulse_cutover::ops::run_shell(cmd);
        }
        Ok(format!("ran {cmd}"))
    }
    fn get_json(&self, _url: &str) -> Result<Option<Value>, String> {
        Ok(None)
    }
    fn now_ms(&self) -> u64 {
        self.now.set(self.now.get() + 25);
        self.now.get()
    }
    fn sleep_ms(&self, ms: u64) {
        self.now.set(self.now.get() + ms);
        if self.dir.join("create-chain.calls").exists() {
            let n = self.restart_after_creation.get();
            if n > 0 {
                self.restart_after_creation.set(n - 1);
                if n == 1 {
                    self.whitelist.borrow_mut().clear();
                    self.paused.set(false);
                    self.events.borrow_mut().push("restart".into());
                }
            }
            let mut f = self.fix_file.borrow_mut();
            if let Some((n, path, text)) = f.as_mut() {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    std::fs::write(&*path, text.as_bytes()).unwrap();
                    *f = None;
                }
            }
        }
    }
}

fn write_script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

const SIDECAR: &str = r#"{"version":2,"source_chain_id":"%s","source_block_id":"%s","account_metadata":[{"name":1,"recv_sequence":3,"auth_sequence":1,"code_sequence":0,"abi_sequence":0},{"name":2,"recv_sequence":2,"auth_sequence":0,"code_sequence":0,"abi_sequence":0}],"global_action_sequence":5,"input_transactions":[]}"#;

/// The upstream pipeline fakes (export, import, compare, fingerprint, create-chain) and the manifest commands
/// (scan, attach, verify). Each records its arguments next to the config.
fn stage_tools(dir: &Path) {
    let d = dir.display();
    write_script(
        &dir.join("fake-export.sh"),
        &format!(
            "#!/bin/sh\nset -e\nsnap=\"$1\"; out=\"$2\"\n\
             sha() {{ if command -v sha256sum >/dev/null 2>&1; then sha256sum \"$1\"; else shasum -a 256 \"$1\"; fi | awk '{{print $1}}'; }}\n\
             mkdir -p \"$out/work/state-history\"\n\
             printf SHIPLOG > \"$out/work/state-history/chain_state_history.log\"\n\
             . {d}/cut-facts.env\n\
             printf '{SIDECAR}' \"$CHAIN_ID\" \"$CUT_BLOCK_ID\" > \"$out/work/deferred-transactions.json\"\n\
             {{ echo \"INPUT_SNAPSHOT_SHA256=$(sha \"$snap\")\"; }} > \"$out/work/manifest.env\"\n"
        ),
    );
    write_script(
        &dir.join("fake-import.sh"),
        &format!(
            "#!/bin/sh\nset -e\n. {d}/cut-facts.env\necho \"$@\" > {d}/import-args.txt\n\
             sha() {{ if command -v sha256sum >/dev/null 2>&1; then sha256sum \"$1\"; else shasum -a 256 \"$1\"; fi | awk '{{print $1}}'; }}\n\
             [ -f \"$4\" ] || {{ echo 'sidecar (4th arg) missing' >&2; exit 2; }}\n\
             printf CKPT > \"$3\"\n\
             printf '{{\"version\":1,\"checkpoint_sha256\":\"%s\",\"checkpoint_revision\":%s,\"source_block_id\":\"%s\",\"source_chain_id\":\"%s\"}}' \
               \"$(sha \"$3\")\" \"$CUT_HEIGHT\" \"$CUT_BLOCK_ID\" \"$CHAIN_ID\" > \"$3.manifest.json\"\n"
        ),
    );
    write_script(
        &dir.join("fake-compare.sh"),
        &format!(
            "#!/bin/sh\n[ -f \"$5\" ] || exit 2\nfor t in {}; do echo \"table $t: rows=1 sha256=aa55\"; done\n",
            pulse_cutover::upstream::REQUIRED_COMPARE_TABLES.join(" ")
        ),
    );
    write_script(
        &dir.join("fake-fingerprint.sh"),
        "#!/bin/sh\necho 'revision 999'\necho 'state_root feedfacecafebeef'\n",
    );
    write_script(
        &dir.join("fake-create-chain.sh"),
        &format!(
            "#!/bin/sh\nset -e\necho run >> {d}/create-chain.calls\n\
             grep -q source_block \"$3\"\n\
             echo SUBNET_ID=2qFyanyVDk2LKrUsUdh3JjtYJYZGqUg9y9QAvMaWdQZZGaLiXY\n\
             echo BLOCKCHAIN_ID={BLOCKCHAIN_ID}\n"
        ),
    );
    // The successor id tool (upstream `xpr_halt_ceremony chain-id --genesis <file>`).
    write_script(
        &dir.join("fake-chain-id.sh"),
        &format!("#!/bin/sh\nset -e\ngrep -q migration_checkpoint_sha256 \"$1\"\ngrep -q migration_schedule_sha256 \"$1\"\necho 'successor chain id:'\necho {SUCCESSOR}\n"),
    );
    // The voter check: the config the agent wrote carries the expected values (fails while voter-check-fails exists).
    write_script(
        &dir.join("fake-voter-check.sh"),
        &format!(
            "#!/bin/sh\n[ -f {d}/voter-check-fails ] && exit 1\n\
             [ -n \"$3\" ] && [ -f {d}/voter-platform-check-fails ] && exit 5\n\
             grep -q \"$2\" \"$1\" || exit 2\n[ -z \"$3\" ] || grep -q \"$3\" \"$1\" || exit 3\necho voter ok\n"
        ),
    );
    // The manifest commands, in upstream's order: scan the contract votes, attach the pair and the source blocks,
    // verify the result. Each appends its name and arguments to manifest-cmds.log.
    write_script(
        &dir.join("fake-scan.sh"),
        &format!(
            "#!/bin/sh\nset -e\necho \"scan $*\" >> {d}/manifest-cmds.log\n\
             [ \"$2 $3 $4 $5 $6 $7\" = \"{} {} 100 200 7 {}\" ] || {{ echo \"window args: $*\" >&2; exit 6; }}\n\
             echo '{{\"votes\":3}}' > \"$1\"\n",
            H - 100,
            H - 1,
            H - 1
        ),
    );
    write_script(
        &dir.join("fake-attach.sh"),
        &format!(
            "#!/bin/sh\nset -e\necho \"attach $*\" >> {d}/manifest-cmds.log\n\
             [ -f \"$2\" ]; [ -f \"$5\" ]\n\
             grep -q '\"halt_height\": {H}' \"$4\"; grep -q '\"pause_height\": {P}' \"$4\"\n\
             n=$(grep -c '\"signature\": \"SIG_K1_' \"$4\"); [ \"$n\" -ge 3 ] || {{ echo \"only $n signatures\" >&2; exit 4; }}\n\
             echo \"$n\" > {d}/attached-signatures\n\
             sed 's/}}$/,\"halt_pair\":true}}/' \"$1\" > \"$3\"\n"
        ),
    );
    write_script(
        &dir.join("fake-verify.sh"),
        &format!(
            "#!/bin/sh\necho \"verify $*\" >> {d}/manifest-cmds.log\n\
             if [ -f {d}/verify-fails ]; then echo 'halt confirmation quorum not met' >&2; exit 1; fi\n\
             grep -q halt_pair \"$1\"; grep -q checkpoint_sha256 \"$1\"\n"
        ),
    );
}

fn config(dir: &Path, halt_extra: &str) -> Config {
    std::fs::write(
        dir.join("genesis-base.json"),
        json!({"initial_timestamp": "2020-04-22T17:00:00",
            "initial_key": pulse_cutover::keys::format_public_k1(&producer_pub()),
            "initial_configuration": {"max_block_cpu_usage": 200000}})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("chain-config-base.json"),
        json!({"system_account": "eosio", "producer_name": "bp1",
            "producer_key": pulse_cutover::keys::format_private_k1(&PRODUCER_SECRET)})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("voter.json"),
        json!({"producer": "bp1", "height": H, "pause_height": P,
            "confirmation": {"out_file": dir.join("voter-out.json").display().to_string()}})
        .to_string(),
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("confirmations")).unwrap();
    let text = format!(
        r#"
journal_path = "{d}/journal.jsonl"
poll_ms = 1

[ceremony]
rehearsal = true
freeze_height = {H}
freeze_strategy = "schedule_at_h"
freeze_lead_blocks = 24
quiescence_polls = 3
import_backend = "upstream"
lock_dir = "{d}/locks"

[source]
rpc_url = "http://mock"
producer_api_url = "http://mock"
snapshot_timeout_secs = 60

[snapshot]
staged_path = "{d}/staged.bin"
dir = "{d}/snapshots"

[target]
metalgo_unit = "mock.service"
rpc_url = "http://127.0.0.1:9650/ext/bc/{{blockchain_id}}/rpc"
quorum_timeout_secs = 60
live_sustain_secs = 1
create_chain_cmd = "sh {d}/fake-create-chain.sh {{genesis}} {{chain_config}} {{manifest}}"
chain_config_dir = "{d}/chain-configs"

[upstream]
work_dir = "{d}/upstream-work"
export_cmd = "sh {d}/fake-export.sh {{snapshot}} {{export_dir}}"
import_bin = "{d}/fake-import.sh"
fingerprint_bin = "{d}/fake-fingerprint.sh"
compare_bin = "{d}/fake-compare.sh"
genesis_base = "{d}/genesis-base.json"
chain_config_base = "{d}/chain-config-base.json"

[hooks]
on_freeze = "freeze-writes"
post_ignite = "resume-traffic"
on_live = "flip-gateway"
on_abort = "reopen-writes"

[halt_ceremony]
stop_height = {P}
min_stop_window_blocks = 20
pause_timeout_secs = 120
ceremony_contract = "cutover"
declaration_digest = "{DECL_DIGEST}"
schedule_version = 7
schedule_sha256 = "{pin}"
quiescence_min_ms = 50
lag_window_ms = 1000
successor_id_cmd = "sh {d}/fake-chain-id.sh {{genesis}}"
declaration_window_blocks = 100
confirmation_lag_blocks = 200
capture_dir = "{d}/capture"
voter_config = "{d}/voter.json"
voter_restart_cmd = "restart-voter"
voter_check_cmd = "sh {d}/fake-voter-check.sh {{voter_config}} {{checkpoint_sha256}} {{platform_chain_id}}"
voter_stop_cmd = "stop-voter"
confirmations_dir = "{d}/confirmations"
committee_size = 4
confirmations_timeout_secs = 30
manifest_cmds = [
  "sh {d}/fake-scan.sh {{fragment}} {{decl_from}} {{decl_to}} {{max_declaration_lag}} {{max_confirmation_lag}} {{schedule_version}} {{singleton_block}}",
  "sh {d}/fake-attach.sh {{checkpoint_manifest}} {{block_h}} {{manifest_out}} {{confirmation}} {{fragment}} {{post_pairs}}",
  "sh {d}/fake-verify.sh {{manifest_out}} {{checkpoint}} {{genesis}}",
]
{halt_extra}
"#,
        d = dir.display(),
        pin = schedule_pin(),
    );
    let path = dir.join("ceremony.toml");
    std::fs::write(&path, text).unwrap();
    Config::load(&path).unwrap()
}

/// One producer's single-signature confirmation of this ceremony (what its voter writes to `out_file`), signed with
/// that producer's block-signing key over the upstream confirmation digest.
fn confirmation(w: &World, producer: &str) -> Value {
    sign_confirmation(
        json!({"version": 3, "declaration_digest": DECL_DIGEST, "halt_height": H, "pause_height": P,
            "pause_block_id": w.block_id(P), "halt_block_id": w.block_id(H),
            "checkpoint_sha256": sha256_hex(CHECKPOINT_BYTES), "new_chain_id": SUCCESSOR,
            "platform_chain_id": PLATFORM_HEX}),
        producer,
    )
}

/// `body` (without signatures) signed by `producer`.
fn sign_confirmation(mut body: Value, producer: &str) -> Value {
    body.as_object_mut().unwrap().remove("signatures");
    let digest = halt::confirmation_digest(&body).unwrap();
    let sig = pulse_cutover::keys::sign_k1(&producer_secret(producer), &digest).unwrap();
    body["signatures"] =
        json!([{"producer": producer, "key": producer_key(producer), "signature": sig}]);
    body
}

fn drop_confirmations(w: &World, producers: &[&str]) {
    for p in producers {
        std::fs::write(
            w.dir.join("confirmations").join(format!("{p}.json")),
            confirmation(w, p).to_string(),
        )
        .unwrap();
    }
}

fn run(cfg: &Config, w: &World) -> Result<State, String> {
    let (journal, recovered) = Journal::open(&cfg.journal_path).unwrap();
    let mut m = Machine::new(cfg, w, journal, recovered);
    m.run()
}

fn entries(cfg: &Config) -> Vec<Value> {
    std::fs::read_to_string(&cfg.journal_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn transition(cfg: &Config, state: &str) -> Option<Value> {
    entries(cfg)
        .into_iter()
        .find(|v| v["kind"] == "transition" && v["state"] == state)
}

fn error_message(cfg: &Config) -> String {
    entries(cfg)
        .into_iter()
        .filter(|v| v["kind"] == "error")
        .map(|v| v["data"]["message"].as_str().unwrap_or("").to_string())
        .next_back()
        .unwrap_or_default()
}

/// The HALTED transition's (reason, detail): a halt is one durable record.
fn halt_reason(cfg: &Config) -> (String, Value) {
    let t = transition(cfg, "HALTED").expect("HALTED");
    (
        t["data"]["reason"].as_str().unwrap_or("").to_string(),
        t["data"]["detail"].clone(),
    )
}

fn restarts(w: &World) -> usize {
    w.hooks
        .borrow()
        .iter()
        .filter(|h| *h == "restart-voter")
        .count()
}

/// A run that ends holding the lock (the halt ceremony's STRANDED): the test's SIGTERM stops it at a safe point.
fn run_to_stop(cfg: &Config, w: &World) {
    let r = run(cfg, w);
    pulse_cutover::stop::clear_for_this_thread();
    assert!(
        matches!(&r, Err(e) if e.starts_with(pulse_cutover::stop::STOPPED)),
        "{r:?}"
    );
    assert!(transition(cfg, "STRANDED").is_some(), "stranded first");
}

/// An operator rollback: the terminal state, and the steps that failed (never discarded).
fn rollback(cfg: &Config, w: &World, force_stranded: bool) -> Result<(State, Vec<String>), String> {
    let (journal, recovered) = Journal::open(&cfg.journal_path).unwrap();
    let mut m = Machine::new(cfg, w, journal, recovered);
    m.operator_rollback_opts(false, force_stranded)
        .map(|o| (o.state, o.failed))
}

/// A run that ends HALTED while holding the lock: the test's SIGTERM stops it.
fn run_to_halt(cfg: &Config, w: &World) -> String {
    let r = run(cfg, w);
    pulse_cutover::stop::clear_for_this_thread();
    let e = r.unwrap_err();
    assert!(
        e.contains("HALTED") && e.contains(pulse_cutover::stop::STOPPED),
        "{e}"
    );
    e
}

fn sentinel() -> Vec<String> {
    vec![ADMISSION_LOCK_SENTINEL.to_string()]
}

#[test]
fn halt_goes_live_on_the_voters_pause_without_ever_pausing_itself() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
    assert!(
        w.capture_err.borrow().is_none(),
        "{:?}",
        w.capture_err.borrow()
    );

    // No self-pause: the producer was paused by its voter, and the agent adopted that pause.
    assert_eq!(
        w.agent_pauses.get(),
        0,
        "the agent must never pause the producer itself"
    );
    assert_eq!(w.resumes.get(), 0);
    let e = entries(&cfg);
    assert!(e
        .iter()
        .any(|v| v["data"]["side_effect"] == "source_pause" && v["data"]["adopted"] == true));
    assert!(!e
        .iter()
        .any(|v| v["data"]["side_effect"] == "source_pause" && v["data"]["adopted"] != true));

    // The lock was set once, at H - lead, and was still in place when the voter paused the producer.
    let log = w.lock_log.borrow().clone();
    assert_eq!(log[0].2, sentinel());
    assert!(
        log[0].0 >= H - 24 && log[0].0 < H,
        "locked at the freeze: {log:?}"
    );
    assert!(!log[0].1, "locked before any pause");
    assert!(
        log.iter().all(|(_, _, l)| *l == sentinel()),
        "never lifted: {log:?}"
    );
    let at_pause = w.hooks_at_pause.borrow().clone().unwrap();
    assert!(at_pause.contains(&"freeze-writes".to_string()));
    assert!(!at_pause.contains(&"reopen-writes".to_string()));

    // The cut is exactly H; the audit covered H+1 up to the paused head, at or past P.
    let snap = transition(&cfg, "SNAPSHOTTED").unwrap();
    assert_eq!(snap["data"]["cut_height"], H);
    assert!(snap["data"]["head_at_pause"].as_u64().unwrap() >= P);
    assert_eq!(snap["data"]["halt_stop_height"], P);
    assert_eq!(snap["data"]["burnoff_transactions"], 0);

    // The import read the cut snapshot, held to the published schedule hash.
    let args = std::fs::read_to_string(dir.path().join("import-args.txt")).unwrap();
    let snap_file = format!("snapshot-{}.bin", w.block_id(H));
    assert!(
        args.contains(&format!(
            "--leap-snapshot {}",
            dir.path().join("snapshots").join(&snap_file).display()
        )) && args
            .trim_end()
            .ends_with(&format!("--schedule-sha256 {}", schedule_pin())),
        "{args}"
    );
    // The migration genesis pins the published schedule hash (and the checkpoint) before the successor id is taken.
    let genesis: Value = serde_json::from_str(
        &std::fs::read_to_string(
            dir.path()
                .join(format!("upstream-work/migration-genesis-{H}.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(genesis["migration_schedule_sha256"], json!(schedule_pin()));

    // The chain config pins this node's own checkpoint.
    let own = sha256_hex(CHECKPOINT_BYTES);
    let cc: Value = serde_json::from_str(
        &std::fs::read_to_string(
            dir.path()
                .join(format!("upstream-work/chain-config-{H}.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(cc["migration_local_checkpoint_sha256"], json!(own));

    // The voter was fed this node's own checkpoint and genesis, and restarted once.
    let voter: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("voter.json")).unwrap())
            .unwrap();
    assert_eq!(voter["confirmation"]["checkpoint_sha256"], json!(own));
    assert_eq!(
        voter["confirmation"]["migration_genesis"],
        json!(dir
            .path()
            .join(format!("upstream-work/migration-genesis-{H}.json"))
            .display()
            .to_string())
    );
    assert_eq!(
        voter["confirmation"]["out_file"],
        json!(dir.path().join("voter-out.json").display().to_string()),
        "other fields kept"
    );
    // The second feed waited for the voter's signed confirmation.
    assert!(std::fs::read_to_string(&cfg.journal_path)
        .unwrap()
        .contains("voter_signed"));
    // After chain creation: this node's own blockchain id, as the hex the voter binds; the voter restarted again.
    assert_eq!(voter["confirmation"]["platform_chain_id"], PLATFORM_HEX);
    assert_eq!(restarts(&w), 2);
    let e = entries(&cfg);
    let pos = |k: &str| e.iter().position(|v| !v["data"][k].is_null()).unwrap();
    assert!(pos("target_blockchain_id") < pos("halt_voter_platform_fed"));
    assert!(pos("halt_voter_platform_fed") < pos("halt_manifest_cmd"));
    // Every confirmation expectation is this node's own and none is skipped.
    let exp = &e[pos("halt_confirmation_expect")]["data"]["halt_confirmation_expect"];
    assert_eq!(exp["platform_chain_id"], PLATFORM_HEX);
    assert_eq!(exp["new_chain_id"], SUCCESSOR);
    assert_eq!(exp["declaration_digest"], DECL_DIGEST);
    assert_eq!(
        exp["checkpoint_sha256"],
        json!(sha256_hex(CHECKPOINT_BYTES))
    );

    // The manifest commands ran in order, after chain creation and before ignition, with the whole window.
    let cmds = std::fs::read_to_string(dir.path().join("manifest-cmds.log")).unwrap();
    let names: Vec<&str> = cmds.lines().map(|l| l.split(' ').next().unwrap()).collect();
    assert_eq!(names, ["scan", "attach", "verify"]);
    let attach = cmds.lines().nth(1).unwrap();
    assert_eq!(attach.matches("--post-block").count() as u64, P - H);
    assert!(
        attach.contains(&format!("block-{}.json", H + 1))
            && attach.contains(&format!("block-{P}.state.json"))
    );
    let hooks = w.hooks.borrow().clone();
    let pos = |pred: &dyn Fn(&String) -> bool| hooks.iter().position(pred).unwrap();
    assert!(pos(&|h| h.contains("fake-create-chain")) < pos(&|h| h.contains("fake-scan")));
    assert!(pos(&|h| h.contains("fake-verify")) < pos(&|h| h == "IGNITE"));

    // The boot manifest is the halt manifest, and the journal pins its sha256.
    let manifest = dir
        .path()
        .join(format!("upstream-work/boot-{H}.manifest.json"));
    let text = std::fs::read(&manifest).unwrap();
    assert!(String::from_utf8_lossy(&text).contains("halt_pair"));
    let rec = pulse_cutover::journal::Journal::replay(&cfg.journal_path).unwrap();
    assert_eq!(
        rec.boot_manifest_sha256.as_deref(),
        Some(sha256_hex(&text).as_str())
    );
    assert_eq!(
        rec.halt_manifest_sha256.as_deref(),
        Some(sha256_hex(&text).as_str())
    );
    let merged: Value = serde_json::from_str(
        &std::fs::read_to_string(
            dir.path()
                .join(format!("upstream-work/halt-confirmation-{H}.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(merged["signatures"].as_array().unwrap().len(), 3);
}

#[test]
fn halt_strands_with_the_lock_held_when_the_voter_never_pauses() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let mut cfg = config(dir.path(), "");
    cfg.halt_ceremony.as_mut().unwrap().pause_timeout_secs = 5;
    let w = World::new(dir.path());
    w.voter_on.set(false);
    w.capture_on.set(false);
    // While the agent holds the lock, a nodeos restart drops it; the next hold tick puts it back.
    w.restart_at.set(P + 300);
    w.stop_on_hold.set(false);
    w.stop_after_infos.set(800);
    run_to_stop(&cfg, &w);
    let reason = transition(&cfg, "STRANDED").unwrap()["data"]["reason"].clone();
    assert!(
        reason
            .as_str()
            .unwrap()
            .contains("not paused at the agreed stop height P"),
        "{reason}"
    );
    assert_eq!(w.agent_pauses.get(), 0);
    assert_eq!(w.resumes.get(), 0);
    assert!(
        !w.hooks.borrow().contains(&"reopen-writes".to_string()),
        "writes never reopened"
    );
    let log = w.lock_log.borrow().clone();
    assert!(
        log.iter().all(|(_, _, l)| *l == sentinel()),
        "never lifted: {log:?}"
    );
    assert!(
        log.len() >= 2 && log.last().unwrap().0 >= P + 300,
        "re-asserted after the restart: {log:?}"
    );
    assert_eq!(*w.whitelist.borrow(), sentinel());
    assert!(std::fs::read_to_string(&cfg.journal_path)
        .unwrap()
        .contains("halt_holding_lock"));

    // A plain rollback refuses (the voter may still be armed); the operator's explicit one reopens.
    let e = rollback(&cfg, &w, false).unwrap_err();
    assert!(
        e.contains("stop the voter") && e.contains("Nothing was changed"),
        "{e}"
    );
    assert_eq!(*w.whitelist.borrow(), sentinel());
    assert_eq!(rollback(&cfg, &w, true), Ok((State::Aborted, vec![])));
    assert!(w.hooks.borrow().contains(&"reopen-writes".to_string()));
    assert_eq!(
        *w.whitelist.borrow(),
        Vec::<String>::new(),
        "the original list is restored"
    );
}

#[test]
fn halt_a_late_voter_pauses_into_a_still_locked_producer() {
    // The voter pauses only after the agent's pause timeout: the agent stranded with the lock held, so nothing
    // reopened in between and the late pause lands on a locked, frozen producer.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let mut cfg = config(dir.path(), "");
    cfg.halt_ceremony.as_mut().unwrap().pause_timeout_secs = 5;
    let w = World::new(dir.path());
    w.voter_at.set(P + 260);
    w.capture_on.set(false);
    w.stop_on_hold.set(false);
    w.stop_after_infos.set(900);
    run_to_stop(&cfg, &w);
    let stranded_head = transition(&cfg, "STRANDED").unwrap();
    assert!(w.paused.get(), "the late voter paused");
    let at_pause = w.hooks_at_pause.borrow().clone().unwrap();
    assert!(!at_pause.contains(&"reopen-writes".to_string()));
    assert!(!w.hooks.borrow().contains(&"reopen-writes".to_string()));
    assert!(w.lock_log.borrow().iter().all(|(_, _, l)| *l == sentinel()));
    assert_eq!((w.agent_pauses.get(), w.resumes.get()), (0, 0));
    assert!(stranded_head["data"]["reason"]
        .as_str()
        .unwrap()
        .contains("not paused"));
}

#[test]
fn halt_a_crash_between_h_and_p_puts_the_lock_back_before_anything_else() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    // nodeos restarts at H+10 (dropping the lock) and the agent dies with it.
    w.crash_at.set(H + 10);
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&cfg, &w)));
    assert!(crashed.is_err(), "the agent died");
    assert_eq!(
        *w.whitelist.borrow(),
        Vec::<String>::new(),
        "the restart dropped the lock"
    );
    let crash_at = w.events.borrow().iter().position(|e| e == "crash").unwrap();
    let head_at_crash = w.head.get();
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
    // What matters for safety between the restart and the re-lock: the producer runs unlocked, and every block it
    // builds in that time could carry a transaction. So: (1) the first MUTATION after the crash is the re-lock (no hook,
    // pause, resume or other whitelist before it); (2) before it the agent only reads, and reads the chain head at most
    // twice (the run's own head read, then FROZEN's lock check reads the whitelist and re-applies it). In this world
    // each head read produces one block, so this bounds the unlocked window to two blocks.
    let after: Vec<String> = w.events.borrow()[crash_at + 1..].to_vec();
    let relock = after
        .iter()
        .position(|e| *e == format!("lock:{ADMISSION_LOCK_SENTINEL}"))
        .expect("re-locked");
    let before = &after[..relock];
    assert!(
        before.iter().all(|e| e == "info" || e.starts_with("read:")),
        "only reads before the re-lock: {before:?}"
    );
    assert!(
        before.iter().filter(|e| *e == "info").count() <= 2,
        "{before:?}"
    );
    let relock_head = w
        .lock_log
        .borrow()
        .iter()
        .find(|(h, _, _)| *h >= head_at_crash)
        .unwrap()
        .0;
    assert!(
        relock_head <= head_at_crash + 2,
        "re-locked at {relock_head}, crash at {head_at_crash}"
    );
    assert_eq!(w.agent_pauses.get(), 0);
}

#[test]
fn halt_audit_catches_a_transaction_between_p_and_the_paused_head() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    // The network stops 4 blocks after this producer's voter paused it; one of those blocks carries a transaction.
    w.overshoot.set(4);
    w.tx_at.borrow_mut().insert(P + 2, 1);
    w.capture_on.set(false);
    w.stop_after_infos.set(600);
    run_to_stop(&cfg, &w);
    let st = transition(&cfg, "STRANDED").unwrap();
    assert!(st["data"]["reason"]
        .as_str()
        .unwrap()
        .starts_with("transactions landed after the cut"));
    assert_eq!(st["data"]["detail"]["blocks"][0]["block"], P + 2);
    assert!(transition(&cfg, "SNAPSHOTTED").is_none());
    assert_eq!(w.agent_pauses.get(), 0);
    assert_eq!(
        w.resumes.get(),
        0,
        "the voter's pause is never resumed by the agent"
    );
    assert_eq!(
        *w.whitelist.borrow(),
        sentinel(),
        "a paused producer keeps the lock"
    );
}

#[test]
fn halt_audit_catches_a_transaction_inside_h_plus_one_to_p() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    w.tx_at.borrow_mut().insert(H + 5, 2);
    w.capture_on.set(false);
    w.stop_after_infos.set(600);
    run_to_stop(&cfg, &w);
    let st = transition(&cfg, "STRANDED").unwrap();
    assert!(st["data"]["reason"]
        .as_str()
        .unwrap()
        .starts_with("transactions landed after the cut"));
    assert_eq!(st["data"]["detail"]["blocks"][0]["block"], H + 5);
    assert_eq!(st["data"]["detail"]["burnoff_transactions"], 2);
    assert!(!w.hooks.borrow().contains(&"reopen-writes".to_string()));
    assert_eq!((w.agent_pauses.get(), w.resumes.get()), (0, 0));
}

#[test]
fn halt_refuses_to_freeze_before_the_declaration_is_finalized() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    *w.ceremony_rows.borrow_mut() = vec![json!({"h": H, "finalized": 0})];
    assert_eq!(run(&cfg, &w), Ok(State::Aborted));
    assert!(error_message(&cfg).contains("declaration is not finalized"));
    assert!(transition(&cfg, "FROZEN").is_none());
    assert!(w.lock_log.borrow().is_empty(), "nothing locked");
    assert!(!w.hooks.borrow().contains(&"freeze-writes".to_string()));

    // A FINALIZED row of another roster (another digest) is refused the same way, with nothing frozen.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    let mut r = ceremony_row();
    r["declaration_digest"] = json!("ab".repeat(32));
    *w.ceremony_rows.borrow_mut() = vec![r];
    assert_eq!(run(&cfg, &w), Ok(State::Aborted));
    assert!(error_message(&cfg).contains("declaration is not finalized"));
    let err = entries(&cfg)
        .into_iter()
        .find(|v| v["kind"] == "error")
        .unwrap();
    assert!(err["data"]["detail"]["problem"]
        .as_str()
        .unwrap()
        .contains("declaration_digest"));
    assert!(w.lock_log.borrow().is_empty() && transition(&cfg, "FROZEN").is_none());
}

#[test]
fn halt_manifest_verify_failure_stops_before_ignition() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    std::fs::write(dir.path().join("verify-fails"), "").unwrap();
    run_to_halt(&cfg, &w);
    let (reason, detail) = halt_reason(&cfg);
    assert!(
        reason.contains("manifest command 3 of 3 failed"),
        "{reason}"
    );
    assert!(
        detail["error"].as_str().unwrap().contains("quorum not met"),
        "{detail}"
    );
    assert!(
        !w.hooks.borrow().contains(&"IGNITE".to_string()),
        "never ignited"
    );
    assert!(!std::fs::read_to_string(&cfg.journal_path)
        .unwrap()
        .contains("ignite_started"));
    // The boot manifest was not replaced by the unverified one.
    let manifest = std::fs::read_to_string(
        dir.path()
            .join(format!("upstream-work/boot-{H}.manifest.json")),
    )
    .unwrap();
    assert!(!manifest.contains("halt_pair"));
}

#[test]
fn halt_resume_after_a_confirmation_timeout_neither_refeeds_the_voter_nor_rebuilds_the_chain() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    // A coordinator-supplied checkpoint already sits in the voter config: the agent replaces it with its own.
    std::fs::write(
        dir.path().join("voter.json"),
        json!({"producer": "bp1", "confirmation": {"checkpoint_sha256": "9".repeat(64), "coordinator_url": "http://coord"}})
            .to_string(),
    )
    .unwrap();
    // Two of four confirmations: no quorum (2 x 3 = 6 is not > 8) before the timeout.
    drop_confirmations(&w, &["bp1", "bp2"]);
    run_to_halt(&cfg, &w);
    let (reason, detail) = halt_reason(&cfg);
    assert!(reason.contains("no quorum of confirmations"), "{reason}");
    assert_eq!(detail["confirmations"]["signed"], 2);
    assert_eq!(detail["confirmations"]["needed"], 3);
    let voter: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("voter.json")).unwrap())
            .unwrap();
    assert_eq!(
        voter["confirmation"]["checkpoint_sha256"],
        json!(sha256_hex(CHECKPOINT_BYTES))
    );
    assert_eq!(
        voter["confirmation"]["coordinator_url"], "http://coord",
        "other fields kept"
    );
    assert_eq!(
        restarts(&w),
        2,
        "the feed after VERIFIED and the platform id after creation"
    );

    // The third confirmation arrives; an operator clears the seal (what `unhalt` journals) and re-runs.
    drop_confirmations(&w, &["bp3"]);
    {
        let (mut j, _) = Journal::open(&cfg.journal_path).unwrap();
        j.evidence(
            State::Halted,
            json!({"unhalted_by": "test", "returning_to": "VERIFIED"}),
        )
        .unwrap();
        j.transition(State::Verified, json!({"unhalted": true}))
            .unwrap();
    }
    w.stop_on_hold.set(false);
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
    assert_eq!(
        restarts(&w),
        2,
        "the journaled voter feeds are not repeated"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("create-chain.calls"))
            .unwrap()
            .lines()
            .count(),
        1,
        "the chain is created once"
    );
}

#[test]
fn halt_one_dissenting_or_duplicate_file_does_not_veto_the_quorum() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    std::fs::write(
        dir.path().join("confirmations/bp1-again.json"),
        confirmation(&w, "bp1").to_string(),
    )
    .unwrap();
    let mut other = confirmation(&w, "bp4");
    other["pause_height"] = json!(P + 1);
    let other = sign_confirmation(other, "bp4");
    std::fs::write(dir.path().join("confirmations/bp4.json"), other.to_string()).unwrap();
    std::fs::write(dir.path().join("confirmations/garbage.json"), "[1,2,3]").unwrap();
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
    let text = std::fs::read_to_string(&cfg.journal_path).unwrap();
    let ignored: Vec<Value> = entries(&cfg)
        .into_iter()
        .filter_map(|v| v["data"].get("halt_confirmation_ignored").cloned())
        .collect();
    assert_eq!(ignored.len(), 3, "{ignored:#?}");
    assert!(text.contains("duplicate: producer bp1"));
    assert!(text.contains("pause_height"));
    assert!(text.contains("malformed"));
    let merged: Value = serde_json::from_str(
        &std::fs::read_to_string(
            dir.path()
                .join(format!("upstream-work/halt-confirmation-{H}.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        merged["signatures"].as_array().unwrap().len(),
        3,
        "bp1 counted once, bp4 not at all"
    );
}

#[test]
fn halt_a_confirmation_still_being_written_is_retried_until_it_parses() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    drop_confirmations(&w, &["bp1", "bp2"]);
    let full = confirmation(&w, "bp3").to_string();
    let path = dir.path().join("confirmations/bp3.json");
    std::fs::write(&path, &full[..full.len() / 2]).unwrap();
    *w.fix_file.borrow_mut() = Some((5, path, full));
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
    let waited = entries(&cfg)
        .into_iter()
        .find_map(|v| v["data"].get("awaiting_halt_confirmations").cloned())
        .expect("waited for the quorum");
    assert_eq!(waited["signed"], 2);
    assert!(waited["pending"][0]["file"]
        .as_str()
        .unwrap()
        .ends_with("bp3.json"));
    assert!(!std::fs::read_to_string(&cfg.journal_path)
        .unwrap()
        .contains("halt_confirmation_ignored"));
}

#[test]
fn halt_confirmations_of_another_platform_id_name_the_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    for p in ["bp1", "bp2", "bp3"] {
        let mut c = confirmation(&w, p);
        c["platform_chain_id"] = json!("12".repeat(32));
        let c = sign_confirmation(c, p);
        std::fs::write(
            dir.path().join(format!("confirmations/{p}.json")),
            c.to_string(),
        )
        .unwrap();
    }
    run_to_halt(&cfg, &w);
    let (reason, _) = halt_reason(&cfg);
    assert!(
        reason.contains("every host must create or join the SAME chain")
            && reason.contains(&"12".repeat(32)),
        "{reason}"
    );
    assert!(!w.hooks.borrow().contains(&"IGNITE".to_string()));
}

#[test]
fn halt_config_validation_and_production_problems() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let text = std::fs::read_to_string(dir.path().join("ceremony.toml")).unwrap();
    let load = |t: String| {
        let p = dir.path().join("variant.toml");
        std::fs::write(&p, t).unwrap();
        Config::load(&p)
    };
    // P within the window, past H.
    assert!(
        load(text.replace(&format!("stop_height = {P}"), "stop_height = 130"))
            .unwrap_err()
            .contains("only 10 blocks")
    );
    assert!(
        load(text.replace(&format!("stop_height = {P}"), &format!("stop_height = {H}")))
            .unwrap_err()
            .contains("must be past H")
    );
    // Producer, schedule_at_h, upstream only.
    assert!(load(text.replace(
        "freeze_strategy = \"schedule_at_h\"",
        "freeze_strategy = \"pause_at_h\""
    ))
    .unwrap_err()
    .contains("schedule_at_h"));
    assert!(load(text.replace("voter_config = ", "# voter_config = "))
        .unwrap_err()
        .contains("voter_restart_cmd needs"));
    // `run` refuses an unknown P.
    let no_p = load(text.replace(&format!("stop_height = {P}"), "")).unwrap();
    assert!(no_p
        .ensure_h_known()
        .unwrap_err()
        .contains("stop_height is 0"));
    assert!(cfg.ensure_h_known().is_ok());
    // ... and an unknown declaration digest, or (with the contract check) schedule version.
    let no_d = load(text.replace(&format!("declaration_digest = \"{DECL_DIGEST}\""), "")).unwrap();
    assert!(no_d
        .ensure_h_known()
        .unwrap_err()
        .contains("declaration_digest is not set"));
    let no_v_text = text.replace("schedule_version = 7", "");
    assert!(load(no_v_text.clone())
        .unwrap_err()
        .contains("uses {schedule_version}"));
    let no_v = load(
        no_v_text
            .replace(" {{schedule_version}}", "")
            .replace(" {schedule_version}", ""),
    )
    .unwrap();
    assert!(no_v
        .ensure_h_known()
        .unwrap_err()
        .contains("schedule_version is not set"));
    // Every placeholder must be one the agent fills in; K and J are required where used, and J covers P - H.
    assert!(
        load(text.replace("{fragment} {decl_from}", "{fragment} {decl_fom}"))
            .unwrap_err()
            .contains("unknown placeholder {decl_fom}")
    );
    assert!(load(text.replace("declaration_window_blocks = 100", ""))
        .unwrap_err()
        .contains("declaration_window_blocks (K)"));
    assert!(load(text.replace(
        "confirmation_lag_blocks = 200",
        "confirmation_lag_blocks = 59"
    ))
    .unwrap_err()
    .contains("below P - H = 60"));
    assert!(load(text.replace(
        "declaration_window_blocks = 100",
        "declaration_window_blocks = 120"
    ))
    .unwrap_err()
    .contains("reaches below block 1"));
    assert!(load(text.replace(DECL_DIGEST, "xyz"))
        .unwrap_err()
        .contains("not 64 hex"));
    // The successor id is computed in every halt ceremony, rehearsal or not; the voter is restarted (or by hand, then
    // checked).
    assert!(
        load(text.replace("successor_id_cmd = ", "# successor_id_cmd = "))
            .unwrap_err()
            .contains("successor_id_cmd is required")
    );
    assert!(
        load(text.replace("voter_restart_cmd = ", "# voter_restart_cmd = "))
            .unwrap_err()
            .contains("voter_manual_restart")
    );
    assert!(load(
        text.replace(
            "voter_restart_cmd = ",
            "voter_manual_restart = true\n# voter_restart_cmd = "
        )
        .replace("voter_check_cmd = ", "# voter_check_cmd = ")
    )
    .unwrap_err()
    .contains("voter_manual_restart needs voter_check_cmd"));
    assert!(load(text.replace(
        "voter_restart_cmd = ",
        "voter_manual_restart = true\n# voter_restart_cmd = "
    ))
    .is_ok());
    // A real cut needs the contract check, the voter feed, restart, check and stop, the manifest commands and a
    // quiescence of one schedule round.
    let mut real = cfg.clone();
    real.ceremony.rehearsal = false;
    {
        let hc = real.halt_ceremony.as_mut().unwrap();
        hc.ceremony_contract = None;
        hc.voter_config = None;
        hc.voter_restart_cmd = None;
        hc.voter_check_cmd = None;
        hc.voter_stop_cmd = None;
        hc.manifest_cmds.clear();
    }
    let probs = real.production_problems().join("\n");
    for k in [
        "ceremony_contract",
        "voter_config",
        "voter_restart_cmd",
        "voter_check_cmd",
        "voter_stop_cmd",
        "manifest_cmds",
        "quiescence_min_ms",
    ] {
        assert!(probs.contains(&format!("halt_ceremony.{k}")), "{probs}");
    }
    let halt_probs: Vec<String> = cfg
        .production_problems()
        .into_iter()
        .filter(|p| p.contains("halt_ceremony"))
        .collect();
    assert_eq!(
        halt_probs.len(),
        2,
        "only the shortened test quiescence and lag window: {halt_probs:?}"
    );
    assert!(halt_probs[0].contains("quiescence_min_ms = 50"));
    assert!(halt_probs[1].contains("lag_window_ms = 1000"));
    // The default quiescence is one schedule round: committee_size x 12 blocks x 500 ms.
    assert_eq!(
        load(text.replace("quiescence_min_ms = 50", ""))
            .unwrap()
            .halt_ceremony
            .unwrap()
            .quiescence_ms(),
        4 * 6000
    );
    let mut full = cfg.halt_ceremony.clone().unwrap();
    full.quiescence_min_ms = None;
    full.committee_size = 21;
    assert_eq!(full.quiescence_ms(), 126_000);
    // The poll count is raised to cover the window whatever the poll interval.
    use pulse_cutover::machine::halt_quiescence_polls;
    assert_eq!(halt_quiescence_polls(6, 500, 6000), 12);
    assert_eq!(halt_quiescence_polls(6, 250, 6000), 24);
    assert_eq!(halt_quiescence_polls(20, 500, 6000), 20);
    assert_eq!(halt_quiescence_polls(3, 0, 50), 50);
}

#[test]
fn halt_off_leaves_the_import_vector_and_chain_config_unchanged() {
    // The same world and tools without [halt_ceremony]: the agent pauses the producer itself, the import gets no
    // --leap-snapshot, and the chain config has no local checkpoint pin.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let text = std::fs::read_to_string(dir.path().join("ceremony.toml")).unwrap();
    let plain = text[..text.find("[halt_ceremony]").unwrap()].to_string();
    std::fs::write(dir.path().join("plain.toml"), plain).unwrap();
    let plain = Config::load(&dir.path().join("plain.toml")).unwrap();
    assert!(plain.halt_ceremony.is_none() && cfg.halt_ceremony.is_some());
    let w = World::new(dir.path());
    w.voter_on.set(false);
    w.capture_on.set(false);
    assert_eq!(
        run(&plain, &w),
        Ok(State::Live),
        "{}",
        error_message(&plain)
    );
    assert_eq!(
        w.agent_pauses.get(),
        1,
        "without the halt ceremony the agent pauses the producer"
    );
    let args = std::fs::read_to_string(dir.path().join("import-args.txt")).unwrap();
    assert!(!args.contains("--leap-snapshot"), "{args}");
    assert_eq!(
        args.split_whitespace().count(),
        4,
        "log, arena, checkpoint, sidecar: {args}"
    );
    let cc = std::fs::read_to_string(
        dir.path()
            .join(format!("upstream-work/chain-config-{H}.json")),
    )
    .unwrap();
    assert!(!cc.contains("migration_local_checkpoint_sha256"));
    assert!(!dir.path().join("manifest-cmds.log").exists());
}

#[test]
fn halt_a_config_without_the_section_is_refused_on_a_halt_journal() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let mut cfg = config(dir.path(), "");
    cfg.halt_ceremony.as_mut().unwrap().pause_timeout_secs = 5;
    let w = World::new(dir.path());
    w.voter_on.set(false);
    w.capture_on.set(false);
    run_to_stop(&cfg, &w);
    // The same journal under a config without [halt_ceremony]: the default rollback path would lift the lock and reopen
    // writes while the voter is armed. Refused, nothing changed.
    let mut plain = cfg.clone();
    plain.halt_ceremony = None;
    let e = rollback(&plain, &w, false).unwrap_err();
    assert!(
        e.starts_with("refusing to operate") && e.contains("Nothing was changed"),
        "{e}"
    );
    let e = rollback(&plain, &w, true).unwrap_err();
    assert!(e.starts_with("refusing to operate"), "{e}");
    assert!(run(&plain, &w)
        .unwrap_err()
        .starts_with("refusing to operate"));
    // Another P is another ceremony too.
    let mut other = cfg.clone();
    other.halt_ceremony.as_mut().unwrap().stop_height = P + 1;
    assert!(rollback(&other, &w, true)
        .unwrap_err()
        .starts_with("refusing to operate"));
    assert_eq!(*w.whitelist.borrow(), sentinel());
    assert!(!w.hooks.borrow().contains(&"reopen-writes".to_string()));
    assert_eq!(w.resumes.get(), 0);
}

#[test]
fn halt_a_replayed_own_pause_before_h_is_final_is_never_resumed() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    w.capture_on.set(false);
    // The agent dies after the freeze, before H; the journal then attributes a pause to the agent (an older agent's
    // record, or a hand-edited one) while LIB < H.
    w.crash_at.set(H - 10);
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&cfg, &w)));
    assert!(crashed.is_err());
    {
        let (mut j, _) = Journal::open(&cfg.journal_path).unwrap();
        j.evidence(
            State::Frozen,
            json!({"side_effect": "source_pause", "episode": 1}),
        )
        .unwrap();
        j.evidence(State::Frozen, json!({"source_pause_ack": 1}))
            .unwrap();
    }
    w.paused.set(true);
    run_to_stop(&cfg, &w);
    assert_eq!(w.resumes.get(), 0, "never resumed by the agent");
    assert_eq!(*w.whitelist.borrow(), sentinel(), "the lock is held");
    assert!(transition(&cfg, "STRANDED").unwrap()["data"]["reason"]
        .as_str()
        .unwrap()
        .contains("never resumes it"));
}

#[test]
fn halt_the_seal_is_kept_while_waiting_for_confirmations_and_halted_holds_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    // No confirmations arrive; a nodeos restart during the wait drops the lock and the voter's pause.
    w.restart_after_creation.set(20);
    run_to_halt(&cfg, &w);
    let (reason, _) = halt_reason(&cfg);
    assert!(reason.contains("no quorum of confirmations"), "{reason}");
    let text = std::fs::read_to_string(&cfg.journal_path).unwrap();
    assert!(text.contains("halt_source_unpaused") && text.contains("admission_lock_lost"));
    assert_eq!(
        *w.whitelist.borrow(),
        sentinel(),
        "re-locked and still held when the agent stopped"
    );
    let restart = w
        .events
        .borrow()
        .iter()
        .position(|e| e == "restart")
        .unwrap();
    assert!(w.events.borrow()[restart..]
        .iter()
        .any(|e| *e == format!("lock:{ADMISSION_LOCK_SENTINEL}")));
    assert!(!w.hooks.borrow().contains(&"IGNITE".to_string()));
}

#[test]
fn halt_a_forced_rollback_without_on_abort_resumes_and_unlocks() {
    // A lock-only rehearsal: no on_freeze, no on_abort.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    config(dir.path(), "");
    let text = std::fs::read_to_string(dir.path().join("ceremony.toml"))
        .unwrap()
        .replace("on_freeze = \"freeze-writes\"", "")
        .replace("on_abort = \"reopen-writes\"", "");
    std::fs::write(dir.path().join("lock-only.toml"), text).unwrap();
    let cfg = Config::load(&dir.path().join("lock-only.toml")).unwrap();
    assert!(cfg.hooks.on_abort.is_none());
    let w = World::new(dir.path());
    w.overshoot.set(4);
    w.tx_at.borrow_mut().insert(P + 2, 1);
    w.capture_on.set(false);
    run_to_stop(&cfg, &w);
    assert!(w.paused.get(), "held paused by the voter");
    // The operator stopped the voter, then forces the rollback: it completes in one go.
    assert_eq!(rollback(&cfg, &w, true), Ok((State::Aborted, vec![])));
    assert_eq!(w.resumes.get(), 1);
    assert!(!w.paused.get());
    assert_eq!(
        *w.whitelist.borrow(),
        Vec::<String>::new(),
        "the original list is restored"
    );
    // A repeat is a no-op.
    assert_eq!(
        rollback(&cfg, &w, true).map(|(s, f)| (s, f.is_empty())),
        Ok((State::Aborted, true))
    );
}

#[test]
fn halt_every_abort_stops_the_voter_first() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    *w.ceremony_rows.borrow_mut() = vec![json!({"h": H, "finalized": 0})];
    assert_eq!(run(&cfg, &w), Ok(State::Aborted));
    let hooks = w.hooks.borrow().clone();
    assert_eq!(
        hooks,
        ["stop-voter"],
        "the voter is stopped and nothing else ran: {hooks:?}"
    );
    let err = entries(&cfg)
        .into_iter()
        .find(|v| v["kind"] == "error")
        .unwrap();
    assert!(err["data"]["detail"]["halt_voter_stop"]["stop"]
        .as_str()
        .unwrap()
        .starts_with("Ok"));
    // After the freeze too (a strand): the voter stop comes before the strand.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let mut cfg = config(dir.path(), "");
    cfg.halt_ceremony.as_mut().unwrap().pause_timeout_secs = 5;
    let w = World::new(dir.path());
    w.voter_on.set(false);
    w.capture_on.set(false);
    run_to_stop(&cfg, &w);
    assert_eq!(
        w.hooks.borrow().last().map(String::as_str),
        Some("stop-voter")
    );
}

#[test]
fn halt_a_voter_that_does_not_pick_up_its_config_stops_the_ceremony() {
    // First feed (after VERIFIED, before chain creation): STRANDED, the lock held.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let mut cfg = config(dir.path(), "");
    cfg.halt_ceremony.as_mut().unwrap().voter_check_timeout_secs = 1;
    let w = World::new(dir.path());
    std::fs::write(dir.path().join("voter-check-fails"), "").unwrap();
    run_to_stop(&cfg, &w);
    let st = transition(&cfg, "STRANDED").unwrap();
    assert!(st["data"]["reason"]
        .as_str()
        .unwrap()
        .contains("did not restart with this node's checkpoint"));
    assert!(
        !dir.path().join("create-chain.calls").exists(),
        "stopped before chain creation"
    );
    assert_eq!(*w.whitelist.borrow(), sentinel());
    // Second feed (after chain creation): HALTED, the lock held, never ignited.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let mut cfg = config(dir.path(), "");
    cfg.halt_ceremony.as_mut().unwrap().voter_check_timeout_secs = 1;
    let w = World::new(dir.path());
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    std::fs::write(dir.path().join("voter-platform-check-fails"), "").unwrap();
    run_to_halt(&cfg, &w);
    let (reason, _) = halt_reason(&cfg);
    assert!(reason.contains("platform chain id"), "{reason}");
    assert!(!w.hooks.borrow().contains(&"IGNITE".to_string()));
    assert_eq!(*w.whitelist.borrow(), sentinel());
}

#[test]
fn halt_join_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    let (journal, recovered) = Journal::open(&cfg.journal_path).unwrap();
    let mut m = Machine::new(&cfg, &w, journal, recovered);
    let e = m.join("e1").unwrap_err();
    assert!(e.contains("not supported with [halt_ceremony]"), "{e}");
    assert!(w.hooks.borrow().is_empty() && w.lock_log.borrow().is_empty());
}

#[test]
fn halt_a_stop_during_a_manifest_command_lands_before_ignition_with_the_lock_held() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    *w.stop_during_cmd.borrow_mut() = Some("fake-scan");
    let r = run(&cfg, &w);
    pulse_cutover::stop::clear_for_this_thread();
    let e = r.unwrap_err();
    assert!(
        e.starts_with(pulse_cutover::stop::STOPPED) && e.contains("NOTHING re-asserts"),
        "{e}"
    );
    assert!(
        !w.hooks.borrow().contains(&"IGNITE".to_string()),
        "never ignited"
    );
    assert!(transition(&cfg, "IGNITED").is_none());
    assert!(!std::fs::read_to_string(&cfg.journal_path)
        .unwrap()
        .contains("ignite_started"));
    assert_eq!(
        *w.whitelist.borrow(),
        sentinel(),
        "the stop lands with the lock held"
    );
    // A resumed run finishes the manifest and goes LIVE.
    *w.stop_during_cmd.borrow_mut() = None;
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
}

#[test]
fn halt_a_rollback_before_the_freeze_stops_the_voter() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    // The agent is stopped while ARMED (nothing frozen), then the operator rolls back.
    w.stop_after_infos.set(4);
    w.stop_on_hold.set(false);
    let r = run(&cfg, &w);
    pulse_cutover::stop::clear_for_this_thread();
    assert!(r.unwrap_err().starts_with(pulse_cutover::stop::STOPPED));
    assert!(transition(&cfg, "FROZEN").is_none());
    w.stop_after_infos.set(0);
    assert_eq!(rollback(&cfg, &w, false), Ok((State::Aborted, vec![])));
    assert_eq!(
        w.hooks.borrow().clone(),
        ["stop-voter"],
        "the voter is stopped, nothing else ran"
    );
}

#[test]
fn halt_every_command_after_the_freeze_keeps_the_seal() {
    // A nodeos restart at the start of every halt ceremony command (voter restart and check, successor id, chain
    // creation, each manifest command): after each, the lock is back before the next command and before ignition.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    w.drop_lock_on_cmd.set(true);
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
    let ev = w.events.borrow().clone();
    let restarts: Vec<usize> = ev
        .iter()
        .enumerate()
        .filter(|(_, e)| *e == "restart")
        .map(|(i, _)| i)
        .collect();
    let commands: Vec<String> = restarts.iter().map(|i| ev[i - 1].clone()).collect();
    for c in [
        "restart-voter",
        "fake-voter-check",
        "fake-chain-id",
        "fake-create-chain",
        "fake-scan",
        "fake-attach",
        "fake-verify",
    ] {
        assert!(
            commands.iter().any(|h| h.contains(c)),
            "{c} was exercised: {commands:?}"
        );
    }
    let relock = format!("lock:{ADMISSION_LOCK_SENTINEL}");
    for i in restarts {
        let next = ev[i + 1..]
            .iter()
            .find(|e| e.starts_with("hook:") || e.starts_with("lock:") || *e == "IGNITE")
            .unwrap();
        assert_eq!(*next, relock, "after {}: {next}", ev[i - 1]);
    }
}

#[test]
fn halt_a_journal_armed_before_the_binding_needs_explicit_adoption() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let mut cfg = config(dir.path(), "");
    cfg.halt_ceremony.as_mut().unwrap().pause_timeout_secs = 5;
    let w = World::new(dir.path());
    w.voter_on.set(false);
    w.capture_on.set(false);
    run_to_stop(&cfg, &w);
    strip_halt_binding(&cfg);
    // The halt config on such a journal is refused (fail closed), the forced rollback included...
    let e = rollback(&cfg, &w, true).unwrap_err();
    assert!(
        e.starts_with("refusing to operate") && e.contains("--adopt-halt-binding"),
        "{e}"
    );
    assert_eq!(*w.whitelist.borrow(), sentinel());
    // ...until the operator adopts the binding: then the journal is bound and the forced rollback completes.
    let (journal, recovered) = Journal::open(&cfg.journal_path).unwrap();
    let mut m = Machine::new(&cfg, &w, journal, recovered);
    m.adopt_halt_binding();
    let out = m.operator_rollback_opts(false, true).unwrap();
    assert_eq!((out.state, out.failed), (State::Aborted, vec![]));
    drop(m);
    assert!(std::fs::read_to_string(&cfg.journal_path)
        .unwrap()
        .contains("halt_binding_adopted"));
    assert_eq!(*w.whitelist.borrow(), Vec::<String>::new());
    // A plain config on the adopted journal is now refused like on any halt journal.
    let mut plain = cfg.clone();
    plain.halt_ceremony = None;
    assert!(rollback(&plain, &w, false)
        .unwrap_err()
        .starts_with("refusing to operate"));
}

#[test]
fn halt_an_older_journal_without_the_halt_ceremony_works_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    config(dir.path(), "");
    let text = std::fs::read_to_string(dir.path().join("ceremony.toml")).unwrap();
    std::fs::write(
        dir.path().join("plain.toml"),
        &text[..text.find("[halt_ceremony]").unwrap()],
    )
    .unwrap();
    let plain = Config::load(&dir.path().join("plain.toml")).unwrap();
    let w = World::new(dir.path());
    w.stop_after_infos.set(4);
    w.stop_on_hold.set(false);
    let r = run(&plain, &w);
    pulse_cutover::stop::clear_for_this_thread();
    assert!(r.unwrap_err().starts_with(pulse_cutover::stop::STOPPED));
    strip_halt_binding(&plain);
    w.stop_after_infos.set(0);
    assert_eq!(rollback(&plain, &w, false), Ok((State::Aborted, vec![])));
}

#[test]
fn halt_a_voter_that_runs_but_never_signs_is_named() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let mut cfg = config(dir.path(), "");
    cfg.halt_ceremony.as_mut().unwrap().voter_check_timeout_secs = 2;
    let w = World::new(dir.path());
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    w.voter_never_signs.set(true);
    run_to_halt(&cfg, &w);
    let (reason, detail) = halt_reason(&cfg);
    assert!(reason.contains("did not sign"), "{reason}");
    assert!(detail["error"]
        .as_str()
        .unwrap()
        .contains("producer pause unverified: true"));
    assert!(!w.hooks.borrow().contains(&"IGNITE".to_string()));
    assert!(
        !dir.path().join("manifest-cmds.log").exists(),
        "halted before the confirmation wait"
    );
}

/// Rewrite the journal as an agent from before the halt binding wrote it: no `halt_ceremony` in the arming record.
fn strip_halt_binding(cfg: &Config) {
    let text = std::fs::read_to_string(&cfg.journal_path).unwrap();
    let lines: Vec<String> = text
        .lines()
        .map(|l| {
            let mut v: Value = serde_json::from_str(l).unwrap();
            if v["kind"] == "transition" && v["state"] == "ARMED" {
                v["data"].as_object_mut().unwrap().remove("halt_ceremony");
            }
            v.to_string()
        })
        .collect();
    std::fs::write(&cfg.journal_path, lines.join("\n") + "\n").unwrap();
}

#[test]
fn halt_the_example_manifest_templates_need_no_hand_editing() {
    // Every placeholder in examples/ceremony.toml's manifest_cmds is one the agent fills in, and no `<...>` literal is
    // left for per-host editing.
    let text = include_str!("../examples/ceremony.toml");
    let templates: Vec<&str> = text
        .lines()
        .filter(|l| l.trim_start().starts_with("#   \"/opt/pulsevm/bin/xpr_"))
        .collect();
    assert_eq!(templates.len(), 3, "{templates:?}");
    for t in templates {
        assert!(!t.contains('<'), "hand-edited literal left: {t}");
        for p in halt::template_placeholders(t) {
            assert!(
                halt::MANIFEST_PLACEHOLDERS.contains(&p.as_str()),
                "{p} in {t}"
            );
        }
    }
}

fn journal_has(cfg: &Config, key: &str) -> bool {
    entries(cfg).iter().any(|v| !v["data"][key].is_null())
}

#[test]
fn halt_a_rollback_whose_voter_stop_fails_changes_nothing_and_is_not_done() {
    // STRANDED (the voter never paused; the lock is held), then a forced rollback whose voter stop fails.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let mut cfg = config(dir.path(), "");
    cfg.halt_ceremony.as_mut().unwrap().pause_timeout_secs = 5;
    let w = World::new(dir.path());
    w.voter_on.set(false);
    w.capture_on.set(false);
    run_to_stop(&cfg, &w);
    assert_eq!(*w.whitelist.borrow(), sentinel());
    let hooks_before = w.hooks.borrow().len();
    w.voter_stop.set(1);
    let (state, failed) = rollback(&cfg, &w, true).unwrap();
    assert_eq!(state, State::Stranded, "nothing moved");
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(
        failed[0].contains("could not be confirmed stopped")
            && failed[0].contains("Stop the voter by hand"),
        "{failed:?}"
    );
    assert_eq!(*w.whitelist.borrow(), sentinel(), "the lock stays held");
    assert_eq!(w.resumes.get(), 0);
    assert_eq!(
        w.hooks.borrow()[hooks_before..].to_vec(),
        ["stop-voter"],
        "nothing but the voter stop ran"
    );
    assert!(!journal_has(&cfg, "rollback_done"), "never reported done");
    assert!(journal_has(&cfg, "rollback_blocked"));
    // The rollback is pending: `run` refuses to carry the ceremony on.
    let e = run(&cfg, &w).unwrap_err();
    pulse_cutover::stop::clear_for_this_thread();
    assert!(e.contains("did not finish"), "{e}");
    // Once the voter can be stopped, the same rollback completes.
    w.voter_stop.set(0);
    assert_eq!(rollback(&cfg, &w, true), Ok((State::Aborted, vec![])));
    assert!(journal_has(&cfg, "rollback_done"));
    assert_eq!(*w.whitelist.borrow(), Vec::<String>::new());
}

#[test]
fn halt_a_rollback_before_the_freeze_whose_voter_stop_fails_is_not_done() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    w.stop_after_infos.set(4);
    w.stop_on_hold.set(false);
    let r = run(&cfg, &w);
    pulse_cutover::stop::clear_for_this_thread();
    assert!(r.unwrap_err().starts_with(pulse_cutover::stop::STOPPED));
    w.stop_after_infos.set(0);
    w.voter_stop.set(1);
    let (state, failed) = rollback(&cfg, &w, false).unwrap();
    assert_eq!(state, State::Armed);
    assert!(
        failed[0].contains("could not be confirmed stopped"),
        "{failed:?}"
    );
    assert!(!journal_has(&cfg, "rollback_done"));
    assert!(run(&cfg, &w).unwrap_err().contains("did not finish"));
    w.voter_stop.set(0);
    assert_eq!(rollback(&cfg, &w, false), Ok((State::Aborted, vec![])));
}

#[test]
fn halt_a_crash_after_the_rollback_stopped_the_voter_replays_as_a_pending_rollback() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    w.stop_after_infos.set(4);
    w.stop_on_hold.set(false);
    let r = run(&cfg, &w);
    pulse_cutover::stop::clear_for_this_thread();
    assert!(r.unwrap_err().starts_with(pulse_cutover::stop::STOPPED));
    w.stop_after_infos.set(0);
    // The voter stops, then the agent dies before anything else is journaled.
    w.voter_stop.set(2);
    let crashed =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rollback(&cfg, &w, false)));
    assert!(crashed.is_err(), "the agent died");
    let (_, recovered) = Journal::open(&cfg.journal_path).unwrap();
    assert!(recovered.rollback_pending, "the intent came first");
    assert!(
        recovered
            .rollback_steps_done
            .iter()
            .any(|s| s == "halt_voter_stop_started"),
        "the intent can no longer be cancelled: {:?}",
        recovered.rollback_steps_done
    );
    // Never resumed as a live ceremony: `run` refuses, `rollback` finishes it.
    let hooks = w.hooks.borrow().len();
    assert!(run(&cfg, &w).unwrap_err().contains("did not finish"));
    assert_eq!(w.hooks.borrow().len(), hooks, "the refused run ran nothing");
    w.voter_stop.set(0);
    assert_eq!(rollback(&cfg, &w, false), Ok((State::Aborted, vec![])));
}

#[test]
fn halt_an_abort_whose_voter_stop_fails_records_an_incomplete_rollback() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    *w.ceremony_rows.borrow_mut() = vec![json!({"h": H, "finalized": 0})];
    w.voter_stop.set(1);
    assert_eq!(run(&cfg, &w), Ok(State::Aborted));
    assert!(
        !journal_has(&cfg, "rollback_done"),
        "not done: the voter may run"
    );
    let incomplete = entries(&cfg)
        .into_iter()
        .find(|v| !v["data"]["rollback_incomplete"].is_null())
        .expect("rollback_incomplete");
    assert!(incomplete["data"]["rollback_incomplete"][0]
        .as_str()
        .unwrap()
        .contains("could not be confirmed stopped"));
    // The operator's rollback stops it and completes.
    w.voter_stop.set(0);
    assert_eq!(rollback(&cfg, &w, false), Ok((State::Aborted, vec![])));
    assert!(journal_has(&cfg, "rollback_done"));
}

#[test]
fn halt_config_checks_the_stop_height_before_any_arithmetic_on_it() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    config(dir.path(), "");
    let text = std::fs::read_to_string(dir.path().join("ceremony.toml")).unwrap();
    let load = |t: String| {
        let p = dir.path().join("variant.toml");
        std::fs::write(&p, t).unwrap();
        Config::load(&p)
    };
    // P = H - 1 with J set: a refusal naming P, never an overflow (debug) or a wrapped window (release).
    for p in [H - 1, H, 1] {
        let e = load(text.replace(&format!("stop_height = {P}"), &format!("stop_height = {p}")))
            .unwrap_err();
        assert!(e.contains("must be past H"), "P = {p}: {e}");
    }
    // P must fit the u32 the confirmation binds.
    let e = load(text.replace(
        &format!("stop_height = {P}"),
        &format!("stop_height = {}", u64::from(u32::MAX) + 1),
    ))
    .unwrap_err();
    assert!(e.contains("u32") || e.contains("at most 4096"), "{e}");
    // The committee is bounded, so the quorum and quiescence arithmetic cannot overflow.
    let e = load(text.replace(
        "committee_size = 4",
        "committee_size = 18446744073709551615",
    ))
    .unwrap_err();
    assert!(e.contains("committee_size"), "{e}");
}

#[test]
fn halt_audit_reads_the_head_after_the_pause_and_covers_a_block_that_arrived_since() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    w.overshoot.set(2);
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    // A block arrives between the agent's last pause read (the pause adopted) and its audit.
    w.block_after_adoption.set(true);
    run_to_stop(&cfg, &w);
    let st = transition(&cfg, "STRANDED").unwrap();
    assert!(
        st["data"]["reason"]
            .as_str()
            .unwrap()
            .contains("transactions landed after the cut"),
        "{st}"
    );
    let blocks = &st["data"]["detail"]["blocks"];
    assert_eq!(blocks[0]["block"], json!(P + 3), "{blocks}");
    assert!(!w.hooks.borrow().contains(&"IGNITE".to_string()));
    assert_eq!(*w.whitelist.borrow(), sentinel());
}

#[test]
fn halt_a_reorg_above_p_that_keeps_p_is_audited_again_before_verified() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    w.overshoot.set(3);
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    let p_id = w.block_id(P);
    // After the audit, the blocks above P are replaced (P keeps its id); the new P+1 carries a transaction.
    w.reorg_after_audit.set(true);
    run_to_stop(&cfg, &w);
    assert_eq!(w.block_id(P), p_id, "P kept its id");
    assert!(
        transition(&cfg, "VERIFIED").is_none(),
        "stopped before VERIFIED"
    );
    let st = transition(&cfg, "STRANDED").unwrap();
    assert!(st["data"]["detail"]["found_by"]
        .as_str()
        .unwrap()
        .contains("re-audit"));
    assert_eq!(st["data"]["detail"]["blocks"][0]["block"], json!(P + 1));
    assert!(entries(&cfg)
        .iter()
        .any(|v| !v["data"]["halt_window_changed"].is_null()));
    assert!(!dir.path().join("create-chain.calls").exists());
}

#[test]
fn halt_an_unchanged_window_is_not_audited_twice() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    w.overshoot.set(3);
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
    let audit = entries(&cfg)
        .into_iter()
        .find_map(|v| v["data"].get("halt_window_audit").cloned())
        .unwrap();
    assert_eq!(audit["through"], json!(P + 3));
    assert_eq!(audit["p_block_id"], json!(w.block_id(P)));
    assert!(!entries(&cfg)
        .iter()
        .any(|v| !v["data"]["halt_window_changed"].is_null()));
}

#[test]
fn halt_the_voter_signature_must_be_this_nodes_own_full_confirmation() {
    let unsigned = |w: &World| {
        let mut c = confirmation(w, "bp1");
        c["signatures"] = json!([]);
        c
    };
    let earlier_round = |w: &World| {
        let mut c = confirmation(w, "bp1");
        c["pause_block_id"] = json!(w.block_id(P - 1));
        sign_confirmation(c, "bp1")
    };
    let other_successor = |w: &World| {
        let mut c = confirmation(w, "bp1");
        c["new_chain_id"] = json!("ff".repeat(32));
        sign_confirmation(c, "bp1")
    };
    let only_a_peer = |w: &World| confirmation(w, "bp2");
    let forged = |w: &World| {
        // bp1's entry, but signed with bp2's key.
        let mut c = confirmation(w, "bp2");
        c["signatures"][0]["producer"] = json!("bp1");
        c["signatures"][0]["key"] = json!(producer_key("bp1"));
        c
    };
    type Doc<'a> = &'a dyn Fn(&World) -> Value;
    let cases: [(&str, Doc, &str); 5] = [
        (
            "no signature",
            &unsigned,
            "no signature of this node's producer bp1",
        ),
        ("an earlier round", &earlier_round, "pause_block_id"),
        ("another successor", &other_successor, "new_chain_id"),
        (
            "only a peer's signature",
            &only_a_peer,
            "no signature of this node's producer bp1",
        ),
        ("a forged signature", &forged, "does not verify"),
    ];
    for (what, doc, why) in cases {
        let dir = tempfile::tempdir().unwrap();
        stage_tools(dir.path());
        let mut cfg = config(dir.path(), "");
        cfg.halt_ceremony.as_mut().unwrap().voter_check_timeout_secs = 1;
        let w = World::new(dir.path());
        drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
        *w.voter_writes.borrow_mut() = Some(doc(&w));
        run_to_halt(&cfg, &w);
        let (reason, detail) = halt_reason(&cfg);
        assert!(reason.contains("did not sign"), "{what}: {reason}");
        let e = detail["error"].as_str().unwrap();
        assert!(e.contains(why), "{what}: {e}");
        assert!(!w.hooks.borrow().contains(&"IGNITE".to_string()), "{what}");
    }
    // Its own good confirmation passes, and the expectations it was held to are journaled.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
    let expect = entries(&cfg)
        .into_iter()
        .find_map(|v| v["data"].get("halt_voter_signature_expect").cloned())
        .unwrap();
    assert_eq!(expect["pause_block_id"], json!(w.block_id(P)));
    assert_eq!(expect["new_chain_id"], json!(SUCCESSOR));
    assert_eq!(expect["producer"], json!("bp1"));
}

/// The source's schedule after a change: bp4's key rotated (same names, same version count) as a new version 8.
fn changed_schedule() -> Value {
    let mut active = schedule_json();
    active["version"] = json!(8);
    active["producers"][3]["authority"][1]["keys"][0]["key"] = json!(producer_key("bp9"));
    json!({"active": active, "pending": null, "proposed": null})
}

#[test]
fn halt_a_schedule_changed_before_arm_aborts_with_nothing_frozen() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    *w.live_schedule.borrow_mut() = Some(changed_schedule());
    let e = run(&cfg, &w).unwrap_err();
    assert!(
        e.contains("preflight failed")
            && e.contains("halt ceremony schedule pin")
            && e.contains("not the published"),
        "{e}"
    );
    assert!(transition(&cfg, "FROZEN").is_none());
    assert!(w.lock_log.borrow().is_empty(), "never locked");
    assert!(!w.hooks.borrow().contains(&"freeze-writes".to_string()));
}

#[test]
fn halt_a_schedule_changed_after_arm_aborts_right_before_the_freeze() {
    for (what, live) in [
        ("a new active schedule", changed_schedule()),
        (
            "a staged pending schedule",
            json!({"active": schedule_json(), "pending": {"version": 8, "producers": schedule_json()["producers"]},
                "proposed": null}),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        stage_tools(dir.path());
        let cfg = config(dir.path(), "");
        let w = World::new(dir.path());
        // ARM sees the published schedule; it changes a few blocks later, before H - freeze_lead_blocks.
        w.schedule_change_at.set(70);
        *w.live_schedule.borrow_mut() = Some(live);
        assert_eq!(run(&cfg, &w), Ok(State::Aborted), "{what}");
        let journal = std::fs::read_to_string(&cfg.journal_path).unwrap();
        assert!(journal.contains("ARMED"), "{what}: armed first");
        let reason = entries(&cfg)
            .into_iter()
            .filter(|v| v["kind"] == "error")
            .map(|v| v["data"].clone())
            .next_back()
            .unwrap();
        assert!(
            reason["message"]
                .as_str()
                .unwrap_or_default()
                .contains("not the published one")
                || reason.to_string().contains("not the published one"),
            "{what}: {reason}"
        );
        assert!(
            reason.to_string().contains("a new signed event"),
            "{what}: the recovery is named"
        );
        assert!(transition(&cfg, "FROZEN").is_none(), "{what}");
        assert!(w.lock_log.borrow().is_empty(), "{what}: never locked");
        assert_eq!(w.hooks.borrow().clone(), ["stop-voter"], "{what}");
    }
}

#[test]
fn halt_the_drill_converts_with_the_signed_pin_or_before_the_event_the_live_schedule_hash() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let mut hc = cfg.halt_ceremony.clone().unwrap();
    let live = json!({"active": schedule_json()});
    hc.schedule_sha256 = Some("AB".repeat(32));
    let (pin, from) = pulse_cutover::drill::drill_schedule_pin(&hc, Some(&live)).unwrap();
    assert_eq!(pin, "ab".repeat(32), "the signed pin wins");
    assert!(from.contains("signed event"));
    hc.schedule_sha256 = None;
    let (pin, from) = pulse_cutover::drill::drill_schedule_pin(&hc, Some(&live)).unwrap();
    assert_eq!(pin, schedule_pin());
    assert!(from.contains("live active schedule"));
    assert!(pulse_cutover::drill::drill_schedule_pin(&hc, None).is_err());
}

#[test]
fn halt_an_automatic_abort_journals_its_decision_before_stopping_the_voter() {
    // Before the freeze (the declaration is not finalized): the agent dies right after the voter stopped.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    *w.ceremony_rows.borrow_mut() = vec![json!({"h": H, "finalized": 0})];
    w.voter_stop.set(2);
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&cfg, &w)));
    assert!(crashed.is_err(), "the agent died");
    let (_, recovered) = Journal::open(&cfg.journal_path).unwrap();
    assert!(
        recovered.rollback_pending,
        "replays as a pending rollback, not ARMED"
    );
    assert!(run(&cfg, &w).unwrap_err().contains("did not finish"));
    w.voter_stop.set(0);
    assert_eq!(rollback(&cfg, &w, false), Ok((State::Aborted, vec![])));

    // After the freeze (the voter never pauses: pause timeout): the strand decision comes first.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let mut cfg = config(dir.path(), "");
    cfg.halt_ceremony.as_mut().unwrap().pause_timeout_secs = 5;
    let w = World::new(dir.path());
    w.voter_on.set(false);
    w.capture_on.set(false);
    w.voter_stop.set(2);
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&cfg, &w)));
    assert!(crashed.is_err(), "the agent died");
    let (_, recovered) = Journal::open(&cfg.journal_path).unwrap();
    assert!(recovered.strand_intent, "replays as a strand to complete");
    w.voter_stop.set(0);
    run_to_stop(&cfg, &w);
    assert_eq!(
        *w.whitelist.borrow(),
        sentinel(),
        "the strand holds the lock"
    );
    assert_eq!(w.resumes.get(), 0);
}

#[test]
fn halt_a_pending_rollback_after_the_freeze_still_has_its_lock_held_by_run() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let mut cfg = config(dir.path(), "");
    cfg.halt_ceremony.as_mut().unwrap().pause_timeout_secs = 5;
    let w = World::new(dir.path());
    w.voter_on.set(false);
    w.capture_on.set(false);
    run_to_stop(&cfg, &w);
    // The forced rollback cannot stop the voter: pending, nothing changed.
    w.voter_stop.set(1);
    let (state, failed) = rollback(&cfg, &w, true).unwrap();
    assert_eq!(state, State::Stranded);
    assert!(!failed.is_empty());
    // A nodeos restart clears the whitelist (and any pause); nothing holds the lock.
    w.whitelist.borrow_mut().clear();
    w.paused.set(false);
    let hooks = w.hooks.borrow().len();
    let e = run(&cfg, &w).unwrap_err();
    pulse_cutover::stop::clear_for_this_thread();
    assert!(e.contains("did not finish"), "{e}");
    assert!(
        e.contains(pulse_cutover::stop::STOPPED),
        "it held until stopped: {e}"
    );
    assert_eq!(
        *w.whitelist.borrow(),
        sentinel(),
        "the refused run re-asserted the lock"
    );
    assert_eq!(w.hooks.borrow().len(), hooks, "and continued nothing");
    assert_eq!(w.resumes.get(), 0);
    assert!(journal_has(&cfg, "halt_pending_rollback_hold"));
}

#[test]
fn halt_the_stop_window_must_cover_the_live_finality_lag_at_arm_and_before_the_freeze() {
    // At ARM: a lag of 30 needs P - H >= 72; the event's 60 is refused before anything happens.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    w.extra_lag.set((0, 28));
    let e = run(&cfg, &w).unwrap_err();
    assert!(
        e.contains("preflight failed") && e.contains("2 x (30 + 2) + 12 = 76"),
        "{e}"
    );
    assert!(w.lock_log.borrow().is_empty());
    // The lag grows after ARM: refused right before the freeze, nothing frozen.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    w.extra_lag.set((70, 28));
    assert_eq!(run(&cfg, &w), Ok(State::Aborted));
    assert!(
        error_message(&cfg).contains("finality lag"),
        "{}",
        error_message(&cfg)
    );
    assert!(transition(&cfg, "FROZEN").is_none());
    assert!(w.lock_log.borrow().is_empty(), "never locked");
}

#[test]
fn halt_capture_polls_on_its_own_interval_well_under_a_block() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    assert_eq!(cfg.halt_ceremony.as_ref().unwrap().capture_poll_ms, 100);
    let text = std::fs::read_to_string(dir.path().join("ceremony.toml")).unwrap();
    let p = dir.path().join("variant.toml");
    for bad in ["0", "500"] {
        std::fs::write(
            &p,
            text.replace(
                "[halt_ceremony]\n",
                &format!("[halt_ceremony]\ncapture_poll_ms = {bad}\n"),
            ),
        )
        .unwrap();
        let e = Config::load(&p).unwrap_err();
        assert!(e.contains("capture_poll_ms"), "{bad}: {e}");
    }
}

fn reorg_world(dir: &Path, reorg: (&'static str, u64, Option<u64>)) -> (Config, World) {
    stage_tools(dir);
    let cfg = config(dir, "");
    let w = World::new(dir);
    // The network stops 3 blocks after P: head P+3, LIB P+1 (LIB trails the head by 2).
    w.overshoot.set(3);
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    *w.reorg_at.borrow_mut() = Some(reorg);
    (cfg, w)
}

#[test]
fn halt_a_same_height_reorg_above_lib_after_the_audit_never_goes_live() {
    // The reviewer's case: right after the audit, the reversible blocks above P+1 (LIB) are replaced by a branch of the
    // same height that carries a transaction at P+2; P keeps its id.
    let dir = tempfile::tempdir().unwrap();
    let (cfg, w) = reorg_world(dir.path(), ("halt_window_audit", P + 1, Some(P + 2)));
    let p_id = w.block_id(P);
    run_to_stop(&cfg, &w);
    assert_eq!(w.block_id(P), p_id);
    assert!(transition(&cfg, "LIVE").is_none() && transition(&cfg, "VERIFIED").is_none());
    let st = transition(&cfg, "STRANDED").unwrap();
    assert_eq!(
        st["data"]["detail"]["blocks"][0]["block"],
        json!(P + 2),
        "{st}"
    );
    assert_eq!(*w.whitelist.borrow(), sentinel(), "the lock is held");
    assert!(!dir.path().join("create-chain.calls").exists());
}

#[test]
fn halt_a_reorg_after_verified_is_caught_before_chain_creation() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, w) = reorg_world(dir.path(), ("halt_voter_fed", P + 1, Some(P + 2)));
    run_to_stop(&cfg, &w);
    assert!(transition(&cfg, "VERIFIED").is_some());
    let st = transition(&cfg, "STRANDED").unwrap();
    let reason = st["data"]["reason"].as_str().unwrap();
    assert!(
        reason.contains("transactions landed after the cut")
            && reason.contains(&format!("\"block\":{}", P + 2)),
        "{reason}"
    );
    assert!(
        !dir.path().join("create-chain.calls").exists(),
        "never created"
    );
    assert_eq!(*w.whitelist.borrow(), sentinel());
}

#[test]
fn halt_a_reorg_after_chain_creation_halts_before_ignition() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, w) = reorg_world(dir.path(), ("halt_voter_platform_fed", P + 1, Some(P + 2)));
    run_to_halt(&cfg, &w);
    let (reason, detail) = halt_reason(&cfg);
    assert!(
        reason.starts_with("transactions landed after the cut"),
        "{reason}"
    );
    assert_eq!(detail["blocks"][0]["block"], json!(P + 2), "{detail}");
    assert!(
        !w.hooks.borrow().contains(&"IGNITE".to_string()),
        "never ignited"
    );
    assert_eq!(*w.whitelist.borrow(), sentinel());
}

#[test]
fn halt_an_empty_same_height_reorg_above_p_is_audited_again_and_goes_live() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, w) = reorg_world(dir.path(), ("halt_window_audit", P + 1, None));
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
    let audits: Vec<Value> = entries(&cfg)
        .into_iter()
        .filter_map(|v| v["data"].get("halt_window_audit").cloned())
        .collect();
    assert!(audits.len() >= 2, "audited again");
    let last = audits.last().unwrap();
    assert_eq!(last["head_id"], json!(w.block_id(P + 3)), "the new branch");
    assert_eq!(last["p_block_id"], json!(w.block_id(P)), "P kept");
}

#[test]
fn halt_a_block_answer_that_cannot_prove_it_is_empty_strands() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    w.capture_on.set(false);
    w.bare_block_at.set(H + 3);
    run_to_stop(&cfg, &w);
    let st = transition(&cfg, "STRANDED").unwrap();
    assert!(
        st["data"]["reason"]
            .as_str()
            .unwrap()
            .contains("cannot be proven empty"),
        "{st}"
    );
    assert!(transition(&cfg, "VERIFIED").is_none());
}

#[test]
fn halt_a_head_that_falls_below_p_after_the_audit_never_forgets_p() {
    // After the halt manifest is installed, the head falls back to P - 1 on another fork (above P - 2) and stays there:
    // a branch without the audited block P. It must never be accepted (nothing after the manifest step re-checks P).
    let dir = tempfile::tempdir().unwrap();
    let (cfg, w) = reorg_world(dir.path(), ("never", 0, None));
    *w.rewind_at.borrow_mut() = Some(("halt_manifest_installed", P - 1, P - 2));
    run_to_halt(&cfg, &w);
    assert!(transition(&cfg, "LIVE").is_none());
    assert!(
        !w.hooks.borrow().contains(&"IGNITE".to_string()),
        "never ignited"
    );
    let (reason, _) = halt_reason(&cfg);
    // A shorter branch below P on another fork moves LIB back too: refused either way, never accepted.
    assert!(
        reason.contains("below P") || reason.contains("LIB went backwards"),
        "{reason}"
    );
    assert_eq!(*w.whitelist.borrow(), sentinel());
}

#[test]
fn halt_a_transient_source_outage_during_a_guard_or_walk_is_retried_not_stranded() {
    for (what, info, block) in [
        ("get_info", Some(("halt_window_audit", 2)), None),
        ("get_block", None, Some(("halt_voter_pause", 2))),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, w) = reorg_world(dir.path(), ("never", 0, None));
        *w.info_outage.borrow_mut() = info;
        *w.block_outage.borrow_mut() = block;
        assert_eq!(
            run(&cfg, &w),
            Ok(State::Live),
            "{what}: {}",
            error_message(&cfg)
        );
        assert!(journal_has(&cfg, "source_rpc_retry"), "{what}: retried");
    }
}

#[test]
fn halt_a_stop_during_the_audit_walk_lands_with_the_lock_held() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, w) = reorg_world(dir.path(), ("never", 0, None));
    *w.stop_on_block.borrow_mut() = Some(("halt_voter_pause", 3));
    let e = run(&cfg, &w).unwrap_err();
    pulse_cutover::stop::clear_for_this_thread();
    assert!(e.starts_with(pulse_cutover::stop::STOPPED), "{e}");
    assert!(
        transition(&cfg, "SNAPSHOTTED").is_none(),
        "stopped inside the walk"
    );
    assert_eq!(*w.whitelist.borrow(), sentinel(), "with the lock held");
}

#[test]
fn halt_an_audit_walk_that_takes_too_long_strands() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, w) = reorg_world(dir.path(), ("never", 0, None));
    // Every get_block takes 10 s: 63 blocks exceed the 300 s bound.
    w.block_cost_ms.set(10_000);
    run_to_stop(&cfg, &w);
    let st = transition(&cfg, "STRANDED").unwrap();
    assert!(
        st["data"]["reason"]
            .as_str()
            .unwrap()
            .contains("did not finish within 300 s"),
        "{st}"
    );
}

#[test]
fn halt_production_after_the_pause_is_bounded_and_journaled_as_deltas() {
    // Other producers keep making (empty, locked) blocks after this producer's pause: tolerated, re-audited as deltas,
    // for pause_timeout_secs only. No confirmations arrive, so the agent waits (re-checking the branch every tick).
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let mut cfg = config(dir.path(), "");
    cfg.halt_ceremony.as_mut().unwrap().pause_timeout_secs = 40;
    cfg.halt_ceremony
        .as_mut()
        .unwrap()
        .confirmations_timeout_secs = 600;
    let w = World::new(dir.path());
    w.overshoot.set(3);
    *w.keep_producing_at.borrow_mut() = Some("halt_voter_platform_fed");
    run_to_halt(&cfg, &w);
    let (reason, _) = halt_reason(&cfg);
    assert!(
        reason.contains("kept producing past the pause continuously"),
        "{reason}"
    );
    assert!(!w.hooks.borrow().contains(&"IGNITE".to_string()));
    let audits: Vec<Value> = entries(&cfg)
        .into_iter()
        .filter_map(|v| v["data"].get("halt_window_audit").cloned())
        .collect();
    assert!(audits.len() >= 2, "re-audited");
    assert_eq!(
        audits.iter().filter(|a| a["ids"].is_array()).count(),
        1,
        "the full id list is journaled once; later audits are deltas"
    );
    for a in &audits[1..] {
        let above = a["ids_above_fork"].as_array().unwrap().len() as u64;
        assert_eq!(
            above,
            a["through"].as_u64().unwrap() - a["fork"].as_u64().unwrap(),
            "{a}"
        );
    }
}

#[test]
fn halt_a_transaction_after_ignition_halts_before_on_live_with_the_lock_held() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, w) = reorg_world(dir.path(), ("\"state\":\"IGNITED\"", P + 1, Some(P + 2)));
    run_to_halt(&cfg, &w);
    let (reason, detail) = halt_reason(&cfg);
    assert!(
        reason.starts_with("transactions landed after the cut")
            && reason.contains("AFTER IGNITION"),
        "{reason}"
    );
    assert_eq!(detail["blocks"][0]["block"], json!(P + 2), "{detail}");
    assert!(w.hooks.borrow().contains(&"IGNITE".to_string()), "ignited");
    assert!(
        !w.hooks.borrow().contains(&"flip-gateway".to_string()),
        "on_live never ran"
    );
    assert!(transition(&cfg, "LIVE").is_none());
    assert_eq!(*w.whitelist.borrow(), sentinel(), "the lock is held");
}

#[test]
fn halt_a_nodeos_restart_after_ignition_is_relocked_before_live() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, w) = reorg_world(dir.path(), ("never", 0, None));
    *w.drop_lock_at.borrow_mut() = Some("\"state\":\"IGNITED\"");
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
    let ev = w.events.borrow().clone();
    let restart = ev.iter().rposition(|e| e == "restart").expect("restarted");
    assert!(
        ev[restart..]
            .iter()
            .any(|e| *e == format!("lock:{ADMISSION_LOCK_SENTINEL}")),
        "re-locked after the restart: {:?}",
        &ev[restart..]
    );
}

#[test]
fn halt_the_stop_window_uses_the_largest_lag_sampled_over_a_round_not_one_sample() {
    // ARM samples a lag of 2 (needs 2 x (2 + 2) + 12 = 20 <= 60); after ARM, until head 85, every other head read
    // shows a lag of 23 (needs 2 x (23 + 2) + 12 = 62 > 60), then the lag is 2 again: a single sample at the freeze
    // would pass; the largest over the round is refused right before the freeze, nothing frozen.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    *w.lag_wobble.borrow_mut() = Some(("\"state\":\"ARMED\"", 21, 85));
    assert_eq!(run(&cfg, &w), Ok(State::Aborted));
    let e = error_message(&cfg);
    assert!(e.contains("finality lag"), "{e}");
    let journal = std::fs::read_to_string(&cfg.journal_path).unwrap();
    assert!(
        journal.contains("\"max_lag\":23"),
        "the largest sample is used"
    );
    assert!(transition(&cfg, "FROZEN").is_none());
    assert!(w.lock_log.borrow().is_empty(), "never locked");
}

#[test]
fn halt_arm_must_leave_one_sampling_window_before_the_freeze() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    config(dir.path(), "");
    let text = std::fs::read_to_string(dir.path().join("ceremony.toml"))
        .unwrap()
        .replace("lag_window_ms = 1000", "lag_window_ms = 3600000");
    std::fs::write(dir.path().join("late.toml"), text).unwrap();
    let late = Config::load(&dir.path().join("late.toml")).unwrap();
    let w = World::new(dir.path());
    let e = run(&late, &w).unwrap_err();
    assert!(
        e.contains("preflight failed") && e.contains("ARM earlier"),
        "{e}"
    );
}

#[test]
fn halt_lag_settings_are_validated_profiled_and_bound_and_the_lock_is_required() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let text = std::fs::read_to_string(dir.path().join("ceremony.toml")).unwrap();
    let load = |t: String| {
        let p = dir.path().join("variant.toml");
        std::fs::write(&p, t).unwrap();
        Config::load(&p)
    };
    assert!(
        load(text.replace("lag_window_ms = 1000", "lag_window_ms = 3600001"))
            .unwrap_err()
            .contains("lag_window_ms")
    );
    assert!(load(text.replace(
        "lag_window_ms = 1000",
        "lag_window_ms = 1000\nlag_margin_blocks = 5000"
    ))
    .unwrap_err()
    .contains("lag_margin_blocks"));
    assert!(
        load(text.replace("[ceremony]\n", "[ceremony]\nadmission_lock = false\n"))
            .unwrap_err()
            .contains("admission_lock = true")
    );
    // 0 is rehearsal only: a production-profile problem.
    let zero = load(text.replace(
        "lag_window_ms = 1000",
        "lag_window_ms = 0\nlag_margin_blocks = 0",
    ))
    .unwrap();
    let problems = zero.production_problems().join("\n");
    assert!(
        problems.contains("lag_window_ms = 0") && problems.contains("lag_margin_blocks = 0"),
        "{problems}"
    );
    // Both are part of the halt binding a journal is armed with.
    let b = cfg.halt_binding();
    assert_eq!(b["lag_window_ms"], json!(1000));
    assert_eq!(b["lag_margin_blocks"], json!(2));
}

fn unhalt_cli(cfg_path: &Path, accept: bool) -> std::process::Output {
    let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_pulse-cutover"));
    c.args(["unhalt", "--config"])
        .arg(cfg_path)
        .arg("--i-understand");
    if accept {
        c.arg("--accept-source-finding");
    }
    c.output().unwrap()
}

#[test]
fn halt_an_accepted_post_ignition_finding_goes_live_and_another_halts_again() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, w) = reorg_world(dir.path(), ("\"state\":\"IGNITED\"", P + 1, Some(P + 2)));
    run_to_halt(&cfg, &w);
    let (reason, _) = halt_reason(&cfg);
    assert!(
        reason.contains("TRANSACTION on the old chain")
            && reason.contains("--accept-source-finding"),
        "{reason}"
    );
    // A plain unhalt does not accept it: the next run halts again on the same finding.
    let out = unhalt_cli(&dir.path().join("ceremony.toml"), false);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    w.hold_baseline.set(1);
    run_to_halt(&cfg, &w);
    // The explicit decision, journaled with the finding: LIVE, the lock still held on the old chain.
    let out = unhalt_cli(&dir.path().join("ceremony.toml"), true);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let accepted = entries(&cfg)
        .into_iter()
        .find_map(|v| v["data"].get("halt_source_finding_accepted").cloned())
        .unwrap();
    assert_eq!(accepted["finding"], "transaction");
    assert_eq!(accepted["blocks"][0]["block"], json!(P + 2));
    w.hold_baseline.set(usize::MAX);
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
    assert_eq!(
        *w.whitelist.borrow(),
        sentinel(),
        "the old chain stays locked"
    );
}

#[test]
fn halt_an_unreadable_source_after_ignition_halts_with_an_accept_path_not_forever() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, w) = reorg_world(dir.path(), ("never", 0, None));
    *w.info_error_after.borrow_mut() = Some(("\"state\":\"IGNITED\"", "connection refused"));
    run_to_halt(&cfg, &w);
    let (reason, detail) = halt_reason(&cfg);
    assert!(reason.contains("could NOT BE READ"), "{reason}");
    assert_eq!(detail["finding"], "unreadable");
    let out = unhalt_cli(&dir.path().join("ceremony.toml"), true);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    w.hold_baseline.set(usize::MAX);
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
}

#[test]
fn halt_a_slow_source_after_ignition_is_not_a_stalled_target() {
    // After ignition every source read takes 30 s of the clock, longer than live_max_gap_secs (20): the target keeps
    // producing all the while, so the sustain window must not see a gap.
    let dir = tempfile::tempdir().unwrap();
    let (cfg, w) = reorg_world(dir.path(), ("never", 0, None));
    *w.info_cost_after.borrow_mut() = Some(("\"state\":\"IGNITED\"", 30_000));
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
    assert!(!journal_has(&cfg, "live_stall"));
}

#[test]
fn halt_brief_unpaused_episodes_far_apart_do_not_add_up() {
    // Two nodeos restarts after the pause, each re-paused by the voter within a few reads, far more than
    // pause_timeout_secs apart: each episode closes; the round is healthy.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let mut cfg = config(dir.path(), "");
    cfg.halt_ceremony.as_mut().unwrap().pause_timeout_secs = 20;
    cfg.halt_ceremony
        .as_mut()
        .unwrap()
        .confirmations_timeout_secs = 3600;
    let w = World::new(dir.path());
    w.overshoot.set(3);
    drop_confirmations(&w, &["bp1", "bp2"]);
    let full = confirmation(&w, "bp3").to_string();
    let path = dir.path().join("confirmations/bp3.json");
    // Bursts 1 s and 45 s after the second voter feed (44 s apart, pause_timeout_secs 20); bp3 arrives at 60 s.
    *w.write_after_bursts.borrow_mut() = Some((60_000, path, full));
    *w.unpause_bursts.borrow_mut() = Some(("halt_voter_platform_fed", vec![1_000, 45_000]));
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
    let opened = entries(&cfg)
        .iter()
        .filter(|v| !v["data"]["halt_production_episode"].is_null())
        .count();
    let closed = entries(&cfg)
        .iter()
        .filter(|v| !v["data"]["halt_production_closed"].is_null())
        .count();
    assert_eq!((opened, closed), (2, 2), "two episodes, each closed");
}

#[test]
fn halt_an_open_production_episode_survives_an_agent_restart() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let mut cfg = config(dir.path(), "");
    cfg.halt_ceremony.as_mut().unwrap().pause_timeout_secs = 40;
    cfg.halt_ceremony
        .as_mut()
        .unwrap()
        .confirmations_timeout_secs = 3600;
    let w = World::new(dir.path());
    w.overshoot.set(3);
    *w.keep_producing_at.borrow_mut() = Some("halt_voter_platform_fed");
    // The agent is stopped right after the episode opened, then restarted: the journaled start is kept, so the
    // continuous production is refused 40 s after it began, not 40 s after the restart.
    *w.stop_on_marker.borrow_mut() = Some("halt_production_episode");
    let r = run(&cfg, &w);
    pulse_cutover::stop::clear_for_this_thread();
    assert!(r.unwrap_err().contains(pulse_cutover::stop::STOPPED));
    run_to_halt(&cfg, &w);
    let (reason, _) = halt_reason(&cfg);
    assert!(
        reason.contains("kept producing past the pause continuously"),
        "{reason}"
    );
    let started = entries(&cfg)
        .iter()
        .filter(|v| !v["data"]["halt_production_episode"].is_null())
        .count();
    assert_eq!(
        started, 1,
        "the restarted agent kept the episode it found in the journal"
    );
}

#[test]
fn halt_a_node_resyncing_below_p_is_waited_for_with_the_lock_held() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, w) = reorg_world(dir.path(), ("never", 0, None));
    w.overshoot.set(0);
    // After VERIFIED the node reads P - 1 for 40 head reads (a crash and resync), then is back at the same P.
    *w.resync_at.borrow_mut() = Some(("halt_voter_fed", 40));
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
    assert!(journal_has(&cfg, "halt_branch_pending"), "it waited");
}

#[test]
fn halt_lib_going_backwards_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, w) = reorg_world(dir.path(), ("never", 0, None));
    *w.lib_drop_at.borrow_mut() = Some(("halt_voter_fed", 5));
    run_to_stop(&cfg, &w);
    let st = transition(&cfg, "STRANDED").unwrap();
    assert!(
        st["data"]["reason"]
            .as_str()
            .unwrap()
            .contains("LIB went backwards"),
        "{st}"
    );
}

#[test]
fn halt_a_source_answering_with_an_error_is_labelled_as_such() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, w) = reorg_world(dir.path(), ("never", 0, None));
    *w.info_error_after.borrow_mut() = Some(("halt_voter_fed", "HTTP 400: bad request"));
    run_to_stop(&cfg, &w);
    let st = transition(&cfg, "STRANDED").unwrap();
    let r = st.to_string();
    assert!(r.contains("answered with an error (not retried)"), "{r}");
    assert!(!r.contains("after the source read retries"), "{r}");
}

#[test]
fn halt_lag_samples_survive_a_restart_inside_the_window() {
    // The agent is stopped while ARMED, after some samples, and restarted: the journaled samples keep the window.
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let cfg = config(dir.path(), "");
    let w = World::new(dir.path());
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    w.stop_after_infos.set(6);
    w.stop_on_hold.set(false);
    let r = run(&cfg, &w);
    pulse_cutover::stop::clear_for_this_thread();
    assert!(r.unwrap_err().starts_with(pulse_cutover::stop::STOPPED));
    assert!(journal_has(&cfg, "halt_lag"));
    w.stop_after_infos.set(0);
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
    // Every sample record, before and after the restart, counts from the same first sample (ARM's).
    let firsts: Vec<u64> = entries(&cfg)
        .iter()
        .filter_map(|v| v["data"]["halt_lag"]["first_ms"].as_u64())
        .collect();
    assert!(!firsts.is_empty());
    assert!(firsts.iter().all(|f| *f == firsts[0]), "{firsts:?}");
}

#[test]
fn halt_a_node_that_stays_below_p_is_refused_after_the_pause_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let (mut cfg, w) = reorg_world(dir.path(), ("never", 0, None));
    cfg.halt_ceremony.as_mut().unwrap().pause_timeout_secs = 10;
    w.overshoot.set(0);
    *w.resync_at.borrow_mut() = Some(("halt_voter_fed", u64::MAX));
    run_to_stop(&cfg, &w);
    let st = transition(&cfg, "STRANDED").unwrap();
    assert!(
        st["data"]["reason"]
            .as_str()
            .unwrap()
            .contains("stayed below P"),
        "{st}"
    );
    assert_eq!(*w.whitelist.borrow(), sentinel());
}

#[test]
fn halt_the_first_audit_must_reach_p() {
    // Right after the voter's pause is adopted, the node reads below P for a few head reads (it restarted): the first
    // audit's branch does not reach P and the round strands instead of journaling a branch without P.
    let dir = tempfile::tempdir().unwrap();
    let (cfg, w) = reorg_world(dir.path(), ("never", 0, None));
    w.overshoot.set(0);
    *w.resync_at.borrow_mut() = Some(("halt_voter_pause", 5));
    run_to_stop(&cfg, &w);
    let st = transition(&cfg, "STRANDED").unwrap();
    assert!(
        st["data"]["reason"]
            .as_str()
            .unwrap()
            .contains("does not reach block P"),
        "{st}"
    );
    assert!(transition(&cfg, "SNAPSHOTTED").is_none());
}

/// Per-node identity: genesis producer bp2 (its key is the genesis initial_key), this node n3 signs as bp3 with its own
/// key. The boot config names bp2 with bp3's key; the switch config names bp3.
fn per_node(dir: &Path, nodes: &str) -> Config {
    let cfg_extra = format!(
        "[producer_identity]\ngenesis_producer = \"bp2\"\nthis_node = \"n3\"\n{nodes}"
    );
    let cfg = config(dir, &cfg_extra);
    std::fs::write(
        dir.join("genesis-base.json"),
        json!({"initial_timestamp": "2020-04-22T17:00:00", "initial_key": producer_key("bp2"),
            "initial_configuration": {"max_block_cpu_usage": 200000}})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("chain-config-base.json"),
        json!({"system_account": "eosio", "producer_name": "bp3",
            "producer_key": pulse_cutover::keys::format_private_k1(&producer_secret("bp3"))})
        .to_string(),
    )
    .unwrap();
    cfg
}

fn node_entries(producers: &[(&str, Option<&str>)]) -> String {
    producers
        .iter()
        .map(|(n, p)| match p {
            Some(p) => format!(
                "[[producer_identity.nodes]]\nnode = \"{n}\"\nproducer = \"{p}\"\nsigning_key = \"{}\"\n",
                producer_key(p)
            ),
            None => format!("[[producer_identity.nodes]]\nnode = \"{n}\"\n"),
        })
        .collect()
}

#[test]
fn per_node_identity_boots_as_the_genesis_producer_and_writes_the_own_config() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let nodes = node_entries(&[
        ("n1", Some("bp1")),
        ("n2", Some("bp2")),
        ("n3", Some("bp3")),
        ("n4", Some("bp4")),
        ("n5", None),
    ]);
    let cfg = per_node(dir.path(), &nodes);
    let w = World::new(dir.path());
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    assert_eq!(run(&cfg, &w), Ok(State::Live), "{}", error_message(&cfg));
    let read = |name: &str| -> Value {
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("upstream-work").join(name)).unwrap()).unwrap()
    };
    let boot = read(&format!("chain-config-{H}.json"));
    assert_eq!(boot["producer_name"], "bp2", "every node boots naming the genesis producer");
    let own = read(&format!("chain-config-{H}.own.json"));
    assert_eq!(own["producer_name"], "bp3");
    assert_eq!(boot["producer_key"], own["producer_key"], "the node keeps its own key");
    let key_pub = pulse_cutover::keys::public_of_private_k1(own["producer_key"].as_str().unwrap()).unwrap();
    assert_eq!(pulse_cutover::keys::format_public_k1(&key_pub), producer_key("bp3"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join(format!("upstream-work/chain-config-{H}.own.json")))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "the own config holds the private key: 0600");
    }
    let evidence: Vec<Value> = entries(&cfg)
        .into_iter()
        .filter(|e| e["data"]["producer_key_check"]["identity"] == "per-node")
        .collect();
    assert!(!evidence.is_empty(), "the per-node check is journaled");
    assert_eq!(evidence[0]["data"]["producer_key_check"]["coverage"]["validators_not_scheduled"][0]["node"], "n5");
}

#[test]
fn per_node_identity_refuses_to_arm_when_a_scheduled_producer_has_no_node() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let nodes = node_entries(&[("n1", Some("bp1")), ("n2", Some("bp2")), ("n3", Some("bp3")), ("n5", None)]);
    let cfg = per_node(dir.path(), &nodes);
    let w = World::new(dir.path());
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    assert_ne!(run(&cfg, &w), Ok(State::Live));
    let msg = entries(&cfg)
        .iter()
        .map(|e| e.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(msg.contains("scheduled producer bp4 has no validator node"), "{msg}");
    assert!(!dir.path().join(format!("upstream-work/chain-config-{H}.json")).exists(), "nothing written");
}

#[test]
fn per_node_identity_refuses_a_base_that_is_not_this_nodes_identity() {
    let dir = tempfile::tempdir().unwrap();
    stage_tools(dir.path());
    let nodes = node_entries(&[("n1", Some("bp1")), ("n2", Some("bp2")), ("n3", Some("bp3")), ("n4", Some("bp4"))]);
    let cfg = per_node(dir.path(), &nodes);
    // The legacy shape: the base names the genesis producer instead of this node's own producer.
    std::fs::write(
        dir.path().join("chain-config-base.json"),
        json!({"producer_name": "bp2", "producer_key": pulse_cutover::keys::format_private_k1(&producer_secret("bp3"))})
            .to_string(),
    )
    .unwrap();
    let w = World::new(dir.path());
    drop_confirmations(&w, &["bp1", "bp2", "bp3"]);
    assert_ne!(run(&cfg, &w), Ok(State::Live));
    let msg = entries(&cfg).iter().map(|e| e.to_string()).collect::<Vec<_>>().join("\n");
    assert!(msg.contains("per-node identity: upstream.chain_config_base producer_name is Some(\\\"bp2\\\")"), "{msg}");
    assert!(!msg.contains("PVT_K1_"), "no private key in the journal");
}
