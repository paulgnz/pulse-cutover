//! The official (#61) import pipeline, driven by the ceremony.
//!
//! MetalBlockchain/pulsevm#61 is the core team's migration path: a pinned
//! Leap nodeos replays the cut snapshot into a SHiP full-state log
//! (`tools/xpr-chainbase-export/export.sh`), `xpr_import_check` hydrates that
//! log into an Arena checkpoint (+ a manifest binding checkpoint bytes to the
//! source block id), and verification is upstream's own:
//! `xpr_19_table_compare` (wire-level nodeos-vs-Arena table comparison — the
//! gate) and `xpr_state_fingerprint` (whole-state root — the cross-node
//! golden). This module orchestrates those tools for the SNAPSHOTTED ->
//! VERIFIED stages when `ceremony.import_backend = "upstream"`, binding every
//! artifact back to the ceremony's pinned cut:
//!
//!   manifest.env INPUT_SNAPSHOT_SHA256  == the cut snapshot's sha256
//!   manifest.json source_block_id       == the pinned cut block id
//!   manifest.json checkpoint_revision   == the pinned cut height
//!
//! Ignition from the checkpoint (PulseVM v1.0.0): `build_boot_artifacts` writes the boot
//! manifest (checkpoint manifest + the FULL packed source cut block, bound to the cut by its
//! computed id), the migration genesis and the chain config; the machine then runs
//! `target.create_chain_cmd` and ignites. Refused for XPR mainnet while
//! `ignite_pending_reasons()` is non-empty; rehearsal-only overrides cover the known v1.0.0
//! gaps (`rehearsal_allow_compare_mismatch`, `rehearsal_allow_chain_id_change`).
//!
//! The fork importer plays NO verification role here (its equivalence to #61
//! was established once, by the published cross-check — see docs/DESIGN.md §8
//! "Upstream alignment and import backends"); `[upstream] fork_audit = true` can journal its
//! fingerprints as a clearly-labeled dev/audit extra, never a gate.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use serde_json::{json, Value};

use crate::{config::Upstream, ops::ChainOps, verify};

#[derive(Debug, Clone)]
pub struct UpstreamOutcome {
    pub export_dir: PathBuf,
    pub ship_log: PathBuf,
    /// export.sh's manifest.env, parsed (pinned source revision, input and
    /// output hashes).
    pub manifest_env: BTreeMap<String, String>,
    /// Whether the export was re-used from a completed previous attempt
    /// (crash-resume idempotency) instead of re-run.
    pub export_reused: bool,
    pub checkpoint_path: PathBuf,
    /// xpr_import_check's `<checkpoint>.manifest.json`, verbatim.
    pub checkpoint_manifest: Value,
    pub checkpoint_sha256: String,
    pub checkpoint_revision: u64,
    pub source_block_id: String,
    /// Per-table `table <name>: rows=N sha256=...` stdout of the 19-table
    /// compare (None when no compare_bin is configured).
    pub compare_stdout: Option<String>,
    pub compare_report_path: Option<PathBuf>,
    /// REHEARSAL ONLY: the tables xpr_19_table_compare reported as differing that
    /// `rehearsal_allow_compare_mismatch` allowed (empty = the compare matched outright).
    pub compare_allowed_mismatch: Vec<String>,
    /// xpr_state_fingerprint's whole-state root.
    pub state_root: Option<String>,
    /// xpr_state_fingerprint's per-table (name, sha256) lines.
    pub fingerprint_tables: Vec<(String, String)>,
}

/// Parse export.sh's `manifest.env` (KEY=value lines).
pub fn parse_manifest_env(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            if l.is_empty() || l.starts_with('#') {
                return None;
            }
            l.split_once('=')
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        })
        .collect()
}

/// Find the first file named `name` at or below `dir` (export.sh may nest
/// its own --work-dir under the agent's export dir; depth-limited).
pub fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    fn walk(dir: &Path, name: &str, depth: u32) -> Option<PathBuf> {
        if depth > 6 {
            return None;
        }
        let mut subdirs = Vec::new();
        for entry in std::fs::read_dir(dir).ok()? {
            let entry = entry.ok()?;
            let path = entry.path();
            if path.is_file() && entry.file_name().to_string_lossy() == name {
                return Some(path);
            }
            if path.is_dir() {
                subdirs.push(path);
            }
        }
        subdirs.into_iter().find_map(|d| walk(&d, name, depth + 1))
    }
    walk(dir, name, 0)
}

fn fresh_dir(path: &Path) -> Result<(), String> {
    if path.exists() {
        std::fs::remove_dir_all(path).map_err(|e| format!("clear {}: {e}", path.display()))?;
    }
    std::fs::create_dir_all(path).map_err(|e| format!("create {}: {e}", path.display()))
}

#[derive(serde::Deserialize)]
struct SidecarSeq {
    #[serde(default)]
    source_chain_id: Option<String>,
    source_block_id: String,
    global_action_sequence: u64,
    #[serde(default)]
    account_metadata: Vec<SidecarAccountSeq>,
}

#[derive(serde::Deserialize)]
struct SidecarAccountSeq {
    recv_sequence: u64,
}

/// Gate the sidecar's sequence counters before anything is imported. Hard failures: no
/// `source_chain_id` (upstream then skips its exact-coverage check), a chain id or block id
/// that is not the cut's, no per-account rows, a zero global sequence, and recv_sequences that do
/// not sum to global_action_sequence (every receipt bumps both once).
pub fn check_sidecar(path: &Path, chain_id: &str, cut_block_id: &str) -> Result<Value, String> {
    let f =
        std::fs::File::open(path).map_err(|e| format!("open sidecar {}: {e}", path.display()))?;
    let sc: SidecarSeq = serde_json::from_reader(std::io::BufReader::new(f)).map_err(|e| {
        format!(
            "sidecar {} is not valid JSON of the expected shape: {e}",
            path.display()
        )
    })?;
    let src = sc.source_chain_id.as_deref().ok_or(
        "sidecar has no source_chain_id: it predates full-state export, so per-account action \
         sequence counters would be missing or unchecked (history paging would reset at the cut). \
         Re-export with the current deferred-sidecar plugin",
    )?;
    if !chain_id.is_empty() && !src.eq_ignore_ascii_case(chain_id) {
        return Err(format!(
            "sidecar source_chain_id {src} is not this chain ({chain_id})"
        ));
    }
    if !sc.source_block_id.eq_ignore_ascii_case(cut_block_id) {
        return Err(format!(
            "sidecar source_block_id {} is not the cut block {cut_block_id}",
            sc.source_block_id
        ));
    }
    if sc.account_metadata.is_empty() {
        return Err(
            "sidecar has no account_metadata rows: every account's recv/auth/code/abi \
                    sequence would restart at 0"
                .into(),
        );
    }
    if sc.global_action_sequence == 0 {
        return Err(
            "sidecar global_action_sequence is 0: the global action sequence would restart".into(),
        );
    }
    let sum_recv: u128 = sc
        .account_metadata
        .iter()
        .map(|a| a.recv_sequence as u128)
        .sum();
    // Every receipt bumps the global sequence once and exactly one receiver's recv_sequence once, so on a
    // chain that started at genesis these are equal. Proven exact on a real XPR testnet export (2026-10-01:
    // 1,983,236,481 both): a mismatch means counters were lost or altered, and history paging would break.
    if sum_recv != sc.global_action_sequence as u128 {
        return Err(format!(
            "sidecar sequence counters are inconsistent: sum of recv_sequence {sum_recv} != global_action_sequence {} \
             (counters lost or altered in export; history paging would break at the cut)",
            sc.global_action_sequence
        ));
    }
    Ok(json!({
        "accounts": sc.account_metadata.len(),
        "global_action_sequence": sc.global_action_sequence,
        "sum_recv_sequence": sum_recv.to_string(),
        "recv_sum_matches_global": sum_recv == sc.global_action_sequence as u128,
    }))
}

