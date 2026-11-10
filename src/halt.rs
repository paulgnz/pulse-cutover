//! Halt ceremony glue (`[halt_ceremony]`, opt-in): cooperation with the upstream halt ceremony (PR #129).
//!
//! In that design the producers declare H before it (on-chain declaration votes), every producer is paused by its
//! own voter at an agreed stop height P > H, and a 15-of-21 confirmation binds H's block id, P's block id, the
//! migration checkpoint and the successor chain. The target node refuses to boot unless the checkpoint was converted
//! with `--leap-snapshot`, the boot manifest carries the declaration, the confirmation quorum and the source blocks
//! H..P, and the chain config pins the checkpoint this node derived itself (`migration_local_checkpoint_sha256`).
//!
//! This module holds the pure parts the state machine and the CLI share (docs/HALT-CEREMONY.md):
//! - the stop height rules ([`check_stop_height`]);
//! - the declaration-finalized check before the admission lock ([`declaration_problem`]);
//! - the voter config feed ([`write_voter_config`]): only ever from this node's own conversion;
//! - the header capture of H..P while those blocks are still reversible ([`capture_tick`], [`check_capture`]);
//! - the file-drop confirmation merge ([`merge_confirmations`]); a network coordinator is NOT implemented
//!   ([`ConfirmationSource`] is the extension point).

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

/// The upstream restore gate accepts at most this many post-H blocks (H+1..P).
pub const MAX_STOP_WINDOW_BLOCKS: u64 = 4096;

/// The largest frozen schedule this agent accepts (upstream bounds a snapshot's schedule at 1,024 producers; a real
/// committee is 21). Keeps the quorum and quiescence arithmetic far from overflow.
pub const MAX_COMMITTEE_SIZE: usize = 1024;

/// P must sit past H by at least `min_window` blocks (the operator sets it from the measured finality lag:
/// `P - H >= 2 x (head - LIB) + 12`, or the snapshot of H never finalizes) and by at most
/// [`MAX_STOP_WINDOW_BLOCKS`].
pub fn check_stop_height(h: u64, p: u64, min_window: u64) -> Result<(), String> {
    if h == 0 {
        return Err(
            "the halt ceremony needs H (freeze_height) before it can check the stop height".into(),
        );
    }
    if p <= h {
        return Err(format!(
            "stop height P = {p} must be past H = {h} (the voters pause at P; H+1..P must be empty)"
        ));
    }
    // The confirmation binds H and P as u32 (upstream `HaltConfirmation`).
    if p > u64::from(u32::MAX) {
        return Err(format!(
            "stop height P = {p} does not fit the u32 the upstream confirmation binds"
        ));
    }
    let window = p - h; // p > h checked above
    if window < min_window {
        return Err(format!(
            "stop height P = {p} is only {window} blocks past H = {h}; halt_ceremony.min_stop_window_blocks is \
             {min_window} (P - H >= 2 x finality lag + 12, or the snapshot of H never finalizes)"
        ));
    }
    if window > MAX_STOP_WINDOW_BLOCKS {
        return Err(format!(
            "stop height P = {p} is {window} blocks past H = {h}; the upstream restore gate accepts at most \
             {MAX_STOP_WINDOW_BLOCKS} post-H blocks"
        ));
    }
    Ok(())
}

/// The upstream voter's own rule (`stop_window_covers_finality`): P − H must be at least twice the finality lag
/// (head − LIB) plus one producer turn (12 blocks), or H is still reversible when every producer stops at P and its
/// snapshot never finalizes; a voter that sees a shorter window before H exits. The voter samples head − LIB ONCE, at
/// its start, and the lag varies across a producer round, so this agent applies the rule to the LARGEST lag it sampled
/// (`max_lag`, over at least one schedule round) plus `margin` blocks. Some(why) when it does not hold.
pub fn stop_window_finality_problem(h: u64, p: u64, max_lag: u64, margin: u64) -> Option<String> {
    let lag = max_lag.saturating_add(margin);
    let needed = lag.saturating_mul(2).saturating_add(12);
    let window = p.saturating_sub(h);
    (window < needed).then(|| {
        format!(
            "P - H = {window} blocks does not cover the source's finality lag (largest sampled head - LIB {max_lag}, \
             plus a margin of {margin}): the upstream voter needs P - H >= 2 x lag + 12 and samples the lag once at its \
             start, so this agent requires 2 x ({max_lag} + {margin}) + 12 = {needed} (a voter that sees a shorter \
             window exits before H, and the snapshot of H would never finalize); agree a P of at least H + {needed} \
             in a new event"
        )
    })
}

/// Leap renders contract bools as JSON bools or 0/1, and uint64 fields as numbers or decimal strings.
fn abi_bool(v: &Value) -> Option<bool> {
    v.as_bool()
        .or_else(|| v.as_u64().map(|n| n != 0))
        .or_else(|| match v.as_str() {
            Some("true") | Some("1") => Some(true),
            Some("false") | Some("0") => Some(false),
            _ => None,
        })
}

fn abi_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

/// What this node expects of the ceremony contract's declaration: the signed event's digest and schedule version, the
/// event's H, and this node's source chain id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclarationExpect {
    pub h: u64,
    pub source_chain_id: String,
    pub declaration_digest: String,
    pub schedule_version: u64,
}

/// The ceremony contract's `ceremony` singleton (`get_table_rows` rows) must show a FINALIZED declaration of exactly
/// this ceremony before the admission lock starts: same H, same source chain, same schedule version, and the digest the
/// signed event names (which binds the frozen roster and the contract account). The lock refuses every transaction,
/// the remaining declaration votes included, and the voters only pause their producers once the declaration has its
/// quorum. A finalized row for another roster or digest is refused like an unfinalized one. None = all good.
pub fn declaration_problem(rows: &[Value], want: &DeclarationExpect) -> Option<String> {
    let Some(row) = rows.first() else {
        return Some(
            "no ceremony row: the declaration was never initialized on the ceremony contract"
                .into(),
        );
    };
    let h = want.h;
    match row.get("h").and_then(abi_u64) {
        Some(x) if x == h => {}
        Some(x) => {
            return Some(format!(
                "the ceremony row is for H = {x}, not this event's H = {h}"
            ))
        }
        None => return Some(format!("the ceremony row has no readable h: {row}")),
    }
    let text = |k: &str| row.get(k).and_then(|v| v.as_str()).map(str::to_lowercase);
    if text("source_chain_id").as_deref() != Some(want.source_chain_id.to_lowercase().as_str()) {
        return Some(format!(
            "the ceremony row's source_chain_id {:?} is not this chain ({})",
            text("source_chain_id"),
            want.source_chain_id
        ));
    }
    match row.get("schedule_version").and_then(abi_u64) {
        Some(v) if v == want.schedule_version => {}
        other => {
            return Some(format!(
                "the ceremony row's schedule_version {other:?} is not the signed event's {}",
                want.schedule_version
            ))
        }
    }
    if text("declaration_digest").as_deref()
        != Some(want.declaration_digest.to_lowercase().as_str())
    {
        return Some(format!(
            "the ceremony row's declaration_digest {:?} is not the signed event's {} (another roster, H, chain or \
             contract account)",
            text("declaration_digest"),
            want.declaration_digest
        ));
    }
    match row.get("finalized").and_then(abi_bool) {
        Some(true) => None,
        Some(false) => Some(format!(
            "the declaration for H = {h} is not finalized (no 2/3+1 quorum of declaration votes yet)"
        )),
        None => Some(format!("the ceremony row has no readable finalized flag: {row}")),
    }
}

// ------------------------------------------------------------------------------------------------ schedule pin --

fn push_varuint32(mut v: u32, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// The published schedule hash, exactly as upstream's `pack_schedule_hash` (pulsevm_database `source_schedule.rs`)
/// computes it: sha256 of Leap's `fc::raw::pack` of a `producer_authority_schedule` made of single-key, weight-one
/// producers: the version (u32 little endian), the member count (varuint32), then per producer, in schedule order,
/// the name (u64 little endian), the authority variant tag 0 (`block_signing_authority_v0`), the threshold 1 (u32
/// little endian), the key count 1 (varuint32), the key type tag 0 (K1), the 33-byte compressed key and the weight 1
/// (u16 little endian). The value `xpr_snapshot_schedule <snapshot>` prints as `schedule sha256 (publish this and pin
/// it in the migration genesis): <hex>`, `xpr_import_check --schedule-sha256` requires and the migration genesis pins
/// as `migration_schedule_sha256`.
pub fn pack_schedule_hash(version: u32, members: &[(u64, [u8; 33])]) -> [u8; 32] {
    use sha2::Digest;
    let mut packed = Vec::with_capacity(8 + members.len() * 48);
    packed.extend_from_slice(&version.to_le_bytes());
    // Bounded by MAX_COMMITTEE_SIZE in every caller; a count that does not fit is clamped, never wrapped.
    push_varuint32(
        u32::try_from(members.len()).unwrap_or(u32::MAX),
        &mut packed,
    );
    for (producer, key) in members {
        packed.extend_from_slice(&producer.to_le_bytes());
        packed.push(0);
        packed.extend_from_slice(&1u32.to_le_bytes());
        push_varuint32(1, &mut packed);
        packed.push(0);
        packed.extend_from_slice(key);
        packed.extend_from_slice(&1u16.to_le_bytes());
    }
    sha2::Sha256::digest(&packed).into()
}

/// The single K1 block-signing key of one schedule entry, accepting exactly the shapes that denote a v0 block-signing
/// authority in `get_producer_schedule` and `get_block_header_state`: `"authority": [0 | 1 | "block_signing_authority_v0",
/// {"threshold": 1, "keys": [{"key": .., "weight": 1}]}]` (0 and 1 as the upstream voter accepts them). Refused: the pre-2.0 `block_signing_key` form (an entry without
/// `authority`: no Leap 5 node prints it, and accepting it would let a schedule the published hash was never computed
/// over pass as one), any other variant tag or array shape, a threshold, weight or key count other than one, and any
/// field the authority object or a key entry does not have in that form. Upstream's converter and the published
/// schedule hash cover only that form.
pub fn schedule_entry_key(entry: &Value, name: &str) -> Result<String, String> {
    let Some(auth) = entry.get("authority").filter(|a| !a.is_null()) else {
        return Err(format!(
            "schedule entry {name} has no `authority` (block_signing_authority_v0): the legacy block_signing_key form \
             is not accepted"
        ));
    };
    let unsupported = || {
        format!(
            "scheduled producer {name} is not a block_signing_authority_v0 with a single K1 key, threshold 1 and \
             weight 1 (the published schedule hash covers only that form): {auth}"
        )
    };
    let [tag, inner] = auth.as_array().map(Vec::as_slice).unwrap_or_default() else {
        return Err(unsupported());
    };
    // The forms that denote the one v0 block-signing authority: the numeric tags 0 and 1 the upstream voter and
    // `migration_attach` accept (their comment: Leap 4 prints 0, Leap 5 prints 1) and the ABI type name. All hash the
    // same (`pack_schedule_hash` packs tag 0). Confirm the real form with one curl before a run (docs).
    let v0 = matches!(tag.as_u64(), Some(0) | Some(1))
        || tag.as_str() == Some("block_signing_authority_v0");
    let only = |v: &Value, fields: &[&str]| {
        v.as_object()
            .is_some_and(|o| o.keys().all(|k| fields.contains(&k.as_str())))
    };
    let keys = inner["keys"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    match keys {
        [k] if v0
            && only(inner, &["threshold", "keys"])
            && only(k, &["key", "weight"])
            && inner["threshold"].as_u64() == Some(1)
            && k["weight"].as_u64() == Some(1) =>
        {
            k["key"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(unsupported)
        }
        _ => Err(unsupported()),
    }
}

/// One active schedule as the published hash covers it: its version and its producers in schedule order, each with
/// its single K1 block-signing key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedSchedule {
    pub version: u32,
    pub producers: Vec<(String, [u8; 33])>,
}

impl PinnedSchedule {
    /// The schedule from a `get_producer_schedule` answer's `active` (or a header state's `active_schedule`): the
    /// Leap 5 shape only (`authority = [<tag>, {threshold, keys: [{key, weight}]}]`; see [`schedule_entry_key`]).
    /// Refused, as upstream's converter refuses them: anything but exactly one K1 key of weight 1 with threshold 1, a
    /// version that is not a u32, a duplicate producer, an empty or oversized schedule.
    pub fn from_active(active: &Value) -> Result<Self, String> {
        let version = active["version"]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| {
                format!(
                    "the active schedule has no u32 version: {}",
                    active["version"]
                )
            })?;
        let list = active["producers"]
            .as_array()
            .ok_or("the active schedule has no producers list")?;
        if list.is_empty() || list.len() > MAX_COMMITTEE_SIZE {
            return Err(format!(
                "the active schedule has {} producers (1..={MAX_COMMITTEE_SIZE} supported)",
                list.len()
            ));
        }
        let mut producers: Vec<(String, [u8; 33])> = Vec::with_capacity(list.len());
        for p in list {
            let name = p["producer_name"]
                .as_str()
                .ok_or("a schedule entry has no producer_name")?;
            let key = schedule_entry_key(p, name)?;
            crate::upstream::name_to_u64(name)?;
            if producers.iter().any(|(n, _)| n == name) {
                return Err(format!("the active schedule names {name} twice"));
            }
            producers.push((name.to_string(), crate::keys::parse_public_k1(&key)?));
        }
        Ok(PinnedSchedule { version, producers })
    }

    /// [`pack_schedule_hash`] of this schedule, as 64 lowercase hex.
    pub fn sha256_hex(&self) -> Result<String, String> {
        let members = self
            .producers
            .iter()
            .map(|(n, k)| crate::upstream::name_to_u64(n).map(|v| (v, *k)))
            .collect::<Result<Vec<_>, String>>()?;
        Ok(hex::encode(pack_schedule_hash(self.version, &members)))
    }
}

/// Why the source's live schedule (a `get_producer_schedule` answer) is not the published one this ceremony pinned
/// (None = it is): the active schedule must hash to `pin`, carry the signed event's `schedule_version` when given, and
/// no schedule change may be pending or proposed (a pending schedule at H makes upstream's converter refuse the
/// snapshot; a proposed one would change the committee before or after H).
pub fn schedule_pin_problem(
    live: &Value,
    pin: &str,
    schedule_version: Option<u64>,
) -> Option<String> {
    let active = match PinnedSchedule::from_active(&live["active"]) {
        Ok(a) => a,
        Err(e) => return Some(format!("the live active schedule cannot be hashed: {e}")),
    };
    let actual = match active.sha256_hex() {
        Ok(h) => h,
        Err(e) => return Some(e),
    };
    if !actual.eq_ignore_ascii_case(pin) {
        return Some(format!(
            "the live active schedule (v{}, {} producers) hashes to {actual}, not the published {pin} the signed event \
             pins: the schedule changed since it was published",
            active.version,
            active.producers.len()
        ));
    }
    if let Some(v) = schedule_version {
        if u64::from(active.version) != v {
            return Some(format!(
                "the live active schedule is v{}, not the signed event's schedule_version {v}",
                active.version
            ));
        }
    }
    for k in ["pending", "proposed"] {
        let staged = &live[k];
        if !staged.is_null()
            && staged["producers"]
                .as_array()
                .is_some_and(|l| !l.is_empty())
        {
            return Some(format!(
                "a {k} schedule change is staged on the source (v{}): the snapshot of H would carry it and the \
                 published pin would no longer hold",
                staged["version"]
            ));
        }
    }
    None
}

/// 64 lowercase hex characters, or None.
pub fn hex64(s: &str) -> Option<String> {
    let s = s.trim();
    (s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())).then(|| s.to_lowercase())
}

