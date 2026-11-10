//! Coordinated arming: every producer cuts at the same H because a coordinator publishes it once,
//! signed, instead of N operators typing it by hand.
//!
//! Trust model
//! - Messages are ed25519-signed by coordinator keys that each producer lists in its OWN config
//!   (`[coordination] coordinator_keys`). Mission control only relays them; it cannot forge one.
//! - Three message types, all for one `event_id`:
//!   - event — "the cut will be at H on this chain with these parameters" (published ahead of time)
//!   - arm — "go": the agent may start the ceremony for that event
//!   - abort — "stop": honoured only before IGNITED (after that, falling back would drop
//!     transactions already accepted by the new chain; that is a human decision)
//! - Every agent re-checks an event against its local config (chain_id, freeze lead, cpu scale)
//!   and the live head (H must be at least `min_lead_blocks` ahead) before accepting it.
//! - `auto_arm = false` (default): a signed arm ALSO needs a local confirmation file, so no remote
//!   party can start a ceremony on a box whose operator has not said yes.
//!
//! Wire format: `{"payload": "<json string>", "sig": "<128 hex>", "key": "<64 hex>"}`. The
//! signature covers the payload string's exact bytes (no canonicalization ambiguity).
//!
//! Event binding (optional fields, all covered by the signature):
//!   roster          [{"producer", "instance_id"?}] — the servers that must agree before ignition;
//!                   `await` writes it into the derived config and the fleet gate counts ONLY
//!                   these members, with fresh reports (see machine.rs `fleet_gate`)
//!   quorum          how many roster members must agree (default: all; never the local config's)
//!   release_sha256  the PulseVM plugin build; rejected if `target.plugin_path` hashes differently
//!                   or is not set (an unverifiable plugin refuses the event)
//!   snapshot_sha256 the expected cut snapshot hash, once known (becomes snapshot.expected_sha256)
//!   stop_height     the upstream halt ceremony's agreed stop height P (becomes halt_ceremony.stop_height); required
//!                   by a node with [halt_ceremony], refused by one without (docs/HALT-CEREMONY.md)
//!   schedule_sha256 with stop_height: the published hash of the source's active producer schedule (becomes
//!                   halt_ceremony.schedule_sha256); `await` refuses the event while this node's live schedule hashes
//!                   to anything else
//! XPR mainnet (RISK-REGISTER D-10): the event must name `chain_id` and `h`; at a fresh ARM the agent re-fetches
//! it from the relay, re-verifies the signature and the payload hash, and requires it to bind this node's source
//! chain, H, roster and quorum (`mainnet_event_problems`). Events without chain_id still load elsewhere.
//! Arm binding: an arm must carry `event_hash` = sha256 of the accepted event's exact signed payload
//! string (the relay enforces this too; the agent checks it itself in `check_arm`). An event is
//! identified by id AND payload hash: a different body under the same id is validated from scratch.
//! Still NOT done (next step): per-BP SIGNED acknowledgements. Today the fleet gate reads beacon
//! reports through the relay; a roster bounds WHO counts and freshness bounds WHEN, but a
//! compromised relay could still misreport them.

use std::path::{Path, PathBuf};
use std::time::Duration;

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde_json::{json, Value};

use crate::config::Config;

/// Verify one signed message against the allowed keys. Returns the parsed payload.
pub fn verify(msg: &Value, allowed_keys: &[String]) -> Result<Value, String> {
    let payload = msg["payload"].as_str().ok_or("message has no payload")?;
    let key_hex = msg["key"]
        .as_str()
        .ok_or("message has no key")?
        .to_lowercase();
    if !allowed_keys.iter().any(|k| k.to_lowercase() == key_hex) {
        return Err(format!(
            "key {}… is not a configured coordinator key",
            &key_hex[..12.min(key_hex.len())]
        ));
    }
    let key: [u8; 32] = hex::decode(&key_hex)
        .map_err(|e| e.to_string())?
        .try_into()
        .map_err(|_| "key must be 32 bytes")?;
    let sig: [u8; 64] = hex::decode(msg["sig"].as_str().ok_or("message has no sig")?)
        .map_err(|e| e.to_string())?
        .try_into()
        .map_err(|_| "sig must be 64 bytes")?;
    VerifyingKey::from_bytes(&key)
        .map_err(|e| e.to_string())?
        .verify(payload.as_bytes(), &Signature::from_bytes(&sig))
        .map_err(|_| "signature does not verify".to_string())?;
    serde_json::from_str(payload).map_err(|e| format!("payload is not JSON: {e}"))
}