/// Why `run_pipeline` did not produce an outcome.
#[derive(Debug, Clone, PartialEq)]
pub enum PipelineError {
    /// Verification failed (the machine aborts with this reason).
    Failed(String),
    /// The `abort` callback said stop (a signed coordinator abort): the running step was killed
    /// and nothing after it ran. `during` names the step.
    Aborted { during: &'static str },
}

impl From<String> for PipelineError {
    fn from(e: String) -> Self {
        PipelineError::Failed(e)
    }
}

impl From<&str> for PipelineError {
    fn from(e: &str) -> Self {
        PipelineError::Failed(e.to_string())
    }
}

/// One pipeline step's external command, cut short if `abort` fires while it runs.
fn step<O: ChainOps>(
    ops: &O,
    cmd: &str,
    during: &'static str,
    abort: &mut impl FnMut(bool) -> bool,
) -> Result<Result<String, String>, PipelineError> {
    match ops.run_long_cancellable(cmd, &mut || abort(false)) {
        Ok(Some(out)) => Ok(Ok(out)),
        Ok(None) => Err(PipelineError::Aborted { during }),
        Err(e) => Ok(Err(e)),
    }
}

/// How the pipeline runs its four external steps.
///
/// - [`PipelineExec::Shell`] (the ceremony, unchanged): `export_cmd` is the operator's shell template and the three
///   tools run as quoted shell strings through `run_long_cancellable`.
/// - [`PipelineExec::Argv`] (the readiness drill, r30 round 4): NOTHING runs through a shell. The export is a fixed
///   `docker run` argument vector built from the explicit `[upstream] export_image` / `export_tools_dir` /
///   `chain_state_db_size_mb` fields ([`drill_export_argv`]), and the tools run by argument vector
///   (`run_argv_cancellable`), so no configured text can smuggle another command into a drill.
#[derive(Debug, Clone)]
pub enum PipelineExec {
    Shell,
    Argv(DrillExport),
}

/// The drill's export: the published Leap 5.0.3 sidecar image and the export tools directory, mounted read-only.
#[derive(Debug, Clone)]
pub struct DrillExport {
    /// Pinned by digest (`name@sha256:<64 hex>`, r30 round 5).
    pub image: String,
    pub tools_dir: PathBuf,
    pub chain_state_db_size_mb: u64,
    /// The docker CLI by absolute path (pinned by sha256 in the drill; never looked up through PATH).
    pub docker_bin: PathBuf,
    /// The LOCAL daemon socket, passed explicitly as `--host unix://<socket>`.
    pub docker_socket: PathBuf,
    /// r30 round 5: the container's name, chosen before it is created and journaled first, so a cancel can stop the
    /// container itself (killing the docker CLI does not stop a daemon-managed container).
    pub container_name: String,
    /// `--cidfile`: docker writes the container id there (it refuses an existing file).
    pub cidfile: PathBuf,
}

/// `<docker_bin> --host unix://<socket>`: the start of every docker argument vector a drill runs.
pub fn drill_docker_prefix(docker_bin: &Path, socket: &Path) -> Vec<String> {
    vec![
        docker_bin.display().to_string(),
        "--host".into(),
        format!("unix://{}", socket.display()),
    ]
}

/// Inside the image: where the sidecar image keeps nodeos and the pinned Leap checkout (the published
/// `leap-sidecar:5.0.3` layout export.sh's preflight checks).
pub const DRILL_EXPORT_NODEOS: &str = "/usr/local/bin/nodeos";
pub const DRILL_EXPORT_XPR_CORE: &str = "/src/leap";
/// export.sh's own timeout for the export nodeos (seconds).
pub const DRILL_EXPORT_TIMEOUT_SECS: u64 = 7200;

/// The fixed `docker run` argument vector of a drill's export: no shell, no network, the snapshot and the tools
/// mounted read-only, output only into the drill's fresh export directory. Err when a host path cannot be expressed
/// in docker's `-v src:dst[:ro]` syntax unambiguously (a `:` or `,` in it, or a relative path).
pub fn drill_export_argv(
    ex: &DrillExport,
    export_dir: &Path,
    snapshot: &Path,
) -> Result<Vec<String>, String> {
    let mount = |p: &Path, what: &str| -> Result<String, String> {
        let s = p.display().to_string();
        if !p.is_absolute() || s.contains(':') || s.contains(',') || s.contains('\n') {
            return Err(format!(
                "{what} {s} cannot be mounted unambiguously (absolute, no ':' or ',')"
            ));
        }
        Ok(s)
    };
    if !ex.docker_bin.is_absolute() || !ex.docker_socket.is_absolute() {
        return Err("docker_bin and docker_socket must be absolute paths".into());
    }
    let name_ok = !ex.container_name.is_empty()
        && ex.container_name.len() <= 64
        && ex
            .container_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !name_ok {
        return Err(format!(
            "container name {:?} is not a plain name",
            ex.container_name
        ));
    }
    let mut argv = drill_docker_prefix(&ex.docker_bin, &ex.docker_socket);
    argv.extend([
        "run".to_string(),
        "--rm".into(),
        "--name".into(),
        ex.container_name.clone(),
        "--cidfile".into(),
        mount(&ex.cidfile, "cidfile")?,
        "--network".into(),
        "none".into(),
    ]);
    argv.extend(vec![
        "-v".into(),
        format!("{}:/out", mount(export_dir, "export dir")?),
        "-v".into(),
        format!("{}:/in/cut.bin:ro", mount(snapshot, "snapshot")?),
        "-v".into(),
        format!("{}:/xce:ro", mount(&ex.tools_dir, "export_tools_dir")?),
        "--entrypoint".into(),
        "bash".into(),
        ex.image.clone(),
        "/xce/export.sh".into(),
        "--nodeos".into(),
        DRILL_EXPORT_NODEOS.into(),
        "--xpr-core".into(),
        DRILL_EXPORT_XPR_CORE.into(),
        "--snapshot".into(),
        "/in/cut.bin".into(),
        "--work-dir".into(),
        "/out/export".into(),
        "--chain-state-db-size-mb".into(),
        ex.chain_state_db_size_mb.to_string(),
        "--timeout-seconds".into(),
        DRILL_EXPORT_TIMEOUT_SECS.to_string(),
        "--deferred-sidecar".into(),
        "/out/deferred-transactions.json".into(),
    ]);
    Ok(argv)
}

/// The ceremony's quoted shell form of a tool's argument vector: byte-for-byte what the pipeline always ran
/// (`'<bin>' '<arg>' …`).
fn quoted(argv: &[String]) -> String {
    argv.iter()
        .map(|a| format!("'{a}'"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Run one tool step in the given mode.
fn tool_step<O: ChainOps>(
    ops: &O,
    exec: &PipelineExec,
    argv: &[String],
    during: &'static str,
    abort: &mut impl FnMut(bool) -> bool,
) -> Result<Result<String, String>, PipelineError> {
    match exec {
        PipelineExec::Shell => step(ops, &quoted(argv), during, abort),
        PipelineExec::Argv(_) => match ops.run_argv_cancellable(argv, &mut || abort(false)) {
            Ok(Some(out)) => Ok(Ok(out)),
            Ok(None) => Err(PipelineError::Aborted { during }),
            Err(e) => Ok(Err(e)),
        },
    }
}

/// Drive the whole #61 pipeline over the cut snapshot. `progress` receives
/// journal-ready evidence blobs between steps; `PipelineError::Failed` is a verification failure
/// (the machine aborts with it). `abort(force)` is asked before every step (force = true) and
/// polled while each external tool runs (force = false: the callback may rate-limit itself); when
/// it returns true the running tool is killed and `PipelineError::Aborted` is returned at once
/// (stage-2 run 3: an abort posted at SNAPSHOTTED was otherwise honoured only after VERIFIED).
/// Idempotent on resume: a completed export (manifest.env + chain_state_history.log present) is
/// re-used; import, compare and fingerprint re-run into fresh arena directories every time.
/// `halt_schedule_pin` (the halt ceremony): the import also reads the cut snapshot (`--leap-snapshot`) and is held to
/// the published schedule hash (`--schedule-sha256`).
#[allow(clippy::too_many_arguments)]
pub fn run_pipeline<O: ChainOps>(
    up: &Upstream,
    ops: &O,
    snapshot: &Path,
    snapshot_sha256: &str,
    cut_height: u64,
    cut_block_id: &str,
    chain_id: &str,
    halt_schedule_pin: Option<&str>,
    progress: impl FnMut(Value),
    abort: impl FnMut(bool) -> bool,
) -> Result<UpstreamOutcome, PipelineError> {
    run_pipeline_exec(
        up,
        ops,
        &PipelineExec::Shell,
        snapshot,
        snapshot_sha256,
        cut_height,
        cut_block_id,
        chain_id,
        halt_schedule_pin,
        progress,
        abort,
    )
}

/// `xpr_import_check <chain_state_history.log> <arena-dir> <checkpoint> <deferred-transactions.json>` (the v2 sidecar,
/// which upstream requires for any checkpoint), and with the halt ceremony `--leap-snapshot <cut snapshot>
/// --schedule-sha256 <published hash>` appended: the converter then reads H's producer schedule from the Leap
/// snapshot's block state, refuses it unless it hashes to the published value, and writes it into the checkpoint, so the
/// checkpoint hash binds the committee. Upstream's halt ceremony refuses to boot from a checkpoint converted without
/// them (and its converter refuses `--leap-snapshot` without `--schedule-sha256`). Without the halt ceremony the vector
/// is exactly what the pipeline always ran.
pub fn import_argv(
    up: &Upstream,
    ship_log: &Path,
    arena: &Path,
    checkpoint: &Path,
    sidecar: &Path,
    leap_snapshot: Option<(&Path, &str)>,
) -> Vec<String> {
    let mut argv: Vec<String> = [
        up.import_bin.display().to_string(),
        ship_log.display().to_string(),
        arena.display().to_string(),
        checkpoint.display().to_string(),
        sidecar.display().to_string(),
    ]
    .into();
    if let Some((snapshot, schedule_sha256)) = leap_snapshot {
        argv.push("--leap-snapshot".into());
        argv.push(snapshot.display().to_string());
        argv.push("--schedule-sha256".into());
        argv.push(schedule_sha256.to_lowercase());
    }
    argv
}

/// [`run_pipeline`] with an explicit [`PipelineExec`]: `Shell` is the ceremony's path, `Argv` the drill's.
#[allow(clippy::too_many_arguments)]
pub fn run_pipeline_exec<O: ChainOps>(
    up: &Upstream,
    ops: &O,
    exec: &PipelineExec,
    snapshot: &Path,
    snapshot_sha256: &str,
    cut_height: u64,
    cut_block_id: &str,
    chain_id: &str,
    halt_schedule_pin: Option<&str>,
    mut progress: impl FnMut(Value),
    mut abort: impl FnMut(bool) -> bool,
) -> Result<UpstreamOutcome, PipelineError> {
    if abort(true) {
        return Err(PipelineError::Aborted {
            during: "before export",
        });
    }
    std::fs::create_dir_all(&up.work_dir)
        .map_err(|e| format!("create upstream work_dir {}: {e}", up.work_dir.display()))?;
    let export_dir = up.work_dir.join(format!("export-{cut_height}"));

    // ---- 1. export.sh: pinned Leap replays the .bin into a SHiP log ----
    let complete = find_file(&export_dir, "chain_state_history.log")
        .zip(find_file(&export_dir, "manifest.env"));
    let (ship_log, manifest_path, export_reused) = match complete {
        Some((log, env)) => {
            progress(json!({
                "upstream_export": "reused completed export from a previous attempt",
                "export_dir": export_dir.display().to_string(),
            }));
            (log, env, true)
        }
        None => {
            fresh_dir(&export_dir)?;
            let started;
            let out = match exec {
                PipelineExec::Shell => {
                    let cmd = up
                        .export_cmd
                        .replace("{snapshot}", &snapshot.display().to_string())
                        .replace("{export_dir}", &export_dir.display().to_string());
                    progress(json!({"upstream_export_cmd": cmd}));
                    started = ops.now_ms();
                    step(ops, &cmd, "export", &mut abort)?
                        .map_err(|e| format!("upstream export_cmd failed: {e}"))?
                }
                PipelineExec::Argv(ex) => {
                    let argv = drill_export_argv(ex, &export_dir, snapshot)?;
                    progress(json!({"upstream_export_argv": argv}));
                    started = ops.now_ms();
                    tool_step(ops, exec, &argv, "export", &mut abort)?.map_err(|e| {
                        format!("export (docker, fixed argument vector) failed: {e}")
                    })?
                }
            };
            let log = find_file(&export_dir, "chain_state_history.log").ok_or(
                "export_cmd succeeded but no chain_state_history.log found under the export dir",
            )?;
            let env = find_file(&export_dir, "manifest.env")
                .ok_or("export_cmd succeeded but no manifest.env found under the export dir")?;
            progress(json!({
                "upstream_export": "ok",
                "output_tail": out.chars().rev().take(400).collect::<String>().chars().rev().collect::<String>(),
                "ship_log": log.display().to_string(),
                "export_wall_ms": ops.now_ms().saturating_sub(started),
            }));
            (log, env, false)
        }
    };
    // The deferred/input-transaction sidecar carries what SHiP cannot: the
    // input-transaction dedupe set (replay protection across the cut) and
    // deferred transactions. The importer restores it atomically with the
    // SHiP rows and the compare gate checks it, so it is mandatory.
    let sidecar = find_file(&export_dir, "deferred-transactions.json").ok_or(
        "export produced no deferred-transactions.json sidecar — run export.sh with \
         --deferred-sidecar /out/deferred-transactions.json on a nodeos build with the \
         deferred-sidecar plugin; without it the migrated chain has no transaction dedupe \
         set (post-cut replay protection) and deferred transactions are lost",
    )?;
    progress(json!({"upstream_sidecar": sidecar.display().to_string()}));
    // Action sequence counters (global_action_sequence, per-account recv/auth/code/abi) come ONLY
    // from the sidecar: SHiP carries none of them. A missing or partial sidecar silently restarts
    // them, which breaks every client that pages history by sequence (upstream issue #101).
    let seq = check_sidecar(&sidecar, chain_id, cut_block_id)?;
    progress(json!({"upstream_sidecar_sequences": seq}));
    let manifest_env = parse_manifest_env(
        &std::fs::read_to_string(&manifest_path)
            .map_err(|e| format!("read {}: {e}", manifest_path.display()))?,
    );
    // Gate: the export consumed exactly the ceremony's cut snapshot.
    match manifest_env.get("INPUT_SNAPSHOT_SHA256") {
        Some(sha) if sha.eq_ignore_ascii_case(snapshot_sha256) => {}
        Some(sha) => {
            return Err(PipelineError::Failed(format!(
                "export manifest INPUT_SNAPSHOT_SHA256 {sha} != cut snapshot sha256 \
                 {snapshot_sha256} — the export did not consume this ceremony's cut"
            )));
        }
        None => return Err("export manifest.env has no INPUT_SNAPSHOT_SHA256".into()),
    }
    progress(json!({"upstream_export_manifest": manifest_env}));
    if abort(true) {
        return Err(PipelineError::Aborted {
            during: "after export",
        });
    }

    // ---- 2. xpr_import_check: SHiP log -> Arena checkpoint + manifest ----
    let checkpoint_path = up.work_dir.join(format!("checkpoint-{cut_height}.bin"));
    let arena_import = up.work_dir.join(format!("arena-import-{cut_height}"));
    fresh_dir(&arena_import)?;
    let _ = std::fs::remove_file(&checkpoint_path);
    let _ = std::fs::remove_file(manifest_json_path(&checkpoint_path));
    let started = ops.now_ms();
    let import_argv = import_argv(
        up,
        &ship_log,
        &arena_import,
        &checkpoint_path,
        &sidecar,
        halt_schedule_pin.map(|pin| (snapshot, pin)),
    );
    let import_out = tool_step(ops, exec, &import_argv, "import", &mut abort)?
        .map_err(|e| format!("xpr_import_check failed: {e}"))?;
    let checkpoint_manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(manifest_json_path(&checkpoint_path))
            .map_err(|e| format!("read checkpoint manifest: {e}"))?,
    )
    .map_err(|e| format!("parse checkpoint manifest: {e}"))?;
    let checkpoint_sha256 = checkpoint_manifest
        .get("checkpoint_sha256")
        .and_then(|v| v.as_str())
        .ok_or("checkpoint manifest missing checkpoint_sha256")?
        .to_string();
    let checkpoint_revision = checkpoint_manifest
        .get("checkpoint_revision")
        .and_then(|v| v.as_u64())
        .ok_or("checkpoint manifest missing checkpoint_revision")?;
    let source_block_id = checkpoint_manifest
        .get("source_block_id")
        .and_then(|v| v.as_str())
        .ok_or("checkpoint manifest missing source_block_id")?
        .to_string();
    progress(json!({
        "upstream_import": {
            "checkpoint": checkpoint_path.display().to_string(),
            "checkpoint_sha256": checkpoint_sha256,
            "checkpoint_revision": checkpoint_revision,
            "source_block_id": source_block_id,
            "summary_tail": import_out.lines().last().unwrap_or(""),
            "import_wall_ms": ops.now_ms().saturating_sub(started),
        }
    }));
    // Gates: the checkpoint is OF the pinned cut.
    if checkpoint_revision != cut_height {
        return Err(PipelineError::Failed(format!(
            "upstream checkpoint revision {checkpoint_revision} != pinned cut height {cut_height}"
        )));
    }
    if !source_block_id.eq_ignore_ascii_case(cut_block_id) {
        return Err(PipelineError::Failed(format!(
            "upstream checkpoint source_block_id {source_block_id} != pinned cut block id \
             {cut_block_id}"
        )));
    }

    if abort(true) {
        return Err(PipelineError::Aborted {
            during: "after import",
        });
    }

    // ---- 3. xpr_19_table_compare: THE verification gate (when staged) ----
    let (compare_stdout, compare_report_path, compare_allowed_mismatch) = match &up.compare_bin {
        Some(bin) => {
            let arena_cmp = up.work_dir.join(format!("arena-compare-{cut_height}"));
            fresh_dir(&arena_cmp)?;
            let report = up
                .work_dir
                .join(format!("compare-report-{cut_height}.json"));
            let _ = std::fs::remove_file(&report);
            let started = ops.now_ms();
            // A non-zero exit (any nodeos-vs-Arena table difference) is a
            // verification FAILURE, unless (rehearsal only) every failing table it names is on
            // the explicit allowlist.
            let compare_argv: Vec<String> = [
                bin.display().to_string(),
                ship_log.display().to_string(),
                checkpoint_path.display().to_string(),
                arena_cmp.display().to_string(),
                chain_id.to_string(),
                sidecar.display().to_string(),
                report.display().to_string(),
            ]
            .into();
            let res = tool_step(ops, exec, &compare_argv, "table compare", &mut abort)?;
            let wall = ops.now_ms().saturating_sub(started);
            match res {
                Ok(out) => {
                    // Exit 0 is not enough: the output must show a matching line for every required
                    // table (a tool that compared nothing, or a different tool, must not certify), except a table
                    // proven empty on both sides (`classify_unreported_tables`).
                    let missing = compare_missing_tables(&out, &[]);
                    let (empty, refused) =
                        classify_unreported_tables(&missing, &out, "passed", &checkpoint_manifest);
                    if !refused.is_empty() {
                        progress(
                            json!({"upstream_19_table_compare": {"result": "INCOMPLETE", "missing_tables": missing, "refused": refused, "output": out}}),
                        );
                        return Err(PipelineError::Failed(format!(
                            "xpr_19_table_compare exited 0 but did not report a matching line for every required table \
                             (missing: {}): not a verification",
                            refused.join(", ")
                        )));
                    }
                    let mut matched = json!({
                        "result": "MATCH",
                        "tables": out.lines().collect::<Vec<_>>(),
                        "report": report.display().to_string(),
                        "compare_wall_ms": wall,
                    });
                    if !empty.is_empty() {
                        matched["empty_on_both_sides"] = json!(empty);
                    }
                    progress(json!({ "upstream_19_table_compare": matched }));
                    (Some(out), Some(report), vec![])
                }
                Err(e) => {
                    let failing = compare_failing_tables(&e);
                    let allow = &up.rehearsal_allow_compare_mismatch;
                    // Allowed only when the table is on the list AND its failure is exactly the known
                    // difference for that table (never "any mismatch in global_property").
                    let mut known: Vec<(String, String)> = vec![];
                    let mut not_allowed: Vec<String> = vec![];
                    for t in &failing {
                        if !allow.contains(t) {
                            not_allowed.push(t.clone());
                            continue;
                        }
                        match known_compare_difference(t, &e, chain_id) {
                            Ok(sig) => known.push((t.clone(), sig)),
                            Err(why) => not_allowed.push(format!("{t} ({why})")),
                        }
                    }
                    let missing = compare_missing_tables(&e, &failing);
                    let (empty, refused) =
                        classify_unreported_tables(&missing, &e, "FAILED", &checkpoint_manifest);
                    if !refused.is_empty()
                        && !allow.is_empty()
                        && not_allowed.is_empty()
                        && !failing.is_empty()
                    {
                        not_allowed.push(format!(
                            "required table(s) not reported: {}",
                            refused.join(", ")
                        ));
                    }
                    if allow.is_empty() || failing.is_empty() || !not_allowed.is_empty() {
                        progress(json!({
                            "upstream_19_table_compare": {
                                "result": "MISMATCH",
                                "failing_tables": failing,
                                "not_allowed": not_allowed,
                                "rehearsal_allow_compare_mismatch": allow,
                                "output": e,
                                "report": report.display().to_string(),
                                "compare_wall_ms": wall,
                            }
                        }));
                        let why = if allow.is_empty() {
                            String::new()
                        } else if failing.is_empty() {
                            " (the failure names no table, so the rehearsal allowlist cannot apply)"
                                .to_string()
                        } else {
                            format!(
                                " (not on the rehearsal allowlist, or not the known difference: {})",
                                not_allowed.join(", ")
                            )
                        };
                        return Err(PipelineError::Failed(format!(
                            "xpr_19_table_compare FAILED — the nodeos SHiP snapshot and the Arena \
                             re-serialization disagree (verification failure){why}: {e}"
                        )));
                    }
                    let mut allowed = json!({
                        "result": "MISMATCH ALLOWED BY REHEARSAL OVERRIDE",
                        "REHEARSAL_ONLY": "upstream.rehearsal_allow_compare_mismatch is set: this is NOT a valid verification for a real cut",
                        "failing_tables": failing,
                        "known_differences": known.iter().map(|(t, sig)| json!({"table": t, "matched": sig})).collect::<Vec<_>>(),
                        "rehearsal_allow_compare_mismatch": allow,
                        "output": e,
                        "report": report.display().to_string(),
                        "compare_wall_ms": wall,
                    });
                    if !empty.is_empty() {
                        allowed["empty_on_both_sides"] = json!(empty);
                    }
                    progress(json!({ "upstream_19_table_compare": allowed }));
                    (Some(e), Some(report), failing)
                }
            }
        }
        None => {
            // VERIFIED means "compared": without the comparison there is no evidence of state
            // equivalence, only a digest of whatever was imported.
            progress(json!({"upstream_19_table_compare": "NOT CONFIGURED: verification refused"}));
            return Err(PipelineError::Failed(
                "upstream.compare_bin is not configured: VERIFIED requires the official table comparison \
                 (xpr_19_table_compare); set compare_bin"
                    .into(),
            ));
        }
    };

    if abort(true) {
        return Err(PipelineError::Aborted {
            during: "after table compare",
        });
    }

    // ---- 4. xpr_state_fingerprint: whole-state root (cross-node golden) ----
    let arena_fp = up.work_dir.join(format!("arena-fingerprint-{cut_height}"));
    fresh_dir(&arena_fp)?;
    let fp_argv: Vec<String> = [
        up.fingerprint_bin.display().to_string(),
        checkpoint_path.display().to_string(),
        arena_fp.display().to_string(),
    ]
    .into();
    let fp_out = tool_step(ops, exec, &fp_argv, "state fingerprint", &mut abort)?
        .map_err(|e| format!("xpr_state_fingerprint failed: {e}"))?;
    let (state_root, fingerprint_tables) = verify::parse_upstream_report(&fp_out);
    progress(json!({
        "upstream_state_fingerprint": {
            "state_root": state_root,
            "tables": fingerprint_tables
                .iter()
                .map(|(n, s)| format!("{n} {s}"))
                .collect::<Vec<_>>(),
        }
    }));
    // A whole-state commitment is part of the evidence (and what the fleet gate compares).
    let root_ok = state_root.as_deref().is_some_and(|r| {
        r.len() >= 16 && r.chars().all(|c| c.is_ascii_hexdigit()) && r.chars().any(|c| c != '0')
    });
    if !root_ok {
        return Err(PipelineError::Failed(format!(
            "xpr_state_fingerprint printed no usable state_root ({state_root:?}): VERIFIED requires a non-empty whole-state commitment"
        )));
    }
    if let Some(golden) = &up.golden_state_root {
        match &state_root {
            Some(root) if root.eq_ignore_ascii_case(golden) => {
                progress(json!({"upstream_golden_state_root": "MATCH"}));
            }
            Some(root) => {
                return Err(PipelineError::Failed(format!(
                    "upstream state_root {root} != published golden {golden}"
                )));
            }
            None => {
                return Err(
                    "golden_state_root configured but xpr_state_fingerprint printed \
                            no state_root"
                        .into(),
                );
            }
        }
    }

    Ok(UpstreamOutcome {
        export_dir,
        ship_log,
        manifest_env,
        export_reused,
        checkpoint_path,
        checkpoint_manifest,
        checkpoint_sha256,
        checkpoint_revision,
        source_block_id,
        compare_stdout,
        compare_report_path,
        compare_allowed_mismatch,
        state_root,
        fingerprint_tables,
    })
}

/// `<checkpoint>.manifest.json`: the manifest xpr_import_check writes next to the checkpoint.
pub fn manifest_json_path(checkpoint: &Path) -> PathBuf {
    PathBuf::from(format!("{}.manifest.json", checkpoint.display()))
}

/// Failing table names in `xpr_19_table_compare` output (stdout and stderr, as the failed
/// command reports them). Every table line is `table <name>: ...`; a matching table prints
/// `rows=N sha256=...`, anything else (`nodeos=... arena=...`, `first differing row ...`) marks
/// the table as failing. Exact names, de-duplicated, in output order.
pub fn compare_failing_tables(output: &str) -> Vec<String> {
    let re = regex::Regex::new(r"(?m)(?:^|[\s:])table ([a-z0-9_]+): (.*)$").expect("static regex");
    let mut failing: Vec<String> = vec![];
    for c in re.captures_iter(output) {
        let (name, rest) = (&c[1], c[2].trim_start());
        if rest.starts_with("rows=") || compare_line_is_field_match(name, rest) {
            continue;
        }
        if !failing.iter().any(|f| f == name) {
            failing.push(name.to_string());
        }
    }
    failing
}

/// Upstream PR #129 from cc8f84fe compares `global_property` field by field (the two rows differ in length by design)
/// and prints `table global_property: equal field by field; ignored the Leap-only fields (...)` instead of `rows=…`.
/// That form counts as a match for `global_property` only; any other table must still print `rows=`.
pub const GLOBAL_PROPERTY_FIELD_MATCH: &str =
    "equal field by field; ignored the Leap-only fields (";

fn compare_line_is_field_match(table: &str, rest: &str) -> bool {
    table == "global_property" && rest.starts_with(GLOBAL_PROPERTY_FIELD_MATCH)
}

/// Every table `xpr_19_table_compare` (PulseVM v1.0.0) reports. A passing comparison must print a
/// matching `table <name>: rows=… sha256=…` line for each (a newer tool may print more).
pub const REQUIRED_COMPARE_TABLES: &[&str] = &[
    "account",
    "account_metadata",
    "code",
    "contract_table",
    "contract_row",
    "contract_index64",
    "contract_index128",
    "contract_index256",
    "contract_index_double",
    "global_property",
    "protocol_state",
    "permission",
    "permission_link",
    "resource_limits",
    "resource_usage",
    "resource_limits_state",
    "resource_limits_config",
    "transaction",
    "dynamic_global_property",
];

/// Tables whose v1.0.0 compare failure has a KNOWN, recognisable signature (the SHiP serializer
/// defects reported upstream). Only these may be named in `rehearsal_allow_compare_mismatch`, and
/// a failure is allowed only when it matches the signature (see `known_compare_difference`).
/// A PulseVM protocol upgrade schedule (rc.27), validated with PulseVM's own rules
/// (`docs/protocol-features.md` §4.1) and its canonical hash (§7): SHA-256 of `PVMUPG01`, the entry count
/// (u32 LE), then each `(protocol_version u32 LE, activation_height u32 LE)`.
#[derive(Debug, Clone, PartialEq)]
pub struct ProtocolSchedule {
    pub entries: Vec<(u32, u32)>,
    pub hash: String,
}

impl ProtocolSchedule {
    pub fn empty() -> Self {
        Self::from_entries(vec![])
    }

    fn from_entries(entries: Vec<(u32, u32)>) -> Self {
        let mut buf = b"PVMUPG01".to_vec();
        buf.extend((entries.len() as u32).to_le_bytes());
        for (v, h) in &entries {
            buf.extend(v.to_le_bytes());
            buf.extend(h.to_le_bytes());
        }
        let hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&buf));
        ProtocolSchedule { entries, hash }
    }

    /// Parse `upgrade.json` bytes exactly as PulseVM does: empty/whitespace or `{}` = empty; unknown fields,
    /// heights 0/1, non-increasing heights or versions, a first version ≤ 1, more than 1,024 entries: rejected.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        if bytes.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(Self::empty());
        }
        // The same typed shape PulseVM deserializes into (unknown AND duplicate fields rejected, u32 bounds, an
        // explicit null list rejected), rc.27 review: a Value parse silently kept the last duplicate key.
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Root {
            #[serde(default)]
            protocol_upgrades: Vec<Entry>,
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Entry {
            protocol_version: u32,
            activation_height: u32,
        }
        let root: Root =
            serde_json::from_slice(bytes).map_err(|e| format!("protocol upgrade schedule: {e}"))?;
        if root.protocol_upgrades.len() > 1024 {
            return Err("protocol upgrade schedule: more than 1,024 entries".into());
        }
        let mut entries: Vec<(u32, u32)> = vec![];
        for (i, e) in root.protocol_upgrades.iter().enumerate() {
            let (ver, height) = (e.protocol_version, e.activation_height);
            if height <= 1 {
                return Err(format!(
                    "protocol_upgrades[{i}]: activation height {height} (0 and 1 are rejected)"
                ));
            }
            match entries.last() {
                None if ver <= 1 => {
                    return Err(format!(
                        "protocol_upgrades[0]: first protocol version {ver} must be > 1"
                    ))
                }
                Some((pv, ph)) if ver <= *pv || height <= *ph => {
                    return Err(format!(
                        "protocol_upgrades[{i}]: versions and heights must strictly increase"
                    ))
                }
                _ => {}
            }
            entries.push((ver, height));
        }
        Ok(Self::from_entries(entries))
    }