/// A MetalGo blockchain id as the voter and the upstream tools bind it: 64 hex characters. Accepts what the voter's
/// `parse_chain_id` accepts: 64 hex, base58 of the 32 raw bytes, or CB58 (base58 of the 32 bytes plus the last four
/// bytes of their sha256, the form `create_chain_cmd` prints).
pub fn platform_id_hex(id: &str) -> Result<String, String> {
    if let Some(h) = hex64(id) {
        return Ok(h);
    }
    let raw = bs58::decode(id.trim())
        .into_vec()
        .map_err(|e| format!("blockchain id {id:?} is neither hex nor base58: {e}"))?;
    match raw.len() {
        32 => Ok(hex::encode(raw)),
        36 => {
            use sha2::Digest;
            let sum = sha2::Sha256::digest(&raw[..32]);
            if raw[32..] != sum[28..] {
                return Err(format!("blockchain id {id:?}: CB58 checksum mismatch"));
            }
            Ok(hex::encode(&raw[..32]))
        }
        n => Err(format!(
            "blockchain id {id:?} decodes to {n} bytes, want 32 (or 36 with the CB58 checksum)"
        )),
    }
}

/// What this node writes into its voter's config: the checkpoint sha256 of ITS OWN conversion and the migration
/// genesis IT built. Never taken from a coordinator or a peer (the voter refuses to adopt a coordinator's checkpoint for
/// the same reason: a signer must attest only a state it derived).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoterFeed {
    pub checkpoint_sha256: String,
    pub migration_genesis: PathBuf,
}

impl VoterFeed {
    pub fn to_json(&self) -> Value {
        json!({"checkpoint_sha256": self.checkpoint_sha256,
            "migration_genesis": self.migration_genesis.display().to_string()})
    }

    fn fields(&self) -> Vec<(&'static str, String)> {
        vec![
            ("checkpoint_sha256", self.checkpoint_sha256.clone()),
            (
                "migration_genesis",
                self.migration_genesis.display().to_string(),
            ),
        ]
    }
}

fn read_json_object(path: &Path, what: &str) -> Result<serde_json::Map<String, Value>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("read {what} {}: {e}", path.display()))?;
    match serde_json::from_str::<Value>(&text)
        .map_err(|e| format!("{what} {} is not JSON: {e}", path.display()))?
    {
        Value::Object(m) => Ok(m),
        _ => Err(format!("{what} {} is not a JSON object", path.display())),
    }
}

/// Does the voter config's `confirmation` object already carry every one of `fields`?
pub fn voter_fields_hold(path: &Path, fields: &[(&str, String)]) -> Result<bool, String> {
    let cfg = read_json_object(path, "voter config")?;
    let c = cfg.get("confirmation");
    Ok(fields
        .iter()
        .all(|(k, v)| c.and_then(|c| c.get(*k)).and_then(|x| x.as_str()) == Some(v.as_str())))
}

/// Write `fields` into the voter's JSON config under `confirmation`, keeping every other field and the file's
/// permissions; written to a temporary file next to it and renamed over it. Ok(true) = the file changed, Ok(false) = it
/// already held exactly these values (nothing written).
pub fn write_voter_fields(path: &Path, fields: &[(&str, String)]) -> Result<bool, String> {
    if voter_fields_hold(path, fields)? {
        return Ok(false);
    }
    let mut cfg = read_json_object(path, "voter config")?;
    let conf = cfg
        .entry("confirmation")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| {
            format!(
                "voter config {}: `confirmation` is not an object",
                path.display()
            )
        })?;
    for (k, v) in fields {
        conf.insert((*k).into(), json!(v));
    }
    let text = serde_json::to_string_pretty(&Value::Object(cfg)).expect("json") + "\n";
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".pulse-cutover.tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text.as_bytes()).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    // Keep owner and group (a root agent must not leave a root-owned file a non-root voter cannot read), then the mode.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (uid, gid) = (meta.uid(), meta.gid());
        let kept = std::os::unix::fs::chown(&tmp, Some(uid), Some(gid));
        let now = std::fs::metadata(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        if now.uid() != uid || now.gid() != gid {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "cannot keep the voter config's owner {uid}:{gid} on the rewritten file ({kept:?}): run the agent as \
                 root or as that owner, or the voter cannot read its config"
            ));
        }
    }
    std::fs::set_permissions(&tmp, meta.permissions())
        .map_err(|e| format!("chmod {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .map_err(|e| format!("rename {} over {}: {e}", tmp.display(), path.display()))?;
    Ok(true)
}

/// Does the voter config already carry `feed` (`confirmation.checkpoint_sha256` and `confirmation.migration_genesis`)?
pub fn voter_config_holds(path: &Path, feed: &VoterFeed) -> Result<bool, String> {
    voter_fields_hold(path, &feed.fields())
}

/// Write `feed` into the voter's JSON config (`confirmation.checkpoint_sha256`, `confirmation.migration_genesis`).
pub fn write_voter_config(path: &Path, feed: &VoterFeed) -> Result<bool, String> {
    if hex64(&feed.checkpoint_sha256).is_none() {
        return Err(format!(
            "refusing to feed the voter a checkpoint sha256 that is not 64 hex characters ({:?})",
            feed.checkpoint_sha256
        ));
    }
    write_voter_fields(path, &feed.fields())
}

/// Write this node's own blockchain id (64 hex) into the voter config as `confirmation.platform_chain_id`.
pub fn write_voter_platform(path: &Path, platform_hex: &str) -> Result<bool, String> {
    let h = hex64(platform_hex).ok_or(format!(
        "refusing to feed the voter a platform chain id that is not 64 hex characters ({platform_hex:?})"
    ))?;
    write_voter_fields(path, &[("platform_chain_id", h)])
}

// ------------------------------------------------------------------------------------------------ header capture --

/// `block-<n>.json` (Leap `get_block`) in the capture directory.
pub fn block_path(dir: &Path, n: u64) -> PathBuf {
    dir.join(format!("block-{n}.json"))
}

/// `block-<n>.state.json` (Leap `get_block_header_state`) in the capture directory.
pub fn state_path(dir: &Path, n: u64) -> PathBuf {
    dir.join(format!("block-{n}.state.json"))
}

/// The block number an Antelope block id carries in its first four bytes (big endian).
pub fn block_num_of_id(id: &str) -> Option<u64> {
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(&id[..8], 16).ok()
}

/// Where the capture reads blocks and header states (nodeos `/v1/chain`). A trait so tests can script a chain.
pub trait PairSource {
    /// (head, LIB).
    fn head_lib(&self) -> Result<(u64, u64), String>;
    fn block(&self, n: u64) -> Result<Value, String>;
    fn header_state(&self, n: u64) -> Result<Value, String>;
    /// The local producer reports paused (`/v1/producer/paused`). Err when not configured or unreachable.
    fn producer_paused(&self) -> Result<bool, String> {
        Err("no producer API configured".into())
    }
}

/// [`PairSource`] over a nodeos HTTP API. `host_header`: Leap validates the Host header against its listening address,
/// so a port-mapped node may need its in-container value (e.g. `0.0.0.0:8888`).
pub struct HttpPairSource {
    base: String,
    host_header: Option<String>,
    producer_api: Option<String>,
    agent: ureq::Agent,
}

impl HttpPairSource {
    pub fn new(base: &str, host_header: Option<String>) -> Self {
        HttpPairSource {
            base: base.trim_end_matches('/').to_string(),
            host_header,
            producer_api: None,
            agent: ureq::AgentBuilder::new()
                .timeout_connect(std::time::Duration::from_secs(5))
                .timeout(std::time::Duration::from_secs(15))
                .build(),
        }
    }

    /// Also read the local producer's paused state from this producer API base.
    pub fn with_producer_api(mut self, base: &str) -> Self {
        self.producer_api = Some(base.trim_end_matches('/').to_string());
        self
    }

    fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        self.post_to(&self.base, path, body)
    }

    fn post_to(&self, base: &str, path: &str, body: Value) -> Result<Value, String> {
        let url = format!("{base}{path}");
        let mut req = self.agent.post(&url);
        if let Some(h) = &self.host_header {
            req = req.set("Host", h);
        }
        match req.send_json(body) {
            Ok(r) => r
                .into_json::<Value>()
                .map_err(|e| format!("{url}: bad json: {e}")),
            Err(ureq::Error::Status(code, r)) => {
                let text = r.into_string().unwrap_or_default();
                Err(format!("{url}: HTTP {code}: {text}"))
            }
            Err(e) => Err(format!("{url}: {e}")),
        }
    }
}

