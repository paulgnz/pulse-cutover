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
    let window = p - h;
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

/// The ceremony contract's `ceremony` singleton (`get_table_rows` rows) must show a FINALIZED declaration for this H
/// before the admission lock starts: the lock refuses every transaction, the remaining declaration votes included, and
/// the voters only pause their producers once the declaration has its quorum. None = finalized for H.
pub fn declaration_problem(rows: &[Value], h: u64) -> Option<String> {
    let Some(row) = rows.first() else {
        return Some(
            "no ceremony row: the declaration was never initialized on the ceremony contract"
                .into(),
        );
    };
    match row.get("h").and_then(abi_u64) {
        Some(x) if x == h => {}
        Some(x) => {
            return Some(format!(
                "the ceremony row is for H = {x}, not this event's H = {h}"
            ))
        }
        None => return Some(format!("the ceremony row has no readable h: {row}")),
    }
    match row.get("finalized").and_then(abi_bool) {
        Some(true) => None,
        Some(false) => Some(format!(
            "the declaration for H = {h} is not finalized (no 2/3+1 quorum of declaration votes yet)"
        )),
        None => Some(format!("the ceremony row has no readable finalized flag: {row}")),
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

/// Does the voter config already carry `feed` (`confirmation.checkpoint_sha256` and `confirmation.migration_genesis`)?
pub fn voter_config_holds(path: &Path, feed: &VoterFeed) -> Result<bool, String> {
    let cfg = read_json_object(path, "voter config")?;
    let c = cfg.get("confirmation");
    Ok(c.and_then(|c| c.get("checkpoint_sha256"))
        .and_then(|v| v.as_str())
        == Some(feed.checkpoint_sha256.as_str())
        && c.and_then(|c| c.get("migration_genesis"))
            .and_then(|v| v.as_str())
            == Some(feed.migration_genesis.display().to_string().as_str()))
}

/// Write `feed` into the voter's JSON config (`confirmation.checkpoint_sha256`, `confirmation.migration_genesis`),
/// keeping every other field and the file's permissions; written to a temporary file next to it and renamed over it.
/// Ok(true) = the file changed, Ok(false) = it already held exactly these values (nothing written).
pub fn write_voter_config(path: &Path, feed: &VoterFeed) -> Result<bool, String> {
    if feed.checkpoint_sha256.len() != 64
        || !feed
            .checkpoint_sha256
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
    {
        return Err(format!(
            "refusing to feed the voter a checkpoint sha256 that is not 64 hex characters ({:?})",
            feed.checkpoint_sha256
        ));
    }
    if voter_config_holds(path, feed)? {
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
    conf.insert("checkpoint_sha256".into(), json!(feed.checkpoint_sha256));
    conf.insert(
        "migration_genesis".into(),
        json!(feed.migration_genesis.display().to_string()),
    );
    let text = serde_json::to_string_pretty(&Value::Object(cfg)).expect("json") + "\n";
    let perms = std::fs::metadata(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .permissions();
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".pulse-cutover.tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text.as_bytes()).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::set_permissions(&tmp, perms).map_err(|e| format!("chmod {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .map_err(|e| format!("rename {} over {}: {e}", tmp.display(), path.display()))?;
    Ok(true)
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
}

/// [`PairSource`] over a nodeos HTTP API. `host_header`: Leap validates the Host header against its listening address,
/// so a port-mapped node may need its in-container value (e.g. `0.0.0.0:8888`).
pub struct HttpPairSource {
    base: String,
    host_header: Option<String>,
    agent: ureq::Agent,
}

impl HttpPairSource {
    pub fn new(base: &str, host_header: Option<String>) -> Self {
        HttpPairSource {
            base: base.trim_end_matches('/').to_string(),
            host_header,
            agent: ureq::AgentBuilder::new()
                .timeout_connect(std::time::Duration::from_secs(5))
                .timeout(std::time::Duration::from_secs(15))
                .build(),
        }
    }

    fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        let url = format!("{}{path}", self.base);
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

/// A block carries no transaction: an empty `transactions` list and, when present, an all-zero `transaction_mroot`.
pub fn block_is_empty(b: &Value) -> bool {
    let no_list = b
        .get("transactions")
        .and_then(|t| t.as_array())
        .is_none_or(|a| a.is_empty());
    let zero_root = b
        .get("transaction_mroot")
        .and_then(|v| v.as_str())
        .is_none_or(|r| r.bytes().all(|c| c == b'0'));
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
    Ok(CaptureTick {
        head,
        lib,
        through,
        done: through == Some(p),
        fetched,
    })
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

/// Where the collected confirmations come from. Only [`ConfirmationSource::FileDrop`] exists: single-signature
/// confirmation files (what each producer's voter writes to its `confirmation.out_file`) dropped into one directory, or
/// one already merged file. EXTENSION POINT, NOT IMPLEMENTED: a network coordinator (the voter's `coordinator_url`
/// endpoints `/cutover/params` and `/cutover/confirmations`) would be another variant here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmationSource {
    FileDrop(PathBuf),
}

impl ConfirmationSource {
    /// The confirmation documents, named by file, in file-name order. A directory yields every `*.json` file in it.
    pub fn read(&self) -> Result<Vec<(String, Value)>, String> {
        match self {
            ConfirmationSource::FileDrop(path) => {
                let mut files: Vec<PathBuf> = if path.is_dir() {
                    std::fs::read_dir(path)
                        .map_err(|e| format!("read {}: {e}", path.display()))?
                        .filter_map(|e| e.ok().map(|e| e.path()))
                        .filter(|p| p.extension().is_some_and(|x| x == "json") && p.is_file())
                        .collect()
                } else if path.is_file() {
                    vec![path.clone()]
                } else {
                    vec![]
                };
                files.sort();
                files
                    .into_iter()
                    .map(|f| {
                        let text = std::fs::read_to_string(&f)
                            .map_err(|e| format!("read {}: {e}", f.display()))?;
                        let v: Value = serde_json::from_str(&text)
                            .map_err(|e| format!("{} is not JSON: {e}", f.display()))?;
                        Ok((f.display().to_string(), v))
                    })
                    .collect()
            }
        }
    }
}

/// `signed x 3 > total x 2`, integer math: strictly more than two thirds (15 of 21), as the upstream tally counts.
pub fn quorum_met(signed: usize, total: usize) -> bool {
    total > 0 && signed * 3 > total * 2
}

/// What every confirmation must bind, from this node's own ceremony (never from the files themselves).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfirmationExpect {
    pub halt_height: Option<u64>,
    pub pause_height: Option<u64>,
    pub halt_block_id: Option<String>,
    pub pause_block_id: Option<String>,
    pub checkpoint_sha256: Option<String>,
}

/// The merged confirmation: one template, every signature.
#[derive(Debug, Clone, PartialEq)]
pub struct MergedConfirmations {
    pub confirmation: Value,
    pub signers: Vec<String>,
    pub total: usize,
    pub quorum: bool,
}

impl MergedConfirmations {
    pub fn summary(&self) -> Value {
        json!({"signed": self.signers.len(), "total": self.total, "quorum": self.quorum,
            "needed": self.total * 2 / 3 + 1, "signers": self.signers})
    }
}

/// Merge confirmation documents (each the voter's `HaltConfirmation` JSON with its `signatures`) into the single
/// document the upstream attach tool takes (`--confirmation`). Every document must carry the identical unsigned body
/// (version, declaration digest, H, P, both block ids, checkpoint, successor and platform ids) and that body must bind
/// `expect`; a producer or key that signs twice, in one file or across files, is refused (never silently deduplicated:
/// two different signatures from one key mean two different bodies or a broken signer). The signatures themselves are
/// NOT verified here: the upstream attach and verify tools recover every one of them.
pub fn merge_confirmations(
    docs: &[(String, Value)],
    total: usize,
    expect: &ConfirmationExpect,
) -> Result<MergedConfirmations, String> {
    if docs.is_empty() {
        return Err("no confirmation files".into());
    }
    let mut template: Option<(String, Value)> = None;
    let mut sigs: Vec<(String, Value)> = vec![];
    for (name, doc) in docs {
        let obj = doc
            .as_object()
            .ok_or(format!("{name}: a confirmation must be a JSON object"))?;
        let list = obj
            .get("signatures")
            .and_then(|s| s.as_array())
            .ok_or(format!("{name}: no signatures list"))?;
        let mut body = obj.clone();
        body.remove("signatures");
        let body = Value::Object(body);
        match &template {
            None => template = Some((name.clone(), body)),
            Some((first, t)) if *t != body => {
                let differs: Vec<&String> = t
                    .as_object()
                    .into_iter()
                    .flat_map(|m| m.keys())
                    .chain(body.as_object().into_iter().flat_map(|m| m.keys()))
                    .filter(|k| t.get(k.as_str()) != body.get(k.as_str()))
                    .collect();
                return Err(format!(
                    "{name} confirms a different body than {first} (differs in {}): every producer must sign the same \
                     confirmation",
                    differs
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<std::collections::BTreeSet<_>>()
                        .into_iter()
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            Some(_) => {}
        }
        for s in list {
            let producer = s.get("producer").and_then(|v| v.as_str()).unwrap_or("");
            let key = s.get("key").and_then(|v| v.as_str()).unwrap_or("");
            if producer.is_empty()
                || key.is_empty()
                || s.get("signature").and_then(|v| v.as_str()).is_none()
            {
                return Err(format!(
                    "{name}: a signature entry without producer, key or signature: {s}"
                ));
            }
            if let Some((other, _)) = sigs.iter().find(|(_, x)| {
                x.get("producer").and_then(|v| v.as_str()) == Some(producer)
                    || x.get("key").and_then(|v| v.as_str()) == Some(key)
            }) {
                return Err(format!(
                    "duplicate confirmation: producer {producer} (key {key}) signs in {name} and again in {other}; \
                     remove one by hand after finding out why"
                ));
            }
            sigs.push((name.clone(), s.clone()));
        }
    }
    let (_, body) = template.expect("at least one document");
    let field = |k: &str| body.get(k).cloned().unwrap_or(Value::Null);
    let mut wrong = vec![];
    if let Some(h) = expect.halt_height {
        if field("halt_height").as_u64() != Some(h) {
            wrong.push(format!(
                "halt_height {} (this node's H is {h})",
                field("halt_height")
            ));
        }
    }
    if let Some(p) = expect.pause_height {
        if field("pause_height").as_u64() != Some(p) {
            wrong.push(format!(
                "pause_height {} (the agreed P is {p})",
                field("pause_height")
            ));
        }
    }
    for (k, want) in [
        ("halt_block_id", &expect.halt_block_id),
        ("pause_block_id", &expect.pause_block_id),
        ("checkpoint_sha256", &expect.checkpoint_sha256),
    ] {
        if let Some(want) = want {
            if !field(k)
                .as_str()
                .is_some_and(|v| v.eq_ignore_ascii_case(want))
            {
                wrong.push(format!("{k} {} (this node's own is {want})", field(k)));
            }
        }
    }
    if !wrong.is_empty() {
        return Err(format!(
            "the confirmations do not confirm this node's ceremony: {}",
            wrong.join("; ")
        ));
    }
    sigs.sort_by(|a, b| {
        a.1.get("producer")
            .and_then(|v| v.as_str())
            .cmp(&b.1.get("producer").and_then(|v| v.as_str()))
    });
    let signers: Vec<String> = sigs
        .iter()
        .filter_map(|(_, s)| {
            s.get("producer")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .collect();
    let mut confirmation = body;
    confirmation["signatures"] = Value::Array(sigs.into_iter().map(|(_, s)| s).collect());
    Ok(MergedConfirmations {
        quorum: quorum_met(signers.len(), total),
        signers,
        total,
        confirmation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u64, tag: &str) -> String {
        format!("{n:08x}{}", tag.repeat(56 / tag.len()))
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
    }

    #[test]
    fn declaration_must_be_finalized_for_this_h() {
        assert_eq!(
            declaration_problem(&[json!({"h": 120, "finalized": true})], 120),
            None
        );
        assert_eq!(
            declaration_problem(&[json!({"h": "120", "finalized": 1})], 120),
            None
        );
        assert!(
            declaration_problem(&[json!({"h": 120, "finalized": 0})], 120)
                .unwrap()
                .contains("not finalized")
        );
        assert!(
            declaration_problem(&[json!({"h": 119, "finalized": true})], 120)
                .unwrap()
                .contains("H = 119")
        );
        assert!(declaration_problem(&[], 120)
            .unwrap()
            .contains("never initialized"));
        assert!(declaration_problem(&[json!({"h": 120})], 120)
            .unwrap()
            .contains("finalized flag"));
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
            (t.done, t.fetched),
            (true, 0),
            "an idempotent re-run fetches nothing"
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
        }
    }

    #[test]
    fn merge_counts_against_a_strict_two_thirds_quorum() {
        assert!(quorum_met(15, 21) && !quorum_met(14, 21) && !quorum_met(2, 3) && quorum_met(3, 4));
        let docs: Vec<(String, Value)> = (0..15)
            .map(|i| {
                (
                    format!("c{i:02}.json"),
                    conf(
                        &format!("bp{i:02}"),
                        &format!("PUB_K1_{i}"),
                        &"c".repeat(64),
                    ),
                )
            })
            .collect();
        let m = merge_confirmations(&docs, 21, &expect()).unwrap();
        assert!(m.quorum);
        assert_eq!(m.signers.len(), 15);
        assert_eq!(m.confirmation["signatures"].as_array().unwrap().len(), 15);
        assert_eq!(m.confirmation["halt_height"], 120);
        assert_eq!(m.summary()["needed"], 15);
        let m = merge_confirmations(&docs[..14], 21, &expect()).unwrap();
        assert!(!m.quorum, "14 of 21 is not a quorum");
    }

    #[test]
    fn merge_refuses_duplicates_other_bodies_and_foreign_checkpoints() {
        let c = "c".repeat(64);
        let dup = vec![
            ("a.json".to_string(), conf("bpa", "PUB_K1_a", &c)),
            ("b.json".to_string(), conf("bpa", "PUB_K1_a", &c)),
        ];
        let e = merge_confirmations(&dup, 21, &expect()).unwrap_err();
        assert!(
            e.contains("duplicate confirmation") && e.contains("bpa"),
            "{e}"
        );
        let same_key = vec![
            ("a.json".to_string(), conf("bpa", "PUB_K1_a", &c)),
            ("b.json".to_string(), conf("bpb", "PUB_K1_a", &c)),
        ];
        assert!(merge_confirmations(&same_key, 21, &expect())
            .unwrap_err()
            .contains("duplicate"));
        let mut other = conf("bpb", "PUB_K1_b", &c);
        other["pause_height"] = json!(181);
        let e = merge_confirmations(
            &[
                ("a.json".into(), conf("bpa", "PUB_K1_a", &c)),
                ("b.json".into(), other),
            ],
            21,
            &expect(),
        )
        .unwrap_err();
        assert!(
            e.contains("different body") && e.contains("pause_height"),
            "{e}"
        );
        let e = merge_confirmations(
            &[("a.json".into(), conf("bpa", "PUB_K1_a", &"9".repeat(64)))],
            21,
            &expect(),
        )
        .unwrap_err();
        assert!(
            e.contains("checkpoint_sha256") && e.contains("this node's own"),
            "{e}"
        );
        assert!(merge_confirmations(&[], 21, &expect()).is_err());
    }

    #[test]
    fn file_drop_reads_json_files_in_name_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b.json"), "{\"x\":2}").unwrap();
        std::fs::write(dir.path().join("a.json"), "{\"x\":1}").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "ignored").unwrap();
        let docs = ConfirmationSource::FileDrop(dir.path().to_path_buf())
            .read()
            .unwrap();
        assert_eq!(docs.len(), 2);
        assert!(docs[0].0.ends_with("a.json") && docs[1].1["x"] == 2);
        let missing = ConfirmationSource::FileDrop(dir.path().join("nope"))
            .read()
            .unwrap();
        assert!(missing.is_empty());
    }
}