    pub fn load(path: Option<&Path>) -> Result<Self, String> {
        match path {
            None => Ok(Self::empty()),
            Some(p) => {
                Self::parse(&std::fs::read(p).map_err(|e| format!("read {}: {e}", p.display()))?)
                    .map_err(|e| format!("{}: {e}", p.display()))
            }
        }
    }

    /// The highest scheduled protocol version (1 when empty).
    pub fn max_version(&self) -> u32 {
        self.entries.last().map(|(v, _)| *v).unwrap_or(1)
    }

    /// Err when an activation falls in (`cut`, `cut + margin`]: the rules would switch while the fleet ignites.
    /// An activation at or below the cut is refused too: a new chain imported at H has no history to activate in.
    pub fn check_against_cut(&self, cut: u64, margin: u64) -> Result<(), String> {
        for (v, h) in &self.entries {
            if (*h as u64) <= cut.saturating_add(margin) {
                return Err(format!("protocol upgrade to version {v} at height {h} is within {margin} blocks of (or before) \
                    the cut height {cut}: move it later, or set upstream.protocol_upgrade_margin_blocks"));
            }
        }
        Ok(())
    }

    /// The schedule as PulseVM's `upgrade.json` (canonical field order).
    pub fn to_json(&self) -> Value {
        json!({"protocol_upgrades": self.entries.iter()
            .map(|(v, h)| json!({"protocol_version": v, "activation_height": h})).collect::<Vec<_>>()})
    }
}