impl PairSource for HttpPairSource {
    fn head_lib(&self) -> Result<(u64, u64), String> {
        let v = self.post("/v1/chain/get_info", json!({}))?;
        let n = |k: &str| {
            v.get(k)
                .and_then(abi_u64)
                .ok_or(format!("get_info has no {k}: {v}"))
        };
        Ok((n("head_block_num")?, n("last_irreversible_block_num")?))
    }
    fn block(&self, n: u64) -> Result<Value, String> {
        self.post(
            "/v1/chain/get_block",
            json!({"block_num_or_id": n.to_string()}),
        )
    }
    fn header_state(&self, n: u64) -> Result<Value, String> {
        self.post(
            "/v1/chain/get_block_header_state",
            json!({"block_num_or_id": n.to_string()}),
        )
    }
    fn producer_paused(&self) -> Result<bool, String> {
        let base = self
            .producer_api
            .as_deref()
            .ok_or("no producer API configured")?;
        let v = self.post_to(base, "/v1/producer/paused", json!({}))?;
        v.as_bool()
            .ok_or_else(|| format!("/v1/producer/paused answered {v}"))
    }
}

fn read_json(path: &Path) -> Option<Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
}

/// The id of a block JSON, checked against the height it must be.
fn block_id_at(b: &Value, n: u64, what: &str) -> Result<String, String> {
    let id = b
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or(format!("{what} {n} has no id"))?;
    match block_num_of_id(id) {
        Some(x) if x == n => Ok(id.to_lowercase()),
        Some(x) => Err(format!("{what} {n} has the id of block {x} ({id})")),
        None => Err(format!("{what} {n} has a malformed id {id:?}")),
    }
}

/// A block carries no transaction: an empty `transactions` list AND a `transaction_mroot` of exactly 64 zero hex digits
/// (the upstream voter requires the same), both present (Leap's `get_block` always prints both). Fails closed: an answer
/// missing either, or with a root of another length, cannot prove the block empty.
pub fn block_is_empty(b: &Value) -> bool {
    let no_list = b
        .get("transactions")
        .and_then(|t| t.as_array())
        .is_some_and(|a| a.is_empty());
    let zero_root = b
        .get("transaction_mroot")
        .and_then(|v| v.as_str())
        .is_some_and(|r| r.len() == 64 && r.bytes().all(|c| c == b'0'));
    no_list && zero_root
}

/// One stored pair at `n`: (block id, previous id). Err = missing, unreadable or inconsistent.
fn stored_pair(dir: &Path, n: u64) -> Result<(String, String), String> {
    let b = read_json(&block_path(dir, n)).ok_or(format!("block {n} not captured"))?;
    let s = read_json(&state_path(dir, n)).ok_or(format!("header state {n} not captured"))?;
    let id = block_id_at(&b, n, "block")?;
    let sid = block_id_at(&s, n, "header state")?;
    if sid != id {
        return Err(format!(
            "header state {n} is for block {sid}, not the captured block {id}"
        ));
    }
    let prev = b
        .get("previous")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_lowercase();
    Ok((id, prev))
}

fn write_atomic(path: &Path, v: &Value) -> Result<(), String> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, serde_json::to_string(v).expect("json"))
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))
}

/// What one capture pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureTick {
    pub head: u64,
    pub lib: u64,
    /// Pairs H..=`through` are captured and hash-linked (None: not even H yet).
    pub through: Option<u64>,
    /// Every pair H..=P is captured.
    pub done: bool,
    /// Pairs fetched (and written) in this pass.
    pub fetched: u64,
    /// When done: the captured id of block P, after every captured block was reconciled with the chain this pass.
    /// The capture is complete once this stays the same for some polls with the producer paused (`halt-capture`).
    pub p_block_id: Option<String>,
}

/// One capture pass over H..=min(head, P), resumable: pairs already captured and linked are kept; a missing pair is
/// fetched (block, then its header state, which nodeos serves only while the block is reversible) and written
/// atomically. A fetched block that does not link to the captured block before it (a micro-fork replaced it) drops that
/// earlier pair, which the next pass fetches again. Err = the capture is lost: a missing pair whose block is already
/// irreversible (its header state can no longer be served), or an inconsistent answer for an irreversible block. A
/// transient error ends the pass without failing (the caller retries).
pub fn capture_tick(
    src: &dyn PairSource,
    dir: &Path,
    h: u64,
    p: u64,
) -> Result<CaptureTick, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let (head, lib) = src.head_lib()?;
    let mut through: Option<u64> = None;
    let mut fetched = 0u64;
    let mut prev_id: Option<String> = None;
    let top = head.min(p);
    let mut n = h;
    while n <= top {
        if let Ok((id, prev)) = stored_pair(dir, n) {
            if prev_id.as_ref().is_none_or(|p| *p == prev) {
                prev_id = Some(id);
                through = Some(n);
                n += 1;
                continue;
            }
        }
        let lost = |e: String| -> Result<CaptureTick, String> {
            if lib >= n && !crate::machine::transient_rpc_error(&e) {
                Err(format!(
                    "capture lost to finality: block {n} is irreversible (LIB {lib}) and its pair could not be \
                     captured ({e}); the upstream gate needs every pair H..P captured while reversible"
                ))
            } else {
                Ok(CaptureTick {
                    head,
                    lib,
                    through,
                    done: false,
                    fetched,
                    p_block_id: None,
                })
            }
        };
        let b = match src.block(n) {
            Ok(b) => b,
            Err(e) => return lost(e),
        };
        let s = match src.header_state(n) {
            Ok(s) => s,
            Err(e) => return lost(e),
        };
        let id = match block_id_at(&b, n, "block") {
            Ok(id) => id,
            Err(e) => return lost(e),
        };
        match block_id_at(&s, n, "header state") {
            Ok(sid) if sid == id => {}
            Ok(sid) => return lost(format!("header state {n} is for {sid}, the block is {id}")),
            Err(e) => return lost(e),
        }
        let prev = b
            .get("previous")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_lowercase();
        if let Some(want) = &prev_id {
            if *want != prev {
                // The captured block n-1 is not this block's parent: drop it, fetch it again next pass.
                let _ = std::fs::remove_file(block_path(dir, n - 1));
                let _ = std::fs::remove_file(state_path(dir, n - 1));
                return Ok(CaptureTick {
                    head,
                    lib,
                    through: (n - 1 > h).then(|| n - 2),
                    done: false,
                    fetched,
                    p_block_id: None,
                });
            }
        }
        write_atomic(&block_path(dir, n), &b)?;
        write_atomic(&state_path(dir, n), &s)?;
        fetched += 1;
        prev_id = Some(id);
        through = Some(n);
        n += 1;
    }
    let mut done = through == Some(p);
    // Reconcile every captured block with the chain, at or below LIB too (a micro-fork that crossed LIB between two
    // polls must not pass as settled): a replaced pair and everything after it is dropped and fetched again while its
    // header state is still served; a replaced block that is already irreversible loses the capture.
    if done {
        for n in h..=p {
            let id = match src.block(n).and_then(|b| block_id_at(&b, n, "block")) {
                Ok(id) => id,
                Err(_) => {
                    done = false; // cannot confirm this pass
                    break;
                }
            };
            let stored = stored_pair(dir, n).ok().map(|(id, _)| id);
            if Some(&id) != stored.as_ref() {
                for m in n..=p {
                    let _ = std::fs::remove_file(block_path(dir, m));
                    let _ = std::fs::remove_file(state_path(dir, m));
                }
                if lib >= n {
                    return Err(format!(
                        "capture lost to finality: block {n} was replaced on the chain (now {id}) and is irreversible \
                         (LIB {lib}): its header state can no longer be captured"
                    ));
                }
                through = (n > h).then(|| n - 1);
                done = false;
                break;
            }
        }
    }
    let p_block_id = if done {
        stored_pair(dir, p).ok().map(|(id, _)| id)
    } else {
        None
    };
    Ok(CaptureTick {
        head,
        lib,
        through,
        done,
        fetched,
        p_block_id,
    })
}

/// When `halt-capture` is complete: every pair H..P captured, linked and reconciled with the chain ([`capture_tick`]
/// `done`), the local producer reports paused, and block P's id has stayed the same for `needed` consecutive polls.
/// "P irreversible" cannot be the criterion: once every producer pauses at P, LIB stops short of P.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaptureWatch {
    stable: u32,
    last_p: Option<String>,
}

impl CaptureWatch {
    /// Feed one pass; true once complete.
    pub fn observe(
        &mut self,
        tick: &CaptureTick,
        paused: Result<bool, String>,
        needed: u32,
    ) -> bool {
        match (&tick.p_block_id, paused) {
            (Some(id), Ok(true)) if tick.done => {
                if self.last_p.as_ref() == Some(id) {
                    self.stable += 1;
                } else {
                    self.stable = 1;
                    self.last_p = Some(id.clone());
                }
            }
            _ => {
                self.stable = 0;
                self.last_p = None;
            }
        }
        self.stable >= needed
    }
}

/// The `halt-capture` loop: [`capture_tick`] passes until [`CaptureWatch`] says the capture is complete, then the
/// completeness check. A pass that fetched pairs and is not done yet is followed AT ONCE by another one (catch-up: the
/// head may have moved while it ran); otherwise the loop sleeps `poll_ms`. On a chain whose LIB trails the head by one
/// block (a single producer), each header state is served for about one block interval (500 ms), so `poll_ms` must
/// stay well under it (`halt_ceremony.capture_poll_ms`, default 100). `give_up` is asked before every sleep (Some(why)
/// ends the loop with that error); `progress` sees every pass.
#[allow(clippy::too_many_arguments)]
pub fn run_capture(
    src: &dyn PairSource,
    dir: &Path,
    h: u64,
    p: u64,
    poll_ms: u64,
    stable_polls: u32,
    sleep: &mut dyn FnMut(u64),
    give_up: &mut dyn FnMut() -> Option<String>,
    progress: &mut dyn FnMut(Result<&CaptureTick, &str>),
) -> Result<CaptureReport, String> {
    let mut watch = CaptureWatch::default();
    loop {
        let mut again = false;
        match capture_tick(src, dir, h, p) {
            Ok(t) => {
                progress(Ok(&t));
                if watch.observe(&t, src.producer_paused(), stable_polls) {
                    return check_capture(dir, h, p);
                }
                again = t.fetched > 0 && !t.done;
            }
            Err(e) if e.starts_with("capture lost") => return Err(e),
            Err(e) => progress(Err(&e)),
        }
        if let Some(why) = give_up() {
            return Err(why);
        }
        if !again {
            sleep(poll_ms);
        }
    }
}

/// A complete capture of H..=P.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureReport {
    pub h: u64,
    pub p: u64,
    pub h_block_id: String,
    pub p_block_id: String,
    pub pairs: u64,
}