/// Check an `event` payload against this node's config and the live head.
pub fn validate_event(
    ev: &Value,
    cfg: &Config,
    network: &str,
    head: Option<u64>,
    min_lead: u64,
) -> Result<u64, String> {
    if ev["type"] != "event" {
        return Err("not an event message".into());
    }
    if ev["network"].as_str() != Some(network) {
        return Err(format!(
            "event is for network {}, this node is on {network}",
            ev["network"]
        ));
    }
    if let Some(want) = &cfg.ceremony.chain_id {
        if ev["chain_id"].as_str() != Some(want.as_str()) {
            return Err("event chain_id differs from this node's config".into());
        }
    }
    let h = ev["h"].as_u64().ok_or("event has no H")?;
    if let Some(v) = ev["freeze_lead_blocks"].as_u64() {
        if v != cfg.ceremony.freeze_lead_blocks {
            return Err(format!(
                "event freeze_lead_blocks {v} ≠ local {}",
                cfg.ceremony.freeze_lead_blocks
            ));
        }
    }
    // Compared whatever the backend: the field is part of the signed payload and producers must
    // agree on it (on the upstream backend it is inert; Config::warnings says so).
    if let Some(v) = ev["import_cpu_scale"].as_u64() {
        if v != cfg.ceremony.import_cpu_scale {
            return Err(format!(
                "event import_cpu_scale {v} ≠ local {}",
                cfg.ceremony.import_cpu_scale
            ));
        }
    }
    if let Some(head) = head {
        if h < head + min_lead {
            return Err(format!(
                "H {h} is only {} blocks ahead of head {head} (minimum {min_lead})",
                h.saturating_sub(head)
            ));
        }
        // The halt ceremony samples the finality lag from ARM to the freeze: the event must leave room for an ARM
        // that early (the agent refuses a later ARM with the same number).
        if let Some(problem) = halt_arm_lead_problem(cfg, ev, h, head) {
            return Err(problem);
        }
    }
    // rc.23 review #8: a producer-mode event without a roster has no quorum to judge: the fleet gate would
    // count whoever reports, and the resume guard could never tell whether peers can commit without
    // this node. Refused (api / history nodes do not freeze a source, and may follow such an event).
    let has_roster = ev
        .get("roster")
        .and_then(|r| r.as_array())
        .is_some_and(|a| !a.is_empty());
    if cfg.ceremony.mode == crate::config::Mode::Producer && !has_roster {
        return Err("event has no roster: a producer-mode ceremony needs the event's signed roster and quorum \
                    (coord.mjs event --roster … --quorum N)".into());
    }
    if let Some(roster) = ev.get("roster").filter(|r| !r.is_null()) {
        let members: Vec<crate::config::RosterMember> = serde_json::from_value(roster.clone())
            .map_err(|e| format!("event roster is malformed: {e}"))?;
        if members.is_empty() {
            return Err("event roster is empty".into());
        }
        crate::config::check_roster(&members).map_err(|e| format!("event {e}"))?;
        if let Some(q) = ev["quorum"].as_u64() {
            if q == 0 || q as usize > members.len() {
                return Err(format!(
                    "event quorum {q} is not within 1..={}",
                    members.len()
                ));
            }
        }
    }
    // The Metal network the target runs on (a private rehearsal network, or a public one): this node's
    // validator must be configured for the same one.
    if let Some(n) = ev.get("metal_network_id").filter(|v| !v.is_null()) {
        let n = n.as_u64().ok_or("event metal_network_id is not a number")?;
        let local = cfg
            .target
            .expected_metal_network(cfg.ceremony.chain_id.as_deref().or(ev["chain_id"].as_str()));
        if local != Some(n) {
            return Err(format!(
                "event metal_network_id {n} ≠ this node's {} (set target.metal_network_id)",
                local
                    .map(|l| l.to_string())
                    .unwrap_or_else(|| "unknown".into())
            ));
        }
    }
    // rc.33: the new chain's id, pinned and signed (decision 2026-10-19: a NEW chain_id for the cutover).
    match ev.get("target_chain_id").filter(|t| !t.is_null()) {
        Some(t) => {
            let t = t
                .as_str()
                .filter(|t| t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or("event target_chain_id is not a chain_id (64 hex characters)")?;
            if let Some(local) = &cfg.ceremony.target_chain_id {
                if !local.eq_ignore_ascii_case(t) {
                    return Err(
                        "event target_chain_id differs from this node's ceremony.target_chain_id"
                            .into(),
                    );
                }
            }
            if !cfg.is_shadow()
                && ev["chain_id"]
                    .as_str()
                    .is_some_and(|c| crate::config::is_xpr_mainnet(c) && c.eq_ignore_ascii_case(t))
            {
                return Err("event target_chain_id equals the XPR MAINNET source chain_id: the cutover moves to a NEW chain_id".into());
            }
        }
        None if ev["chain_id"]
            .as_str()
            .is_some_and(crate::config::is_xpr_mainnet)
            && !cfg.is_shadow() =>
        {
            return Err("an XPR MAINNET event must pin the new chain's id (target_chain_id; coord.mjs event --target-chain-id)".into());
        }
        None => {}
    }
    // The halt ceremony's agreed stop height P, signed next to H: a [halt_ceremony] node needs it, and a node without
    // that section must not follow an event whose producers stop at P (the fleet would run two procedures).
    match (
        ev.get("stop_height").filter(|v| !v.is_null()),
        &cfg.halt_ceremony,
    ) {
        (Some(p), Some(hc)) => {
            let p = p
                .as_u64()
                .ok_or("event stop_height is not a block number")?;
            crate::halt::check_stop_height(h, p, hc.min_stop_window_blocks)
                .map_err(|e| format!("event {e}"))?;
            if hc.stop_height > 0 && hc.stop_height != p {
                return Err(format!(
                    "event stop_height {p} ≠ local halt_ceremony.stop_height {}",
                    hc.stop_height
                ));
            }
            // The declaration the producers vote on (it binds the roster and the contract account) and the schedule
            // version it names: the declaration check before the freeze and the confirmations are held to them.
            let digest = ev["declaration_digest"]
                .as_str()
                .and_then(crate::halt::hex64)
                .ok_or("event has no declaration_digest (64 hex): a [halt_ceremony] node needs the declaration the \
                        producers vote on (coord.mjs event --declaration-digest)")?;
            if hc
                .declaration_digest
                .as_deref()
                .is_some_and(|d| !d.eq_ignore_ascii_case(&digest))
            {
                return Err("event declaration_digest differs from local halt_ceremony.declaration_digest".into());
            }
            let version = ev["schedule_version"].as_u64().ok_or(
                "event has no schedule_version: a [halt_ceremony] node needs the frozen schedule's version \
                 (coord.mjs event --schedule-version)",
            )?;
            if hc.schedule_version.is_some_and(|v| v != version) {
                return Err("event schedule_version differs from local halt_ceremony.schedule_version".into());
            }
            // The published schedule hash: every host pins the same value before H (the converter, the genesis and
            // the voters are all held to it).
            let pin = ev["schedule_sha256"]
                .as_str()
                .and_then(crate::halt::hex64)
                .ok_or("event has no schedule_sha256 (64 hex): a [halt_ceremony] node needs the published hash of the \
                        source's active schedule (coord.mjs event --schedule-sha256; xpr_snapshot_schedule prints it)")?;
            if hc
                .schedule_sha256
                .as_deref()
                .is_some_and(|d| !d.eq_ignore_ascii_case(&pin))
            {
                return Err("event schedule_sha256 differs from local halt_ceremony.schedule_sha256".into());
            }
        }
        (None, Some(_)) => {
            return Err("event has no stop_height: a [halt_ceremony] node needs the agreed stop height P in the \
                        signed event (coord.mjs event --stop-height)"
                .into())
        }
        (Some(_), None) => {
            return Err("event pins a stop_height (the upstream halt ceremony) but this node has no [halt_ceremony] \
                        section"
                .into())
        }
        (None, None) => {
            if ["declaration_digest", "schedule_version", "schedule_sha256"]
                .iter()
                .any(|k| !ev[*k].is_null())
            {
                return Err("event carries halt ceremony fields (declaration_digest / schedule_version / \
                            schedule_sha256) without a stop_height"
                    .into());
            }
        }
    }
    // rc.33: the all-producers gate. Malformed, unhashed, uncovered or newer than this agent: refused. A real
    // (non-rehearsal) producer ceremony needs one.
    match ev.get("producer_gate").filter(|g| !g.is_null()) {
        Some(g) => {
            let gate: crate::producer_gate::ProducerGate = serde_json::from_value(g.clone())
                .map_err(|e| format!("event producer_gate is malformed: {e}"))?;
            let roster: Vec<crate::config::RosterMember> = ev
                .get("roster")
                .filter(|r| !r.is_null())
                .map(|r| serde_json::from_value(r.clone()))
                .transpose()
                .map_err(|e| format!("event roster is malformed: {e}"))?
                .unwrap_or_default();
            gate.check(&roster).map_err(|e| format!("event {e}"))?;
            if let Some(p) = gate.mainnet_cover_problem(
                ev["chain_id"].as_str().or(cfg.ceremony.chain_id.as_deref()),
                cfg.ceremony.rehearsal || cfg.is_shadow(),
            ) {
                return Err(format!("event {p}"));
            }
            if ev["event_id"].as_str() != Some(gate.event_id.as_str())
                || ev["h"].as_u64() != Some(gate.h)
            {
                return Err(format!(
                    "event producer_gate is bound to event {} at H {}, not this event",
                    gate.event_id, gate.h
                ));
            }
            if !crate::producer_gate::version_at_least(
                env!("CARGO_PKG_VERSION"),
                &gate.min_agent_version,
            ) {
                return Err(format!(
                    "event producer_gate needs agent {} or newer; this agent is {}",
                    gate.min_agent_version,
                    env!("CARGO_PKG_VERSION")
                ));
            }
            if cfg.ceremony.mode == crate::config::Mode::Producer && !cfg.ceremony.admission_lock {
                return Err(
                    "event producer_gate needs ceremony.admission_lock = true on every member"
                        .into(),
                );
            }
        }
        None if cfg.ceremony.mode == crate::config::Mode::Producer && !cfg.ceremony.rehearsal => {
            return Err("event has no producer_gate: a producer ceremony needs every producer that can produce before \
                        the pause bound into the signed event (coord.mjs event --producer-gate yes)"
                .into());
        }
        None => {}
    }
    if let Some(want) = ev["release_sha256"].as_str() {
        if let Some(path) = &cfg.target.plugin_path {
            let (got, _) = crate::verify::sha256_file(path)
                .map_err(|e| format!("cannot hash plugin {}: {e}", path.display()))?;
            if !got.eq_ignore_ascii_case(want) {
                return Err(format!(
                    "event release_sha256 {}… ≠ installed plugin {}…",
                    &want[..12.min(want.len())],
                    &got[..12]
                ));
            }
        } else {
            return Err("event pins release_sha256 but this node has no target.plugin_path: the installed \
                        plugin cannot be verified, so the event is refused (set target.plugin_path)".into());
        }
    }
    Ok(h)
}

/// Round-2 review (D-10): what a fresh mainnet ARM authenticated, journaled as `mainnet_event_verified` BEFORE anything
/// freezes, and compared OFFLINE with the config on every later run, join, rollback and unhalt. The roster is
/// normalised (sorted producer|instance_id, instance ids lowercased) so its hash ignores order.
pub fn mainnet_binding(cfg: &Config, chain_id: &str) -> Value {
    use sha2::{Digest, Sha256};
    let co = cfg.coordination.as_ref();
    let mut roster: Vec<String> = co
        .map(|c| {
            c.roster
                .iter()
                .map(|r| {
                    format!(
                        "{}|{}",
                        r.producer,
                        r.instance_id.as_deref().unwrap_or("").to_lowercase()
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    roster.sort_unstable();
    json!({
        "event_id": co.and_then(|c| c.event_id.clone()),
        "event_hash": co.and_then(|c| c.event_hash.as_ref().map(|h| h.to_lowercase())),
        "network": co.map(|c| c.network.clone()),
        "chain_id": chain_id.to_lowercase(),
        "h": cfg.ceremony.freeze_height,
        "roster_sha256": hex::encode(Sha256::digest(roster.join("\n").as_bytes())),
        "roster_len": roster.len(),
        "quorum": co.map(|c| c.fleet_quorum).unwrap_or(0),
        // rc.31 round 5 (review MEDIUM-2): the early-abort setting is part of what the signed event binds.
        "early_abort": co.map(|c| c.early_abort).unwrap_or(false),
        // rc.33: the pinned new chain_id (null when none).
        "target_chain_id": cfg.ceremony.target_chain_id.as_ref().map(|t| t.to_lowercase()),
        // rc.33: the all-producers gate (null when the event has none).
        "producer_gate_sha256": co.and_then(|c| c.producer_gate.as_ref().map(|g| g.sha256.to_lowercase())),
        // The halt ceremony's agreed stop height P (null without [halt_ceremony]).
        "stop_height": cfg.halt_ceremony.as_ref().map(|hc| hc.stop_height),
        "declaration_digest": cfg.halt_ceremony.as_ref().and_then(|hc| hc.declaration_digest.as_ref().map(|d| d.to_lowercase())),
        "schedule_version": cfg.halt_ceremony.as_ref().and_then(|hc| hc.schedule_version),
        "schedule_sha256": cfg.halt_ceremony.as_ref().and_then(|hc| hc.schedule_sha256.as_ref().map(|d| d.to_lowercase())),
    })
}

/// The halt ceremony: how many blocks before H an ARM must arrive (`HaltCeremony::arm_lead_blocks`, the same number the
/// agent's ARM check uses), and why `head` is already too late for that. None = in time, or not a halt event.
pub fn halt_arm_lead_problem(cfg: &Config, ev: &Value, h: u64, head: u64) -> Option<String> {
    let hc = cfg.halt_ceremony.as_ref()?;
    ev.get("stop_height").filter(|v| !v.is_null())?;
    let lead = ev["freeze_lead_blocks"]
        .as_u64()
        .unwrap_or(cfg.ceremony.freeze_lead_blocks);
    let needed = hc.arm_lead_blocks(lead);
    (h < head.saturating_add(needed)).then(|| {
        format!(
            "H {h} is only {} blocks ahead of head {head}: the halt ceremony samples the finality lag for \
             halt_ceremony.lag_window_ms = {} ms between ARM and the freeze, so ARM needs at least {needed} blocks of \
             lead (freeze lead {lead} + the window + {} blocks of tolerance); publish an event with a later H",
            h.saturating_sub(head),
            hc.lag_window(),
            crate::config::LAG_TOLERANCE_BLOCKS
        )
    })
}

/// Some(why) when a journal of an XPR MAINNET ceremony cannot be continued with this config: the fresh ARM's
/// `mainnet_event_verified` binding is missing although the ceremony got past ARMED (a crash before the
/// authentication must never let a resume skip it), or the config's event, chain, H, roster or quorum is not the one
/// that was authenticated. Offline: no relay is needed. `state` = the journal's state (None: no journal yet).
pub fn mainnet_binding_problem(
    cfg: &Config,
    journal_chain: Option<&str>,
    state: Option<crate::state::State>,
    binding: Option<&Value>,
) -> Option<String> {
    let chain = journal_chain.filter(|c| crate::config::is_xpr_mainnet(c))?;
    // A coordinated shadow (producer mode) is bound like a real cut: its fresh ARM journals the same record, and a
    // roster or quorum trimmed between a crash and the resume is refused for it too. Only an uncoordinated shadow
    // (API mode, which never has a fleet gate) has nothing to compare.
    if state.is_none() || (cfg.is_shadow() && cfg.coordination.is_none()) {
        return None;
    }
    match binding {
        None if state == Some(crate::state::State::Armed) => None, // still pre-freeze: the ARM preflight authenticates
        None => Some("this XPR MAINNET journal has no `mainnet_event_verified` record (the signed event was never \
                       authenticated before the freeze): refused. Nothing was changed; resolve it with the coordinator \
                       by hand"
            .into()),
        Some(b) => {
            let now = mainnet_binding(cfg, chain);
            let fields = ["event_id", "event_hash", "network", "chain_id", "h", "roster_sha256", "quorum", "early_abort",
                "producer_gate_sha256", "target_chain_id", "stop_height", "declaration_digest", "schedule_version",
                "schedule_sha256"];
            // A binding journaled before rc.31 has no early_abort: it was off.
            let off = json!(false);
            let get = |v: &Value, f: &str| -> Value {
                v.get(f).cloned().unwrap_or_else(|| if f == "early_abort" { off.clone() } else { Value::Null })
            };
            let diff: Vec<String> = fields.iter()
                .filter(|f| get(b, f) != get(&now, f))
                .map(|f| format!("{f}: authenticated {} vs config {}", b.get(*f).unwrap_or(&Value::Null), now[*f]))
                .collect();
            (!diff.is_empty()).then(|| format!(
                "the config is not the XPR MAINNET event that was authenticated at ARM ({}): refused. Nothing was changed",
                diff.join("; ")))
        }
    }
}

/// sha256 (hex) of a signed message's exact payload string: the relay's `event_hash`.
pub fn payload_hash(msg: &Value) -> Option<String> {
    use sha2::{Digest, Sha256};
    msg["payload"]
        .as_str()
        .map(|p| hex::encode(Sha256::digest(p.as_bytes())))
}

/// An (already signature-verified) arm payload applies to THIS accepted event.
pub fn check_arm(
    arm: &Value,
    event_id: &str,
    network: &str,
    event_hash: &str,
) -> Result<(), String> {
    if arm["type"] != "arm" {
        return Err("not an arm message".into());
    }
    if arm["event_id"].as_str() != Some(event_id) {
        return Err("arm is for another event".into());
    }
    if arm["network"].as_str() != Some(network) {
        return Err("arm is for another network".into());
    }
    // The arm must name the exact event payload it authorizes (sha256 of the signed payload
    // string, as the relay computes it): an arm can never be replayed onto a different event body
    // published under the same id.
    match arm["event_hash"].as_str() {
        Some(h) if h.eq_ignore_ascii_case(event_hash) => Ok(()),
        Some(_) => Err("arm event_hash does not match the accepted event's payload".into()),
        None => Err("arm carries no event_hash: it is not bound to an event payload".into()),
    }
}

/// True when `doc` (GET /api/coord/<network>) carries a valid signed abort for `event_id`.
pub fn aborted(doc: &Value, keys: &[String], network: &str, event_id: &str) -> bool {
    doc.get("abort")
        .filter(|m| !m.is_null())
        .and_then(|m| verify(m, keys).ok())
        .map(|p| {
            p["type"] == "abort"
                && p["network"].as_str() == Some(network)
                && p["event_id"].as_str() == Some(event_id)
        })
        .unwrap_or(false)
}

/// rc.29: true when `doc` carries the signed `event` for `event_id` on `network` (and, when known, with exactly the
/// payload `await` accepted). A relay answer without it (an empty store, a restore from backup, another network)
/// says nothing about aborts: it is "unknown", never "no abort".
pub fn carries_event(
    doc: &Value,
    keys: &[String],
    network: &str,
    event_id: &str,
    event_hash: Option<&str>,
) -> bool {
    let Some(m) = doc.get("event").filter(|m| !m.is_null()) else {
        return false;
    };
    let Ok(p) = verify(m, keys) else { return false };
    p["type"] == "event"
        && p["network"].as_str() == Some(network)
        && p["event_id"].as_str() == Some(event_id)
        && event_hash.is_none_or(|h| payload_hash(m).is_some_and(|x| x.eq_ignore_ascii_case(h)))
}

/// RISK-REGISTER D-10 (XPR mainnet, checked at a fresh ARM before anything freezes): the relay's answer `doc`
/// must carry the signed event this config was derived from, and that signed payload must bind this ceremony.
/// Checks, all fail-closed (an empty list means authenticated and bound):
/// - the event verifies against `coordinator_keys` and sha256(payload) == `coordination.event_hash`;
/// - type, network and event_id equal the config's;
/// - `chain_id` is present and equals the source chain this node reports;
/// - `h` is present and equals `ceremony.freeze_height`;
/// - the signed roster equals the config's roster (producer + instance_id, as a set; both empty in api mode is
///   fine), and when a roster is signed, its quorum (default: every member) equals `coordination.fleet_quorum`.
///
/// A relay that does not answer, or answers without our event, is NOT "no problem": the caller passes `None`.
pub fn mainnet_event_problems(
    doc: Option<&Value>,
    cfg: &Config,
    source_chain_id: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    let Some(co) = cfg.coordination.as_ref() else {
        out.push("no [coordination] section: the signed event cannot be checked".into());
        return out;
    };
    let (Some(event_id), Some(event_hash)) = (co.event_id.as_deref(), co.event_hash.as_deref())
    else {
        out.push("coordination.event_id / event_hash missing: run the config `pulse-cutover await` derived".into());
        return out;
    };
    let Some(doc) = doc.filter(|d| d.is_object()) else {
        out.push("the coordinator relay did not answer: the signed event cannot be authenticated (unknown is never yes)".into());
        return out;
    };
    let Some(msg) = doc.get("event").filter(|m| !m.is_null()) else {
        out.push(format!(
            "the relay does not serve a signed event for {}: the event cannot be authenticated",
            co.network
        ));
        return out;
    };
    let ev = match verify(msg, &co.coordinator_keys) {
        Ok(ev) => ev,
        Err(e) => {
            out.push(format!(
                "the relay's event does not verify against coordinator_keys: {e}"
            ));
            return out;
        }
    };
    match payload_hash(msg) {
        Some(h) if h.eq_ignore_ascii_case(event_hash) => {}
        _ => {
            out.push("the relay's signed event is not the payload this config was derived from (event_hash differs)".into());
            return out;
        }
    }
    if ev["type"] != "event" {
        out.push("the signed message is not an event".into());
    }
    if ev["network"].as_str() != Some(co.network.as_str()) {
        out.push(format!(
            "the signed event's network {} is not coordination.network {}",
            ev["network"], co.network
        ));
    }
    if ev["event_id"].as_str() != Some(event_id) {
        out.push(format!(
            "the signed event's event_id {} is not coordination.event_id {event_id}",
            ev["event_id"]
        ));
    }
    match ev["chain_id"].as_str() {
        Some(c) if c.eq_ignore_ascii_case(source_chain_id) => {}
        Some(c) => out.push(format!(
            "the signed event is for chain_id {c}, but this source is {source_chain_id}"
        )),
        None => out.push(
            "the signed event names no chain_id: a mainnet event must bind the chain it cuts"
                .into(),
        ),
    }
    match ev["h"].as_u64() {
        Some(h) if h == cfg.ceremony.freeze_height => {}
        Some(h) => out.push(format!(
            "the signed event's H {h} is not ceremony.freeze_height {}",
            cfg.ceremony.freeze_height
        )),
        None => out.push("the signed event names no H".into()),
    }
    let norm = |m: &[crate::config::RosterMember]| -> std::collections::BTreeSet<(String, Option<String>)> {
        m.iter().map(|r| (r.producer.clone(), r.instance_id.as_ref().map(|i| i.to_lowercase()))).collect()
    };
    let signed_roster: Vec<crate::config::RosterMember> =
        match ev.get("roster").filter(|r| !r.is_null()) {
            None => Vec::new(),
            Some(r) => match serde_json::from_value(r.clone()) {
                Ok(m) => m,
                Err(e) => {
                    out.push(format!("the signed event's roster is malformed: {e}"));
                    return out;
                }
            },
        };
    if norm(&signed_roster) != norm(&co.roster) {
        out.push("the signed event's roster differs from coordination.roster".into());
    }
    if !signed_roster.is_empty() {
        let q = ev["quorum"].as_u64().unwrap_or(signed_roster.len() as u64);
        if q as usize != co.fleet_quorum {
            out.push(format!(
                "the signed event's quorum {q} is not coordination.fleet_quorum {}",
                co.fleet_quorum
            ));
        }
    }
    // rc.31 round 5 (review MEDIUM-2): the early abort is the signed event's decision.
    if let Some(p) = co.producer_gate.as_ref().and_then(|g| {
        g.mainnet_cover_problem(
            Some(source_chain_id),
            cfg.ceremony.rehearsal || cfg.is_shadow(),
        )
    }) {
        out.push(p);
    }
    // rc.33: the pinned new chain_id is the signed one, and it is new.
    let signed_target = ev["target_chain_id"].as_str().map(str::to_lowercase);
    let cfg_target = cfg
        .ceremony
        .target_chain_id
        .as_ref()
        .map(|t| t.to_lowercase());
    if signed_target != cfg_target {
        out.push(format!(
            "the signed event's target_chain_id ({}) is not ceremony.target_chain_id ({})",
            signed_target.as_deref().unwrap_or("none"),
            cfg_target.as_deref().unwrap_or("none")
        ));
    }
    if signed_target.is_none() && !cfg.is_shadow() {
        out.push("the signed event pins no target_chain_id: a mainnet cutover moves to a NEW chain_id, named in the event".into());
    }
    if !cfg.is_shadow()
        && signed_target
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case(source_chain_id))
    {
        out.push("the signed event's target_chain_id is the source chain_id: the cutover moves to a NEW chain_id".into());
    }
    // The halt ceremony's stop height P is the signed one.
    let signed_p = ev["stop_height"].as_u64();
    let cfg_p = cfg.halt_ceremony.as_ref().map(|hc| hc.stop_height);
    if signed_p != cfg_p {
        out.push(format!(
            "the signed event's stop_height ({}) is not halt_ceremony.stop_height ({})",
            signed_p.map(|p| p.to_string()).as_deref().unwrap_or("none"),
            cfg_p.map(|p| p.to_string()).as_deref().unwrap_or("none")
        ));
    }
    let signed_d = ev["declaration_digest"].as_str().map(str::to_lowercase);
    let cfg_d = cfg
        .halt_ceremony
        .as_ref()
        .and_then(|hc| hc.declaration_digest.as_ref().map(|d| d.to_lowercase()));
    if signed_d != cfg_d
        || ev["schedule_version"].as_u64()
            != cfg
                .halt_ceremony
                .as_ref()
                .and_then(|hc| hc.schedule_version)
    {
        out.push("the signed event's declaration_digest / schedule_version are not the config's halt_ceremony values".into());
    }
    if ev["schedule_sha256"].as_str().map(str::to_lowercase)
        != cfg
            .halt_ceremony
            .as_ref()
            .and_then(|hc| hc.schedule_sha256.as_ref().map(|d| d.to_lowercase()))
    {
        out.push(
            "the signed event's schedule_sha256 is not the config's halt_ceremony.schedule_sha256"
                .into(),
        );
    }
    // rc.33: the config's producer gate is the signed one.
    let signed_gate = ev["producer_gate"]["sha256"]
        .as_str()
        .map(str::to_lowercase);
    let cfg_gate = co.producer_gate.as_ref().map(|g| g.sha256.to_lowercase());
    if signed_gate != cfg_gate {
        out.push(format!(
            "the signed event's producer_gate ({}) is not coordination.producer_gate ({})",
            signed_gate.as_deref().unwrap_or("none"),
            cfg_gate.as_deref().unwrap_or("none")
        ));
    }
    let signed_early = ev["early_abort"].as_bool() == Some(true);
    if signed_early != co.early_abort {
        out.push(format!(
            "coordination.early_abort = {} but the signed event says {signed_early}",
            co.early_abort
        ));
    }
    out
}

/// rc.31 round 5 (review MEDIUM-2): does the relay's signed event for this ceremony (verified against the configured
/// keys and, when known, the accepted payload hash) turn the early abort on? Unknown (no answer, no event) = false.
pub fn signed_early_abort(doc: &Value, cfg: &Config) -> bool {
    let Some(co) = cfg.coordination.as_ref() else {
        return false;
    };
    let Some(event_id) = co.event_id.as_deref() else {
        return false;
    };
    if !carries_event(
        doc,
        &co.coordinator_keys,
        &co.network,
        event_id,
        co.event_hash.as_deref(),
    ) {
        return false;
    }
    verify(&doc["event"], &co.coordinator_keys)
        .ok()
        .is_some_and(|p| p["early_abort"].as_bool() == Some(true))
}

/// True when `doc` carries a valid signed `complete` for `event_id` (the coordinator closed an event that ran).
/// `await` records it as a terminal tombstone: a completed event is never accepted or armed again, even by an
/// agent whose journal directory never saw it run (a new run directory has no "ran" tombstone).
pub fn completed(doc: &Value, keys: &[String], network: &str, event_id: &str) -> bool {
    doc.get("complete")
        .filter(|m| !m.is_null())
        .and_then(|m| verify(m, keys).ok())
        .map(|p| {
            p["type"] == "complete"
                && p["network"].as_str() == Some(network)
                && p["event_id"].as_str() == Some(event_id)
        })
        .unwrap_or(false)
}

// ---- tombstones: decisions about an event id that are final on this node ------------------------
// `coord-tombstones.json` next to the journal: {event_id: {kind, at, reason}}. kind = "aborted" (a
// signed abort was seen: final for that id, whatever the relay serves later, across restarts),
// "missed" (an ARM arrived too late to act on), "ran" (this node already ran a ceremony for it).
// `await` never accepts or arms a tombstoned event; the ceremony treats an "aborted" tombstone as
// a standing abort.

fn tombstone_file(cfg: &Config) -> PathBuf {
    cfg.journal_path
        .parent()
        .unwrap_or(Path::new("."))
        .join("coord-tombstones.json")
}

/// The tombstone recorded for `event_id`, if any.
pub fn tombstone(cfg: &Config, event_id: &str) -> Option<Value> {
    let t = std::fs::read_to_string(tombstone_file(cfg)).ok()?;
    let v: Value = serde_json::from_str(&t).ok()?;
    v.get(event_id).cloned().filter(|x| !x.is_null())
}

/// rc.31 (review): where this box records that it ENDED an event without verifying (separate from the signed-abort
/// tombstones): beside the beacon token (installed outside every run directory), else the box's lock directory.
pub fn exit_tombstone_path(cfg: &Config, event_id: &str) -> PathBuf {
    let dir = cfg
        .beacon
        .as_ref()
        .and_then(|b| b.token_file.as_ref())
        .and_then(|t| t.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| crate::drill::lock_dir(cfg));
    let safe: String = event_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    dir.join(format!("event-exit-{safe}.json"))
}

/// The local exit tombstone for `event_id`, if this box wrote one.
pub fn exit_tombstone(cfg: &Config, event_id: &str) -> Option<Value> {
    let t = std::fs::read_to_string(exit_tombstone_path(cfg, event_id)).ok()?;
    let v: Value =
        serde_json::from_str(&t).unwrap_or(json!({"reason": "unreadable tombstone (still final)"}));
    Some(v)
}

/// Write the local exit tombstone (fsynced) for `event_id`. Never removed by the agent.
pub fn record_exit_tombstone(cfg: &Config, event_id: &str, reason: &str) -> Result<(), String> {
    let path = exit_tombstone_path(cfg, event_id);
    if path.exists() {
        return Ok(());
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("create {}: {e}", d.display()))?;
    }
    let body = json!({"event_id": event_id, "kind": "exited_without_verifying", "reason": reason,
        "journal": cfg.journal_path.display().to_string()})
    .to_string();
    let mut f =
        std::fs::File::create(&path).map_err(|e| format!("create {}: {e}", path.display()))?;
    std::io::Write::write_all(&mut f, body.as_bytes())
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    f.sync_all()
        .map_err(|e| format!("fsync {}: {e}", path.display()))
}

/// An `aborted` tombstone: a signed abort for this id was seen on this node.
pub fn is_tombstoned(cfg: &Config, event_id: &str) -> bool {
    tombstone(cfg, event_id).is_some_and(|t| t["kind"] == "aborted")
}

/// Record a final decision for `event_id` (atomic rewrite; an existing "aborted" is never
/// downgraded). Errors are logged, never fatal, but a corrupt store is NOT overwritten.
pub fn record_tombstone(cfg: &Config, event_id: &str, kind: &str, reason: &str) {
    let path = tombstone_file(cfg);
    let mut all: serde_json::Map<String, Value> = match std::fs::read_to_string(&path) {
        Ok(t) => match serde_json::from_str::<Value>(&t) {
            Ok(Value::Object(m)) => m,
            _ => {
                eprintln!("await: ERROR: {} is corrupt; not overwriting it (decision for {event_id}: {kind})", path.display());
                return;
            }
        },
        Err(_) => serde_json::Map::new(),
    };
    if all.get(event_id).is_some_and(|t| t["kind"] == "aborted") {
        return;
    }
    all.insert(event_id.to_string(), json!({"kind": kind, "at": chrono::Utc::now().to_rfc3339(), "reason": crate::beacon::sanitize_short(reason)}));
    let text = serde_json::to_string_pretty(&Value::Object(all)).unwrap_or_default();
    if let Err(e) = crate::secrets::write_file(&path, text.as_bytes(), false) {
        eprintln!(
            "await: ERROR: cannot record the {kind} decision for {event_id} in {}: {e}",
            path.display()
        );
    }
}

/// How far in the future an ARM's issued_at may be (clock skew allowance).
pub const MAX_ARM_FUTURE_MS: u64 = 120_000;
/// How old an ARM may be.
pub const MAX_ARM_AGE_MS: u64 = 15 * 60_000;

/// An ARM's issued_at against `now_ms`: Ok, or why it cannot be acted on. A future-dated ARM is
/// refused (saturating arithmetic used to accept it as fresh).
pub fn arm_fresh(arm: &Value, now_ms: u64) -> Result<(), String> {
    let t = arm["issued_at_ms"]
        .as_u64()
        .ok_or("arm carries no issued_at_ms")?;
    if t > now_ms + MAX_ARM_FUTURE_MS {
        return Err(format!(
            "arm is dated {} s in the future (more than {} s of clock skew): refused",
            (t - now_ms) / 1000,
            MAX_ARM_FUTURE_MS / 1000
        ));
    }
    if now_ms.saturating_sub(t) >= MAX_ARM_AGE_MS {
        return Err(format!("arm is older than {} min", MAX_ARM_AGE_MS / 60_000));
    }
    Ok(())
}

fn state_file(cfg: &Config) -> PathBuf {
    cfg.journal_path
        .parent()
        .unwrap_or(Path::new("."))
        .join("coord-state.json")
}

/// Coordination status the beacon reports (written by `await`).
pub fn read_state(cfg: &Config) -> Value {
    std::fs::read_to_string(state_file(cfg))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

/// Write the coordination status the beacon reports. Err names the file and the OS error.
pub fn try_write_state(cfg: &Config, v: &Value) -> Result<(), String> {
    let mut v = v.clone();
    if let Some(r) = v
        .get("reason")
        .and_then(|r| r.as_str())
        .map(crate::beacon::sanitize_short)
    {
        v["reason"] = json!(r);
    }
    let path = state_file(cfg);
    std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap_or_default())
        .map_err(|e| format!("cannot write coordination state {}: {e}", path.display()))
}

/// `try_write_state`, logging a failure on stderr (once per distinct error) instead of dropping
/// it: a journal directory the service cannot write (e.g. created by root) otherwise left mission
/// control without this node's acceptance/abort status and nobody knew why. Never fatal: the
/// ceremony itself does not depend on this file.
fn write_state(cfg: &Config, v: &Value) {
    static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    match try_write_state(cfg, v) {
        Ok(()) => {
            if let Ok(mut l) = LAST.lock() {
                l.clear();
            }
        }
        Err(e) => {
            let mut l = LAST.lock().unwrap_or_else(|p| p.into_inner());
            if *l != e {
                eprintln!("await: ERROR: {e}; mission control will not see this node's coordination status \
                           (fix the directory's ownership/permissions)");
                *l = e;
            }
        }
    }
}

/// Derived ceremony config for one event: H, event_id and the event's bindings (roster, quorum,
/// expected snapshot hash) from the signed event. H derivation is switched OFF: H is the event's.
pub fn derived_config(
    src: &Path,
    ev: &Value,
    event_hash: Option<&str>,
    out: &Path,
) -> Result<(), String> {
    let h = ev["h"].as_u64().ok_or("event has no H")?;
    let event_id = ev["event_id"].as_str().ok_or("event has no event_id")?;
    let text = std::fs::read_to_string(src).map_err(|e| e.to_string())?;
    let mut doc: toml::Value = toml::from_str(&text).map_err(|e| e.to_string())?;
    let cer = doc["ceremony"]
        .as_table_mut()
        .ok_or("config has no [ceremony]")?;
    cer.insert("freeze_height".into(), toml::Value::Integer(h as i64));
    cer.remove("derive_h_at_arm");
    // rc.33: the pinned new chain_id (validated by `validate_event`).
    match ev["target_chain_id"].as_str() {
        Some(t) => {
            cer.insert(
                "target_chain_id".into(),
                toml::Value::String(t.to_lowercase()),
            );
        }
        None => {
            cer.remove("target_chain_id");
        }
    }
    // The halt ceremony's agreed stop height P (validated by `validate_event`).
    if let Some(p) = ev["stop_height"].as_u64() {
        let hc = doc
            .get_mut("halt_ceremony")
            .and_then(|v| v.as_table_mut())
            .ok_or("the event pins a stop_height but the config has no [halt_ceremony]")?;
        hc.insert("stop_height".into(), toml::Value::Integer(p as i64));
        match ev["declaration_digest"].as_str() {
            Some(d) => hc.insert(
                "declaration_digest".into(),
                toml::Value::String(d.to_lowercase()),
            ),
            None => hc.remove("declaration_digest"),
        };
        match ev["schedule_version"].as_u64() {
            Some(v) => hc.insert("schedule_version".into(), toml::Value::Integer(v as i64)),
            None => hc.remove("schedule_version"),
        };
        match ev["schedule_sha256"].as_str() {
            Some(d) => hc.insert(
                "schedule_sha256".into(),
                toml::Value::String(d.to_lowercase()),
            ),
            None => hc.remove("schedule_sha256"),
        };
    } else if let Some(hc) = doc.get_mut("halt_ceremony").and_then(|v| v.as_table_mut()) {
        for k in [
            "stop_height",
            "declaration_digest",
            "schedule_version",
            "schedule_sha256",
        ] {
            hc.remove(k);
        }
    }
    let co = doc["coordination"]
        .as_table_mut()
        .ok_or("config has no [coordination]")?;
    co.insert("event_id".into(), toml::Value::String(event_id.into()));
    match event_hash {
        Some(h) => {
            co.insert("event_hash".into(), toml::Value::String(h.into()));
        }
        None => {
            co.remove("event_hash");
        }
    }
    if let Some(roster) = ev.get("roster").filter(|r| r.is_array()) {
        let t: toml::Value = toml::Value::try_from(roster).map_err(|e| format!("roster: {e}"))?;
        co.insert("roster".into(), t);
        // The event decides the quorum; a local fleet_quorum is never inherited. No quorum in the
        // event means every roster member must agree.
        let q = ev["quorum"]
            .as_u64()
            .unwrap_or(roster.as_array().map(|a| a.len()).unwrap_or(0) as u64);
        co.insert("fleet_quorum".into(), toml::Value::Integer(q as i64));
    }
    // rc.31: the early abort is the signed event's decision (one setting for the whole fleet); absent = off.
    co.insert(
        "early_abort".into(),
        toml::Value::Boolean(ev["early_abort"].as_bool() == Some(true)),
    );
    // rc.33: the signed producer gate (validated by `validate_event`), as [coordination.producer_gate].
    match ev.get("producer_gate").filter(|g| !g.is_null()) {
        Some(g) => {
            let gate: crate::producer_gate::ProducerGate =
                serde_json::from_value(g.clone()).map_err(|e| format!("producer_gate: {e}"))?;
            co.insert(
                "producer_gate".into(),
                toml::Value::try_from(&gate).map_err(|e| format!("producer_gate: {e}"))?,
            );
        }
        None => {
            co.remove("producer_gate");
        }
    }
    if let Some(sha) = ev["snapshot_sha256"].as_str() {
        if let Some(snap) = doc.get_mut("snapshot").and_then(|v| v.as_table_mut()) {
            snap.insert("expected_sha256".into(), toml::Value::String(sha.into()));
        }
    }
    std::fs::write(out, toml::to_string(&doc).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())
}

/// `pulse-cutover await`: wait for a signed event + arm, then run the ceremony with that exact H.
/// rc.32 (review): the ceremony this node started under `await` and that has not ended: the most recent event with a
/// tombstone (any kind: a "ran" record can be upgraded to "aborted" by a later signed abort) whose derived config
/// `ceremony-<id>.toml` exists and whose journal is ARMED through VERIFIED, or STRANDED. Terminal journals (LIVE,
/// ABORTED) and HALTED stay idle and sealed. Returns (event id, derived config path, journal state).
pub fn resumable_ceremony(cfg: &Config) -> Option<(String, PathBuf, crate::state::State)> {
    use crate::state::State;
    let t = std::fs::read_to_string(tombstone_file(cfg)).ok()?;
    let all: serde_json::Map<String, Value> = match serde_json::from_str(&t).ok()? {
        Value::Object(m) => m,
        _ => return None,
    };
    let mut ids: Vec<(String, String)> = all
        .iter()
        .map(|(id, v)| (v["at"].as_str().unwrap_or("").to_string(), id.clone()))
        .collect();
    ids.sort();
    let dir = cfg.journal_path.parent().unwrap_or(Path::new("."));
    for (_, id) in ids.into_iter().rev() {
        let derived = dir.join(format!("ceremony-{id}.toml"));
        if !derived.exists() {
            continue;
        }
        let Ok(dcfg) = Config::load(&derived) else {
            continue;
        };
        let Ok(rec) = crate::journal::Journal::replay(&dcfg.journal_path) else {
            return None;
        };
        // The most recent started ceremony decides: an older one is never resumed over it.
        return match rec.state {
            Some(
                st @ (State::Armed
                | State::Frozen
                | State::Snapshotted
                | State::Verified
                | State::Stranded),
            ) => Some((id, derived, st)),
            _ => None,
        };
    }
    None
}

/// rc.32 (review): run `pulse-cutover run --config <derived>` as a child and return its exit code. SIGTERM / SIGINT
/// received by `await` (systemd stops the main process first) are forwarded to the child, which stops at its next safe
/// point (exit 6), and `await` waits for it instead of leaving it to the unit's final SIGKILL.
pub fn run_ceremony_child(derived: &Path) -> Result<i32, String> {
    let mut child = std::process::Command::new(std::env::current_exe().map_err(|e| e.to_string())?)
        .args(["run", "--config"])
        .arg(derived)
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut forwarded = false;
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            return Ok(status.code().unwrap_or(1));
        }
        if !forwarded && crate::stop::requested() {
            forwarded = true;
            eprintln!("await: stop requested: forwarding SIGTERM to the ceremony (pid {}) and waiting for its safe stop", child.id());
            #[cfg(unix)]
            unsafe {
                libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// What `await` found when it held a halt event's published schedule hash against the node's live schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ScheduleCheck {
    /// The live active schedule hashes to the pin (or the event / node has no halt ceremony).
    Holds,
    /// `get_producer_schedule` could not be read, after the retries: nothing is known about the schedule.
    Unreadable(String),
    /// It was read, and it is not the published schedule (or a change is staged).
    Changed(String),
}

/// The halt ceremony, at `await`: the node's live active schedule against the event's published hash. The read is
/// retried (`attempts`, `retry_ms` apart) so one failed request is not taken for a schedule change.
pub(crate) fn await_schedule_check(
    a: &ureq::Agent,
    cfg: &Config,
    ev: &Value,
    attempts: u32,
    retry_ms: u64,
) -> ScheduleCheck {
    let (Some(hc), Some(pin)) = (cfg.halt_ceremony.as_ref(), ev["schedule_sha256"].as_str()) else {
        return ScheduleCheck::Holds;
    };
    let url = format!(
        "{}/v1/chain/get_producer_schedule",
        cfg.source.rpc_url.trim_end_matches('/')
    );
    let mut last = String::new();
    for attempt in 0..attempts.max(1) {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(retry_ms));
        }
        let live = match a.post(&url).send_json(json!({})) {
            Ok(r) => match r.into_json::<Value>() {
                Ok(v) => v,
                Err(e) => {
                    last = format!("bad json: {e}");
                    continue;
                }
            },
            Err(e) => {
                last = e.to_string();
                continue;
            }
        };
        let version = ev["schedule_version"].as_u64().or(hc.schedule_version);
        return match crate::halt::schedule_pin_problem(&live, pin, version) {
            None => ScheduleCheck::Holds,
            Some(why) => ScheduleCheck::Changed(format!("schedule pin: {why}")),
        };
    }
    ScheduleCheck::Unreadable(format!(
        "could not read the source's schedule (get_producer_schedule, {} attempts): {last}",
        attempts.max(1)
    ))
}

pub fn run_await(cfg: &Config, config_path: &Path) -> Result<i32, String> {
    let co = cfg
        .coordination
        .as_ref()
        .ok_or("config has no [coordination] section")?;
    if co.coordinator_keys.is_empty() {
        return Err("[coordination] coordinator_keys is empty: refusing to trust anyone".into());
    }
    // rc.32 (review): a restarted `await` (Restart=on-failure after a crashed `run`) resumes the ceremony it started,
    // from its journal, instead of idling on its own "ran" tombstone. Journaled in the ceremony journal first.
    if let Some((id, derived, state)) = resumable_ceremony(cfg) {
        eprintln!(
            "await: resuming the ceremony for event {id} from its journal ({}, state {})",
            derived.display(),
            state.as_str()
        );
        if let Ok(dcfg) = Config::load(&derived) {
            match crate::journal::Journal::open(&dcfg.journal_path) {
                Ok((mut j, _)) => {
                    let _ = j.evidence(state, json!({"await_resume": {"event_id": id, "state": state.as_str(),
                        "derived_config": derived.display().to_string(),
                        "note": "await restarted with this ceremony unfinished: resuming it with `run`"}}));
                }
                Err(e) => eprintln!("await: could not journal the resume ({e}); resuming anyway"),
            }
        }
        return run_ceremony_child(&derived);
    }
    let a = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .build();
    let base = co.url.trim_end_matches('/');
    // (event_id, H, sha256 of the event's signed payload): an event is identified by BOTH id and
    // body; a changed body under the same id is a different event and is validated again.
    let mut accepted: Option<(String, u64, String)> = None;
    let mut accepted_ev: Value = Value::Null;
    // The event id whose signed abort / tombstone was last recorded in the state file (written once).
    let mut aborted_seen: Option<String> = None;
    let mut last_note = String::new();
    let note = |s: &str, last: &mut String| {
        if s != last {
            eprintln!("await: {s}");
            *last = s.to_string();
        }
    };
    loop {
        let doc: Value = match a.get(&format!("{base}/api/coord/{}", co.network)).call() {
            Ok(r) => r.into_json().unwrap_or(Value::Null),
            Err(e) => {
                note(
                    &format!("mission control unreachable ({e}); retrying"),
                    &mut last_note,
                );
                std::thread::sleep(Duration::from_secs(3));
                continue;
            }
        };
        let head = a
            .post(&format!(
                "{}/v1/chain/get_info",
                cfg.source.rpc_url.trim_end_matches('/')
            ))
            .send_json(json!({}))
            .ok()
            .and_then(|r| r.into_json::<Value>().ok())
            .and_then(|v| v["head_block_num"].as_u64());
        // 1. event
        match doc
            .get("event")
            .filter(|m| !m.is_null())
            .map(|m| verify(m, &co.coordinator_keys))
        {
            Some(Ok(ev)) => {
                let id = ev["event_id"].as_str().unwrap_or("").to_string();
                let hash = doc["event"]
                    .get("payload")
                    .and_then(|_| payload_hash(&doc["event"]))
                    .unwrap_or_default();
                let signed_abort = aborted(&doc, &co.coordinator_keys, &co.network, &id);
                if signed_abort {
                    // Persisted at once: a relay that later omits the abort, or a restart, cannot
                    // resurrect the event.
                    record_tombstone(
                        cfg,
                        &id,
                        "aborted",
                        "signed abort relayed by the coordinator",
                    );
                } else if completed(&doc, &co.coordinator_keys, &co.network, &id)
                    && tombstone(cfg, &id).is_none()
                {
                    // The coordinator closed this event (it ran): terminal here too, never accepted again.
                    record_tombstone(
                        cfg,
                        &id,
                        "completed",
                        "signed complete relayed by the coordinator",
                    );
                }
                if let Some(t) = tombstone(cfg, &id).filter(|t| t["kind"] != "aborted") {
                    // Missed or already run on this node: terminal for this id.
                    if aborted_seen.as_deref() != Some(id.as_str()) {
                        write_state(
                            cfg,
                            &json!({"event_id": id, "accepted": false, "armed": false, "terminal": t["kind"],
                            "reason": format!("event {id} is terminal on this node ({})", t["kind"].as_str().unwrap_or("?")), "at": chrono::Utc::now().to_rfc3339()}),
                        );
                        aborted_seen = Some(id.clone());
                    }
                    accepted = None;
                    note(
                        &format!(
                            "event {id} is terminal on this node ({}): waiting for a new event",
                            t["kind"].as_str().unwrap_or("?")
                        ),
                        &mut last_note,
                    );
                } else if signed_abort || is_tombstoned(cfg, &id) {
                    // A signed abort is final for its event id, whatever the event body (a new
                    // attempt is a new event id): never (re-)accept it. Without this the loop
                    // dropped the event, re-accepted it on the next poll, dropped it again
                    // (accepted/aborted flipping every 3 s), and an `await` started after the
                    // abort accepted the aborted event.
                    if aborted_seen.as_deref() != Some(id.as_str()) {
                        let was_accepted = accepted.as_ref().is_some_and(|(x, _, _)| x == &id);
                        write_state(
                            cfg,
                            &json!({"event_id": id, "accepted": was_accepted, "armed": false, "aborted": true,
                            "at": chrono::Utc::now().to_rfc3339()}),
                        );
                        aborted_seen = Some(id.clone());
                    }
                    accepted = None;
                    note(&format!("event {id} is aborted by the coordinator (signed); waiting for a new event"), &mut last_note);
                } else if accepted
                    .as_ref()
                    .map(|(x, _, hx)| x != &id || hx != &hash)
                    .unwrap_or(true)
                {
                    accepted = None;
                    let valid = validate_event(&ev, cfg, &co.network, head, co.min_lead_blocks)
                        .and_then(|h| match await_schedule_check(&a, cfg, &ev, 3, 1000) {
                            ScheduleCheck::Holds => Ok(h),
                            ScheduleCheck::Unreadable(e) | ScheduleCheck::Changed(e) => Err(e),
                        });
                    match valid {
                        Ok(h) => {
                            accepted = Some((id.clone(), h, hash.clone()));
                            accepted_ev = ev.clone();
                            write_state(
                                cfg,
                                &json!({"event_id": id, "h": h, "accepted": true, "armed": false, "at": chrono::Utc::now().to_rfc3339(),
                                    // rc.33: the gate this node accepted (mission control checks it before relaying the arm).
                                    "producer_gate_sha256": ev["producer_gate"]["sha256"]}),
                            );
                            note(
                                &format!("accepted event {id}: cut at H = {h}"),
                                &mut last_note,
                            );
                        }
                        Err(e) => {
                            write_state(
                                cfg,
                                &json!({"event_id": id, "accepted": false, "reason": e}),
                            );
                            note(&format!("REJECTED event {id}: {e}"), &mut last_note);
                        }
                    }
                } else {
                    match await_schedule_check(&a, cfg, &ev, 3, 1000) {
                        ScheduleCheck::Holds => {}
                        // An accepted halt event is held to its schedule pin on every poll: a schedule that changed
                        // since withdraws the acceptance (no stale readiness); the next poll validates the event from
                        // scratch.
                        ScheduleCheck::Changed(e) => {
                            accepted = None;
                            write_state(
                                cfg,
                                &json!({"event_id": id, "accepted": false, "withdrawn": true, "reason": e}),
                            );
                            note(
                                &format!("WITHDREW acceptance of event {id}: {e} (re-checked on every poll; a \
                                          changed schedule needs a new pin and a new event)"),
                                &mut last_note,
                            );
                        }
                        // Nothing is known: the acceptance stands (ARM and the step right before the freeze read the
                        // schedule again and refuse on unknown), and the failed read is reported as what it is.
                        ScheduleCheck::Unreadable(e) => note(
                            &format!("event {id} stays accepted, but {e}: retried on the next poll (ARM and the \
                                      freeze refuse while it cannot be read)"),
                            &mut last_note,
                        ),
                    }
                }
            }
            Some(Err(e)) => note(&format!("ignoring event: {e}"), &mut last_note),
            None => note("no event published; waiting", &mut last_note),
        }
        // 2. arm (an aborted event never reaches here: step 1 dropped it)
        if let (Some((id, h, ev_hash)), Some(Ok(arm))) = (
            &accepted,
            doc.get("arm")
                .filter(|m| !m.is_null())
                .map(|m| verify(m, &co.coordinator_keys)),
        ) {
            let bound = check_arm(&arm, id, &co.network, ev_hash);
            if let Err(e) = &bound {
                if arm["event_id"].as_str() == Some(id.as_str()) {
                    note(&format!("ignoring arm for {id}: {e}"), &mut last_note);
                }
            }
            if bound.is_ok() {
                let fresh = arm_fresh(&arm, chrono::Utc::now().timestamp_millis() as u64);
                let confirm = cfg
                    .journal_path
                    .parent()
                    .unwrap_or(Path::new("."))
                    .join(format!("confirm-{id}"));
                let halt_late = head.and_then(|x| halt_arm_lead_problem(cfg, &accepted_ev, *h, x));
                let missed =
                    head.is_some_and(|x| *h < x + co.min_lead_blocks / 2) || halt_late.is_some();
                if let Err(why) = &fresh {
                    note(&format!("ignoring arm for {id}: {why}"), &mut last_note);
                } else if is_tombstoned(cfg, id) {
                    note(
                        &format!("arm for {id} ignored: the event is aborted"),
                        &mut last_note,
                    );
                } else if missed {
                    // The window is gone for good (H too close to, or behind, the head): a terminal
                    // decision, recorded and reported, not a loop that re-reads the same ARM forever.
                    let why = match &halt_late {
                        Some(p) => format!("ARM for {id} missed its window: {p}"),
                        None => format!("ARM for {id} missed its window: H {h} is too close to head {head:?} (needs {} blocks of lead)", co.min_lead_blocks / 2),
                    };
                    record_tombstone(cfg, id, "missed", &why);
                    write_state(
                        cfg,
                        &json!({"event_id": id, "h": h, "accepted": true, "armed": false, "terminal": "missed", "reason": why, "at": chrono::Utc::now().to_rfc3339()}),
                    );
                    eprintln!("await: {why}. Not starting; this event is terminal on this node (publish a new event).");
                    return Ok(3);
                } else if !co.auto_arm && !confirm.exists() {
                    note(&format!("ARM received for {id} (H = {h}). auto_arm is off: to start, the operator runs `touch {}`", confirm.display()), &mut last_note);
                } else if head.is_none() {
                    note(&format!("ARM received for {id} but the source head is unknown; not starting yet"), &mut last_note);
                } else {
                    let derived = cfg
                        .journal_path
                        .parent()
                        .unwrap_or(Path::new("."))
                        .join(format!("ceremony-{id}.toml"));
                    derived_config(
                        config_path,
                        &accepted_ev,
                        accepted.as_ref().map(|(_, _, hx)| hx.as_str()),
                        &derived,
                    )?;
                    write_state(
                        cfg,
                        &json!({"event_id": id, "h": h, "accepted": true, "armed": true, "at": chrono::Utc::now().to_rfc3339(),
                            "producer_gate_sha256": accepted_ev["producer_gate"]["sha256"]}),
                    );
                    eprintln!("await: ARMED by signed coordinator message for {id}: running the ceremony at H = {h}");
                    // Recorded before the run starts: a restarted `await` never arms the same event
                    // again (the ceremony itself resumes from its journal with `run`).
                    record_tombstone(
                        cfg,
                        id,
                        "ran",
                        "this node started the ceremony for this event",
                    );
                    return run_ceremony_child(&derived);
                }
            }
        }
        // rc.32 (review): a stop while waiting for an event or an ARM ends `await` cleanly (nothing is running).
        for _ in 0..15 {
            if crate::stop::requested() {
                eprintln!("await: stop requested while waiting: exiting (no ceremony running)");
                return Ok(crate::stop::EXIT_STOPPED);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    /// The agent and mission control must compute the same `event_hash` for the same signed
    /// payload. The vector is shared with control/test (control/test/fixtures/event-hash-vector.json).
    #[test]
    fn event_hash_matches_the_shared_control_vector() {
        let v: Value = serde_json::from_str(include_str!(
            "../control/test/fixtures/event-hash-vector.json"
        ))
        .unwrap();
        let msg = serde_json::json!({ "payload": v["payload"].as_str().unwrap() });
        assert_eq!(payload_hash(&msg).as_deref(), v["event_hash"].as_str());
    }

    fn signed(sk: &SigningKey, payload: &Value) -> Value {
        let p = payload.to_string();
        json!({"payload": p, "sig": hex::encode(sk.sign(p.as_bytes()).to_bytes()), "key": hex::encode(sk.verifying_key().to_bytes())})
    }

    #[test]
    fn verifies_only_configured_keys_and_untampered_payloads() {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let other = SigningKey::from_bytes(&[9u8; 32]);
        let keys = vec![hex::encode(sk.verifying_key().to_bytes())];
        let m = signed(
            &sk,
            &json!({"type": "event", "network": "rehearsal", "event_id": "e1", "h": 100}),
        );
        assert_eq!(verify(&m, &keys).unwrap()["h"], 100);
        // wrong key
        assert!(verify(&signed(&other, &json!({"type": "event"})), &keys).is_err());
        // tampered payload
        let mut t = m.clone();
        t["payload"] = json!(m["payload"].as_str().unwrap().replace("100", "999"));
        assert!(verify(&t, &keys).unwrap_err().contains("does not verify"));
    }

    #[test]
    fn derived_config_binds_h_roster_quorum_and_snapshot_and_drops_derivation() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("c.toml");
        std::fs::write(&src, "journal_path = \"/j\"\n[ceremony]\nfreeze_height = 0\nfreeze_margin = 10\nderive_h_at_arm = true\n[snapshot]\nstaged_path = \"/s\"\n[coordination]\nurl = \"https://mc\"\nnetwork = \"testnet\"\n").unwrap();
        let ev = json!({"type": "event", "event_id": "e7", "h": 900,
            "roster": [{"producer": "bp1", "instance_id": "aa"}, {"producer": "bp2"}], "quorum": 2,
            "snapshot_sha256": "ff00"});
        let out = dir.path().join("d.toml");
        derived_config(&src, &ev, None, &out).unwrap();
        let d: toml::Value = toml::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(d["ceremony"]["freeze_height"].as_integer(), Some(900));
        assert!(
            d["ceremony"].get("derive_h_at_arm").is_none(),
            "H must come from the event, not be derived"
        );
        assert_eq!(d["coordination"]["event_id"].as_str(), Some("e7"));
        assert_eq!(d["coordination"]["fleet_quorum"].as_integer(), Some(2));
        assert_eq!(d["coordination"]["roster"].as_array().unwrap().len(), 2);
        assert_eq!(d["snapshot"]["expected_sha256"].as_str(), Some("ff00"));
    }

    fn vector_gate() -> Value {
        let v: Value = serde_json::from_str(include_str!(
            "../control/test/fixtures/producer-gate-vector.json"
        ))
        .unwrap();
        v["gate"].clone()
    }

    #[test]
    fn rc33_derived_config_carries_the_signed_producer_gate_intact() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("c.toml");
        std::fs::write(&src, "journal_path = \"/j\"\n[ceremony]\nfreeze_height = 0\n[snapshot]\nstaged_path = \"/s\"\n[coordination]\nurl = \"https://mc\"\nnetwork = \"testnet\"\n").unwrap();
        let ev = json!({"type": "event", "event_id": vector_gate()["event_id"], "h": vector_gate()["h"],
            "roster": [{"producer": "bp1"}, {"producer": "bp2"}, {"producer": "bp3"}], "producer_gate": vector_gate()});
        let out = dir.path().join("d.toml");
        derived_config(&src, &ev, Some("aa"), &out).unwrap();
        let d: toml::Value = toml::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        let g: crate::producer_gate::ProducerGate = d["coordination"]["producer_gate"]
            .clone()
            .try_into()
            .unwrap();
        let want: crate::producer_gate::ProducerGate =
            serde_json::from_value(vector_gate()).unwrap();
        assert_eq!(g, want, "the TOML round trip keeps every bound field");
        assert_eq!(g.compute_sha256(), want.sha256);
        // An event without a gate removes a stale one from the base config.
        let ev2 = json!({"type": "event", "event_id": "e9", "h": 901});
        derived_config(&out, &ev2, None, &out).unwrap();
        let d: toml::Value = toml::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert!(d["coordination"].get("producer_gate").is_none());
    }

    #[test]
    fn rc33_validate_event_refuses_a_missing_tampered_uncovered_or_too_new_gate() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = readiness_cfg(dir.path());
        let roster = json!([{"producer": "bp1"}, {"producer": "bp2"}, {"producer": "bp3"}]);
        let ev = |gate: Option<Value>| {
            let mut e = json!({"type": "event", "network": "testnet", "event_id": vector_gate()["event_id"],
                "h": vector_gate()["h"], "roster": roster.clone()});
            if let Some(g) = gate {
                e["producer_gate"] = g;
            }
            e
        };
        let vh = vector_gate()["h"].as_u64().unwrap();
        assert_eq!(
            validate_event(&ev(Some(vector_gate())), &cfg, "testnet", Some(100), 10),
            Ok(vh)
        );
        // A gate bound to another event (an aborted one re-issued with the same schedule) is refused.
        let mut other = ev(Some(vector_gate()));
        other["event_id"] = json!("ev-other");
        assert!(validate_event(&other, &cfg, "testnet", Some(100), 10)
            .unwrap_err()
            .contains("bound to event"));
        let e = validate_event(&ev(None), &cfg, "testnet", Some(100), 10).unwrap_err();
        assert!(e.contains("no producer_gate"), "{e}");
        let mut t = vector_gate();
        t["active"]["producers"][0] = json!("bpzulu");
        assert!(validate_event(&ev(Some(t)), &cfg, "testnet", Some(100), 10)
            .unwrap_err()
            .contains("sha256"));
        let mut short = ev(Some(vector_gate()));
        short["roster"] = json!([{"producer": "bp1"}, {"producer": "bp2"}]);
        assert!(validate_event(&short, &cfg, "testnet", Some(100), 10)
            .unwrap_err()
            .contains("no roster member runs their agent"));
        let mut g: crate::producer_gate::ProducerGate =
            serde_json::from_value(vector_gate()).unwrap();
        g.min_agent_version = "9.0.0".into();
        g.sha256 = g.compute_sha256();
        let e = validate_event(
            &ev(Some(serde_json::to_value(&g).unwrap())),
            &cfg,
            "testnet",
            Some(100),
            10,
        )
        .unwrap_err();
        assert!(e.contains("needs agent 9.0.0"), "{e}");
    }

    #[test]
    fn arm_must_bind_the_exact_event_payload() {
        // Review #4: a correctly signed arm carrying the WRONG event_hash started the ceremony.
        let arm = |h: &str| json!({"type": "arm", "network": "testnet", "event_id": "e1", "event_hash": h});
        assert!(check_arm(&arm("aa"), "e1", "testnet", "aa").is_ok());
        assert!(check_arm(&arm("bb"), "e1", "testnet", "aa")
            .unwrap_err()
            .contains("event_hash"));
        assert!(
            check_arm(
                &json!({"type": "arm", "network": "testnet", "event_id": "e1"}),
                "e1",
                "testnet",
                "aa"
            )
            .is_err(),
            "an arm without event_hash is not bound to any payload"
        );
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let ev = signed(&sk, &json!({"type": "event", "event_id": "e1"}));
        use sha2::{Digest, Sha256};
        assert_eq!(
            payload_hash(&ev).unwrap(),
            hex::encode(Sha256::digest(ev["payload"].as_str().unwrap().as_bytes()))
        );
    }

    #[test]
    fn state_write_failure_is_an_error_not_silence() {
        // Stage-2 rig: a root-owned journal dir made every write fail silently.
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("c.toml");
        std::fs::write(&cfg_path, format!(
            "journal_path = \"{}/missing-dir/journal.jsonl\"\n[ceremony]\nprofile = \"readiness\"\n[source]\nrpc_url = \"http://m\"\nproducer_api_url = \"http://m\"\n\
             [snapshot]\nstaged_path = \"/s\"\n[target]\nmetalgo_unit = \"m\"\nrpc_url = \"http://m\"\n", dir.path().display())).unwrap();
        let cfg = Config::load(&cfg_path).unwrap();
        let err = try_write_state(&cfg, &json!({"event_id": "e1"})).unwrap_err();
        assert!(
            err.contains("cannot write coordination state") && err.contains("coord-state.json"),
            "{err}"
        );
        write_state(&cfg, &json!({"event_id": "e1"})); // logs, never panics
        std::fs::create_dir_all(dir.path().join("missing-dir")).unwrap();
        try_write_state(&cfg, &json!({"event_id": "e1"})).unwrap();
        assert_eq!(read_state(&cfg)["event_id"], "e1");
    }

    fn readiness_cfg(dir: &Path) -> Config {
        let p = dir.join("c.toml");
        std::fs::write(&p, format!(
            "journal_path = \"{}/journal.jsonl\"\n[ceremony]\nprofile = \"readiness\"\n[source]\nrpc_url = \"http://m\"\nproducer_api_url = \"http://m\"\n\
             [snapshot]\nstaged_path = \"/s\"\n[target]\nmetalgo_unit = \"m\"\nrpc_url = \"http://m\"\n", dir.display())).unwrap();
        Config::load(&p).unwrap()
    }

    /// A readiness-profile config (validation of the ceremony sections skipped), api mode (no roster or gate needed by
    /// `validate_event`), with `extra` appended.
    fn halt_event_cfg(dir: &Path, name: &str, extra: &str) -> Config {
        let p = dir.join(name);
        std::fs::write(&p, format!(
            "journal_path = \"{}/journal.jsonl\"\n[ceremony]\nprofile = \"readiness\"\nmode = \"api\"\n[source]\nrpc_url = \"http://m\"\nproducer_api_url = \"http://m\"\n\
             [snapshot]\nstaged_path = \"/s\"\n[target]\nmetalgo_unit = \"m\"\nrpc_url = \"http://m\"\n{extra}", dir.display())).unwrap();
        Config::load(&p).unwrap()
    }

    const HALT_SECTION: &str =
        "[halt_ceremony]\ncapture_dir = \"/cap\"\nconfirmations_dir = \"/conf\"\nmin_stop_window_blocks = 50\n";

    #[test]
    fn halt_await_and_the_agent_agree_on_how_late_arm_may_come() {
        let dir = tempfile::tempdir().unwrap();
        let halt = halt_event_cfg(dir.path(), "h.toml", HALT_SECTION);
        let ev = json!({"type": "event", "network": "testnet", "event_id": "e1", "h": 1000, "stop_height": 1700,
            "declaration_digest": "dd".repeat(32), "schedule_version": 7, "schedule_sha256": "5c".repeat(32)});
        // 21 producers by default: one round of 126 s = 252 blocks, + freeze lead 24 + 2 = 278 blocks.
        let needed = halt.halt_ceremony.as_ref().unwrap().arm_lead_blocks(24);
        assert_eq!(needed, 278);
        let e = validate_event(&ev, &halt, "testnet", Some(1000 - 277), 10).unwrap_err();
        assert!(e.contains("at least 278 blocks of lead"), "{e}");
        assert_eq!(
            validate_event(&ev, &halt, "testnet", Some(1000 - 278), 10),
            Ok(1000)
        );
        // The ARM check uses the same function: in time at 278 blocks, missed at 277.
        assert!(halt_arm_lead_problem(&halt, &ev, 1000, 1000 - 278).is_none());
        assert!(halt_arm_lead_problem(&halt, &ev, 1000, 1000 - 277).is_some());
        // Without the halt ceremony nothing changes.
        let plain = halt_event_cfg(dir.path(), "p.toml", "");
        assert!(halt_arm_lead_problem(&plain, &ev, 1000, 999).is_none());
    }

    #[test]
    fn halt_event_needs_a_valid_signed_stop_height_on_a_halt_ceremony_node() {
        let dir = tempfile::tempdir().unwrap();
        let halt = halt_event_cfg(dir.path(), "h.toml", HALT_SECTION);
        let plain = halt_event_cfg(dir.path(), "p.toml", "");
        let ev = |p: Option<u64>| {
            let mut e = json!({"type": "event", "network": "testnet", "event_id": "e1", "h": 1000});
            if let Some(p) = p {
                e["stop_height"] = json!(p);
                e["declaration_digest"] = json!("DD".repeat(32));
                e["schedule_version"] = json!(7);
                e["schedule_sha256"] = json!("5C".repeat(32));
            }
            e
        };
        assert_eq!(
            validate_event(&ev(Some(1060)), &halt, "testnet", Some(100), 10),
            Ok(1000)
        );
        let e = validate_event(&ev(None), &halt, "testnet", Some(100), 10).unwrap_err();
        assert!(e.contains("no stop_height"), "{e}");
        assert!(
            validate_event(&ev(Some(1000)), &halt, "testnet", Some(100), 10)
                .unwrap_err()
                .contains("must be past H")
        );
        assert!(
            validate_event(&ev(Some(1030)), &halt, "testnet", Some(100), 10)
                .unwrap_err()
                .contains("only 30 blocks")
        );
        assert!(
            validate_event(&ev(Some(9000)), &halt, "testnet", Some(100), 10)
                .unwrap_err()
                .contains("at most 4096")
        );
        let mut s = ev(Some(1060));
        s["stop_height"] = json!("1060");
        assert!(validate_event(&s, &halt, "testnet", Some(100), 10)
            .unwrap_err()
            .contains("not a block number"));
        // The declaration digest and schedule version travel with P, and must match a locally typed value.
        for (k, v, want) in [
            ("declaration_digest", Value::Null, "no declaration_digest"),
            ("declaration_digest", json!("xyz"), "no declaration_digest"),
            ("schedule_version", Value::Null, "no schedule_version"),
            ("schedule_sha256", Value::Null, "no schedule_sha256"),
            ("schedule_sha256", json!("5c"), "no schedule_sha256"),
        ] {
            let mut e = ev(Some(1060));
            e[k] = v;
            let err = validate_event(&e, &halt, "testnet", Some(100), 10).unwrap_err();
            assert!(err.contains(want), "{k}: {err}");
        }
        let pinned = halt_event_cfg(
            dir.path(),
            "d.toml",
            &format!(
                "{HALT_SECTION}declaration_digest = \"{}\"\nschedule_version = 8\n",
                "ee".repeat(32)
            ),
        );
        assert!(
            validate_event(&ev(Some(1060)), &pinned, "testnet", Some(100), 10)
                .unwrap_err()
                .contains("declaration_digest differs")
        );
        let mut stray = ev(None);
        stray["declaration_digest"] = json!("dd".repeat(32));
        assert!(validate_event(&stray, &plain, "testnet", Some(100), 10)
            .unwrap_err()
            .contains("without a stop_height"));
        let mut stray = ev(None);
        stray["schedule_sha256"] = json!("5c".repeat(32));
        assert!(validate_event(&stray, &plain, "testnet", Some(100), 10)
            .unwrap_err()
            .contains("without a stop_height"));
        // A locally typed schedule pin must be the signed one.
        let pinned = halt_event_cfg(
            dir.path(),
            "s.toml",
            &format!("{HALT_SECTION}schedule_sha256 = \"{}\"\n", "ee".repeat(32)),
        );
        assert!(
            validate_event(&ev(Some(1060)), &pinned, "testnet", Some(100), 10)
                .unwrap_err()
                .contains("schedule_sha256 differs")
        );
        // A node without the section refuses an event whose producers stop at P; an event without P is unchanged.
        assert!(
            validate_event(&ev(Some(1060)), &plain, "testnet", Some(100), 10)
                .unwrap_err()
                .contains("no [halt_ceremony]")
        );
        assert_eq!(
            validate_event(&ev(None), &plain, "testnet", Some(100), 10),
            Ok(1000)
        );
        // A locally typed P must be the signed one.
        let typed = halt_event_cfg(
            dir.path(),
            "t.toml",
            &format!("{HALT_SECTION}stop_height = 1070\n"),
        );
        assert!(
            validate_event(&ev(Some(1060)), &typed, "testnet", Some(100), 10)
                .unwrap_err()
                .contains("≠ local")
        );
        // The authenticated mainnet binding carries P (null without the section).
        assert_eq!(mainnet_binding(&typed, "aa")["stop_height"], 1070);
        assert!(mainnet_binding(&plain, "aa")["stop_height"].is_null());
    }

    /// Read one HTTP request completely (headers, then the body by content-length) before answering, so the client is
    /// never reset while still sending.
    fn read_whole_request(c: &mut std::net::TcpStream) {
        use std::io::Read;
        let mut got: Vec<u8> = vec![];
        let mut buf = [0u8; 1024];
        loop {
            let Ok(n) = c.read(&mut buf) else { return };
            if n == 0 {
                return;
            }
            got.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&got).to_string();
            if let Some(end) = text.find("\r\n\r\n") {
                let len = text[..end]
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if got.len() >= end + 4 + len {
                    return;
                }
            }
        }
    }

    /// One-shot local HTTP server answering every request with `body` (a nodeos stand-in; no network).
    fn serve_json(body: Value, requests: usize) -> String {
        use std::io::Write;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            for _ in 0..requests {
                let Ok((mut c, _)) = l.accept() else { return };
                read_whole_request(&mut c);
                let b = body.to_string();
                let _ = write!(c, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{b}", b.len());
            }
        });
        format!("http://{addr}")
    }

    /// A local HTTP server that answers the first `failures` requests with HTTP 500, then `body` once.
    fn serve_json_after_failures(body: Value, failures: usize) -> String {
        use std::io::Write;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            for i in 0..=failures {
                let Ok((mut c, _)) = l.accept() else { return };
                read_whole_request(&mut c);
                let (status, b) = if i < failures {
                    ("500 Internal Server Error", "{}".to_string())
                } else {
                    ("200 OK", body.to_string())
                };
                let _ = write!(c, "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{b}", b.len());
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn halt_await_checks_the_live_schedule_against_the_pin_every_time() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::keys::format_public_k1(&[2u8; 33]);
        let active = json!({"version": 7, "producers": [{"producer_name": "bpa",
            "authority": [0, {"threshold": 1, "keys": [{"key": key, "weight": 1}]}]}]});
        let pin = crate::halt::PinnedSchedule::from_active(&active)
            .unwrap()
            .sha256_hex()
            .unwrap();
        // No connection pool: the stub closes every connection (a pooled stream reset on a closed socket can panic in
        // ureq 2.x when the body is read).
        let a = ureq::AgentBuilder::new().max_idle_connections(0).build();
        let ev = json!({"stop_height": 1060, "schedule_version": 7, "schedule_sha256": pin});
        let cfg_for = |url: &str, name: &str| {
            let mut c = halt_event_cfg(dir.path(), name, HALT_SECTION);
            c.source.rpc_url = url.to_string();
            c
        };
        let same = cfg_for(
            &serve_json(
                json!({"active": active, "pending": null, "proposed": null}),
                2,
            ),
            "a.toml",
        );
        assert_eq!(
            await_schedule_check(&a, &same, &ev, 1, 0),
            ScheduleCheck::Holds
        );
        assert_eq!(
            await_schedule_check(&a, &same, &ev, 1, 0),
            ScheduleCheck::Holds,
            "every poll asks again"
        );
        let mut changed = active.clone();
        changed["version"] = json!(8);
        let moved = cfg_for(
            &serve_json(
                json!({"active": changed, "pending": null, "proposed": null}),
                1,
            ),
            "b.toml",
        );
        match await_schedule_check(&a, &moved, &ev, 3, 0) {
            ScheduleCheck::Changed(e) => assert!(
                e.contains("schedule pin") && e.contains("not the published"),
                "{e}"
            ),
            other => panic!("{other:?}"),
        }
        // A failed read is retried, and reported as unreadable, never as a changed schedule.
        let flaky = cfg_for(
            &serve_json_after_failures(
                json!({"active": active, "pending": null, "proposed": null}),
                1,
            ),
            "f.toml",
        );
        assert_eq!(
            await_schedule_check(&a, &flaky, &ev, 3, 0),
            ScheduleCheck::Holds
        );
        // A single read (what `await` did before the retry) takes the same failure as unreadable, at most.
        let flaky_once = cfg_for(
            &serve_json_after_failures(
                json!({"active": active, "pending": null, "proposed": null}),
                1,
            ),
            "g.toml",
        );
        assert!(matches!(
            await_schedule_check(&a, &flaky_once, &ev, 1, 0),
            ScheduleCheck::Unreadable(_)
        ));
        let down = cfg_for("http://127.0.0.1:9", "c.toml");
        match await_schedule_check(&a, &down, &ev, 3, 0) {
            ScheduleCheck::Unreadable(e) => {
                assert!(
                    e.contains("could not read") && e.contains("3 attempts"),
                    "{e}"
                )
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn halt_derived_config_carries_the_signed_stop_height() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("c.toml");
        std::fs::write(&src, format!("journal_path = \"/j\"\n[ceremony]\nfreeze_height = 0\n[snapshot]\nstaged_path = \"/s\"\n[coordination]\nurl = \"https://mc\"\nnetwork = \"testnet\"\n{HALT_SECTION}")).unwrap();
        let out = dir.path().join("d.toml");
        derived_config(
            &src,
            &json!({"type": "event", "event_id": "e7", "h": 900, "stop_height": 990,
                "declaration_digest": "DD".repeat(32), "schedule_version": 7, "schedule_sha256": "5C".repeat(32)}),
            None,
            &out,
        )
        .unwrap();
        let d: toml::Value = toml::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(
            d["halt_ceremony"]["declaration_digest"].as_str(),
            Some("dd".repeat(32).as_str())
        );
        assert_eq!(d["halt_ceremony"]["schedule_version"].as_integer(), Some(7));
        assert_eq!(
            d["halt_ceremony"]["schedule_sha256"].as_str(),
            Some("5c".repeat(32).as_str())
        );
        assert_eq!(d["halt_ceremony"]["stop_height"].as_integer(), Some(990));
        assert_eq!(
            d["halt_ceremony"]["min_stop_window_blocks"].as_integer(),
            Some(50)
        );
        derived_config(
            &out,
            &json!({"type": "event", "event_id": "e8", "h": 901}),
            None,
            &out,
        )
        .unwrap();
        let d: toml::Value = toml::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert!(
            d["halt_ceremony"].get("stop_height").is_none(),
            "a stale P is not inherited"
        );
        assert!(
            d["halt_ceremony"].get("schedule_sha256").is_none(),
            "nor a stale pin"
        );
        let plain = dir.path().join("plain.toml");
        std::fs::write(&plain, "journal_path = \"/j\"\n[ceremony]\nfreeze_height = 0\n[snapshot]\nstaged_path = \"/s\"\n[coordination]\nurl = \"https://mc\"\nnetwork = \"testnet\"\n").unwrap();
        assert!(derived_config(
            &plain,
            &json!({"type": "event", "event_id": "e9", "h": 900, "stop_height": 990}),
            None,
            &out
        )
        .unwrap_err()
        .contains("no [halt_ceremony]"));
    }

    /// Review: an abort was only an in-memory flag; a relay that later omitted it, or a restart,
    /// let the same event be accepted again.
    #[test]
    fn an_abort_tombstone_is_final_across_restarts_and_never_downgraded() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = readiness_cfg(dir.path());
        assert!(!is_tombstoned(&cfg, "e1"));
        record_tombstone(&cfg, "e1", "aborted", "signed abort");
        let again = readiness_cfg(dir.path()); // a "restart": a fresh config, same directory
        assert!(is_tombstoned(&again, "e1"));
        record_tombstone(&again, "e1", "ran", "later");
        assert_eq!(
            tombstone(&again, "e1").unwrap()["kind"],
            "aborted",
            "an abort is never overwritten"
        );
        record_tombstone(&again, "e2", "missed", "too late");
        assert!(
            !is_tombstoned(&again, "e2"),
            "missed is terminal but not an abort"
        );
        assert_eq!(tombstone(&again, "e2").unwrap()["kind"], "missed");
        // A corrupt store is not overwritten (and an abort recorded there stays someone's problem to fix).
        std::fs::write(dir.path().join("coord-tombstones.json"), "{oops").unwrap();
        record_tombstone(&again, "e3", "ran", "x");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("coord-tombstones.json")).unwrap(),
            "{oops"
        );
    }

    #[test]
    fn arm_freshness_refuses_future_dated_and_stale_arms() {
        let now = 1_000_000_000_000u64;
        assert!(arm_fresh(&json!({"issued_at_ms": now - 1000}), now).is_ok());
        assert!(
            arm_fresh(&json!({"issued_at_ms": now + 60_000}), now).is_ok(),
            "small clock skew"
        );
        assert!(arm_fresh(&json!({"issued_at_ms": now + 3_600_000}), now)
            .unwrap_err()
            .contains("future"));
        assert!(arm_fresh(&json!({"issued_at_ms": now - 16 * 60_000}), now)
            .unwrap_err()
            .contains("older"));
        assert!(arm_fresh(&json!({}), now).is_err());
    }

    #[test]
    fn abort_must_match_network_and_event() {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let keys = vec![hex::encode(sk.verifying_key().to_bytes())];
        let doc = json!({"abort": signed(&sk, &json!({"type": "abort", "network": "rehearsal", "event_id": "e1"}))});
        assert!(aborted(&doc, &keys, "rehearsal", "e1"));
        assert!(!aborted(&doc, &keys, "rehearsal", "e2"));
        assert!(!aborted(&doc, &keys, "mainnet", "e1"));
        assert!(!aborted(&json!({"abort": null}), &keys, "rehearsal", "e1"));
    }

    #[test]
    fn a_signed_complete_is_recognised_per_event_and_network() {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let other = SigningKey::from_bytes(&[8u8; 32]);
        let keys = vec![hex::encode(sk.verifying_key().to_bytes())];
        let doc = json!({"complete": signed(&sk, &json!({"type": "complete", "network": "rehearsal", "event_id": "e1"}))});
        assert!(completed(&doc, &keys, "rehearsal", "e1"));
        assert!(!completed(&doc, &keys, "rehearsal", "e2"));
        assert!(!completed(&doc, &keys, "mainnet", "e1"));
        assert!(!completed(
            &json!({"complete": null}),
            &keys,
            "rehearsal",
            "e1"
        ));
        let forged = json!({"complete": signed(&other, &json!({"type": "complete", "network": "rehearsal", "event_id": "e1"}))});
        assert!(
            !completed(&forged, &keys, "rehearsal", "e1"),
            "only configured coordinator keys"
        );
        // an abort is not a complete
        let ab = json!({"complete": signed(&sk, &json!({"type": "abort", "network": "rehearsal", "event_id": "e1"}))});
        assert!(!completed(&ab, &keys, "rehearsal", "e1"));
        // recorded as a terminal (non-abort) tombstone
        let dir = tempfile::tempdir().unwrap();
        let cfg = readiness_cfg(dir.path());
        record_tombstone(&cfg, "e1", "completed", "signed complete");
        assert_eq!(tombstone(&cfg, "e1").unwrap()["kind"], "completed");
        assert!(!is_tombstoned(&cfg, "e1"));
    }
}