pub const KNOWN_COMPARE_DIFFERENCES: &[&str] = &["contract_index_double", "global_property"];

/// Required tables with no matching line in `output`, excluding `failing` ones.
pub fn compare_missing_tables(output: &str, failing: &[String]) -> Vec<String> {
    REQUIRED_COMPARE_TABLES
        .iter()
        .filter(|t| !failing.iter().any(|f| f == *t))
        .filter(|t| {
            // As in compare_failing_tables: a failed command's first stdout line shares a line with
            // the error prefix.
            let re = regex::Regex::new(&format!(
                r"(?m)(?:^|[\s:])table {}: (.*)$",
                regex::escape(t)
            ))
            .expect("regex");
            let reported = re.captures_iter(output).any(|c| {
                let rest = c[1].trim_start();
                rest.starts_with("rows=") || compare_line_is_field_match(t, rest)
            });
            !reported
        })
        .map(|t| t.to_string())
        .collect()
}

/// Required tables the compare reads from the source SHiP log, each with the `import_summary` field of
/// xpr_import_check's checkpoint manifest that counts the same source rows (the importer decodes every row of every
/// delta of that log and counts each row once, under exactly one of these fields). Only these tables can be
/// `empty on both sides`. Not listed, so a missing line for them is never accepted: `protocol_state` (its summary
/// field counts activated features, not rows) and the two sidecar tables `transaction` and `dynamic_global_property`
/// (the compare always prints a line for them).
const SOURCE_ROW_COUNT_FIELDS: &[(&str, &str)] = &[
    ("account", "accounts"),
    ("account_metadata", "account_metadata"),
    ("code", "code_rows"),
    ("contract_table", "contract_tables"),
    ("contract_row", "contract_rows"),
    ("contract_index64", "index64_rows"),
    ("contract_index128", "index128_rows"),
    ("contract_index256", "index256_rows"),
    ("contract_index_double", "index_double_rows"),
    ("global_property", "global_properties"),
    ("permission", "permissions"),
    ("permission_link", "permission_links"),
    ("resource_limits", "resource_limits"),
    ("resource_usage", "resource_usage"),
    ("resource_limits_state", "resource_states"),
    ("resource_limits_config", "resource_configs"),
];

/// Judge the required tables the compare printed NO line for (`missing`, from [`compare_missing_tables`]).
/// Returns (accepted: `{table, evidence}` records, refused: `"<table> (<reason>)"`).
///
/// Why an absence can mean "empty on both sides": `xpr_19_table_compare` loops over its fixed table list and, for
/// each, prints `table <name>: rows=…` when both sides hash equal and are present, a `nodeos=… arena=…` line when they
/// differ, and NOTHING only when the table is absent from the source SHiP log AND from Arena's re-serialization (a
/// full-state SHiP log carries no delta for an empty table). It has no other skip: every error returns before the
/// loop, and its closing line (`… nodeos/Arena comparison passed` on exit 0, `… FAILED` otherwise) is printed only
/// after it. The output alone cannot tell that apart from a tool that skipped a table, so an absence is accepted only
/// with all of:
/// - the closing line for this exit status (`completed_word`: `passed` or `FAILED`), so the loop ran to its end;
/// - a table whose source rows the importer counts ([`SOURCE_ROW_COUNT_FIELDS`]);
/// - the checkpoint manifest this run's import wrote (already bound to the cut's height and block id) showing
///   `import_summary.<field> = 0`: the importer read the same SHiP log and found no row for it.
///
/// A count above 0 (the source has rows: the compare skipped or lost the table), a missing count, or a missing closing
/// line is refused, naming the table and the reason.
pub fn classify_unreported_tables(
    missing: &[String],
    output: &str,
    completed_word: &str,
    checkpoint_manifest: &Value,
) -> (Vec<Value>, Vec<String>) {
    let completed = regex::Regex::new(&format!(
        r"\d+-table nodeos/Arena comparison {}\b",
        regex::escape(completed_word)
    ))
    .expect("regex")
    .is_match(output);
    let mut accepted = vec![];
    let mut refused = vec![];
    for t in missing {
        let Some((_, field)) = SOURCE_ROW_COUNT_FIELDS.iter().find(|(n, _)| n == t) else {
            refused.push(if matches!(t.as_str(), "transaction" | "dynamic_global_property") {
                format!("{t} (the compare always prints this table: no line means it was not compared)")
            } else {
                format!("{t} (the importer reports no source row count for this table, so its absence cannot be shown to mean empty)")
            });
            continue;
        };
        if !completed {
            refused.push(format!(
                "{t} (no closing 'nodeos/Arena comparison {completed_word}' line: the compare may not have reached it)"
            ));
            continue;
        }
        match checkpoint_manifest
            .get("import_summary")
            .and_then(|s| s.get(*field))
            .and_then(Value::as_u64)
        {
            Some(0) => accepted.push(json!({
                "table": t,
                "evidence": format!(
                    "empty on both sides: no compare line, the compare completed, and the importer counted \
                     import_summary.{field} = 0 source rows"
                ),
            })),
            Some(n) => refused.push(format!(
                "{t} (the source has {n} rows for it, import_summary.{field}, but the compare printed no line: \
                 it skipped or lost the table)"
            )),
            None => refused.push(format!(
                "{t} (the checkpoint manifest has no import_summary.{field} row count to show the source has no rows \
                 for it)"
            )),
        }
    }
    (accepted, refused)
}

/// Does `table`'s failure in the compare output match its KNOWN v1.0.0 difference? Ok(description)
/// or Err(why not). The signatures, from the stage-2 cut:
/// - `contract_index_double`: present on the nodeos side, absent on the Arena side (`arena=None`):
///   Arena does not serialize that table at all. A table that exists on both sides with different
///   rows is NOT this difference.
/// - `global_property`: one row on each side, and the first differing row is exactly 14 bytes
///   shorter on the Arena side (157 vs 143 on v1.0.0: the proposed-schedule envelope and the
///   trailing configuration fields the declared ABI has and the serializer omits). Any other row
///   count or size difference is a different defect.
pub fn known_compare_difference(
    table: &str,
    output: &str,
    chain_id: &str,
) -> Result<String, String> {
    let re = regex::Regex::new(&format!(
        r"table {}: nodeos=(Some\(TableReport \{{ rows: (\d+)[^)]*\)|None) arena=(Some\(TableReport \{{ rows: (\d+)[^)]*\)|None)",
        regex::escape(table)
    ))
    .expect("regex");
    let c = re
        .captures(output)
        .ok_or("no nodeos=/arena= report line for it")?;
    let rows = |i: usize| c.get(i).and_then(|m| m.as_str().parse::<u64>().ok());
    let (nodeos_none, arena_none) = (&c[1] == "None", &c[3] == "None");
    match table {
        "contract_index_double" => {
            if !nodeos_none && arena_none {
                Ok("known: Arena does not serialize contract_index_double (nodeos rows present, arena=None)".into())
            } else {
                Err("not the known difference: the table exists on the Arena side too (a real mismatch)".into())
            }
        }
        "global_property" => {
            if nodeos_none || arena_none || rows(2) != Some(1) || rows(4) != Some(1) {
                return Err("not the known difference: expected one row on each side".into());
            }
            global_property_known_difference(output, chain_id)
        }
        other => Err(format!("{other} has no known difference")),
    }
}

/// Where PulseVM v1.0.0's Arena serialization of the `global_property` row omits bytes that nodeos writes (rc.31 review
/// L3, measured on the recorded v1.0.0 compare log): 6 bytes right after the first byte, and 8 more bytes 54 bytes into
/// what remains (in front of the configuration's tail and the chain_id). 6 + 8 = the 14-byte size difference.
const GP_OMIT_FIRST: (usize, usize) = (1, 6);
const GP_OMIT_SECOND: (usize, usize) = (54, 8);
/// The compared prefix must reach this far into the Arena row: past the chain parameters and into the chain_id
/// (which starts at Arena byte 66), so a different chain or different parameters can never match.
const GP_MIN_COMPARED: usize = 70;
/// Round 3 (review L3): the omitted spans are PINNED to the values v1.0.0's nodeos rows carry (recorded log), not just
/// dropped: 6 zero bytes, then `58 02 00 00 80 53 3b 00`.
const GP_OMITTED_FIRST: [u8; 6] = [0, 0, 0, 0, 0, 0];
const GP_OMITTED_SECOND: [u8; 8] = [0x58, 0x02, 0x00, 0x00, 0x80, 0x53, 0x3b, 0x00];
/// Where the chain_id starts in the Arena row.
const GP_ARENA_CHAIN_ID_AT: usize = 66;
/// Upstream 23f72161 `redenominate_cpu_caps` (xpr_import.rs POINT_MAX_BLOCK_CPU_USAGE, POINT_MAX_TRANSACTION_CPU_USAGE,
/// POINT_MIN_TRANSACTION_CPU_USAGE): Arena byte offset of each u32 (little endian) and the exact value it must carry.
/// Offsets measured on a 23f72161 compare (max_block_cpu_usage, max_transaction_cpu_usage, min_transaction_cpu_usage).
const GP_CPU_CAPS: [(usize, u32); 3] = [(34, 3_000_000_000), (42, 1_000_000_000), (46, 100_000)];