/// The completeness check: every pair H..=P present, each header state for its own block, every block from H+1 on
/// linked to the one before it and empty. Err names the first problem.
pub fn check_capture(dir: &Path, h: u64, p: u64) -> Result<CaptureReport, String> {
    if p <= h {
        return Err(format!("stop height P = {p} is not past H = {h}"));
    }
    let mut prev_id = String::new();
    let mut h_id = String::new();
    for n in h..=p {
        let (id, prev) = stored_pair(dir, n)?;
        if n == h {
            h_id = id.clone();
        } else {
            if prev != prev_id {
                return Err(format!(
                    "block {n} does not link to the captured block {}: previous is {prev}, captured {prev_id}",
                    n - 1
                ));
            }
            let b = read_json(&block_path(dir, n)).unwrap_or_default();
            if !block_is_empty(&b) {
                return Err(format!(
                    "block {n} (in H+1..P) carries transactions: the upstream gate refuses this window"
                ));
            }
        }
        prev_id = id;
    }
    Ok(CaptureReport {
        h,
        p,
        h_block_id: h_id,
        p_block_id: prev_id,
        pairs: p - h + 1,
    })
}

/// Every placeholder the agent fills in for `manifest_cmds`.
pub const MANIFEST_PLACEHOLDERS: &[&str] = &[
    "checkpoint_manifest",
    "checkpoint",
    "manifest_out",
    "genesis",
    "chain_config",
    "block_h",
    "halt_state",
    "post_pairs",
    "confirmation",
    "fragment",
    "declaration",
    "sidecar",
    "h",
    "p",
    "decl_from",
    "decl_to",
    "singleton_block",
    "max_declaration_lag",
    "max_confirmation_lag",
    "schedule_version",
    "source_rpc",
    "contract",
    "blockchain_id",
    "platform_chain_id",
    "capture_dir",
];

/// The `{name}` placeholders a template uses (names of lowercase letters and `_`), in order.
pub fn template_placeholders(t: &str) -> Vec<String> {
    let re = regex::Regex::new(r"\{([a-z_]+)\}").expect("static regex");
    re.captures_iter(t).map(|c| c[1].to_string()).collect()
}

/// POSIX shell quoting for a path inside a command template.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// `--post-block <block-n.json> --post-state <block-n.state.json>` for every n in H+1..=P, in order (the upstream
/// attach tool's arguments for the post-H window).
pub fn post_pair_args(dir: &Path, h: u64, p: u64) -> String {
    ((h + 1)..=p)
        .map(|n| {
            format!(
                "--post-block {} --post-state {}",
                shell_quote(&block_path(dir, n).display().to_string()),
                shell_quote(&state_path(dir, n).display().to_string())
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// --------------------------------------------------------------------------------------------------- confirmations --

/// One candidate confirmation file: its name, and its JSON or why it could not be read yet.
pub type DropFile = (String, Result<Value, String>);

/// Where the collected confirmations come from. Only [`ConfirmationSource::FileDrop`] exists: single-signature
/// confirmation files (what each producer's voter writes to its `confirmation.out_file`) dropped into one directory, or
/// one already merged file. The drop convention: write under a temporary name, then rename to `<producer>.json` (a
/// rename is atomic; a file still being written under its final name is read as unreadable and retried). Names that
/// start with `.` or do not end in `.json` are never read. EXTENSION POINT, NOT IMPLEMENTED: a network coordinator (the
/// voter's `coordinator_url` endpoints `/cutover/params` and `/cutover/confirmations`) would be another variant here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmationSource {
    FileDrop(PathBuf),
}

impl ConfirmationSource {
    /// Every candidate file, in file-name order, with its parsed JSON or why it could not be read (unreadable, not JSON
    /// yet). Err only when the drop location itself cannot be listed.
    pub fn read(&self) -> Result<Vec<DropFile>, String> {
        self.read_all().map(|(files, _)| files)
    }

    /// [`read`](Self::read), plus the names in the drop that are never read (they start with `.` or do not end in
    /// `.json`: temporary names of the drop convention, or stray files), for reporting.
    pub fn read_all(&self) -> Result<(Vec<DropFile>, Vec<String>), String> {
        match self {
            ConfirmationSource::FileDrop(path) => {
                let mut skipped = vec![];
                let mut files: Vec<PathBuf> = if path.is_dir() {
                    let mut v = vec![];
                    for p in std::fs::read_dir(path)
                        .map_err(|e| format!("read {}: {e}", path.display()))?
                        .filter_map(|e| e.ok().map(|e| e.path()))
                    {
                        let dot = p
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with('.'));
                        if p.extension().is_some_and(|x| x == "json") && !dot && p.is_file() {
                            v.push(p);
                        } else {
                            skipped.push(p.display().to_string());
                        }
                    }
                    v
                } else if path.is_file() {
                    vec![path.clone()]
                } else {
                    vec![]
                };
                files.sort();
                skipped.sort();
                let files = files
                    .into_iter()
                    .map(|f| {
                        let doc = std::fs::read_to_string(&f)
                            .map_err(|e| format!("unreadable: {e}"))
                            .and_then(|t| {
                                serde_json::from_str::<Value>(&t)
                                    .map_err(|e| format!("not (yet) valid JSON: {e}"))
                            });
                        (f.display().to_string(), doc)
                    })
                    .collect();
                Ok((files, skipped))
            }
        }
    }
}

/// `signed x 3 > total x 2`, integer math: strictly more than two thirds (15 of 21), as the upstream tally counts.
pub fn quorum_met(signed: usize, total: usize) -> bool {
    total > 0 && signed * 3 > total * 2
}

/// The smallest quorum for a committee of `total`.
pub fn quorum_needed(total: usize) -> usize {
    total * 2 / 3 + 1
}

/// What every counted confirmation must bind, from this node's own ceremony (never from the files themselves). The
/// state machine sets every field; the standalone `halt-confirmations` command may leave some unknown and says which.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfirmationExpect {
    pub halt_height: Option<u64>,
    pub pause_height: Option<u64>,
    pub halt_block_id: Option<String>,
    pub pause_block_id: Option<String>,
    pub checkpoint_sha256: Option<String>,
    pub declaration_digest: Option<String>,
    pub new_chain_id: Option<String>,
    pub platform_chain_id: Option<String>,
}

impl ConfirmationExpect {
    /// The checks this expectation cannot make (fields left unknown).
    pub fn skipped(&self) -> Vec<&'static str> {
        let mut out = vec![];
        for (k, unknown) in [
            ("halt_height", self.halt_height.is_none()),
            ("pause_height", self.pause_height.is_none()),
            ("halt_block_id", self.halt_block_id.is_none()),
            ("pause_block_id", self.pause_block_id.is_none()),
            ("checkpoint_sha256", self.checkpoint_sha256.is_none()),
            ("declaration_digest", self.declaration_digest.is_none()),
            ("new_chain_id", self.new_chain_id.is_none()),
            ("platform_chain_id", self.platform_chain_id.is_none()),
        ] {
            if unknown {
                out.push(k);
            }
        }
        out
    }

    /// How `body` differs from this node's expectations (empty = it confirms this node's ceremony).
    pub fn differences(&self, body: &Value) -> Vec<String> {
        let field = |k: &str| body.get(k).cloned().unwrap_or(Value::Null);
        let mut out = vec![];
        for (k, want) in [
            ("halt_height", self.halt_height),
            ("pause_height", self.pause_height),
        ] {
            if let Some(w) = want {
                if field(k).as_u64() != Some(w) {
                    out.push(format!("{k} {} (this node's is {w})", field(k)));
                }
            }
        }
        for (k, want) in [
            ("halt_block_id", &self.halt_block_id),
            ("pause_block_id", &self.pause_block_id),
            ("checkpoint_sha256", &self.checkpoint_sha256),
            ("declaration_digest", &self.declaration_digest),
            ("new_chain_id", &self.new_chain_id),
            ("platform_chain_id", &self.platform_chain_id),
        ] {
            if let Some(w) = want {
                if !field(k).as_str().is_some_and(|v| v.eq_ignore_ascii_case(w)) {
                    out.push(format!("{k} {} (this node's own is {w})", field(k)));
                }
            }
        }
        out
    }
}

/// The upstream confirmation's signing domain (`pulsevm_chain_types` migration.rs `HALT_CONFIRMATION_DOMAIN_V3`).
pub const CONFIRMATION_DOMAIN_V3: &[u8] = b"PULSEVM-XPR-HALT-CONFIRMATION-v3";
/// The only confirmation version upstream signs and verifies (`HaltConfirmation::VERSION`).
pub const CONFIRMATION_VERSION: u64 = 3;

fn hex32(body: &Value, k: &str) -> Result<[u8; 32], String> {
    let s = body[k]
        .as_str()
        .ok_or_else(|| format!("{k} is not a string"))?;
    let v = hex::decode(s).map_err(|e| format!("{k} is not hex: {e}"))?;
    v.try_into().map_err(|_| format!("{k} is not 32 bytes"))
}

/// The confirmation's signing digest, exactly as upstream `HaltConfirmation::digest` computes it: sha256 of the domain
/// `PULSEVM-XPR-HALT-CONFIRMATION-v3` || declaration digest || H (u32 big endian) || P (u32 big endian) || block P id
/// || block H id || checkpoint sha256 || successor id || platform id, the six ids as raw 32 bytes from hex. Any other
/// version is refused, as upstream does. Cross-check on a host: `pulse-cutover halt-confirmations --print-digests`
/// prints this digest per file; the voter's `--print-digest` prints its own (`"role": "confirmation"`, `"digest"`).
pub fn confirmation_digest(body: &Value) -> Result<[u8; 32], String> {
    use sha2::Digest;
    if body["version"].as_u64() != Some(CONFIRMATION_VERSION) {
        return Err(format!(
            "confirmation version {} is not {CONFIRMATION_VERSION}",
            body["version"]
        ));
    }
    let u32_of = |k: &str| -> Result<u32, String> {
        body[k]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| format!("{k} is not a u32"))
    };
    let mut m = Vec::with_capacity(CONFIRMATION_DOMAIN_V3.len() + 32 * 6 + 8);
    m.extend_from_slice(CONFIRMATION_DOMAIN_V3);
    m.extend_from_slice(&hex32(body, "declaration_digest")?);
    m.extend_from_slice(&u32_of("halt_height")?.to_be_bytes());
    m.extend_from_slice(&u32_of("pause_height")?.to_be_bytes());
    for k in [
        "pause_block_id",
        "halt_block_id",
        "checkpoint_sha256",
        "new_chain_id",
        "platform_chain_id",
    ] {
        m.extend_from_slice(&hex32(body, k)?);
    }
    Ok(sha2::Sha256::digest(&m).into())
}

/// The frozen schedule: producer -> compressed signing key.
pub type Roster = std::collections::BTreeMap<String, [u8; 33]>;

/// The active schedule from H's header state (`get_block_header_state` as `halt-capture` stores it): every producer
/// with its single K1 key, in the Leap 5 shape only (`active_schedule.producers[].authority`; see
/// [`schedule_entry_key`]).
pub fn roster_from_header_state(state: &Value) -> Result<Roster, String> {
    let producers = state["active_schedule"]["producers"]
        .as_array()
        .ok_or("the header state has no active_schedule.producers")?;
    let mut out = Roster::new();
    for p in producers {
        let name = p["producer_name"]
            .as_str()
            .ok_or("a schedule entry has no producer_name")?;
        let key = schedule_entry_key(p, name)?;
        out.insert(name.to_string(), crate::keys::parse_public_k1(&key)?);
    }
    if out.is_empty() {
        return Err("the header state's active schedule is empty".into());
    }
    Ok(out)
}