/// rc.31 review L3: the global_property known difference, judged on the BYTES, not only the size. Only the
/// `table global_property: first differing row` section of the output is read (never another table's lines). Both rows
/// must be present with nodeos exactly 14 bytes longer, and the printed nodeos row with the two known omissions removed
/// must equal the printed Arena row over at least `GP_MIN_COMPARED` bytes (chain parameters and the chain_id prefix).
/// Missing hex, a size difference other than 14 or any other differing byte is a real mismatch. Used by the drill's
/// `known_gaps_only` class and by the ceremony's rehearsal allowlist alike.
fn global_property_known_difference(output: &str, chain_id: &str) -> Result<String, String> {
    let mut section = String::new();
    let mut inside = false;
    for line in output.lines() {
        if line.starts_with("table ") {
            inside = line.starts_with("table global_property: first differing row");
            continue;
        }
        if inside {
            section.push_str(line);
            section.push('\n');
        }
    }
    if section.is_empty() {
        return Err(
            "not the known difference: no global_property row section in the output".into(),
        );
    }
    let side = |name: &str| -> Option<(u64, Vec<u8>)> {
        let c = regex::Regex::new(&format!(
            r"(?m)^\s*{name} present=true bytes=(\d+) hex=([0-9a-fA-F]+)"
        ))
        .expect("regex")
        .captures(&section)?;
        let hex = &c[2];
        let even = &hex[..hex.len() - hex.len() % 2];
        Some((c[1].parse().ok()?, hex::decode(even).ok()?))
    };
    let (Some((n, nb)), Some((a, ab))) = (side("nodeos"), side("arena")) else {
        return Err("not the known difference: the global_property section lacks a row size and hex for both sides".into());
    };
    if n != a + 14 {
        return Err(format!("not the known difference: row sizes nodeos {n} / arena {a} (expected Arena exactly 14 bytes shorter)"));
    }
    let (o1, l1) = GP_OMIT_FIRST;
    let (o2, l2) = GP_OMIT_SECOND;
    if nb.len() < o1 + l1 {
        return Err(
            "not the known difference: the printed nodeos row is too short to compare".into(),
        );
    }
    if nb[o1..o1 + l1] != GP_OMITTED_FIRST {
        return Err(
            "not the known difference: the first omitted span is not the recorded v1.0.0 value"
                .into(),
        );
    }
    let mut stripped: Vec<u8> = nb[..o1].iter().chain(&nb[o1 + l1..]).copied().collect();
    if stripped.get(o2..o2 + l2) != Some(&GP_OMITTED_SECOND[..]) {
        return Err(
            "not the known difference: the second omitted span is not the recorded v1.0.0 value"
                .into(),
        );
    }
    if stripped.len() >= o2 + l2 {
        stripped.drain(o2..o2 + l2);
    } else {
        return Err(
            "not the known difference: the printed nodeos row is too short to compare".into(),
        );
    }
    // Upstream 23f72161 (PR #129) redenominates the three CPU caps on conversion (xpr_import.rs `redenominate_cpu_caps`:
    // XPR microseconds -> PulseVM points), so the Arena row carries fixed point values where nodeos carries the source's
    // microseconds. Accepted only when the Arena carries EXACTLY those pinned constants; the nodeos side is the source's.
    let mut cpu_caps_redenominated = false;
    if GP_CPU_CAPS
        .iter()
        .all(|(at, v)| ab.get(*at..*at + 4) == Some(&v.to_le_bytes()[..]))
        && GP_CPU_CAPS.iter().all(|(at, _)| stripped.len() >= at + 4)
    {
        for (at, _) in GP_CPU_CAPS {
            stripped[at..at + 4].copy_from_slice(&ab[at..at + 4]);
        }
        cpu_caps_redenominated = true;
    }
    let len = stripped.len().min(ab.len());
    if len < GP_MIN_COMPARED {
        return Err(format!("not the known difference: only {len} comparable bytes printed (need {GP_MIN_COMPARED}, through the chain_id prefix)"));
    }
    // The chain_id against the configured source chain_id, as far as the tool prints it (the rest is unchecked: DESIGN).
    let want = hex::decode(chain_id.trim())
        .map_err(|_| "not the known difference: the configured chain_id is not hex".to_string())?;
    let seen = &ab[GP_ARENA_CHAIN_ID_AT.min(ab.len())..];
    let k = seen.len().min(want.len());
    if k == 0 || seen[..k] != want[..k] {
        return Err("not the known difference: the global_property row's chain_id is not the configured source chain_id".into());
    }
    if stripped[..len] != ab[..len] {
        let at = (0..len).find(|i| stripped[*i] != ab[*i]).unwrap_or(0);
        return Err(format!("not the known difference: with the 14 known bytes removed the rows still differ at Arena byte {at}"));
    }
    // Round 4 (review LOW-1): when the tool prints WHOLE rows (no `...`, the decoded length equals `bytes=`), the whole
    // row is checked: equal after the transformation (so the full chain_id and the configuration tail are compared), the
    // full 32-byte chain_id equals the configured one, and each row hashes to its side's printed table digest (the
    // tool's framing: present byte, uvarint length, payload), so the printed rows are the rows the digests cover.
    let full = nb.len() as u64 == n && ab.len() as u64 == a;
    if full {
        if stripped != ab {
            return Err(
                "not the known difference: the whole rows differ beyond the 14 known bytes".into(),
            );
        }
        if ab.get(GP_ARENA_CHAIN_ID_AT..GP_ARENA_CHAIN_ID_AT + 32) != Some(&want[..]) {
            return Err("not the known difference: the row's full chain_id is not the configured source chain_id".into());
        }
        let digest = |row: &[u8]| {
            let mut h = <sha2::Sha256 as sha2::Digest>::new();
            sha2::Digest::update(&mut h, [1u8]);
            let mut l = row.len() as u64;
            loop {
                let mut b = (l as u8) & 0x7f;
                l >>= 7;
                if l != 0 {
                    b |= 0x80;
                }
                sha2::Digest::update(&mut h, [b]);
                if l == 0 {
                    break;
                }
            }
            sha2::Digest::update(&mut h, row);
            hex::encode(sha2::Digest::finalize(h))
        };
        let re = regex::Regex::new(
            r#"table global_property: nodeos=Some\(TableReport \{ rows: 1, sha256: "([0-9a-f]{64})" \}\) arena=Some\(TableReport \{ rows: 1, sha256: "([0-9a-f]{64})" \}\)"#,
        )
        .expect("regex");
        let Some(c) = re.captures(output) else {
            return Err(
                "not the known difference: whole rows printed but no table digests to bind them to"
                    .into(),
            );
        };
        if digest(&nb) != c[1] || digest(&ab) != c[2] {
            return Err(
                "not the known difference: the printed rows do not hash to the table digests"
                    .into(),
            );
        }
        return Ok(format!("known: global_property row {n} bytes on nodeos, {a} on Arena; whole rows equal once the 14 bytes v1.0.0 omits are removed{}, chain_id and digests verified", gp_caps_note(cpu_caps_redenominated)));
    }
    Ok(format!("known: global_property row {n} bytes on nodeos, {a} on Arena; equal over {len} printed bytes (of {a}: the tool prints 96 per row) once the 14 bytes v1.0.0 omits are removed{}", gp_caps_note(cpu_caps_redenominated)))
}

fn gp_caps_note(redenominated: bool) -> &'static str {
    if redenominated {
        " and the three CPU caps carry upstream's pinned point values (3e9/1e9/1e5)"
    } else {
        ""
    }
}

/// What still stands between an upstream ignition and an XPR MAINNET cutover (docs/UPSTREAM-ASKS.md). Kept as
/// data: an upstream ignite is refused for XPR mainnet while this is non-empty, and a rehearsal
/// ignite journals it as warnings every time.
pub fn ignite_pending_reasons() -> Vec<&'static str> {
    vec![
        "new chain_id: it must be settable at genesis and published before H (U-1: PulseVM \
         v1.0.0 signs with the blockchain id metalgo derives at chain creation, so the id is \
         only known after H and wallets, exchanges and the signed event cannot pin it)",
        "PulseVM must enforce TAPOS (U-7: Leap parity; block-summary ring checked at admission \
         and block application); with a new chain_id this is not the replay defence",
        "imported accounts must be billed CPU in the units their limits are in (#106: \
         PulseVM v1.0.0 bills metering points against microsecond limits, so accounts run \
         out of CPU within seconds of the cut)",
        "every producer must sign with its own registered key (#107: the migrated system \
         contract re-elects producers at the first onblock and a node whose key differs \
         stops producing). PulseVM seeds schedule v0 with each node's OWN producer_name, so \
         nodes cannot boot under their own names: [producer_identity] per-node boots every \
         node as genesis_producer and each node switches to its own name by a restart once \
         the elected schedule is active (src/identity.rs; one restart per validator)",
        "a fleet-wide commit point: the target must not produce or admit transactions until \
         a fleet-signed COMMIT exists (#113, sealed start; docs/DESIGN-authority-boundary.md), \
         or a partial abort can leave two writable chains",
        "a producer election must not be able to halt the chain (#122: the migrated system contract \
         keeps electing the schedule; one that leaves out every validator's producer means nobody \
         can build again, and kickbp, unregprod or a vote change can trigger it)",
    ]
}

// ------------------------------------------------- boot from the checkpoint --

/// The anchor block the migrated chain starts from: the FULL packed `signed_block` at the cut,
/// every transaction receipt included. Upstream's `xpr_attach_source_block` refuses a boundary
/// block with transactions and a block emptied of them fails the controller's transaction_mroot
/// check; the controller itself accepts the complete block (proven on the stage-2 rig, PulseVM
/// v1.0.0). Built here from nodeos `get_block` JSON and bound to the cut by its computed id.
#[derive(Debug, Clone)]
pub struct PackedBlock {
    pub bytes: Vec<u8>,
    /// sha256(header) with the first 4 bytes replaced by the block number (Antelope block id).
    pub id: String,
    pub block_num: u32,
    pub receipts: usize,
}

fn varuint32(out: &mut Vec<u8>, mut n: u64) {
    loop {
        let mut b = (n & 0x7f) as u8;
        n >>= 7;
        if n != 0 {
            b |= 0x80;
        }
        out.push(b);
        if n == 0 {
            break;
        }
    }
}

fn hex_field(v: &Value, k: &str) -> Result<Vec<u8>, String> {
    let s = v
        .get(k)
        .and_then(|x| x.as_str())
        .ok_or_else(|| format!("block JSON missing {k}"))?;
    hex::decode(s).map_err(|e| format!("block {k} is not hex: {e}"))
}

fn u64_field(v: &Value, k: &str) -> Result<u64, String> {
    let f = v.get(k).ok_or_else(|| format!("block JSON missing {k}"))?;
    f.as_u64()
        .or_else(|| f.as_str().and_then(|s| s.parse().ok()))
        .ok_or_else(|| format!("block {k} is not a number: {f}"))
}

fn bytes_field(out: &mut Vec<u8>, b: &[u8]) {
    varuint32(out, b.len() as u64);
    out.extend_from_slice(b);
}

/// Antelope `name` -> u64 (the standard 5-bit packing, 13th char 4 bits).
pub fn name_to_u64(s: &str) -> Result<u64, String> {
    if s.len() > 13 {
        return Err(format!("name {s:?} is longer than 13 characters"));
    }
    let sym = |c: u8| -> Result<u64, String> {
        match c {
            b'a'..=b'z' => Ok((c - b'a') as u64 + 6),
            b'1'..=b'5' => Ok((c - b'1') as u64 + 1),
            b'.' => Ok(0),
            _ => Err(format!(
                "name {s:?} has an invalid character {:?}",
                c as char
            )),
        }
    };
    let mut v = 0u64;
    for (i, c) in s.bytes().enumerate() {
        let x = sym(c)?;
        if i < 12 {
            v |= (x & 0x1f) << (64 - 5 * (i + 1));
        } else {
            if x > 0x0f {
                return Err(format!("name {s:?}: 13th character must be in [.1-5a-j]"));
            }
            v |= x & 0x0f;
        }
    }
    Ok(v)
}

/// `YYYY-MM-DDTHH:MM:SS[.mmm]` (UTC) -> Antelope block_timestamp slot (500 ms since 2000-01-01).
pub fn block_timestamp_slot(ts: &str) -> Result<u32, String> {
    let bad = || format!("block timestamp {ts:?} is not YYYY-MM-DDTHH:MM:SS[.mmm]");
    let ts = ts.trim_end_matches('Z');
    let (date, time) = ts.split_once('T').ok_or_else(bad)?;
    let d: Vec<i64> = date
        .split('-')
        .map(|x| x.parse().map_err(|_| bad()))
        .collect::<Result<_, _>>()?;
    let (hms, frac) = time.split_once('.').unwrap_or((time, "0"));
    let t: Vec<i64> = hms
        .split(':')
        .map(|x| x.parse().map_err(|_| bad()))
        .collect::<Result<_, _>>()?;
    if d.len() != 3
        || t.len() != 3
        || frac.is_empty()
        || frac.len() > 3
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(bad());
    }
    let ms_frac: i64 = format!("{frac:0<3}").parse().map_err(|_| bad())?;
    // days_from_civil (H. Hinnant), proleptic Gregorian.
    let (y, m, day) = (d[0] - if d[1] <= 2 { 1 } else { 0 }, d[1], d[2]);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let ms = ((days * 24 + t[0]) * 60 + t[1]) * 60_000 + t[2] * 1000 + ms_frac;
    let since = ms - 946_684_800_000;
    if since < 0 || since % 500 != 0 {
        return Err(format!(
            "block timestamp {ts:?} is not on a 500 ms slot after 2000-01-01"
        ));
    }
    u32::try_from(since / 500).map_err(|_| bad())
}

/// `SIG_K1_…` / `SIG_R1_…` -> variant index + 65 bytes, checksum verified
/// (ripemd160(sig ‖ "K1"/"R1")[..4]).
pub fn pack_signature(sig: &str) -> Result<Vec<u8>, String> {
    use ripemd::Digest as _;
    let (idx, kind, b58) = if let Some(r) = sig.strip_prefix("SIG_K1_") {
        (0u8, "K1", r)
    } else if let Some(r) = sig.strip_prefix("SIG_R1_") {
        (1u8, "R1", r)
    } else {
        return Err(format!(
            "unsupported signature {sig:?} (only SIG_K1_ / SIG_R1_)"
        ));
    };
    let raw = bs58::decode(b58)
        .into_vec()
        .map_err(|e| format!("signature base58: {e}"))?;
    if raw.len() != 69 {
        return Err(format!(
            "signature decodes to {} bytes, expected 69",
            raw.len()
        ));
    }
    let mut h = ripemd::Ripemd160::new();
    h.update(&raw[..65]);
    h.update(kind.as_bytes());
    if h.finalize()[..4] != raw[65..] {
        return Err(format!("signature {sig:.24}… has a bad checksum"));
    }
    let mut out = vec![idx];
    out.extend_from_slice(&raw[..65]);
    Ok(out)
}

/// `[[type, "hex"], …]` (header/block extensions) -> vector<pair<uint16, bytes>>.
fn pack_extensions(out: &mut Vec<u8>, v: Option<&Value>, what: &str) -> Result<(), String> {
    let exts = match v {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(a)) => a.clone(),
        Some(other) => return Err(format!("block {what} is not an array: {other}")),
    };
    varuint32(out, exts.len() as u64);
    for e in exts {
        let (t, data) = match &e {
            Value::Array(p) if p.len() == 2 => (p[0].as_u64(), p[1].as_str()),
            Value::Object(o) => (
                o.get("type").and_then(|x| x.as_u64()),
                o.get("data").and_then(|x| x.as_str()),
            ),
            _ => (None, None),
        };
        let (t, data) = t
            .zip(data)
            .ok_or_else(|| format!("block {what} entry {e} is not [type, hex]"))?;
        out.extend_from_slice(
            &u16::try_from(t)
                .map_err(|_| format!("{what} type {t} > u16"))?
                .to_le_bytes(),
        );
        bytes_field(
            out,
            &hex::decode(data).map_err(|e| format!("{what} data: {e}"))?,
        );
    }
    Ok(())
}

/// Pack a nodeos `get_block` JSON (Leap 5 legacy block) into its wire `signed_block`, and check it
/// is self-consistent: every packed transaction id must equal sha256(packed_trx) (uncompressed).
/// The caller binds the result to the cut by comparing `id`.
pub fn pack_signed_block(block: &Value) -> Result<PackedBlock, String> {
    use sha2::Digest as _;
    let mut out = Vec::new();
    let ts = block
        .get("timestamp")
        .and_then(|x| x.as_str())
        .ok_or("block JSON missing timestamp")?;
    out.extend_from_slice(&block_timestamp_slot(ts)?.to_le_bytes());
    let producer = block
        .get("producer")
        .and_then(|x| x.as_str())
        .ok_or("block JSON missing producer")?;
    out.extend_from_slice(&name_to_u64(producer)?.to_le_bytes());
    out.extend_from_slice(
        &u16::try_from(u64_field(block, "confirmed")?)
            .map_err(|_| "confirmed > u16")?
            .to_le_bytes(),
    );
    let previous = hex_field(block, "previous")?;
    for (k, b) in [
        ("previous", &previous),
        ("transaction_mroot", &hex_field(block, "transaction_mroot")?),
        ("action_mroot", &hex_field(block, "action_mroot")?),
    ] {
        if b.len() != 32 {
            return Err(format!("block {k} is {} bytes, expected 32", b.len()));
        }
        out.extend_from_slice(b);
    }
    out.extend_from_slice(
        &u32::try_from(u64_field(block, "schedule_version")?)
            .map_err(|_| "schedule_version > u32")?
            .to_le_bytes(),
    );
    match block.get("new_producers") {
        None | Some(Value::Null) => out.push(0),
        Some(_) => {
            return Err(
                "the cut block carries a producer schedule change (new_producers): not supported \
                        as a migration anchor — choose a cut without a schedule change"
                    .into(),
            )
        }
    }
    pack_extensions(
        &mut out,
        block.get("header_extensions"),
        "header_extensions",
    )?;
    let header_len = out.len();
    let sig = block
        .get("producer_signature")
        .and_then(|x| x.as_str())
        .ok_or("block JSON missing producer_signature")?;
    out.extend_from_slice(&pack_signature(sig)?);
    let txs = block
        .get("transactions")
        .and_then(|x| x.as_array())
        .ok_or("block JSON missing transactions[] (need the full block with receipts)")?;
    varuint32(&mut out, txs.len() as u64);
    for (i, t) in txs.iter().enumerate() {
        let status = match t.get("status").and_then(|x| x.as_str()) {
            Some("executed") => 0u8,
            Some("soft_fail") => 1,
            Some("hard_fail") => 2,
            Some("delayed") => 3,
            Some("expired") => 4,
            other => return Err(format!("receipt {i}: unknown status {other:?}")),
        };
        out.push(status);
        out.extend_from_slice(
            &u32::try_from(u64_field(t, "cpu_usage_us")?)
                .map_err(|_| "cpu_usage_us > u32")?
                .to_le_bytes(),
        );
        varuint32(&mut out, u64_field(t, "net_usage_words")?);
        match t.get("trx") {
            Some(Value::String(id)) => {
                let id = hex::decode(id).map_err(|e| format!("receipt {i}: trx id: {e}"))?;
                if id.len() != 32 {
                    return Err(format!("receipt {i}: trx id is {} bytes", id.len()));
                }
                out.push(0);
                out.extend_from_slice(&id);
            }
            Some(trx @ Value::Object(_)) => {
                out.push(1);
                let sigs = trx
                    .get("signatures")
                    .and_then(|x| x.as_array())
                    .ok_or_else(|| format!("receipt {i}: no signatures"))?;
                varuint32(&mut out, sigs.len() as u64);
                for s in sigs {
                    out.extend_from_slice(&pack_signature(
                        s.as_str()
                            .ok_or_else(|| format!("receipt {i}: signature not a string"))?,
                    )?);
                }
                let comp = match trx.get("compression").and_then(|x| x.as_str()) {
                    Some("none") | None => 0u8,
                    Some("zlib") => 1,
                    Some(o) => return Err(format!("receipt {i}: unknown compression {o:?}")),
                };
                out.push(comp);
                let cfd = hex::decode(
                    trx.get("packed_context_free_data")
                        .and_then(|x| x.as_str())
                        .unwrap_or(""),
                )
                .map_err(|e| format!("receipt {i}: packed_context_free_data: {e}"))?;
                bytes_field(&mut out, &cfd);
                let packed =
                    hex_field(trx, "packed_trx").map_err(|e| format!("receipt {i}: {e}"))?;
                if comp == 0 {
                    if let Some(want) = trx.get("id").and_then(|x| x.as_str()) {
                        let got = hex::encode(sha2::Sha256::digest(&packed));
                        if !got.eq_ignore_ascii_case(want) {
                            return Err(format!(
                                "receipt {i}: sha256(packed_trx) {got} != transaction id {want}"
                            ));
                        }
                    }
                }
                bytes_field(&mut out, &packed);
            }
            other => return Err(format!("receipt {i}: unsupported trx {other:?}")),
        }
    }
    pack_extensions(&mut out, block.get("block_extensions"), "block_extensions")?;
    let prev_num = u32::from_be_bytes(previous[..4].try_into().expect("32 bytes"));
    let block_num = prev_num
        .checked_add(1)
        .ok_or("previous block number overflows")?;
    let mut digest: [u8; 32] = sha2::Sha256::digest(&out[..header_len]).into();
    digest[..4].copy_from_slice(&block_num.to_be_bytes());
    Ok(PackedBlock {
        bytes: out,
        id: hex::encode(digest),
        block_num,
        receipts: txs.len(),
    })
}

/// The three files a PulseVM v1.0.0 node boots a migrated chain from, written into the
/// upstream work dir and journaled by hash.
#[derive(Debug, Clone)]
pub struct BootArtifacts {
    pub manifest: PathBuf,
    pub manifest_sha256: String,
    pub genesis: PathBuf,
    pub genesis_sha256: String,
    pub chain_config: PathBuf,
    pub chain_config_sha256: String,
    /// Per-node identity: the config this node switches to (its own producer_name) once the successor's active
    /// schedule names its producer. None = shared identity, the genesis producer, or a validator without a producer.
    pub own_chain_config: Option<(PathBuf, String)>,
    pub source_block_bytes: usize,
    pub source_block_receipts: usize,
}

/// Deterministic artifact paths for a cut (a resumed agent re-derives them).
pub fn boot_paths(up: &Upstream, cut_height: u64) -> (PathBuf, PathBuf, PathBuf) {
    (
        up.work_dir.join(format!("boot-{cut_height}.manifest.json")),
        up.work_dir
            .join(format!("migration-genesis-{cut_height}.json")),
        up.work_dir.join(format!("chain-config-{cut_height}.json")),
    )
}