/// Why one signature entry of a confirmation does not count (None = it verifies): the producer must be in the frozen
/// schedule, its claimed key must be that producer's schedule key, and the signature must recover to it over
/// [`confirmation_digest`] of the body.
pub fn signature_problem(body: &Value, sig: &Value, roster: &Roster) -> Option<String> {
    let producer = sig["producer"].as_str().unwrap_or("");
    let Some(want) = roster.get(producer) else {
        return Some(format!("{producer} is not in the frozen schedule"));
    };
    match sig["key"].as_str().map(crate::keys::parse_public_k1) {
        Some(Ok(k)) if k == *want => {}
        Some(Ok(_)) => return Some("the claimed key is not the producer's schedule key".into()),
        Some(Err(e)) => return Some(e),
        None => return Some("no key".into()),
    }
    let digest = match confirmation_digest(body) {
        Ok(d) => d,
        Err(e) => return Some(e),
    };
    let recovered = sig["signature"]
        .as_str()
        .ok_or_else(|| "no signature".to_string())
        .and_then(crate::keys::parse_signature_k1)
        .and_then(|c| crate::keys::recover_k1(&c, &digest));
    match recovered {
        Ok(k) if k == *want => None,
        Ok(_) => Some("the signature recovers to another key".into()),
        Err(e) => Some(e),
    }
}

/// Why the voter's `out_file` does not hold THIS node's own signed confirmation (None = it does): every expectation
/// must be known (nothing is taken from the file), the unsigned body must match all of them, and a signature by
/// `producer` (this node's voter) must verify: the producer is in `roster`, the key is its schedule key and the
/// signature recovers to it over [`confirmation_digest`]. A file from an earlier round, or one without a valid
/// signature of this producer, is refused.
pub fn own_confirmation_problem(
    doc: &Value,
    expect: &ConfirmationExpect,
    producer: &str,
    roster: &Roster,
) -> Option<String> {
    let unknown = expect.skipped();
    if !unknown.is_empty() {
        return Some(format!(
            "this node's expectations are incomplete ({}): cannot check the voter's confirmation",
            unknown.join(", ")
        ));
    }
    let Some(obj) = doc.as_object() else {
        return Some("not a JSON object".into());
    };
    let mut body = obj.clone();
    let sigs = body.remove("signatures");
    let body = Value::Object(body);
    let diff = expect.differences(&body);
    if !diff.is_empty() {
        return Some(format!(
            "it confirms another ceremony than this node's: {}",
            diff.join("; ")
        ));
    }
    if let Err(e) = confirmation_digest(&body) {
        return Some(e);
    }
    let sigs = sigs.and_then(|s| s.as_array().cloned()).unwrap_or_default();
    let mine: Vec<&Value> = sigs
        .iter()
        .filter(|s| s["producer"].as_str() == Some(producer))
        .collect();
    if mine.is_empty() {
        return Some(format!(
            "it carries no signature of this node's producer {producer} ({} signature(s) in all)",
            sigs.len()
        ));
    }
    let problems: Vec<String> = mine
        .iter()
        .filter_map(|s| signature_problem(&body, s, roster))
        .collect();
    if problems.len() == mine.len() {
        return Some(format!(
            "the signature of {producer} does not verify: {}",
            problems.join("; ")
        ));
    }
    None
}

/// The confirmations of this node's ceremony, merged: one body, every distinct signer once.
#[derive(Debug, Clone, PartialEq)]
pub struct MergedConfirmations {
    pub confirmation: Value,
    pub signers: Vec<String>,
    pub total: usize,
    pub quorum: bool,
}

/// One collection pass over the drop: the matching group (possibly short of the quorum), what was ignored and why, and
/// what could not be read yet.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Collected {
    pub merged: Option<MergedConfirmations>,
    /// `{file, reason, ...}` for every file or signature not counted: malformed, another ceremony (with the
    /// differences), a duplicate producer or key (the first one counts), another body that also passes the checks.
    pub ignored: Vec<Value>,
    /// Files that could not be read or parsed (a write in progress): retried on the next pass.
    pub pending: Vec<(String, String)>,
}

impl Collected {
    pub fn summary(&self, total: usize) -> Value {
        let signed = self.merged.as_ref().map(|m| m.signers.len()).unwrap_or(0);
        json!({"signed": signed, "total": total, "needed": quorum_needed(total),
            "quorum": self.merged.as_ref().is_some_and(|m| m.quorum),
            "signers": self.merged.as_ref().map(|m| m.signers.clone()).unwrap_or_default(),
            "ignored": self.ignored, "pending": self.pending.iter().map(|(f, e)| json!({"file": f, "error": e})).collect::<Vec<_>>()})
    }