/// `chain-config-<h>.json` -> `chain-config-<h>.own.json`: per-node identity's post-switch config.
pub fn own_config_path(boot: &Path) -> PathBuf {
    boot.with_extension("own.json")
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

/// `private`: the file holds signer material (see `crate::secrets::write_file`).
fn write_json(path: &Path, v: &Value, private: bool) -> Result<String, String> {
    use sha2::Digest as _;
    let text = serde_json::to_string_pretty(v).expect("json") + "\n";
    crate::secrets::write_file(path, text.as_bytes(), private)?;
    Ok(hex::encode(sha2::Sha256::digest(text.as_bytes())))
}

/// Build the boot manifest (checkpoint manifest + the FULL source cut block), the migration
/// genesis (base + `migration_checkpoint_sha256`) and the chain config (base +
/// `migration_checkpoint` + `migration_manifest`). `source_block` is nodeos `get_block` JSON
/// for the cut; its packed id must equal `cut_block_id`.
///
/// `halt_schedule_pin` (the halt ceremony): the chain config also carries `migration_local_checkpoint_sha256` = this
/// node's OWN conversion's checkpoint sha256 (upstream's restore gate refuses a migration boot unless that value equals
/// the genesis pin and the manifest's checkpoint hash, so a validator never boots from a checkpoint it only received),
/// and the genesis carries `migration_schedule_sha256` = the published schedule hash (part of the ceremony chain id the
/// confirmations bind; upstream refuses a migration genesis without it).
pub fn build_boot_artifacts(
    up: &Upstream,
    outcome: &UpstreamOutcome,
    source_block: &Value,
    cut_height: u64,
    cut_block_id: &str,
    chain_id: &str,
    halt_schedule_pin: Option<&str>,
    identity: Option<&crate::identity::ProducerIdentity>,
) -> Result<BootArtifacts, String> {
    let packed = pack_signed_block(source_block)
        .map_err(|e| format!("cannot pack the source cut block: {e}"))?;
    if packed.block_num as u64 != cut_height || !packed.id.eq_ignore_ascii_case(cut_block_id) {
        return Err(format!(
            "the packed source block is not the cut: computed id {} (block {}) != cut block id {cut_block_id} \
             (block {cut_height}) — wrong block, or the JSON is not a faithful get_block",
            packed.id, packed.block_num
        ));
    }
    let mut manifest = outcome.checkpoint_manifest.clone();
    let m = manifest
        .as_object_mut()
        .ok_or("checkpoint manifest is not a JSON object")?;
    if let Some(src) = m.get("source_chain_id").and_then(|v| v.as_str()) {
        if !chain_id.is_empty() && !src.eq_ignore_ascii_case(chain_id) {
            return Err(format!(
                "checkpoint manifest source_chain_id {src} is not this chain ({chain_id})"
            ));
        }
    }
    m.insert("source_block".into(), json!(hex::encode(&packed.bytes)));
    let (manifest_path, genesis_path, config_path) = boot_paths(up, cut_height);
    // The manifest and the genesis are SHARED artifacts (identical on every validator, handed to
    // chain creation): signer material in either is refused outright.
    if crate::secrets::has_private_key(&manifest) {
        return Err("the checkpoint manifest contains something that looks like a private key: refusing to build a shared boot artifact from it".into());
    }
    let manifest_sha256 = write_json(&manifest_path, &manifest, false)?;

    let base = up
        .genesis_base
        .as_ref()
        .ok_or("upstream.genesis_base is not set")?;
    let mut genesis = read_json_object(base, "upstream.genesis_base")?;
    for k in ["initial_timestamp", "initial_key", "initial_configuration"] {
        if !genesis.contains_key(k) {
            return Err(format!(
                "upstream.genesis_base {} has no {k}",
                base.display()
            ));
        }
    }
    genesis.insert(
        "migration_checkpoint_sha256".into(),
        json!(outcome.checkpoint_sha256),
    );
    if let Some(pin) = halt_schedule_pin {
        let pin = crate::halt::hex64(pin).ok_or_else(|| {
            format!("the published schedule hash {pin:?} is not 64 hex characters")
        })?;
        genesis.insert("migration_schedule_sha256".into(), json!(pin));
    }
    let genesis = Value::Object(genesis);
    if crate::secrets::has_private_key(&genesis) {
        return Err(format!(
            "upstream.genesis_base {} contains a private key: the migration genesis is shared with every validator \
             and chain creation; it may carry initial_key (a PUBLIC key) only",
            base.display()
        ));
    }
    let genesis_sha256 = write_json(&genesis_path, &genesis, false)?;

    let mut cc = match &up.chain_config_base {
        Some(p) => read_json_object(p, "upstream.chain_config_base")?,
        None => serde_json::Map::new(),
    };
    cc.insert(
        "migration_checkpoint".into(),
        json!(outcome.checkpoint_path.display().to_string()),
    );
    cc.insert(
        "migration_manifest".into(),
        json!(manifest_path.display().to_string()),
    );
    if halt_schedule_pin.is_some() {
        cc.insert(
            "migration_local_checkpoint_sha256".into(),
            json!(outcome.checkpoint_sha256),
        );
    }
    // Per-node identity (src/identity.rs): every validator BOOTS naming genesis_producer (PulseVM seeds schedule v0 with
    // the node's producer_name) and keeps its own producer_key; the own-name config is written beside it for the
    // switch after the schedule change.
    let (cc, own) = match identity {
        Some(pi) => {
            pi.check_base(&cc)?;
            pi.boot_configs(&cc)
        }
        None => (cc, None),
    };
    // Per-node: chain_config_base usually carries this node's producer_key. Written 0600 from
    // creation, only into a directory nobody else can write (secrets::write_file).
    let cc = Value::Object(cc);
    let chain_config_sha256 = write_json(&config_path, &cc, crate::secrets::has_private_key(&cc))?;
    let own_chain_config = match own {
        Some(own) => {
            let own = Value::Object(own);
            let path = own_config_path(&config_path);
            let sha = write_json(&path, &own, crate::secrets::has_private_key(&own))?;
            Some((path, sha))
        }
        None => None,
    };
    Ok(BootArtifacts {
        manifest: manifest_path,
        manifest_sha256,
        genesis: genesis_path,
        genesis_sha256,
        chain_config: config_path,
        chain_config_sha256,
        own_chain_config,
        source_block_bytes: packed.bytes.len(),
        source_block_receipts: packed.receipts,
    })
}

/// `BLOCKCHAIN_ID=<id>` (and optionally `SUBNET_ID=<id>`) from create_chain_cmd output; the last
/// occurrence wins. Ids are Metal CB58 strings.
pub fn parse_create_chain_output(out: &str) -> Result<(String, Option<String>), String> {
    let re =
        regex::Regex::new(r"(?m)^\s*(BLOCKCHAIN_ID|SUBNET_ID)=([1-9A-HJ-NP-Za-km-z]{32,64})\s*$")
            .expect("static regex");
    let (mut bid, mut sid) = (None, None);
    for c in re.captures_iter(out) {
        match &c[1] {
            "BLOCKCHAIN_ID" => bid = Some(c[2].to_string()),
            _ => sid = Some(c[2].to_string()),
        }
    }
    let bid = bid.ok_or("create_chain_cmd printed no BLOCKCHAIN_ID=<cb58 id> line")?;
    Ok((bid, sid))
}

// --------------------------------------------------------------- tests --

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_schedule_hash_matches_pulsevm_and_rules_match_its_validator() {
        // PulseVM docs/protocol-features.md §7: the example hash is of §4's two-entry schedule.
        let two = ProtocolSchedule::parse(
            br#"{"protocol_upgrades":[{"protocol_version":2,"activation_height":1000000},
            {"protocol_version":3,"activation_height":1500000}]}"#,
        )
        .unwrap();
        assert_eq!(
            two.hash,
            "e73c3b500964300ce82280695d0608e80d9b50602531b560e9ec33e04e09e914"
        );
        assert_eq!(two.max_version(), 3);
        let s = ProtocolSchedule::parse(
            br#"{"protocol_upgrades":[{"protocol_version":2,"activation_height":1000000}]}"#,
        )
        .unwrap();
        assert_eq!(
            (s.max_version(), ProtocolSchedule::parse(b"  ").unwrap()),
            (2, ProtocolSchedule::empty())
        );
        assert_eq!(
            ProtocolSchedule::parse(b"{}").unwrap(),
            ProtocolSchedule::empty()
        );
        assert_eq!(
            ProtocolSchedule::parse(br#"{"protocol_upgrades":[]}"#).unwrap(),
            ProtocolSchedule::empty()
        );
        for bad in [
            &br#"{"protocol_upgrades":[{"protocol_version":2,"activation_heigth":1000000}]}"#[..],
            br#"{"protocol_upgrades":[{"protocol_version":2,"activation_height":1}]}"#,
            br#"{"protocol_upgrades":[{"protocol_version":1,"activation_height":10}]}"#,
            br#"{"protocol_upgrades":[{"protocol_version":2,"activation_height":10},{"protocol_version":3,"activation_height":10}]}"#,
            br#"{"protocol_upgrades":[{"protocol_version":3,"activation_height":10},{"protocol_version":2,"activation_height":20}]}"#,
            br#"{"protocol_upgrades":[{"protocol_version":2,"activation_height":-5}]}"#,
            br#"{"protocol_upgrades":[{"protocol_version":2,"activation_height":5000000000}]}"#,
            br#"{"upgrades":[]}"#,
            br#"{"protocol_upgrades":null}"#,
            br#"{"protocol_upgrades":[{"protocol_version":2,"protocol_version":3,"activation_height":10}]}"#,
            br#"{"protocol_upgrades":[],"protocol_upgrades":[]}"#,
            br#"{"protocol_upgrades":[{"protocol_version":2.5,"activation_height":10}]}"#,
        ] {
            assert!(ProtocolSchedule::parse(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
        // Gaps in versions are accepted (PulseVM rule).
        assert!(ProtocolSchedule::parse(br#"{"protocol_upgrades":[{"protocol_version":2,"activation_height":10},{"protocol_version":5,"activation_height":20}]}"#).is_ok());
        // Against the cut: anything at or before H + margin is refused.
        assert!(s.check_against_cut(800_000, 100_000).is_ok());
        assert!(s
            .check_against_cut(900_000, 100_000)
            .unwrap_err()
            .contains("within 100000 blocks"));
        assert!(
            s.check_against_cut(2_000_000, 0).is_err(),
            "an activation before the cut is refused"
        );
        assert!(ProtocolSchedule::empty()
            .check_against_cut(1, 1_000_000)
            .is_ok());
        assert_eq!(
            ProtocolSchedule::parse(s.to_json().to_string().as_bytes()).unwrap(),
            s
        );
    }

    #[test]
    fn manifest_env_parses_key_values() {
        let env = parse_manifest_env(
            "XPR_CORE_REVISION=d133c6413ce8ce2e96096a0513ec25b4a8dbe837\n\
             INPUT_SNAPSHOT_SHA256=d2e3e6071edfa93ec4777aeb817ff63c76ae40a76ec6e1ca755f252c54b026d7\n\
             CHAIN_STATE_HISTORY_SHA256=579e9d21\n\
             # comment\n\
             CHAIN_STATE_HISTORY_LOG=chain_state_history.log\n",
        );
        assert_eq!(
            env["XPR_CORE_REVISION"],
            "d133c6413ce8ce2e96096a0513ec25b4a8dbe837"
        );
        assert_eq!(
            env["INPUT_SNAPSHOT_SHA256"],
            "d2e3e6071edfa93ec4777aeb817ff63c76ae40a76ec6e1ca755f252c54b026d7"
        );
        assert_eq!(env.len(), 4);
    }

    #[test]
    fn find_file_walks_nested_export_layout() {
        // export.sh nests its own --work-dir under the agent's export dir
        // (docker mounts make this the natural shape).
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("work/state-history");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("chain_state_history.log"), b"x").unwrap();
        std::fs::write(dir.path().join("work").join("manifest.env"), b"A=1").unwrap();
        assert_eq!(
            find_file(dir.path(), "chain_state_history.log").unwrap(),
            nested.join("chain_state_history.log")
        );
        assert!(find_file(dir.path(), "manifest.env").is_some());
        assert!(find_file(dir.path(), "nope.log").is_none());
    }

    #[test]
    fn import_argv_adds_the_leap_snapshot_only_for_the_halt_ceremony() {
        let up: Upstream = toml::from_str(
            "work_dir = \"/w\"\nexport_cmd = \"x\"\nimport_bin = \"/bin/xpr_import_check\"\nfingerprint_bin = \"/bin/f\"\n",
        )
        .unwrap();
        let (log, arena, ckpt, side, snap) = (
            Path::new("/w/export-120/chain_state_history.log"),
            Path::new("/w/arena-import-120"),
            Path::new("/w/checkpoint-120.bin"),
            Path::new("/w/export-120/deferred-transactions.json"),
            Path::new("/snap/snapshot-abc.bin"),
        );
        // Without the halt ceremony: byte-identical to what the pipeline always ran (sidecar as the 4th positional).
        assert_eq!(
            import_argv(&up, log, arena, ckpt, side, None),
            [
                "/bin/xpr_import_check",
                "/w/export-120/chain_state_history.log",
                "/w/arena-import-120",
                "/w/checkpoint-120.bin",
                "/w/export-120/deferred-transactions.json"
            ]
        );
        assert_eq!(
            quoted(&import_argv(&up, log, arena, ckpt, side, None)),
            "'/bin/xpr_import_check' '/w/export-120/chain_state_history.log' '/w/arena-import-120' \
             '/w/checkpoint-120.bin' '/w/export-120/deferred-transactions.json'"
        );
        // With it: the cut snapshot and the published schedule hash, as the flag-and-value pairs xpr_import_check takes
        // anywhere on its command line (it refuses --leap-snapshot without --schedule-sha256).
        let pin = "AB".repeat(32);
        let halt = import_argv(&up, log, arena, ckpt, side, Some((snap, &pin)));
        assert_eq!(halt.len(), 9);
        assert_eq!(
            &halt[..5],
            &import_argv(&up, log, arena, ckpt, side, None)[..]
        );
        assert_eq!(
            &halt[5..],
            [
                "--leap-snapshot",
                "/snap/snapshot-abc.bin",
                "--schedule-sha256",
                &"ab".repeat(32)
            ]
        );
    }

    #[test]
    fn ignite_pending_reasons_name_only_the_mainnet_gaps() {
        let reasons = ignite_pending_reasons().join(" ");
        assert!(reasons.contains("chain_id") && reasons.contains("TAPOS"));
        // RISK-REGISTER blockers B-1 (#106), B-2 (#107) and A-1 (#113) are refusals too.
        assert!(
            reasons.contains("#106")
                && reasons.contains("#107")
                && reasons.contains("#113")
                && reasons.contains("#122")
        );
        assert_eq!(ignite_pending_reasons().len(), 6);
    }

    /// The stage-2 rig's real cut block (XPR testnet 408461570, 6 receipts) and the anchor the
    /// PulseVM v1.0.0 controller accepted, built there by a one-off script: packing in Rust must
    /// reproduce it byte for byte, and its computed id must be the cut block id.
    #[test]
    fn full_source_block_reproduces_the_rig_anchor_exactly() {
        let block: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/xpr-testnet-block-408461570.json"
        ))
        .unwrap();
        let want: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/boot-manifest-408461570.json"
        ))
        .unwrap();
        let p = pack_signed_block(&block).unwrap();
        assert_eq!(
            p.id,
            "1858a10265a2714f8d77797b02b164ca83e1d73f3776576e9f055cda4d979fed"
        );
        assert_eq!(p.block_num, 408461570);
        assert_eq!(p.receipts, 6);
        assert_eq!(
            hex::encode(&p.bytes),
            want["source_block"].as_str().unwrap()
        );
    }

    #[test]
    fn tampered_block_json_changes_the_id_or_fails() {
        let block: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/xpr-testnet-block-408461570.json"
        ))
        .unwrap();
        let mut b = block.clone();
        b["action_mroot"] = json!("00".repeat(32));
        assert_ne!(
            pack_signed_block(&b).unwrap().id,
            pack_signed_block(&block).unwrap().id
        );
        let mut b = block.clone();
        b["transactions"][0]["trx"]["packed_trx"] = json!("00");
        assert!(pack_signed_block(&b)
            .unwrap_err()
            .contains("sha256(packed_trx)"));
        let mut b = block.clone();
        let sig = b["producer_signature"].as_str().unwrap().to_string();
        b["producer_signature"] = json!(format!(
            "{}{}",
            &sig[..sig.len() - 1],
            if sig.ends_with('6') { '7' } else { '6' }
        ));
        assert!(pack_signed_block(&b).is_err());
        let mut b = block;
        b.as_object_mut().unwrap().remove("transactions");
        assert!(pack_signed_block(&b).unwrap_err().contains("transactions"));
    }

    #[test]
    fn names_and_timestamps_pack_like_antelope() {
        assert_eq!(name_to_u64("eosio").unwrap(), 0x5530ea0000000000);
        assert_eq!(name_to_u64("eosio.token").unwrap(), 0x5530ea033482a600);
        assert!(name_to_u64("EOSIO").is_err());
        assert_eq!(block_timestamp_slot("2000-01-01T00:00:00.000").unwrap(), 0);
        assert_eq!(block_timestamp_slot("2000-01-01T00:00:00.500").unwrap(), 1);
        assert_eq!(
            block_timestamp_slot("2026-09-30T00:00:01.000").unwrap(),
            0x649e1b02
        );
        assert!(block_timestamp_slot("2026-09-30T00:00:01.250").is_err());
    }

    #[test]
    fn compare_output_names_exactly_the_failing_tables() {
        let out = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/compare-v1.0.0-408461570.log"
        ))
        .unwrap();
        assert_eq!(
            compare_failing_tables(&out),
            vec!["contract_index_double", "global_property"]
        );
        // As the failed command reports it: "`cmd` exited ...: <stderr> <stdout>" — the first
        // stdout line shares a line with the prefix.
        let wrapped = "`x` exited exit status: 1:  table permission: nodeos=1 arena=2\ntable account: rows=1 sha256=aa".to_string();
        assert_eq!(compare_failing_tables(&wrapped), vec!["permission"]);
        assert!(compare_failing_tables("21-table nodeos/Arena comparison FAILED").is_empty());
    }

    /// The real v1.0.0 failure (stage-2 cut) matches the known signatures; anything else does not.
    #[test]
    fn global_property_known_difference_compares_bytes_in_its_own_section() {
        let out = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/compare-v1.0.0-408461570.log"
        ))
        .unwrap();
        const TESTNET: &str = "71ee83bcf52142d61019d95f9cc5427ba6a0d7ff8accd9e2088ae2abeaf3d3dd";
        assert!(known_compare_difference("global_property", &out, TESTNET).is_ok());
        // Another configured chain: refused even though the two rows agree with each other.
        assert!(known_compare_difference("global_property", &out, &"ab".repeat(32)).is_err());
        // An omitted span with other content (same size): refused.
        let other_span = out.replacen("hex=0100000000000001", "hex=0100000000000101", 1);
        assert_ne!(other_span, out);
        assert!(known_compare_difference("global_property", &other_span, TESTNET).is_err());
        let other_span2 = out.replacen("5802000080533b00", "5802000080533b01", 1);
        assert!(known_compare_difference("global_property", &other_span2, TESTNET).is_err());
        // Another chain (the chain_id prefix differs on the Arena side), same sizes: a real mismatch.
        let other_chain = out.replace(
            "000071ee83bcf52142d61019d95f9cc5427ba6a0",
            "000071ee83bcf52142d61019d95f9cc5427ca6a0",
        );
        assert_ne!(other_chain, out);
        assert!(known_compare_difference("global_property", &other_chain, TESTNET).is_err());
        // A chain parameter differs (Arena side), same sizes: a real mismatch.
        let other_param = out.replacen(
            "arena present=true bytes=143 hex=01010000100000000000e803",
            "arena present=true bytes=143 hex=01010000100000000000e903",
            1,
        );
        assert_ne!(other_param, out);
        assert!(known_compare_difference("global_property", &other_param, TESTNET).is_err());
        // The sizes alone (no hex) are no longer enough.
        let no_hex = regex::Regex::new(r" hex=[0-9a-f]+\.\.\.")
            .unwrap()
            .replace_all(&out, "")
            .to_string();
        assert!(known_compare_difference("global_property", &no_hex, TESTNET).is_err());
        // Row lines under ANOTHER table's section are never read as global_property's.
        let moved = out.replace(
            "table global_property: first differing row index 0",
            "table permission: first differing row index 0",
        );
        assert!(known_compare_difference("global_property", &moved, TESTNET).is_err());
    }

    #[test]
    fn global_property_whole_rows_are_checked_when_printed_in_full() {
        const CHAIN: &str = "71ee83bcf52142d61019d95f9cc5427ba6a0d7ff8accd9e2088ae2abeaf3d3dd";
        let fixture = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/compare-v1.0.0-408461570.log"
        ))
        .unwrap();
        let re =
            regex::Regex::new(r"(?m)^\s*(nodeos|arena) present=true bytes=\d+ hex=([0-9a-f]+)")
                .unwrap();
        let prefix = |side: &str| {
            hex::decode(&re.captures_iter(&fixture).find(|c| &c[1] == side).unwrap()[2]).unwrap()
        };
        // Whole rows built from the recorded prefixes: Arena = its 96 printed bytes + the chain_id's last 2 bytes + a
        // 45-byte tail; nodeos = the same with the two known spans put back.
        let tail: Vec<u8> = (0..45u8).collect();
        let chain = hex::decode(CHAIN).unwrap();
        let mut arena = prefix("arena");
        arena.extend_from_slice(&chain[30..]);
        arena.extend_from_slice(&tail);
        assert_eq!(arena.len(), 143);
        let mut nodeos = vec![arena[0]];
        nodeos.extend_from_slice(&GP_OMITTED_FIRST);
        nodeos.extend_from_slice(&arena[1..54]);
        nodeos.extend_from_slice(&GP_OMITTED_SECOND);
        nodeos.extend_from_slice(&arena[54..]);
        assert_eq!(nodeos.len(), 157);
        assert_eq!(&nodeos[..96], &prefix("nodeos")[..]);
        let framed = |row: &[u8]| {
            let mut v = vec![1u8, row.len() as u8 & 0x7f | 0x80, (row.len() >> 7) as u8];
            if row.len() < 128 {
                v = vec![1u8, row.len() as u8];
            }
            v.extend_from_slice(row);
            hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&v))
        };
        let out = |n: &[u8], a: &[u8], dn: &str, da: &str| {
            format!("table global_property: nodeos=Some(TableReport {{ rows: 1, sha256: \"{dn}\" }}) arena=Some(TableReport {{ rows: 1, sha256: \"{da}\" }})\n\
                     table global_property: first differing row index 0\n  nodeos present=true bytes={} hex={}\n  arena present=true bytes={} hex={}\n",
                n.len(), hex::encode(n), a.len(), hex::encode(a))
        };
        let good = out(&nodeos, &arena, &framed(&nodeos), &framed(&arena));
        assert!(global_property_known_difference(&good, CHAIN)
            .unwrap()
            .contains("whole rows"));
        // A different config tail on the Arena side (same size): refused (the prefix check alone could not see it).
        let mut bad_tail = arena.clone();
        bad_tail[140] ^= 1;
        assert!(global_property_known_difference(
            &out(&nodeos, &bad_tail, &framed(&nodeos), &framed(&bad_tail)),
            CHAIN
        )
        .is_err());
        // The last 2 chain_id bytes differ on both sides: refused against the configured chain.
        let (mut n2, mut a2) = (nodeos.clone(), arena.clone());
        a2[97] ^= 1;
        n2[111] ^= 1;
        assert!(global_property_known_difference(
            &out(&n2, &a2, &framed(&n2), &framed(&a2)),
            CHAIN
        )
        .is_err());
        // Rows that do not hash to the printed digests: refused.
        assert!(global_property_known_difference(
            &out(&nodeos, &arena, &framed(&arena), &framed(&nodeos)),
            CHAIN
        )
        .is_err());
    }

    #[test]
    fn global_property_field_by_field_line_counts_as_a_match_for_that_table_only() {
        // Upstream cc8f84fe's passing output for global_property (measured on the dry-run box).
        let gp = "table global_property: equal field by field; ignored the Leap-only fields (proposed-schedule prefix, \
                  deferred_trx_expiration_window=600, max_transaction_delay=3888000); nodeos row 157 bytes, PulseVM row 143 bytes";
        let mut o: String = REQUIRED_COMPARE_TABLES
            .iter()
            .filter(|t| **t != "global_property")
            .map(|t| format!("table {t}: rows=1 sha256=aa\n"))
            .collect();
        o.push_str(gp);
        o.push_str("\n21-table nodeos/Arena comparison passed\n");
        assert!(compare_missing_tables(&o, &[]).is_empty());
        assert!(compare_failing_tables(&o).is_empty());
        // The same wording for any other table is not a match.
        let other = o.replace(
            "table permission: rows=1 sha256=aa",
            "table permission: equal field by field; ignored the Leap-only fields (x)",
        );
        assert_eq!(compare_missing_tables(&other, &[]), ["permission"]);
        assert_eq!(compare_failing_tables(&other), ["permission"]);
        // A field-by-field FAILURE (upstream prints the decoder's error instead) still fails.
        let bad = o.replace(gp, "table global_property: chain_id differs");
        assert_eq!(compare_failing_tables(&bad), ["global_property"]);
        assert_eq!(compare_missing_tables(&bad, &[]), ["global_property"]);
    }

    #[test]
    fn an_unreported_table_is_accepted_only_when_provably_empty_on_both_sides() {
        let summary = json!({"import_summary": {"index64_rows": 0, "permission_links": 0, "index128_rows": 7}});
        let lines = |omit: &[&str], closing: &str| {
            let mut o: String = REQUIRED_COMPARE_TABLES
                .iter()
                .filter(|t| !omit.contains(t))
                .map(|t| format!("table {t}: rows=1 sha256=aa\n"))
                .collect();
            o.push_str(closing);
            o
        };
        let missing = |o: &str| compare_missing_tables(o, &[]);
        // Nothing missing: nothing to judge.
        let full = lines(&[], "21-table nodeos/Arena comparison passed");
        assert_eq!(
            classify_unreported_tables(&missing(&full), &full, "passed", &summary),
            (vec![], vec![])
        );
        // Exit 0, zero source rows: accepted.
        let o = lines(
            &["contract_index64", "permission_link"],
            "21-table nodeos/Arena comparison passed",
        );
        let (ok, refused) = classify_unreported_tables(&missing(&o), &o, "passed", &summary);
        assert!(refused.is_empty(), "{refused:?}");
        assert_eq!(ok.len(), 2);
        assert_eq!(ok[0]["table"], "contract_index64");
        // The failed command's form (stderr, then stdout on the same line): the closing line still counts for FAILED,
        // never for `passed`.
        let failed = format!(
            "`cmp` exited 1: table global_property: nodeos=… arena=…\n21-table nodeos/Arena comparison FAILED {}",
            lines(&["permission_link", "global_property"], "")
        );
        let m = compare_missing_tables(&failed, &["global_property".to_string()]);
        assert_eq!(m, ["permission_link"]);
        assert_eq!(
            classify_unreported_tables(&m, &failed, "FAILED", &summary)
                .0
                .len(),
            1
        );
        assert_eq!(
            classify_unreported_tables(&m, &failed, "passed", &summary)
                .1
                .len(),
            1
        );
        // Rows on the source, no count, no manifest summary, protocol_state, a sidecar table: refused.
        let o = lines(
            &[
                "contract_index128",
                "contract_index256",
                "protocol_state",
                "dynamic_global_property",
            ],
            "21-table nodeos/Arena comparison passed",
        );
        let (ok, refused) = classify_unreported_tables(&missing(&o), &o, "passed", &summary);
        assert!(ok.is_empty());
        assert_eq!(refused.len(), 4, "{refused:?}");
        assert!(refused[0].starts_with("contract_index128 (the source has 7 rows"));
        assert!(refused[1].starts_with("contract_index256 (the checkpoint manifest has no"));
        assert!(refused[2].starts_with("protocol_state (the importer reports no source row count"));
        assert!(refused[3].starts_with("dynamic_global_property (the compare always prints"));
        let o = lines(
            &["permission_link"],
            "21-table nodeos/Arena comparison passed",
        );
        assert_eq!(
            classify_unreported_tables(&missing(&o), &o, "passed", &json!({}))
                .1
                .len(),
            1
        );
        // No closing line: the loop may not have reached the table.
        let o = lines(&["permission_link"], "");
        let (ok, refused) = classify_unreported_tables(&missing(&o), &o, "passed", &summary);
        assert!(ok.is_empty() && refused[0].contains("no closing"));
    }

    #[test]
    fn global_property_accepts_only_upstreams_pinned_cpu_point_caps() {
        // Upstream 23f72161 writes fixed point values for the three CPU caps on the Arena side; the nodeos side keeps the
        // source's microseconds. Built from the v1.0.0 fixture by rewriting only the Arena row's printed hex.
        let out = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/compare-v1.0.0-408461570.log"
        ))
        .unwrap();
        let chain = "71ee83bcf52142d61019d95f9cc5427ba6a0d7ff8accd9e2088ae2abeaf3d3dd";
        let re =
            regex::Regex::new(r"(?m)^(\s*arena present=true bytes=\d+ hex=)([0-9a-f]+)").unwrap();
        let hex_now = re.captures(&out).unwrap()[2].to_string();
        let with = |caps: [u32; 3]| {
            let mut b = hex::decode(&hex_now[..hex_now.len() - hex_now.len() % 2]).unwrap();
            for ((at, _), v) in GP_CPU_CAPS.iter().zip(caps) {
                b[*at..*at + 4].copy_from_slice(&v.to_le_bytes());
            }
            out.replacen(&hex_now, &hex::encode(b), 1)
        };
        let ok = known_compare_difference(
            "global_property",
            &with([3_000_000_000, 1_000_000_000, 100_000]),
            chain,
        )
        .unwrap();
        assert!(ok.contains("pinned point values"), "{ok}");
        // Unchanged v1.0.0 rows still pass without the note.
        assert!(!known_compare_difference("global_property", &out, chain)
            .unwrap()
            .contains("pinned point values"));
        // Any other value, or only some of the three, is a real mismatch.
        assert!(known_compare_difference(
            "global_property",
            &with([3_000_000_000, 1_000_000_000, 100_001]),
            chain
        )
        .is_err());
        assert!(known_compare_difference(
            "global_property",
            &with([2_999_999_999, 1_000_000_000, 100_000]),
            chain
        )
        .is_err());
    }

    #[test]
    fn known_compare_differences_match_only_their_signature() {
        let out = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/compare-v1.0.0-408461570.log"
        ))
        .unwrap();
        assert!(known_compare_difference(
            "contract_index_double",
            &out,
            "71ee83bcf52142d61019d95f9cc5427ba6a0d7ff8accd9e2088ae2abeaf3d3dd"
        )
        .is_ok());
        assert!(known_compare_difference(
            "global_property",
            &out,
            "71ee83bcf52142d61019d95f9cc5427ba6a0d7ff8accd9e2088ae2abeaf3d3dd"
        )
        .unwrap()
        .contains("157 bytes"));
        let failing = compare_failing_tables(&out);
        assert!(
            compare_missing_tables(&out, &failing).is_empty(),
            "every other required table matched"
        );
        assert_eq!(
            compare_missing_tables(&out, &[]),
            vec!["contract_index_double", "global_property"]
        );
        // contract_index_double present on both sides with different rows: a real mismatch.
        let both = out.replace(
            "arena=None",
            "arena=Some(TableReport { rows: 133, sha256: \"00\" })",
        );
        assert!(known_compare_difference(
            "contract_index_double",
            &both,
            "71ee83bcf52142d61019d95f9cc5427ba6a0d7ff8accd9e2088ae2abeaf3d3dd"
        )
        .is_err());
        // global_property with a different size gap, or more rows: a different defect.
        assert!(known_compare_difference(
            "global_property",
            &out.replace("bytes=143", "bytes=140"),
            "71ee83bcf52142d61019d95f9cc5427ba6a0d7ff8accd9e2088ae2abeaf3d3dd"
        )
        .is_err());
        assert!(known_compare_difference(
            "global_property",
            &out.replacen("rows: 1,", "rows: 2,", 1),
            "71ee83bcf52142d61019d95f9cc5427ba6a0d7ff8accd9e2088ae2abeaf3d3dd"
        )
        .is_err());
        assert!(known_compare_difference(
            "permission",
            &out,
            "71ee83bcf52142d61019d95f9cc5427ba6a0d7ff8accd9e2088ae2abeaf3d3dd"
        )
        .is_err());
    }

    #[test]
    fn create_chain_output_yields_the_blockchain_id() {
        let (b, s) = parse_create_chain_output(
            "issuing...\nSUBNET_ID=2qFyanyVDk2LKrUsUdh3JjtYJYZGqUg9y9QAvMaWdQZZGaLiXY\nBLOCKCHAIN_ID=2YXVy2NWHZJphNuvWry8So8TpQodhSb7ZVJPxhwhtKS6Z6JjpV\n",
        )
        .unwrap();
        assert_eq!(b, "2YXVy2NWHZJphNuvWry8So8TpQodhSb7ZVJPxhwhtKS6Z6JjpV");
        assert_eq!(
            s.as_deref(),
            Some("2qFyanyVDk2LKrUsUdh3JjtYJYZGqUg9y9QAvMaWdQZZGaLiXY")
        );
        assert!(parse_create_chain_output("ok").is_err());
        assert!(parse_create_chain_output("BLOCKCHAIN_ID=0OIl").is_err());
    }
}