    /// Platform chain ids other than `own` that ignored files bind: a host created or joined another chain.
    pub fn other_platform_ids(&self, own: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .ignored
            .iter()
            .filter_map(|i| i["platform_chain_id"].as_str().map(str::to_lowercase))
            .filter(|p| !p.eq_ignore_ascii_case(own))
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

/// Collect the confirmations (each the voter's `HaltConfirmation` JSON with its `signatures`) into the single document
/// the upstream attach tool takes (`--confirmation`). Tolerant: one dissenting or malformed file never vetoes the
/// rest. Files are grouped by their unsigned body; only bodies that match `expect` (this node's own ceremony) count;
/// among those the largest group is used. Within it a producer or key counts once (the first file in name order). The
/// signatures themselves are NOT verified here: the upstream attach and verify tools recover every one of them.
pub fn collect_confirmations(
    files: &[DropFile],
    total: usize,
    expect: &ConfirmationExpect,
    roster: Option<&Roster>,
) -> Collected {
    let mut out = Collected::default();
    let mut groups: Vec<(Value, Vec<(String, Value)>)> = vec![];
    for (name, doc) in files {
        let doc = match doc {
            Ok(d) => d,
            Err(e) => {
                out.pending.push((name.clone(), e.clone()));
                continue;
            }
        };
        let Some(obj) = doc.as_object() else {
            out.ignored
                .push(json!({"file": name, "reason": "malformed: not a JSON object"}));
            continue;
        };
        let list = obj.get("signatures").and_then(|s| s.as_array());
        let well_formed = list.is_some_and(|l| {
            l.iter().all(|s| {
                ["producer", "key", "signature"].iter().all(|k| {
                    s.get(*k)
                        .and_then(|v| v.as_str())
                        .is_some_and(|v| !v.is_empty())
                })
            })
        });
        let Some(list) = list.filter(|_| well_formed) else {
            out.ignored.push(json!({"file": name,
                "reason": "malformed: no signatures list, or an entry without producer, key or signature"}));
            continue;
        };
        let mut body = obj.clone();
        body.remove("signatures");
        let body = Value::Object(body);
        let diff = expect.differences(&body);
        if !diff.is_empty() {
            out.ignored.push(
                json!({"file": name, "reason": "confirms another ceremony than this node's",
                "differences": diff, "platform_chain_id": body["platform_chain_id"],
                "signers": list.iter().filter_map(|s| s["producer"].as_str()).collect::<Vec<_>>()}),
            );
            continue;
        }
        // A signature that does not verify never counts, and so can never displace a valid one at de-duplication.
        let mut good = vec![];
        for sig in list {
            match roster.map(|r| signature_problem(&body, sig, r)) {
                Some(Some(why)) => out.ignored.push(json!({"file": name, "reason": format!(
                    "bad signature from {}: {why}", sig["producer"].as_str().unwrap_or(""))})),
                _ => good.push((name.clone(), sig.clone())),
            }
        }
        if good.is_empty() {
            continue;
        }
        let entries = good.into_iter();
        match groups.iter_mut().find(|(b, _)| *b == body) {
            Some((_, sigs)) => sigs.extend(entries),
            None => groups.push((body, entries.collect())),
        }
    }
    // Deduplicate inside each group: a producer or key counts once, the first one (file-name order) wins.
    let mut deduped: Vec<(Value, Vec<(String, Value)>)> = vec![];
    for (body, sigs) in groups {
        let mut kept: Vec<(String, Value)> = vec![];
        for (file, s) in sigs {
            let (p, k) = (s["producer"].as_str(), s["key"].as_str());
            if let Some((first, _)) = kept
                .iter()
                .find(|(_, x)| x["producer"].as_str() == p || x["key"].as_str() == k)
            {
                out.ignored.push(json!({"file": file, "reason": format!(
                    "duplicate: producer {} (key {}) already counted from {first}", p.unwrap_or(""), k.unwrap_or(""))}));
                continue;
            }
            kept.push((file, s));
        }
        deduped.push((body, kept));
    }
    let best = deduped
        .iter()
        .enumerate()
        .max_by_key(|(i, (_, k))| (k.len(), std::cmp::Reverse(*i)))
        .map(|(i, _)| i);
    for (i, (body, kept)) in deduped.iter().enumerate() {
        if Some(i) == best {
            continue;
        }
        for (file, _) in kept {
            out.ignored.push(json!({"file": file, "reason": "another body that also passes this node's checks (a smaller group)",
                "body": body}));
        }
    }
    if let Some(i) = best {
        let (body, mut kept) = deduped.swap_remove(i);
        kept.sort_by(|a, b| a.1["producer"].as_str().cmp(&b.1["producer"].as_str()));
        let signers: Vec<String> = kept
            .iter()
            .filter_map(|(_, s)| s["producer"].as_str().map(str::to_string))
            .collect();
        let mut confirmation = body;
        confirmation["signatures"] = Value::Array(kept.into_iter().map(|(_, s)| s).collect());
        out.merged = Some(MergedConfirmations {
            quorum: quorum_met(signers.len(), total),
            signers,
            total,
            confirmation,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u64, tag: &str) -> String {
        format!("{n:08x}{}", tag.repeat(56 / tag.len()))
    }

    #[test]
    fn a_block_is_empty_only_when_it_proves_it() {
        let zero = "0".repeat(64);
        assert!(block_is_empty(
            &json!({"transactions": [], "transaction_mroot": zero})
        ));
        assert!(!block_is_empty(
            &json!({"transactions": [{}], "transaction_mroot": zero})
        ));
        assert!(!block_is_empty(
            &json!({"transactions": [], "transaction_mroot": "ab".repeat(32)})
        ));
        // Fail closed: an answer without either field proves nothing.
        assert!(!block_is_empty(&json!({"id": "x"})));
        assert!(!block_is_empty(&json!({"transactions": []})));
        assert!(!block_is_empty(&json!({"transaction_mroot": zero})));
        // The root must be exactly 64 zero hex digits.
        for root in [
            "0".to_string(),
            "0".repeat(63),
            "0".repeat(65),
            String::new(),
        ] {
            assert!(
                !block_is_empty(&json!({"transactions": [], "transaction_mroot": root})),
                "{root:?}"
            );
        }
    }

    #[test]
    fn stop_height_must_sit_past_h_inside_the_window() {
        assert!(check_stop_height(100, 160, 50).is_ok());
        assert!(check_stop_height(100, 100, 1)
            .unwrap_err()
            .contains("must be past H"));
        assert!(check_stop_height(100, 90, 1)
            .unwrap_err()
            .contains("must be past H"));
        assert!(check_stop_height(100, 130, 50)
            .unwrap_err()
            .contains("only 30 blocks"));
        assert!(check_stop_height(100, 100 + MAX_STOP_WINDOW_BLOCKS + 1, 1)
            .unwrap_err()
            .contains("at most 4096"));
        assert!(check_stop_height(100, 100 + MAX_STOP_WINDOW_BLOCKS, 1).is_ok());
        assert!(check_stop_height(0, 10, 1).is_err());
        let top = u64::from(u32::MAX);
        assert!(check_stop_height(top - 10, top, 1).is_ok());
        assert!(check_stop_height(top, top + 1, 1)
            .unwrap_err()
            .contains("u32"));
    }

    #[test]
    fn the_stop_window_must_cover_twice_the_finality_lag_plus_a_turn() {
        // One producer: LIB one block behind the head, no margin: P - H >= 14.
        assert!(stop_window_finality_problem(100, 114, 1, 0).is_none());
        assert!(stop_window_finality_problem(100, 113, 1, 0)
            .unwrap()
            .contains("2 x (1 + 0) + 12 = 14"));
        // Upstream's own test vector: lag 40 needs 92.
        assert!(stop_window_finality_problem(100, 192, 40, 0).is_none());
        assert!(stop_window_finality_problem(100, 191, 40, 0).is_some());
        // The margin is added to the lag: lag 1 + margin 2 needs 18.
        assert!(stop_window_finality_problem(100, 117, 1, 2).is_some());
        assert!(stop_window_finality_problem(100, 118, 1, 2).is_none());
    }

    fn decl() -> DeclarationExpect {
        DeclarationExpect {
            h: 120,
            source_chain_id: "ab".repeat(32),
            declaration_digest: "dd".repeat(32),
            schedule_version: 7,
        }
    }

    fn row(finalized: Value) -> Value {
        json!({"h": 120, "source_chain_id": "AB".repeat(32), "schedule_version": 7,
            "declaration_digest": "dd".repeat(32), "finalized": finalized, "init_time": "1"})
    }

    #[test]
    fn declaration_must_be_finalized_for_exactly_this_ceremony() {
        assert_eq!(declaration_problem(&[row(json!(true))], &decl()), None);
        assert_eq!(declaration_problem(&[row(json!(1))], &decl()), None);
        let mut r = row(json!(1));
        r["h"] = json!("120");
        assert_eq!(
            declaration_problem(&[r], &decl()),
            None,
            "uint64 as a string"
        );
        assert!(declaration_problem(&[row(json!(0))], &decl())
            .unwrap()
            .contains("not finalized"));
        assert!(declaration_problem(&[], &decl())
            .unwrap()
            .contains("never initialized"));
        // A finalized row of another ceremony is refused like an unfinalized one.
        for (k, v, want) in [
            ("h", json!(119), "H = 119"),
            (
                "declaration_digest",
                json!("ee".repeat(32)),
                "declaration_digest",
            ),
            ("source_chain_id", json!("cd".repeat(32)), "source_chain_id"),
            ("schedule_version", json!(8), "schedule_version"),
            ("finalized", Value::Null, "finalized flag"),
        ] {
            let mut r = row(json!(true));
            r[k] = v;
            let e = declaration_problem(&[r], &decl()).unwrap();
            assert!(e.contains(want), "{k}: {e}");
        }
    }

    /// Independently computed (outside this crate, from the packing rules in upstream `source_schedule.rs`): version
    /// 814, alice (02 01..20), bob (03 ab*32), carol.p1 (02 11*32).
    const SCHEDULE_VECTOR: &str =
        "09db9cb2f699019086068f1ee5f378aedc4b12e230dde2d55dd1859a59a893d0";

    fn vector_keys() -> [[u8; 33]; 3] {
        let mut a = [0u8; 33];
        a[0] = 2;
        for (i, b) in a[1..].iter_mut().enumerate() {
            *b = i as u8 + 1;
        }
        let mut b = [0xabu8; 33];
        b[0] = 3;
        let mut c = [0x11u8; 33];
        c[0] = 2;
        [a, b, c]
    }

    #[test]
    fn schedule_hash_matches_an_independent_vector() {
        let [a, b, c] = vector_keys();
        assert_eq!(
            crate::upstream::name_to_u64("alice").unwrap(),
            0x345c850000000000
        );
        assert_eq!(
            crate::upstream::name_to_u64("carol.p1").unwrap(),
            0x41af4882a1000000
        );
        let members = [
            (crate::upstream::name_to_u64("alice").unwrap(), a),
            (crate::upstream::name_to_u64("bob").unwrap(), b),
            (crate::upstream::name_to_u64("carol.p1").unwrap(), c),
        ];
        assert_eq!(
            hex::encode(pack_schedule_hash(814, &members)),
            SCHEDULE_VECTOR
        );
        // The same schedule as Leap 5's get_producer_schedule prints it.
        let entry = |n: &str, k: &[u8; 33]| {
            json!({"producer_name": n, "authority": ["block_signing_authority_v0",
                {"threshold": 1, "keys": [{"key": crate::keys::format_public_k1(k), "weight": 1}]}]})
        };
        let live = json!({"active": {"version": 814, "producers": [entry("alice", &a), entry("bob", &b), entry("carol.p1", &c)]},
            "pending": null, "proposed": null});
        let s = PinnedSchedule::from_active(&live["active"]).unwrap();
        assert_eq!(s.sha256_hex().unwrap(), SCHEDULE_VECTOR);
        assert_eq!(
            schedule_pin_problem(&live, &SCHEDULE_VECTOR.to_uppercase(), Some(814)),
            None
        );
        // Order, version, members and keys are all covered.
        let mut swapped = live.clone();
        swapped["active"]["producers"] =
            json!([entry("bob", &b), entry("alice", &a), entry("carol.p1", &c)]);
        assert!(schedule_pin_problem(&swapped, SCHEDULE_VECTOR, None)
            .unwrap()
            .contains("hashes to"));
        let mut newer = live.clone();
        newer["active"]["version"] = json!(815);
        assert!(schedule_pin_problem(&newer, SCHEDULE_VECTOR, None)
            .unwrap()
            .contains("hashes to"));
        assert!(schedule_pin_problem(&live, SCHEDULE_VECTOR, Some(813))
            .unwrap()
            .contains("schedule_version 813"));
        let mut pending = live.clone();
        pending["pending"] = json!({"version": 815, "producers": [entry("alice", &a)]});
        assert!(schedule_pin_problem(&pending, SCHEDULE_VECTOR, None)
            .unwrap()
            .contains("pending"));
        let mut proposed = live.clone();
        proposed["proposed"] = json!({"version": 815, "producers": [entry("alice", &a)]});
        assert!(schedule_pin_problem(&proposed, SCHEDULE_VECTOR, None)
            .unwrap()
            .contains("proposed"));
        // Multi-key or weighted authorities are refused, as upstream's converter refuses them.
        let mut multi = live.clone();
        multi["active"]["producers"][0]["authority"][1]["keys"] = json!([
            {"key": crate::keys::format_public_k1(&a), "weight": 1},
            {"key": crate::keys::format_public_k1(&b), "weight": 1}]);
        assert!(schedule_pin_problem(&multi, SCHEDULE_VECTOR, None)
            .unwrap()
            .contains("single K1 key"));
        // Only the v0 variant, in exactly its two-element shape.
        let k = crate::keys::format_public_k1(&a);
        for bad in [
            json!([17, {"threshold": 1, "keys": [{"key": k, "weight": 1}]}]),
            json!([2, {"threshold": 1, "keys": [{"key": k, "weight": 1}]}]),
            json!(["1", {"threshold": 1, "keys": [{"key": k, "weight": 1}]}]),
            json!(["block_signing_authority_v1", {"threshold": 1, "keys": [{"key": k, "weight": 1}]}]),
            json!([0, {"threshold": 1, "keys": [{"key": k, "weight": 1}]}, 0]),
            json!({"threshold": 1, "keys": [{"key": k, "weight": 1}]}),
            json!([0]),
        ] {
            let mut v = live.clone();
            v["active"]["producers"][0]["authority"] = bad.clone();
            assert!(
                schedule_pin_problem(&v, SCHEDULE_VECTOR, None)
                    .unwrap()
                    .contains("block_signing_authority_v0"),
                "{bad}"
            );
            assert!(
                roster_from_header_state(&json!({"active_schedule": v["active"]})).is_err(),
                "{bad}"
            );
        }
        // The forms of the one v0 authority hash identically: tag 0, tag 1 (as the upstream voter accepts), the type name.
        for tag in [json!(0), json!(1), json!("block_signing_authority_v0")] {
            let mut v = live.clone();
            for i in 0..3 {
                v["active"]["producers"][i]["authority"][0] = tag.clone();
            }
            assert_eq!(
                schedule_pin_problem(&v, SCHEDULE_VECTOR, None),
                None,
                "tag {tag}"
            );
        }
    }

    #[test]
    fn platform_ids_are_hex_as_the_voter_binds_them() {
        use sha2::Digest;
        let raw = [7u8; 32];
        let mut cb58 = raw.to_vec();
        cb58.extend_from_slice(&sha2::Sha256::digest(raw)[28..]);
        let cb58 = bs58::encode(&cb58).into_string();
        assert_eq!(platform_id_hex(&cb58).unwrap(), "07".repeat(32));
        assert_eq!(
            platform_id_hex(&bs58::encode(raw).into_string()).unwrap(),
            "07".repeat(32)
        );
        assert_eq!(platform_id_hex(&"0A".repeat(32)).unwrap(), "0a".repeat(32));
        let mut bad = bs58::decode(&cb58).into_vec().unwrap();
        bad[35] ^= 1;
        assert!(platform_id_hex(&bs58::encode(bad).into_string())
            .unwrap_err()
            .contains("checksum"));
        assert!(platform_id_hex("0OIl").is_err());
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("voter.json");
        std::fs::write(&p, r#"{"confirmation":{"out_file":"c.json"}}"#).unwrap();
        assert!(write_voter_platform(&p, &"07".repeat(32)).unwrap());
        assert!(
            !write_voter_platform(&p, &"07".repeat(32)).unwrap(),
            "idempotent"
        );
        assert!(
            write_voter_platform(&p, &cb58).is_err(),
            "only hex is written"
        );
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["confirmation"]["platform_chain_id"], "07".repeat(32));
        assert_eq!(v["confirmation"]["out_file"], "c.json");
    }

    #[test]
    fn voter_config_feed_keeps_other_fields_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("voter.json");
        std::fs::write(
            &p,
            json!({"producer": "bpa", "height": 120, "confirmation": {"out_file": "c.json", "checkpoint_sha256": "ff".repeat(32)}})
                .to_string(),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        let feed = VoterFeed {
            checkpoint_sha256: "ab".repeat(32),
            migration_genesis: dir.path().join("migration-genesis-120.json"),
        };
        assert!(!voter_config_holds(&p, &feed).unwrap());
        assert!(
            write_voter_config(&p, &feed).unwrap(),
            "first write changes the file"
        );
        assert!(voter_config_holds(&p, &feed).unwrap());
        assert!(
            !write_voter_config(&p, &feed).unwrap(),
            "second write is a no-op"
        );
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["producer"], "bpa");
        assert_eq!(v["confirmation"]["out_file"], "c.json");
        assert_eq!(v["confirmation"]["checkpoint_sha256"], "ab".repeat(32));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
        let bad = VoterFeed {
            checkpoint_sha256: "nothex".into(),
            ..feed
        };
        assert!(write_voter_config(&p, &bad).is_err());
    }

    /// A scripted chain: blocks 1..=head, ids tagged per fork, LIB = head - lag; header states served only above LIB.
    struct Chain {
        head: std::cell::Cell<u64>,
        lag: u64,
        tag: std::cell::RefCell<std::collections::BTreeMap<u64, &'static str>>,
        txs_at: Option<u64>,
    }

    impl Chain {
        fn new(head: u64, lag: u64) -> Self {
            Chain {
                head: head.into(),
                lag,
                tag: Default::default(),
                txs_at: None,
            }
        }
        fn tag(&self, n: u64) -> &'static str {
            self.tag.borrow().get(&n).copied().unwrap_or("aa")
        }
    }

    impl PairSource for Chain {
        fn head_lib(&self) -> Result<(u64, u64), String> {
            Ok((self.head.get(), self.head.get().saturating_sub(self.lag)))
        }
        fn block(&self, n: u64) -> Result<Value, String> {
            if n > self.head.get() {
                return Err("unknown block".into());
            }
            let mut b = json!({"id": id(n, self.tag(n)), "previous": id(n - 1, self.tag(n - 1)),
                "transactions": [], "transaction_mroot": "0".repeat(64)});
            if self.txs_at == Some(n) {
                b["transactions"] = json!([{"trx": "x"}]);
                b["transaction_mroot"] = json!("ab".repeat(32));
            }
            Ok(b)
        }
        fn header_state(&self, n: u64) -> Result<Value, String> {
            if n + self.lag <= self.head.get() {
                return Err("HTTP 400: unknown_block".into());
            }
            Ok(json!({"id": id(n, self.tag(n)), "block_num": n}))
        }
    }

    /// A chain that makes one block per `interval` ms of a simulated clock until `stop` (then the producer is paused);
    /// every RPC costs `latency` ms.
    struct Clocked {
        chain: Chain,
        start: u64,
        stop: u64,
        interval: u64,
        latency: u64,
        clock: std::cell::Cell<u64>,
    }

    impl Clocked {
        fn tick(&self) {
            self.clock.set(self.clock.get() + self.latency);
            let head = (self.start + self.clock.get() / self.interval).min(self.stop);
            self.chain.head.set(head);
        }
    }

    impl PairSource for Clocked {
        fn head_lib(&self) -> Result<(u64, u64), String> {
            self.tick();
            self.chain.head_lib()
        }
        fn block(&self, n: u64) -> Result<Value, String> {
            self.tick();
            self.chain.block(n)
        }
        fn header_state(&self, n: u64) -> Result<Value, String> {
            self.tick();
            self.chain.header_state(n)
        }
        fn producer_paused(&self) -> Result<bool, String> {
            Ok(self.chain.head.get() >= self.stop)
        }
    }

    fn capture_with_lib_one_behind(poll_ms: u64) -> Result<CaptureReport, String> {
        let dir = tempfile::tempdir().unwrap();
        // LIB = head - 1: each header state is served only while its block is the head (one 500 ms interval).
        let src = Clocked {
            chain: Chain::new(98, 1),
            start: 98,
            stop: 120,
            interval: 500,
            latency: 20,
            clock: 0.into(),
        };
        let mut polls = 0u32;
        run_capture(
            &src,
            dir.path(),
            100,
            120,
            poll_ms,
            3,
            &mut |ms| src.clock.set(src.clock.get() + ms),
            &mut || {
                polls += 1;
                (polls > 10_000).then(|| "gave up".to_string())
            },
            &mut |_| {},
        )
    }

    #[test]
    fn capture_keeps_up_when_lib_trails_the_head_by_one_block() {
        let r = capture_with_lib_one_behind(100).unwrap();
        assert_eq!((r.h, r.p, r.pairs), (100, 120, 21));
        // The agent's default poll_ms (500, which halt-capture used before it had its own interval) and one poll per
        // second both miss header states that live for one block interval.
        for slow in [500, 1000] {
            assert!(
                capture_with_lib_one_behind(slow)
                    .unwrap_err()
                    .starts_with("capture lost"),
                "{slow} ms"
            );
        }
    }

    #[test]
    fn capture_is_resumable_and_complete_only_through_p() {
        let dir = tempfile::tempdir().unwrap();
        let c = Chain::new(102, 10);
        let t = capture_tick(&c, dir.path(), 100, 105).unwrap();
        assert_eq!((t.through, t.done, t.fetched), (Some(102), false, 3));
        assert!(check_capture(dir.path(), 100, 105)
            .unwrap_err()
            .contains("103"));
        c.head.set(108);
        let t = capture_tick(&c, dir.path(), 100, 105).unwrap();
        assert_eq!(
            (t.through, t.done, t.fetched),
            (Some(105), true, 3),
            "resumed: only the new pairs"
        );
        assert!(!block_path(dir.path(), 106).exists(), "nothing past P");
        let r = check_capture(dir.path(), 100, 105).unwrap();
        assert_eq!(
            (r.pairs, r.h_block_id.clone(), r.p_block_id.clone()),
            (6, id(100, "aa"), id(105, "aa"))
        );
        let t = capture_tick(&c, dir.path(), 100, 105).unwrap();
        assert_eq!(
            (t.done, t.fetched, t.p_block_id.clone()),
            (true, 0, Some(id(105, "aa"))),
            "an idempotent re-run fetches nothing"
        );
    }

    #[test]
    fn capture_is_complete_once_p_is_stable_with_the_producer_paused_not_when_p_is_irreversible() {
        let dir = tempfile::tempdir().unwrap();
        // Everyone paused at P = 105: the head stays at 105 and LIB never reaches it.
        let c = Chain::new(105, 10);
        let mut w = CaptureWatch::default();
        let t = capture_tick(&c, dir.path(), 100, 105).unwrap();
        assert!(t.done && t.lib < 105);
        assert!(
            !w.observe(&t, Ok(false), 3),
            "the producer is not paused yet"
        );
        assert!(!w.observe(&t, Ok(true), 3));
        assert!(
            !w.observe(&t, Err("unreachable".into()), 3),
            "unknown is not paused"
        );
        assert!(!w.observe(&t, Ok(true), 3));
        assert!(!w.observe(&t, Ok(true), 3));
        assert!(
            w.observe(&t, Ok(true), 3),
            "three stable polls with the producer paused"
        );
        // P replaced: the count starts again.
        c.tag.borrow_mut().insert(105, "bb");
        let t = capture_tick(&c, dir.path(), 100, 105).unwrap();
        assert!(!t.done && !w.observe(&t, Ok(true), 3));
    }

    #[test]
    fn capture_refetches_a_late_replacement_while_it_is_reversible() {
        let dir = tempfile::tempdir().unwrap();
        let c = Chain::new(106, 10);
        assert!(capture_tick(&c, dir.path(), 100, 105).unwrap().done);
        // After the capture finished, a micro-fork replaces 104 and 105 (still reversible: LIB 96).
        c.tag.borrow_mut().insert(104, "bb");
        c.tag.borrow_mut().insert(105, "bb");
        let t = capture_tick(&c, dir.path(), 100, 105).unwrap();
        assert!(!t.done && !block_path(dir.path(), 104).exists(), "{t:?}");
        assert_eq!(t.through, Some(103));
        let t = capture_tick(&c, dir.path(), 100, 105).unwrap();
        assert!(t.done);
        assert_eq!(
            check_capture(dir.path(), 100, 105).unwrap().p_block_id,
            id(105, "bb")
        );
    }

    #[test]
    fn capture_reconciles_blocks_a_fork_carried_past_lib_and_loses_them() {
        // Captured with LIB 96. Between two polls a fork replaces 103 and LIB moves to 104 (past 103): the stored 103
        // is no longer the chain's and its replacement's header state cannot be served. Lost, never "settled".
        let dir = tempfile::tempdir().unwrap();
        let c = Chain::new(106, 10);
        assert!(capture_tick(&c, dir.path(), 100, 105).unwrap().done);
        c.tag.borrow_mut().insert(103, "bb");
        c.head.set(114);
        let e = capture_tick(&c, dir.path(), 100, 105).unwrap_err();
        assert!(
            e.contains("block 103 was replaced") && e.contains("LIB 104"),
            "{e}"
        );
    }

    #[test]
    fn capture_started_after_h_went_irreversible_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let c = Chain::new(130, 10);
        let e = capture_tick(&c, dir.path(), 100, 140).unwrap_err();
        assert!(
            e.contains("lost to finality") && e.contains("block 100"),
            "{e}"
        );
    }

    #[test]
    fn capture_refetches_a_block_replaced_by_a_micro_fork() {
        let dir = tempfile::tempdir().unwrap();
        let c = Chain::new(102, 10);
        capture_tick(&c, dir.path(), 100, 104).unwrap();
        // Block 102 is replaced (another branch won); 103 builds on the new 102.
        c.tag.borrow_mut().insert(102, "bb");
        c.head.set(104);
        let t = capture_tick(&c, dir.path(), 100, 104).unwrap();
        assert!(
            !t.done && !block_path(dir.path(), 102).exists(),
            "the stale 102 is dropped"
        );
        let t = capture_tick(&c, dir.path(), 100, 104).unwrap();
        assert!(t.done, "{t:?}");
        assert_eq!(
            check_capture(dir.path(), 100, 104).unwrap().p_block_id,
            id(104, "aa")
        );
        let b102 = read_json(&block_path(dir.path(), 102)).unwrap();
        assert_eq!(b102["id"], json!(id(102, "bb")));
    }

    #[test]
    fn completeness_check_refuses_a_non_empty_window_block_and_a_mismatched_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = Chain::new(106, 10);
        c.txs_at = Some(103);
        assert!(capture_tick(&c, dir.path(), 100, 105).unwrap().done);
        assert!(check_capture(dir.path(), 100, 105)
            .unwrap_err()
            .contains("block 103"));
        // H itself may carry transactions (only H+1..P must be empty).
        let dir = tempfile::tempdir().unwrap();
        c.txs_at = Some(100);
        assert!(capture_tick(&c, dir.path(), 100, 105).unwrap().done);
        assert!(check_capture(dir.path(), 100, 105).is_ok());
        write_atomic(&state_path(dir.path(), 104), &json!({"id": id(104, "cc")})).unwrap();
        assert!(check_capture(dir.path(), 100, 105)
            .unwrap_err()
            .contains("header state 104"));
    }

    #[test]
    fn post_pair_args_list_every_window_block_in_order() {
        let a = post_pair_args(Path::new("/cap"), 10, 12);
        assert_eq!(
            a,
            "--post-block '/cap/block-11.json' --post-state '/cap/block-11.state.json' \
             --post-block '/cap/block-12.json' --post-state '/cap/block-12.state.json'"
        );
        assert_eq!(shell_quote("a'b"), r"'a'\''b'");
    }

    fn conf(producer: &str, key: &str, checkpoint: &str) -> Value {
        json!({"version": 2, "declaration_digest": "d".repeat(64), "halt_height": 120, "pause_height": 180,
            "pause_block_id": id(180, "aa"), "halt_block_id": id(120, "aa"), "checkpoint_sha256": checkpoint,
            "new_chain_id": "e".repeat(64), "platform_chain_id": "f".repeat(64),
            "signatures": [{"producer": producer, "key": key, "signature": format!("SIG_K1_{producer}")}]})
    }

    fn expect() -> ConfirmationExpect {
        ConfirmationExpect {
            halt_height: Some(120),
            pause_height: Some(180),
            halt_block_id: Some(id(120, "aa")),
            pause_block_id: Some(id(180, "aa")),
            checkpoint_sha256: Some("c".repeat(64)),
            declaration_digest: Some("d".repeat(64)),
            new_chain_id: Some("e".repeat(64)),
            platform_chain_id: Some("F".repeat(64)),
        }
    }

    fn file(name: &str, v: Value) -> (String, Result<Value, String>) {
        (name.to_string(), Ok(v))
    }

    #[test]
    fn collect_counts_against_a_strict_two_thirds_quorum() {
        assert!(quorum_met(15, 21) && !quorum_met(14, 21) && !quorum_met(2, 3) && quorum_met(3, 4));
        assert_eq!(
            [1, 2, 3, 4, 5, 7, 21].map(quorum_needed),
            [1, 2, 3, 3, 4, 5, 15]
        );
        let docs: Vec<_> = (0..15)
            .map(|i| {
                file(
                    &format!("c{i:02}.json"),
                    conf(
                        &format!("bp{i:02}"),
                        &format!("PUB_K1_{i}"),
                        &"c".repeat(64),
                    ),
                )
            })
            .collect();
        let c = collect_confirmations(&docs, 21, &expect(), None);
        let m = c.merged.clone().unwrap();
        assert!(m.quorum && c.ignored.is_empty() && c.pending.is_empty());
        assert_eq!(m.signers.len(), 15);
        assert_eq!(m.confirmation["signatures"].as_array().unwrap().len(), 15);
        assert_eq!(m.confirmation["halt_height"], 120);
        assert_eq!(c.summary(21)["needed"], 15);
        assert!(
            !collect_confirmations(&docs[..14], 21, &expect(), None)
                .merged
                .unwrap()
                .quorum
        );
        assert!(expect().skipped().is_empty());
        assert_eq!(
            ConfirmationExpect {
                halt_height: Some(1),
                ..Default::default()
            }
            .skipped()
            .len(),
            7
        );
    }

    #[test]
    fn one_bad_file_never_vetoes_the_rest() {
        let c = "c".repeat(64);
        let mut other_p = conf("bpx", "PUB_K1_x", &c);
        other_p["pause_height"] = json!(181);
        let mut other_platform = conf("bpy", "PUB_K1_y", &c);
        other_platform["platform_chain_id"] = json!("0".repeat(64));
        let docs = vec![
            file("a.json", conf("bpa", "PUB_K1_a", &c)),
            file("b.json", conf("bpb", "PUB_K1_b", &c)),
            file("b2.json", conf("bpb", "PUB_K1_b", &c)), // duplicate producer + key: the first counts
            file("c.json", conf("bpc", "PUB_K1_a", &c)),  // same key as bpa: a duplicate
            file("d.json", conf("bpd", "PUB_K1_d", &"9".repeat(64))), // another checkpoint
            file("e.json", other_p),
            file("f.json", other_platform),
            file("g.json", json!({"signatures": "nope"})),
            file("h.json", json!([1, 2])),
            (
                "i.json".to_string(),
                Err("not (yet) valid JSON: EOF".to_string()),
            ),
            file("j.json", conf("bpj", "PUB_K1_j", &c)),
        ];
        let got = collect_confirmations(&docs, 4, &expect(), None);
        let m = got.merged.clone().unwrap();
        assert_eq!(m.signers, ["bpa", "bpb", "bpj"]);
        assert!(m.quorum, "3 of 4");
        let reasons: Vec<String> = got.ignored.iter().map(|i| i.to_string()).collect();
        assert_eq!(got.ignored.len(), 7, "{reasons:#?}");
        let has =
            |file: &str, what: &str| reasons.iter().any(|r| r.contains(file) && r.contains(what));
        assert!(has("b2.json", "duplicate"));
        assert!(has("c.json", "duplicate"));
        assert!(has("d.json", "checkpoint_sha256"));
        assert!(has("e.json", "pause_height"));
        assert!(has("f.json", "platform_chain_id"));
        assert!(has("g.json", "malformed") && has("h.json", "malformed"));
        assert_eq!(
            got.pending,
            [(
                "i.json".to_string(),
                "not (yet) valid JSON: EOF".to_string()
            )]
        );
        assert_eq!(got.other_platform_ids(&"F".repeat(64)), ["0".repeat(64)]);
    }

    #[test]
    fn the_largest_matching_body_is_used_when_unchecked_fields_differ() {
        let c = "c".repeat(64);
        let mut loose = expect();
        loose.new_chain_id = None;
        let mut odd = conf("bpz", "PUB_K1_z", &c);
        odd["new_chain_id"] = json!("1".repeat(64));
        let docs = vec![
            file("a.json", conf("bpa", "PUB_K1_a", &c)),
            file("b.json", conf("bpb", "PUB_K1_b", &c)),
            file("z.json", odd),
        ];
        let got = collect_confirmations(&docs, 4, &loose, None);
        assert_eq!(got.merged.unwrap().signers, ["bpa", "bpb"]);
        assert!(got.ignored[0].to_string().contains("smaller group"));
        assert!(collect_confirmations(&[], 4, &expect(), None)
            .merged
            .is_none());
    }

    #[test]
    fn confirmation_digest_matches_the_upstream_layout() {
        // Expected value computed independently (Python hashlib) from the upstream layout: sha256 of
        // "PULSEVM-XPR-HALT-CONFIRMATION-v3" || dd*32 || be32(120) || be32(180) || aa*32 || bb*32 || cc*32 || ee*32 || ff*32.
        let body = json!({"version": 3, "declaration_digest": "dd".repeat(32), "halt_height": 120, "pause_height": 180,
            "pause_block_id": "aa".repeat(32), "halt_block_id": "bb".repeat(32), "checkpoint_sha256": "cc".repeat(32),
            "new_chain_id": "ee".repeat(32), "platform_chain_id": "ff".repeat(32)});
        assert_eq!(
            hex::encode(confirmation_digest(&body).unwrap()),
            "cf6a67dd958bcc18f1afe1305838a95641fb923f21737d01349232a8ef27cdec"
        );
        let mut v2 = body.clone();
        v2["version"] = json!(2);
        assert!(confirmation_digest(&v2).unwrap_err().contains("version"));
        let mut short = body;
        short["halt_block_id"] = json!("bb");
        assert!(confirmation_digest(&short)
            .unwrap_err()
            .contains("halt_block_id"));
    }

    fn pk_of(n: u8) -> [u8; 33] {
        crate::keys::public_of_private_k1(&crate::keys::format_private_k1(&[n; 32])).unwrap()
    }

    fn roster4() -> Roster {
        ["bpa", "bpb", "bpc", "bpd"]
            .iter()
            .enumerate()
            .map(|(i, p)| (p.to_string(), pk_of(i as u8 + 1)))
            .collect()
    }

    fn signed(producer: &str, n: u8, body: &Value) -> Value {
        let sig = crate::keys::sign_k1(&[n; 32], &confirmation_digest(body).unwrap()).unwrap();
        let mut doc = body.clone();
        doc["signatures"] = json!([{"producer": producer, "key": crate::keys::format_public_k1(&pk_of(n)), "signature": sig}]);
        doc
    }

    fn body3() -> Value {
        let mut b = conf("x", "x", &"c".repeat(64));
        b.as_object_mut().unwrap().remove("signatures");
        b["version"] = json!(3);
        b
    }

    #[test]
    fn signatures_are_verified_and_a_bad_one_never_vetoes_a_valid_quorum() {
        let body = body3();
        let roster = roster4();
        assert_eq!(
            signature_problem(&body, &signed("bpa", 1, &body)["signatures"][0], &roster),
            None
        );
        // A non-empty but invalid signature, first in name order for bpa: it must not count, and must not displace
        // bpa's later valid file.
        let mut forged = signed("bpa", 1, &body);
        forged["signatures"][0]["signature"] =
            signed("bpb", 2, &body)["signatures"][0]["signature"].clone();
        let mut garbled = signed("bpb", 2, &body);
        garbled["signatures"][0]["signature"] = json!("SIG_K1_notbase58");
        let outsider = signed("bpz", 9, &body);
        let mut wrong_key = signed("bpc", 3, &body);
        wrong_key["signatures"][0]["key"] = json!(crate::keys::format_public_k1(&pk_of(4)));
        let docs = vec![
            file("a0-forged.json", forged),
            file("a1.json", signed("bpa", 1, &body)),
            file("b0-garbled.json", garbled),
            file("b1.json", signed("bpb", 2, &body)),
            file("c0-wrongkey.json", wrong_key),
            file("c1.json", signed("bpc", 3, &body)),
            file("z.json", outsider),
        ];
        let got = collect_confirmations(&docs, 4, &expect(), Some(&roster));
        let m = got.merged.clone().unwrap();
        assert_eq!(m.signers, ["bpa", "bpb", "bpc"]);
        assert!(m.quorum, "the valid quorum stands");
        let reasons = got
            .ignored
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        for f in ["a0-forged", "b0-garbled", "c0-wrongkey", "z.json"] {
            assert!(
                reasons.contains(f) && reasons.contains("bad signature"),
                "{f}: {reasons}"
            );
        }
        assert!(reasons.contains("recovers to another key"), "{reasons}");
        assert!(reasons.contains("not in the frozen schedule"));
        assert!(reasons.contains("not the producer's schedule key"));
        // Without a roster (the standalone command before a capture) signatures are not checked.
        assert_eq!(
            collect_confirmations(&docs[..1], 4, &expect(), None)
                .merged
                .unwrap()
                .signers,
            ["bpa"]
        );
    }

    #[test]
    fn the_roster_comes_from_h_header_state() {
        let pk = crate::keys::format_public_k1(&pk_of(1));
        let state = json!({"active_schedule": {"version": 7, "producers": [
            {"producer_name": "bpa", "authority": [0, {"threshold": 1, "keys": [{"key": pk, "weight": 1}]}]}]}});
        assert_eq!(roster_from_header_state(&state).unwrap()["bpa"], pk_of(1));
        // The pre-2.0 form is refused (Leap 5.0.3 prints `authority`), and so is any field the v0 form does not have.
        let legacy = json!({"active_schedule": {"producers": [{"producer_name": "bpa", "block_signing_key": pk}]}});
        assert!(roster_from_header_state(&legacy)
            .unwrap_err()
            .contains("legacy block_signing_key"));
        for extra in [
            json!([0, {"threshold": 1, "keys": [{"key": pk, "weight": 1}], "waits": []}]),
            json!([0, {"threshold": 1, "keys": [{"key": pk, "weight": 1, "extra": 1}]}]),
        ] {
            let st = json!({"active_schedule": {"producers": [{"producer_name": "bpa", "authority": extra}]}});
            assert!(roster_from_header_state(&st).is_err(), "{st}");
        }
        assert!(roster_from_header_state(&json!({})).is_err());
    }

    #[test]
    fn voter_config_rewrite_keeps_its_group() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("voter.json");
            std::fs::write(&p, r#"{"confirmation":{}}"#).unwrap();
            let mine = std::fs::metadata(&p).unwrap().gid();
            // Another group this user belongs to: a file written fresh would get another group than this one.
            let mut groups = vec![0 as libc::gid_t; 64];
            // SAFETY: the buffer holds 64 entries, as passed.
            let n = unsafe { libc::getgroups(64, groups.as_mut_ptr()) };
            let other = groups[..n.max(0) as usize]
                .iter()
                .copied()
                .find(|g| *g != mine);
            let Some(other) = other else {
                eprintln!("no second group for this user: the group-preservation path is not exercised here");
                return;
            };
            std::os::unix::fs::chown(&p, None, Some(other)).unwrap();
            assert!(write_voter_platform(&p, &"07".repeat(32)).unwrap());
            assert_eq!(
                std::fs::metadata(&p).unwrap().gid(),
                other,
                "the group survives the rewrite"
            );
        }
    }

    #[test]
    fn file_drop_reads_json_files_in_name_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b.json"), "{\"x\":2}").unwrap();
        std::fs::write(dir.path().join("a.json"), "{\"x\":1}").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "ignored").unwrap();
        std::fs::write(dir.path().join(".c.json"), "{}").unwrap();
        std::fs::write(dir.path().join("d.json"), "{\"x\":").unwrap();
        let docs = ConfirmationSource::FileDrop(dir.path().to_path_buf())
            .read()
            .unwrap();
        assert_eq!(docs.len(), 3, "a, b, d (not the dot file, not the .txt)");
        assert!(docs[0].0.ends_with("a.json") && docs[1].1.as_ref().unwrap()["x"] == 2);
        assert!(docs[2]
            .1
            .as_ref()
            .unwrap_err()
            .contains("not (yet) valid JSON"));
        let (_, skipped) = ConfirmationSource::FileDrop(dir.path().to_path_buf())
            .read_all()
            .unwrap();
        assert_eq!(skipped.len(), 2, "{skipped:?}");
        assert!(skipped[0].ends_with(".c.json") && skipped[1].ends_with("notes.txt"));
        let missing = ConfirmationSource::FileDrop(dir.path().join("nope"))
            .read()
            .unwrap();
        assert!(missing.is_empty());
    }
}
