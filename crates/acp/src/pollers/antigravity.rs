//! Antigravity quota poller.
//!
//! Antigravity meters models in dynamic families (`claude_gpt`, `gemini_argon`,
//! `gemini`, ...), each with a 5h and a 7d window. Three payload shapes are accepted:
//! - `{"families": {"<family>": {"five_hour": {...}, "seven_day": {...}, "status": "...", "models": {...}}}}`
//! - `{"quotas": [{"family", "window": "5h"|"7d", "used_percent" | "remaining_fraction", "reset_time", "status"}]}`
//! - `{"models": {"<model>": {"family"?, "quotaInfo": {"remainingFraction", "resetTime"}}}}`
//!   (per-model entries are aggregated into their family's 5h bucket).
//!
//! `VALIDATION_REQUIRED` anywhere in a family's status marks that family's
//! buckets ineligible; at the top level it flags the whole account.
//!
//! Internal completion models (`tab_*`, and unrecommended models of no known
//! family) are not agent quota and are skipped.
//!
//! **Compliance:** Antigravity is strictly ACP-only. pill-router never calls
//! Google's internal quota endpoints itself. Quota comes from the official
//! harness, in this order:
//! 1. an optional configured status command (`pollers.antigravity_status_command`,
//!    run in the account's isolated home with a scrubbed environment, printing
//!    one of the JSON shapes above);
//! 2. an ACP probe of the configured Antigravity ACP server: started with
//!    `--debug` in a short-lived private home holding only its settings and
//!    token, it gets `initialize` and `session/new` (never a prompt) and is
//!    stopped as soon as the session exists. The server logs the plan it loaded
//!    (`loadCodeAssist response:`) and the model quota it fetched
//!    (`CCPA fetchAvailableModels raw response:`) on stderr, which is read here;
//! 3. otherwise passive harness-observed state.

use async_trait::async_trait;
use pill_router_core::config::{AccountConfig, find_on_path};
use pill_router_core::provider::antigravity_family;
use pill_router_core::quota::{BucketKey, BucketKind, QuotaBucket, VALIDATION_REQUIRED};
use pill_router_core::{ConfigStore, Database, OAuthCredential, SubscriptionProvider, Vault};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};

use super::{PollError, PollResult, QuotaPoller};
use crate::error::AcpError;
use crate::harness::{
    ANTIGRAVITY_ACP_DIR, ANTIGRAVITY_TOKEN_FILE, MAX_HARNESS_LINE, account_home,
    materialize_credential_with, provider_command, read_capped_line,
    renew_expiring_antigravity_token, write_antigravity_settings,
};
use crate::protocol::{PROTOCOL_VERSION, methods};
use crate::signin::SigninSettings;
use crate::util::{first, num, parse_time};

fn used_of(w: &Value) -> Option<f64> {
    if let Some(u) = num(first(w, &["used_percent", "used_pct", "utilization"])) {
        return Some(u.clamp(0.0, 100.0));
    }
    num(first(w, &["remaining_fraction", "remainingFraction"]))
        .map(|f| ((1.0 - f) * 100.0).clamp(0.0, 100.0))
}

fn resets_of(w: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    first(w, &["resets_at", "reset_time", "resetTime", "reset_at"]).and_then(parse_time)
}

fn mentions_validation(v: &Value) -> bool {
    ["status", "reason", "error", "state"].iter().any(|k| {
        v.get(*k)
            .map(|x| {
                x.to_string()
                    .to_ascii_uppercase()
                    .contains(VALIDATION_REQUIRED)
            })
            .unwrap_or(false)
    })
}

fn window_kind(name: &str) -> Option<BucketKind> {
    match name.to_ascii_lowercase().as_str() {
        "5h" | "five_hour" | "fivehour" | "session" | "hourly" => Some(BucketKind::FamilyFiveHour),
        "7d" | "seven_day" | "sevenday" | "weekly" | "week" => Some(BucketKind::FamilySevenDay),
        _ => None,
    }
}

/// Internal completion models (tab completion, jump prediction) share the
/// quota payload but are not agent models: a `tab_*` key, or a model the server
/// does not recommend that falls in no known family.
fn internal_model(model: &str, m: &Value, explicit_family: Option<&str>) -> bool {
    if model.to_ascii_lowercase().starts_with("tab_") {
        return true;
    }
    explicit_family.is_none()
        && m.get("recommended").and_then(Value::as_bool) == Some(false)
        && antigravity_family(model) == "other"
}

#[derive(Default)]
struct Agg {
    used: f64,
    resets: Option<chrono::DateTime<chrono::Utc>>,
}

/// Parse an Antigravity quota payload.
pub fn parse_antigravity_quota(v: &Value) -> PollResult {
    let mut r = PollResult::default();
    let mut blocked: BTreeMap<String, bool> = BTreeMap::new();
    let push = |r: &mut PollResult, kind: BucketKind, fam: &str, used: f64, resets| {
        let key = BucketKey::scoped(kind, fam);
        if !r.buckets.iter().any(|b| b.key == key) {
            r.buckets.push(QuotaBucket::new(key, used, resets));
        }
    };

    if let Some(Value::Object(fams)) = v.get("families") {
        for (fam, f) in fams {
            if mentions_validation(f) {
                blocked.insert(fam.clone(), true);
            }
            for (k, kind) in [
                ("five_hour", BucketKind::FamilyFiveHour),
                ("seven_day", BucketKind::FamilySevenDay),
            ] {
                if let Some(w) = f.get(k) {
                    if let Some(u) = used_of(w) {
                        push(&mut r, kind, fam, u, resets_of(w));
                    }
                    if mentions_validation(w) {
                        blocked.insert(fam.clone(), true);
                    }
                }
            }
        }
    }

    if let Some(Value::Array(items)) = v.get("quotas") {
        for q in items {
            let Some(fam) = first(q, &["family", "quota_family"]).and_then(Value::as_str) else {
                continue;
            };
            if mentions_validation(q) {
                blocked.insert(fam.to_string(), true);
            }
            let Some(kind) = first(q, &["window", "period"])
                .and_then(Value::as_str)
                .and_then(window_kind)
            else {
                continue;
            };
            if let Some(u) = used_of(q) {
                push(&mut r, kind, fam, u, resets_of(q));
            }
        }
    }

    if let Some(Value::Object(models)) = v.get("models") {
        let mut agg: BTreeMap<String, Agg> = BTreeMap::new();
        for (model, m) in models {
            let explicit = first(m, &["family", "quota_family"]).and_then(Value::as_str);
            if internal_model(model, m, explicit) {
                continue;
            }
            let fam = explicit
                .map(str::to_string)
                .unwrap_or_else(|| antigravity_family(model));
            let info = first(m, &["quotaInfo", "quota_info"]).unwrap_or(m);
            if mentions_validation(m) || mentions_validation(info) {
                blocked.insert(fam.clone(), true);
            }
            // A model entry with a reset time but no remaining fraction is exhausted.
            let used = used_of(info).or_else(|| resets_of(info).map(|_| 100.0));
            if let Some(u) = used {
                let e = agg.entry(fam).or_default();
                e.used = e.used.max(u);
                let rs = resets_of(info);
                e.resets = match (e.resets, rs) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
            }
        }
        for (fam, a) in agg {
            push(&mut r, BucketKind::FamilyFiveHour, &fam, a.used, a.resets);
        }
    }

    for b in &mut r.buckets {
        if b.key
            .scope
            .as_ref()
            .is_some_and(|s| blocked.contains_key(s))
        {
            b.eligible = false;
            b.ineligible_reason = Some(VALIDATION_REQUIRED.to_string());
        }
    }
    // A blocked family with no reported windows still needs an ineligible marker.
    for fam in blocked.keys() {
        if !r
            .buckets
            .iter()
            .any(|b| b.key.scope.as_deref() == Some(fam))
        {
            let mut b = QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, fam),
                0.0,
                None,
            );
            b.eligible = false;
            b.ineligible_reason = Some(VALIDATION_REQUIRED.to_string());
            r.buckets.push(b);
        }
    }
    r.validation_required = mentions_validation(v)
        || v.get("validation_required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    r.plan_tier = first(v, &["tier", "plan", "plan_tier"])
        .and_then(Value::as_str)
        .map(str::to_string);
    r
}

/// Most Antigravity ACP probes running at once (each starts a server process).
pub const ANTIGRAVITY_PROBE_CONCURRENCY: usize = 2;
/// How long one ACP probe may take: the packaged server unpacks itself on a
/// cold start before it answers.
pub const ANTIGRAVITY_PROBE_TIMEOUT: Duration = Duration::from_secs(45);
/// Most stderr kept from one probe.
const MAX_PROBE_STDERR: usize = 4 * 1024 * 1024;
/// How long stderr is still read after `session/new` answered, for log lines
/// written just before the answer.
const STDERR_GRACE: Duration = Duration::from_millis(1500);

const MODELS_MARKERS: &[&str] = &[
    "CCPA fetchAvailableModels raw response:",
    "CCPA fetchAvailableModels (business) raw response:",
];
/// Common stem of [`MODELS_MARKERS`]: stderr is only parsed for quota JSON
/// once it has been seen.
const MODELS_MARKER_STEM: &str = "fetchAvailableModels";
const CODE_ASSIST_MARKER: &str = "loadCodeAssist response:";
/// Clear evidence the credential is gone: the server wants an interactive
/// login, or Google revoked the grant.
const SIGNIN_MARKERS: &[&str] = &["Launching browser login flow", "invalid_grant"];
/// Weak evidence: the server's own token refresh failed. With a token
/// pill-router just renewed or confirmed valid this is usually a transient
/// upstream error (e.g. a 5xx), so it only means a sign-in when the token was
/// not known to be fresh.
const WEAK_SIGNIN_MARKERS: &[&str] = &["RefreshError"];
/// Probe homes (`agq*`, holding a copy of the token) live here, inside the
/// data directory and private to its owner; leftovers from a crash are
/// removed when the poller starts.
const PROBE_HOMES_DIR: &str = "tmp/ag-probes";
const PROBE_HOME_PREFIX: &str = "agq";
/// One private scratch directory per probe slot, used as the probe's
/// `TMPDIR`. The packaged server writes throwaway files here (a fresh,
/// randomly named copy of its bundled resources on every start) and its Unix
/// sockets; none of it is reusable and none of it is a credential (those stay
/// in the probe home). Probes are stopped with SIGKILL, so the server never
/// cleans up: the slot is wiped when the poller starts, before each probe and
/// right after each probe exits. Kept short because macOS caps Unix socket
/// paths at 104 bytes; this is shorter than an account home's own `tmp`.
const PROBE_UNPACK_DIR: &str = "tmp/ag-unpack";

/// Token renewal before a probe (the same path the harness manager uses).
struct Renewal {
    db: Database,
    vault: Arc<Vault>,
    http: reqwest::Client,
}

pub struct AntigravityPoller {
    config: ConfigStore,
    data_dir: PathBuf,
    timeout: Duration,
    probe_timeout: Duration,
    renewal: Option<Renewal>,
    probes: Arc<tokio::sync::Semaphore>,
    /// Free unpack-directory slots (one per probe permit).
    unpack_slots: Arc<parking_lot::Mutex<Vec<usize>>>,
}

/// An unpack-directory slot, returned to the pool on drop.
struct UnpackSlot {
    slot: usize,
    pool: Arc<parking_lot::Mutex<Vec<usize>>>,
}

impl Drop for UnpackSlot {
    fn drop(&mut self) {
        self.pool.lock().push(self.slot);
    }
}

impl AntigravityPoller {
    pub fn new(config: ConfigStore, data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        sweep_stale_probe_homes(&data_dir.join(PROBE_HOMES_DIR));
        clear_dir_contents(&data_dir.join(PROBE_UNPACK_DIR));
        Self {
            config,
            data_dir,
            timeout: Duration::from_secs(30),
            probe_timeout: ANTIGRAVITY_PROBE_TIMEOUT,
            renewal: None,
            probes: Arc::new(tokio::sync::Semaphore::new(ANTIGRAVITY_PROBE_CONCURRENCY)),
            unpack_slots: Arc::new(parking_lot::Mutex::new(
                (0..ANTIGRAVITY_PROBE_CONCURRENCY).rev().collect(),
            )),
        }
    }

    /// The parent of this poller's probe homes.
    fn probe_homes(&self) -> PathBuf {
        self.data_dir.join(PROBE_HOMES_DIR)
    }

    /// Take a free unpack slot (one exists for every probe permit), make sure
    /// its private directory exists and empty it (a probe whose future was
    /// dropped mid-flight leaves its files behind).
    fn unpack_slot(&self) -> std::io::Result<(UnpackSlot, PathBuf)> {
        let slot = self
            .unpack_slots
            .lock()
            .pop()
            .ok_or_else(|| std::io::Error::other("no free probe unpack slot"))?;
        let slot = UnpackSlot {
            slot,
            pool: self.unpack_slots.clone(),
        };
        let root = self.data_dir.join(PROBE_UNPACK_DIR);
        create_private_tree(&self.data_dir, &root)?;
        let dir = root.join(slot.slot.to_string());
        crate::util::create_private_dir(&dir)?;
        clear_dir_contents(&dir);
        Ok((slot, dir))
    }

    /// A fresh owner-only probe home under the data directory.
    fn probe_home(&self) -> std::io::Result<tempfile::TempDir> {
        let parent = self.probe_homes();
        create_private_tree(&self.data_dir, &parent)?;
        let mut b = tempfile::Builder::new();
        b.prefix(PROBE_HOME_PREFIX);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            b.permissions(std::fs::Permissions::from_mode(0o700));
        }
        b.tempdir_in(&parent)
    }

    /// Renew an expiring access token (vault + account home) before each ACP
    /// probe, so the server never falls back to an interactive login.
    pub fn with_token_renewal(
        mut self,
        db: Database,
        vault: Arc<Vault>,
        http: reqwest::Client,
    ) -> Self {
        self.renewal = Some(Renewal { db, vault, http });
        self
    }

    /// Override the ACP probe timeout (tests).
    pub fn with_probe_timeout(mut self, timeout: Duration) -> Self {
        self.probe_timeout = timeout;
        self
    }

    async fn status_command(
        &self,
        account: &AccountConfig,
        probe: &pill_router_core::config::HarnessBinary,
    ) -> Result<PollResult, PollError> {
        let home = account_home(
            &self.data_dir,
            SubscriptionProvider::Antigravity,
            &account.id,
        );
        crate::util::create_private_dir(&home).map_err(|e| PollError::Other(e.to_string()))?;
        let mut cmd = provider_command(SubscriptionProvider::Antigravity, &probe.path, &home)
            .map_err(|e| PollError::Other(e.to_string()))?;
        cmd.args(&probe.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = tokio::time::timeout(self.timeout, cmd.output())
            .await
            .map_err(|_| PollError::Transport("antigravity status probe timed out".into()))?
            .map_err(|e| PollError::Other(format!("cannot run `{}`: {e}", probe.path)))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !out.status.success() {
            let all = format!("{stdout}\n{stderr}");
            if all.to_ascii_uppercase().contains(VALIDATION_REQUIRED) {
                return Ok(PollResult {
                    validation_required: true,
                    ..Default::default()
                });
            }
            if signin_text(&all) {
                return Ok(PollResult::signin_required());
            }
            return Err(PollError::Other(format!(
                "antigravity status probe failed: {}",
                stderr.lines().next().unwrap_or("unknown error")
            )));
        }
        let v: Value =
            serde_json::from_str(stdout.trim()).map_err(|e| PollError::Parse(e.to_string()))?;
        Ok(parse_antigravity_quota(&v))
    }

    /// Quota from an ACP probe of the configured Antigravity server.
    async fn acp_probe(
        &self,
        account: &AccountConfig,
        credential: &OAuthCredential,
    ) -> Result<PollResult, PollError> {
        let provider = SubscriptionProvider::Antigravity;
        let cfg = self.config.current();
        let bin = cfg.harness.binary_for(provider);
        let Some(path) = find_on_path(&bin.path, std::env::var_os("PATH").as_deref()) else {
            // No Antigravity server installed: keep harness-observed state.
            return Ok(passive());
        };
        if let Some(r) = &self.renewal {
            // A credential the token endpoint itself rejected stays out until a
            // new credential (a sign-in) clears the marker: probing again would
            // only spend another request on a revoked grant. A `needs_signin`
            // status from weaker evidence (server stderr) is probed again.
            if r.db
                .account_meta(&account.id, crate::credentials::META_RENEWAL_REJECTED)
                .ok()
                .flatten()
                .is_some()
            {
                return Ok(PollResult::signin_required());
            }
        }
        let effective = match &self.renewal {
            Some(r) => match renew_expiring_antigravity_token(
                &self.config,
                &r.db,
                &r.vault,
                &r.http,
                &self.data_dir,
                &account.id,
            )
            .await
            {
                Ok(Some(c)) => c,
                Ok(None) | Err(AcpError::NeedsSignin { .. }) => {
                    return Ok(PollResult::signin_required());
                }
                Err(e) => return Err(PollError::Other(e.to_string())),
            },
            None => credential.clone(),
        };
        let fresh = token_is_fresh(&effective);
        let _permit = self
            .probes
            .acquire()
            .await
            .map_err(|e| PollError::Other(e.to_string()))?;
        let (_slot, unpack) = self
            .unpack_slot()
            .map_err(|e| PollError::Other(format!("cannot prepare the probe unpack dir: {e}")))?;
        let dir = self
            .probe_home()
            .map_err(|e| PollError::Other(format!("cannot create a probe home: {e}")))?;
        let settings = SigninSettings::from_config_and_env(&cfg.signin);
        prepare_probe_home(
            dir.path(),
            &account_home(&self.data_dir, provider, &account.id),
            &effective,
            settings.endpoints(provider),
        )
        .map_err(|e| PollError::Other(format!("cannot prepare the probe home: {e}")))?;
        let mut args = bin.args.clone();
        if !args.iter().any(|a| a == "--debug") {
            args.push("--debug".into());
        }
        let mut cmd = provider_command(provider, &path.display().to_string(), dir.path())
            .map_err(|e| PollError::Other(e.to_string()))?;
        // HOME, GEMINI_HOME and the XDG dirs stay on the throwaway probe home
        // (the token lives there); TMPDIR is the slot's short scratch dir, so
        // its socket paths stay under the macOS limit.
        cmd.env("TMPDIR", &unpack);
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| PollError::Other(format!("cannot start `{}`: {e}", path.display())))?;
        let outcome = tokio::time::timeout(
            self.probe_timeout,
            drive_probe(&mut child, &dir.path().display().to_string()),
        )
        .await;
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        clear_dir_contents(&unpack);
        drop(dir);
        let outcome = outcome.map_err(|_| {
            PollError::Transport(format!(
                "antigravity ACP probe timed out after {}s",
                self.probe_timeout.as_secs()
            ))
        })??;
        probe_result(&outcome, fresh)
    }
}

/// Create `dir` and every missing directory between `base` (left as is) and
/// it, each owner-only.
fn create_private_tree(base: &Path, dir: &Path) -> std::io::Result<()> {
    let rel = dir.strip_prefix(base).unwrap_or(dir);
    let mut at = base.to_path_buf();
    for part in rel.components() {
        at.push(part);
        crate::util::create_private_dir(&at)?;
    }
    Ok(())
}

/// Remove probe homes a crashed earlier run left behind (each may hold a
/// copy of a refresh token). Runs when the poller is built, before any probe
/// of this process starts; one poller serves a data directory.
fn sweep_stale_probe_homes(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for e in entries.flatten() {
        let stale = e
            .file_name()
            .to_string_lossy()
            .starts_with(PROBE_HOME_PREFIX)
            && e.file_type().is_ok_and(|t| t.is_dir());
        if stale {
            if let Err(err) = std::fs::remove_dir_all(e.path()) {
                tracing::warn!(error = %err, "could not remove a stale Antigravity probe home");
            }
        }
    }
}

/// Remove everything inside `dir`, keeping `dir` itself. Symlinks are removed,
/// never followed. Best effort: a missing `dir` is fine, other failures are
/// logged (the next clear tries again).
fn clear_dir_contents(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
        let removed = if is_dir {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(err) = removed {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(error = %err, "could not clear the Antigravity probe scratch dir");
            }
        }
    }
}

/// Whether `cred` is known to stay valid for a while: renewed just now, or
/// confirmed unexpired. A token without an expiry is not known to be fresh.
fn token_is_fresh(cred: &OAuthCredential) -> bool {
    cred.expires_at
        .is_some_and(|e| e > chrono::Utc::now() + chrono::Duration::seconds(60))
}

fn passive() -> PollResult {
    PollResult {
        passive: true,
        ..Default::default()
    }
}

/// Lay out a probe home: the account's settings (forced to personal OAuth)
/// and its token file, so the server refreshes with the client that issued
/// the grant. Nothing else from the account home (temp files, conversations,
/// brain) is touched.
fn prepare_probe_home(
    probe: &Path,
    account_home: &Path,
    cred: &OAuthCredential,
    oauth: Option<&crate::signin::SigninEndpoints>,
) -> std::io::Result<()> {
    crate::util::create_private_dir(&probe.join(ANTIGRAVITY_ACP_DIR))?;
    let settings = Path::new(ANTIGRAVITY_ACP_DIR).join("settings.json");
    for rel in [settings.as_path(), Path::new(ANTIGRAVITY_TOKEN_FILE)] {
        if let Ok(bytes) = std::fs::read(account_home.join(rel)) {
            crate::util::write_private_file(&probe.join(rel), &bytes)?;
        }
    }
    write_antigravity_settings(probe)?;
    materialize_credential_with(SubscriptionProvider::Antigravity, probe, cred, oauth)?;
    Ok(())
}

/// What a probe saw before it was stopped.
#[derive(Debug, Default)]
struct ProbeOutcome {
    stderr: String,
    /// The server asked for an interactive login.
    signin: bool,
    /// `session/new` (or `initialize`) answered with this error message.
    rpc_error: Option<String>,
}

fn has_quota_json(stderr: &str) -> bool {
    extract_models_json(stderr).is_some()
}

fn signin_marker(stderr: &str) -> bool {
    SIGNIN_MARKERS.iter().any(|m| stderr.contains(m))
}

/// Send `initialize`, then `session/new`, reading stderr alongside so the
/// pipe never fills. Returns once `session/new` answered (plus a short stderr
/// grace), the server exited, or it asked for a browser login.
async fn drive_probe(
    child: &mut tokio::process::Child,
    cwd: &str,
) -> Result<ProbeOutcome, PollError> {
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| PollError::Other("no stdin".into()))?;
    let mut stdout = BufReader::new(
        child
            .stdout
            .take()
            .ok_or_else(|| PollError::Other("no stdout".into()))?,
    );
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| PollError::Other("no stderr".into()))?;
    write_line(
        &mut stdin,
        &rpc(
            1,
            methods::INITIALIZE,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false
                }
            }),
        ),
    )
    .await?;

    let mut out = ProbeOutcome::default();
    let mut err_bytes: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut line = Vec::new();
    let mut stage = 1i64;
    let mut stderr_open = true;
    let mut stdout_open = true;
    let mut grace: Option<tokio::time::Instant> = None;
    let mut scanned = 0usize;
    // Quota JSON is only looked for once a models marker was seen, and only
    // again after new stderr arrived (never a full re-parse per wake-up).
    let mut models_seen = false;
    let mut quota_checked = 0usize;
    loop {
        // Only the newly read stderr (plus a marker-sized overlap) is scanned.
        let from = scanned.saturating_sub(64);
        scanned = err_bytes.len();
        if from < scanned {
            let fresh = String::from_utf8_lossy(&err_bytes[from..]);
            if signin_marker(&fresh) {
                out.signin = true;
                break;
            }
            models_seen |= fresh.contains(MODELS_MARKER_STEM);
        }
        if let Some(deadline) = grace {
            let complete = models_seen && quota_checked != err_bytes.len() && {
                quota_checked = err_bytes.len();
                has_quota_json(&String::from_utf8_lossy(&err_bytes))
            };
            if !stderr_open || complete || tokio::time::Instant::now() >= deadline {
                break;
            }
        }
        if !stdout_open && !stderr_open {
            break;
        }
        tokio::select! {
            r = read_capped_line(&mut stdout, &mut line, MAX_HARNESS_LINE), if stdout_open && grace.is_none() => {
                match r {
                    Ok(Some(true)) => {
                        let Ok(msg) = serde_json::from_slice::<Value>(&line) else { continue };
                        let id = msg.get("id").and_then(Value::as_i64);
                        if msg.get("method").is_some() {
                            // An agent -> client request: refuse it, nothing is served here.
                            if let Some(rid) = msg.get("id").cloned() {
                                let reply = json!({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "not supported"}});
                                let _ = write_line(&mut stdin, &reply.to_string()).await;
                            }
                            continue;
                        }
                        if id != Some(stage) {
                            continue;
                        }
                        if let Some(e) = msg.get("error") {
                            out.rpc_error = Some(
                                e.get("message").and_then(Value::as_str).map(str::to_string)
                                    .unwrap_or_else(|| e.to_string()),
                            );
                            grace = Some(tokio::time::Instant::now() + STDERR_GRACE);
                            continue;
                        }
                        if stage == 1 {
                            stage = 2;
                            write_line(
                                &mut stdin,
                                &rpc(2, methods::SESSION_NEW, json!({"cwd": cwd, "mcpServers": []})),
                            )
                            .await?;
                        } else {
                            grace = Some(tokio::time::Instant::now() + STDERR_GRACE);
                        }
                    }
                    Ok(Some(false)) => {}
                    Ok(None) | Err(_) => {
                        stdout_open = false;
                        // Exited before answering: whatever stderr holds is all there is.
                        grace = Some(tokio::time::Instant::now() + STDERR_GRACE);
                    }
                }
            }
            r = stderr.read(&mut chunk), if stderr_open => {
                match r {
                    Ok(0) | Err(_) => stderr_open = false,
                    Ok(n) => {
                        let room = MAX_PROBE_STDERR.saturating_sub(err_bytes.len());
                        err_bytes.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
            }
            _ = sleep_until(grace) => {}
        }
    }
    if stage < 2 && out.rpc_error.is_none() && !out.signin && !stdout_open {
        out.rpc_error = Some("the server exited before answering".into());
    }
    out.stderr = String::from_utf8_lossy(&err_bytes).into_owned();
    Ok(out)
}

fn rpc(id: i64, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

async fn write_line(stdin: &mut tokio::process::ChildStdin, line: &str) -> Result<(), PollError> {
    let io = async {
        stdin.write_all(line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await
    };
    io.await
        .map_err(|e| PollError::Other(format!("antigravity probe stdin: {e}")))
}

async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// Turn what a probe saw into a poll result. `token_fresh`: the probe ran
/// with a token pill-router just renewed or confirmed unexpired, so weak
/// sign-in evidence is treated as a transient failure (retried next poll)
/// instead of locking the account out.
fn probe_result(o: &ProbeOutcome, token_fresh: bool) -> Result<PollResult, PollError> {
    if o.signin || signin_marker(&o.stderr) {
        return Ok(PollResult::signin_required());
    }
    let tier = extract_plan_tier(&o.stderr);
    if let Some(v) = extract_models_json(&o.stderr) {
        let mut r = parse_antigravity_quota(&v);
        if !r.buckets.is_empty() || r.validation_required {
            if tier.is_some() {
                r.plan_tier = tier;
            }
            return Ok(r);
        }
    }
    let blocked = o.stderr.to_ascii_uppercase().contains(VALIDATION_REQUIRED)
        || o.rpc_error
            .as_deref()
            .is_some_and(|e| e.to_ascii_uppercase().contains(VALIDATION_REQUIRED));
    let weak = WEAK_SIGNIN_MARKERS.iter().any(|m| o.stderr.contains(m));
    let rpc_signin = o.rpc_error.as_deref().is_some_and(signin_text);
    if weak || rpc_signin {
        if token_fresh {
            tracing::warn!(
                refresh_error = weak,
                rpc_error = rpc_signin,
                "antigravity probe failed to authenticate with a fresh token; retrying next poll"
            );
            return Err(PollError::Other(
                "antigravity probe could not authenticate with a fresh token (likely transient); \
                 retrying next poll"
                    .into(),
            ));
        }
        tracing::debug!("antigravity probe needs a sign-in");
        return Ok(PollResult::signin_required());
    }
    // No quota in the logs (an older server, or no `--debug` output): keep
    // harness-observed buckets and only refresh the flags and the plan.
    Ok(PollResult {
        passive: true,
        validation_required: blocked,
        plan_tier: tier,
        ..Default::default()
    })
}

/// The JSON object logged after a `CCPA fetchAvailableModels ... raw response:`
/// marker (the last complete one, when the server fetched more than once).
/// Only whitespace may separate a marker from its `{`: a marker followed by
/// anything else (an interleaved log line, possibly with its own braces) is
/// skipped, and a later marker is tried instead.
fn extract_models_json(stderr: &str) -> Option<Value> {
    let mut best: Option<(usize, Value)> = None;
    for marker in MODELS_MARKERS {
        for (i, _) in stderr.match_indices(marker) {
            let at = i + marker.len();
            let after = &stderr[at..];
            let body = after.trim_start();
            if !body.starts_with('{') {
                continue;
            }
            let start = at + (after.len() - body.len());
            let mut it = serde_json::Deserializer::from_str(&stderr[start..]).into_iter::<Value>();
            if let Some(Ok(v)) = it.next() {
                if v.is_object() && best.as_ref().is_none_or(|(b, _)| start > *b) {
                    best = Some((start, v));
                }
            }
        }
    }
    best.map(|(_, v)| v)
}

/// Plan tier from the `loadCodeAssist response:` line (a Python dict repr):
/// `paidTier.id` when present, else `currentTier.id`.
fn extract_plan_tier(stderr: &str) -> Option<String> {
    let at = stderr.rfind(CODE_ASSIST_MARKER)? + CODE_ASSIST_MARKER.len();
    let line = stderr[at..].lines().next().unwrap_or("").trim_start();
    let top = dict_entries(line)?;
    ["paidTier", "currentTier"]
        .iter()
        .find_map(|k| tier_id(&top, k))
}

/// The top-level `id` string of the tier object stored under `key` (`None`
/// when the value is not an object, e.g. Python's `None`).
fn tier_id(top: &[(String, &str)], key: &str) -> Option<String> {
    let (_, value) = top.iter().find(|(k, _)| k == key)?;
    dict_entries(value)?
        .iter()
        .find(|(k, _)| k == "id")
        .and_then(|(_, v)| quoted(v))
        .map(|(id, _)| id.trim().to_string())
        .filter(|id| !id.is_empty())
}

/// A `'...'` or `"..."` string at the start of `s` (backslash escapes
/// honoured): its content and the bytes it spans, quotes included.
fn quoted(s: &str) -> Option<(String, usize)> {
    let q = s.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    let mut out = String::new();
    let mut escaped = false;
    for (i, c) in s.char_indices().skip(1) {
        if escaped {
            out.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == q {
            return Some((out, i + 1));
        } else {
            out.push(c);
        }
    }
    None
}

/// Byte length of the value at the start of `s` (a Python dict repr or JSON
/// value): up to the `,` or closing bracket that ends it at nesting depth 0,
/// with brackets and quoted strings (which may hold either) tracked.
fn value_end(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' => {
                i += quoted(&s[i..])?.1;
                continue;
            }
            b'{' | b'[' | b'(' => depth += 1,
            b'}' | b']' | b')' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            b',' if depth == 0 => return Some(i),
            _ => {}
        }
        i += 1;
    }
    (depth == 0).then_some(b.len())
}

/// The top-level `key: value` pairs of the `{...}` object at the start of
/// `s` (values as raw text). Nested objects, lists and strings containing
/// braces or quotes are skipped as a whole, so only keys of this object are
/// returned.
fn dict_entries(s: &str) -> Option<Vec<(String, &str)>> {
    let mut rest = s.strip_prefix('{')?;
    let mut out = Vec::new();
    loop {
        rest = rest.trim_start();
        if rest.starts_with('}') {
            return Some(out);
        }
        let (key, n) = quoted(rest)?;
        rest = rest[n..].trim_start().strip_prefix(':')?.trim_start();
        let end = value_end(rest)?;
        out.push((key, rest[..end].trim_end()));
        rest = rest[end..].trim_start();
        match rest.strip_prefix(',') {
            Some(r) => rest = r,
            None if rest.starts_with('}') => return Some(out),
            None => return None,
        }
    }
}

fn signin_text(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    [
        "not logged in",
        "login required",
        "sign in",
        "unauthorized",
        "unauthenticated",
    ]
    .iter()
    .any(|p| l.contains(p))
}

#[async_trait]
impl QuotaPoller for AntigravityPoller {
    fn provider(&self) -> SubscriptionProvider {
        SubscriptionProvider::Antigravity
    }

    async fn poll(
        &self,
        account: &AccountConfig,
        credential: Option<&OAuthCredential>,
    ) -> Result<PollResult, PollError> {
        let Some(credential) = credential else {
            return Ok(PollResult::signin_required());
        };
        let status = self
            .config
            .current()
            .pollers
            .antigravity_status_command
            .clone();
        match status {
            Some(probe) => self.status_command(account, &probe).await,
            None => self.acp_probe(account, credential).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn families_shape_with_validation_required() {
        let v = json!({"families": {
            "claude_gpt": {"five_hour": {"used_percent": 40, "resets_at": "2030-01-01T00:00:00Z"},
                           "seven_day": {"used_percent": 10}},
            "gemini_argon": {"status": "VALIDATION_REQUIRED", "five_hour": {"used_percent": 0}},
            "gemini": {"five_hour": {"remaining_fraction": 0.25}}
        }});
        let r = parse_antigravity_quota(&v);
        let get = |k: &str| r.buckets.iter().find(|b| b.key.to_string() == k).unwrap();
        assert_eq!(get("family_five_hour:claude_gpt").used_pct, 40.0);
        assert_eq!(get("family_seven_day:claude_gpt").used_pct, 10.0);
        assert_eq!(get("family_five_hour:gemini").used_pct, 75.0);
        let argon = get("family_five_hour:gemini_argon");
        assert!(!argon.eligible);
        assert_eq!(
            argon.ineligible_reason.as_deref(),
            Some(VALIDATION_REQUIRED)
        );
        assert!(!r.validation_required);
    }

    #[test]
    fn quotas_array_and_models_shapes() {
        let v = json!({
            "quotas": [
                {"family": "claude_gpt", "window": "7d", "used_percent": 55, "reset_time": 1893456000},
                {"family": "gemini", "window": "5h", "remaining_fraction": 1.0}
            ],
            "models": {
                "gemini-4-neon": {"quotaInfo": {"remainingFraction": 0.1, "resetTime": "2030-01-01T00:00:00Z"}},
                "gemini-4-neon-high": {"quotaInfo": {"remainingFraction": 0.5}},
                "claude-opus-5-5": {"quotaInfo": {"remainingFraction": 0.9}, "status": "VALIDATION_REQUIRED"}
            }
        });
        let r = parse_antigravity_quota(&v);
        let get = |k: &str| r.buckets.iter().find(|b| b.key.to_string() == k).unwrap();
        assert_eq!(get("family_seven_day:claude_gpt").used_pct, 55.0);
        assert_eq!(get("family_five_hour:gemini").used_pct, 0.0);
        assert!((get("family_five_hour:gemini_argon").used_pct - 90.0).abs() < 1e-9);
        assert!(!get("family_five_hour:claude_gpt").eligible);
        assert!(!get("family_seven_day:claude_gpt").eligible);
    }

    #[test]
    fn model_with_reset_but_no_remaining_fraction_is_exhausted() {
        let r = parse_antigravity_quota(&json!({"models": {
            "gemini-4-neon": {"quotaInfo": {"resetTime": "2030-01-01T00:00:00Z"}}
        }}));
        assert_eq!(r.buckets[0].used_pct, 100.0);
        assert!(r.buckets[0].resets_at.is_some());
    }

    #[test]
    fn top_level_validation_required() {
        let r = parse_antigravity_quota(&json!({"error": {"status": "VALIDATION_REQUIRED"}}));
        assert!(r.validation_required);
    }

    const FREE_LOG: &str = r#"2026-12-05 10:00:01,001 DEBUG agy: starting ACP server
2026-12-05 10:00:02,210 DEBUG agy: loadCodeAssist response: {'currentTier': {'id': 'free-tier', 'name': 'Antigravity', 'description': 'Free'}, 'allowedTiers': [{'id': 'free-tier'}], 'cloudaicompanionProject': 'p-1'}
2026-12-05 10:00:02,480 DEBUG agy: CCPA fetchAvailableModels raw response:
{
  "models": {
    "claude-opus-5-5": {"quotaInfo": {"remainingFraction": 0.4, "resetTime": "2030-01-01T05:00:00Z"}},
    "gpt-6-sol": {"quotaInfo": {"remainingFraction": 0.9, "resetTime": "2030-01-01T04:00:00Z"}},
    "gemini-4-flash": {"quotaInfo": {"remainingFraction": 1.0}},
    "gemini-4-argon": {"quotaInfo": {"remainingFraction": 0.75, "resetTime": "2030-01-01T03:00:00Z"}},
    "tab_flash_lite_preview": {"quotaInfo": {"remainingFraction": 0.0, "resetTime": "2030-01-01T01:00:00Z"}},
    "tab_jump_flash_lite_preview": {"quotaInfo": {"remainingFraction": 0.0}},
    "chat_internal_v2": {"recommended": false, "quotaInfo": {"remainingFraction": 0.1}}
  }
}
2026-12-05 10:00:02,500 DEBUG agy: session created
"#;

    #[test]
    fn extracts_quota_and_free_tier_from_debug_stderr() {
        let r = probe_result(
            &ProbeOutcome {
                stderr: FREE_LOG.into(),
                ..Default::default()
            },
            true,
        )
        .unwrap();
        assert!(!r.passive && !r.needs_signin && !r.validation_required);
        assert_eq!(r.plan_tier.as_deref(), Some("free-tier"));
        let mut keys: Vec<String> = r.buckets.iter().map(|b| b.key.to_string()).collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "family_five_hour:claude_gpt",
                "family_five_hour:gemini",
                "family_five_hour:gemini_argon"
            ],
            "tab_* and unrecommended unknown models are not agent quota"
        );
        let get = |k: &str| r.buckets.iter().find(|b| b.key.to_string() == k).unwrap();
        assert!((get("family_five_hour:claude_gpt").used_pct - 60.0).abs() < 1e-9);
        assert_eq!(get("family_five_hour:gemini").used_pct, 0.0);
    }

    #[test]
    fn paid_tier_wins_over_current_tier() {
        let log = "loadCodeAssist response: {'currentTier': {'id': 'free-tier'}, 'paidTier': {'name': 'Pro', 'id': 'g1-pro-tier'}}\n";
        assert_eq!(extract_plan_tier(log).as_deref(), Some("g1-pro-tier"));
        let none =
            "loadCodeAssist response: {'currentTier': {'id': 'standard-tier'}, 'paidTier': None}\n";
        assert_eq!(extract_plan_tier(none).as_deref(), Some("standard-tier"));
        assert_eq!(extract_plan_tier("nothing here"), None);
    }

    #[test]
    fn tier_id_ignores_nested_ids_and_braces_in_strings() {
        // `privacyNotice` nests its own `id`, and the description holds braces
        // and an escaped quote, all before the tier's real top-level `id`.
        let log = "loadCodeAssist response: {'currentTier': {'privacyNotice': \
                   {'id': 'notice-1', 'showNotice': False}, 'description': \
                   'Free {tier} \\'id\\': \"x\" }{', 'id': 'free-tier', \
                   'name': 'Antigravity'}, 'allowedTiers': [{'id': 'other-tier'}], \
                   'paidTier': None}\n";
        assert_eq!(extract_plan_tier(log).as_deref(), Some("free-tier"));
        // A key that only appears inside a nested value or a string is not a tier.
        let nested = "loadCodeAssist response: {'meta': {'paidTier': {'id': 'nope'}}, \
                      'note': \"'paidTier': {'id': 'nope'}\", 'currentTier': {'id': 'standard-tier'}}\n";
        assert_eq!(extract_plan_tier(nested).as_deref(), Some("standard-tier"));
        // JSON quoting and non-string values parse too.
        let json_line = "loadCodeAssist response: {\"currentTier\": {\"rank\": 2, \
                         \"tags\": [\"a\", {\"id\": \"in-list\"}], \"id\": \"g1-pro-tier\"}}\n";
        assert_eq!(extract_plan_tier(json_line).as_deref(), Some("g1-pro-tier"));
        // Unbalanced text is not guessed at.
        assert_eq!(
            extract_plan_tier("loadCodeAssist response: {'currentTier': {'id': 'x'\n"),
            None
        );
    }

    #[test]
    fn interleaved_log_lines_do_not_break_models_extraction() {
        // A marker followed by an unrelated log line (with its own JSON-looking
        // braces) is skipped; the later marker with the real response wins.
        let log = "CCPA fetchAvailableModels raw response:\n\
                   2026-12-05 10:00:02,481 DEBUG agy: telemetry {\"event\": \"noise\"}\n\
                   2026-12-05 10:00:02,482 DEBUG agy: CCPA fetchAvailableModels raw response:\n\
                   {\"models\": {\"gemini-4-neon\": {\"quotaInfo\": {\"remainingFraction\": 0.3}}}}\n";
        let v = extract_models_json(log).unwrap();
        assert_eq!(
            v.pointer("/models/gemini-4-neon/quotaInfo/remainingFraction"),
            Some(&json!(0.3))
        );
        // A spurious marker followed by unrelated JSON is never taken as quota.
        let spurious = "CCPA fetchAvailableModels raw response: failed, retrying\n\
                        DEBUG agy: config {\"event\": \"noise\"}\n";
        assert!(extract_models_json(spurious).is_none());
        // Whitespace (including newlines) between marker and object is fine.
        assert!(
            extract_models_json("CCPA fetchAvailableModels raw response: \n\t {\"models\": {}}")
                .is_some()
        );
    }

    #[test]
    fn business_marker_and_latest_response_win() {
        let log = "CCPA fetchAvailableModels raw response: {\"models\": {\"gemini-4-neon\": {\"quotaInfo\": {\"remainingFraction\": 0.5}}}}\n\
                   CCPA fetchAvailableModels (business) raw response: {\"models\": {\"gemini-4-neon\": {\"quotaInfo\": {\"remainingFraction\": 0.2}}}}\n";
        let v = extract_models_json(log).unwrap();
        assert_eq!(
            v.pointer("/models/gemini-4-neon/quotaInfo/remainingFraction"),
            Some(&json!(0.2))
        );
        // A response cut off mid-object is not quota yet.
        assert!(
            extract_models_json("CCPA fetchAvailableModels raw response:\n{\"models\": {")
                .is_none()
        );
    }

    #[test]
    fn browser_login_means_signin_and_validation_is_flagged() {
        // Strong evidence means a sign-in even with a fresh token.
        for marker in SIGNIN_MARKERS {
            for fresh in [true, false] {
                let r = probe_result(
                    &ProbeOutcome {
                        stderr: format!("x\n{marker}: please open a browser\n"),
                        ..Default::default()
                    },
                    fresh,
                )
                .unwrap();
                assert!(r.needs_signin, "{marker} fresh={fresh}");
            }
        }
        let r = probe_result(
            &ProbeOutcome {
                stderr: "error: VALIDATION_REQUIRED: verify your account\n".into(),
                ..Default::default()
            },
            true,
        )
        .unwrap();
        assert!(r.validation_required && r.passive && r.buckets.is_empty());
        let unauthenticated = ProbeOutcome {
            rpc_error: Some("Unauthenticated: not logged in".into()),
            ..Default::default()
        };
        assert!(probe_result(&unauthenticated, false).unwrap().needs_signin);
        // With a token pill-router just confirmed, the same answer is retried.
        assert!(probe_result(&unauthenticated, true).is_err());
    }

    #[test]
    fn refresh_error_with_a_fresh_token_is_transient() {
        let o = ProbeOutcome {
            stderr: "google.auth.exceptions.RefreshError: ('backendError', 503)\n".into(),
            ..Default::default()
        };
        let e = probe_result(&o, true).unwrap_err();
        assert!(matches!(e, PollError::Other(_)), "{e:?}");
        // Without a known-fresh token it still means a sign-in.
        assert!(probe_result(&o, false).unwrap().needs_signin);
        // Revocation evidence alongside it is a sign-in either way.
        let revoked = ProbeOutcome {
            stderr: "RefreshError: ('invalid_grant: Token has been expired or revoked.')\n".into(),
            ..Default::default()
        };
        assert!(probe_result(&revoked, true).unwrap().needs_signin);
        // Quota that arrived anyway proves the token works.
        let with_quota = ProbeOutcome {
            stderr: format!("RefreshError: transient\n{FREE_LOG}"),
            ..Default::default()
        };
        let r = probe_result(&with_quota, true).unwrap();
        assert!(!r.needs_signin && !r.buckets.is_empty());
    }

    #[test]
    fn no_quota_in_the_logs_keeps_harness_state() {
        let r = probe_result(
            &ProbeOutcome {
                stderr: "loadCodeAssist response: {'currentTier': {'id': 'free-tier'}}\n".into(),
                ..Default::default()
            },
            true,
        )
        .unwrap();
        assert!(r.passive && !r.needs_signin);
        assert_eq!(r.plan_tier.as_deref(), Some("free-tier"));
        assert!(
            probe_result(&ProbeOutcome::default(), true)
                .unwrap()
                .passive
        );
    }

    #[test]
    fn freshness_needs_a_known_future_expiry() {
        let at = |expires_at| OAuthCredential {
            access_token: "at".into(),
            expires_at,
            ..Default::default()
        };
        let now = chrono::Utc::now();
        assert!(token_is_fresh(&at(Some(now + chrono::Duration::hours(1)))));
        assert!(!token_is_fresh(&at(Some(
            now + chrono::Duration::seconds(5)
        ))));
        assert!(!token_is_fresh(&at(Some(now - chrono::Duration::hours(1)))));
        assert!(!token_is_fresh(&at(None)));
    }

    #[cfg(unix)]
    #[test]
    fn probe_homes_are_private_and_crash_leftovers_are_swept() {
        use std::os::unix::fs::PermissionsExt;
        let data = tempfile::tempdir().unwrap();
        let homes = data.path().join(PROBE_HOMES_DIR);
        std::fs::create_dir_all(homes.join("agqLEFTOVER/.gemini")).unwrap();
        std::fs::write(homes.join("agqLEFTOVER/.gemini/acp_token.json"), "rt").unwrap();
        std::fs::create_dir_all(homes.join("keep-me")).unwrap();

        let cfg = ConfigStore::new(Default::default(), None).unwrap();
        let p = AntigravityPoller::new(cfg, data.path());
        assert!(
            !homes.join("agqLEFTOVER").exists(),
            "stale probe home removed"
        );
        assert!(
            homes.join("keep-me").exists(),
            "only agq* entries are swept"
        );

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let home = p.probe_home().unwrap();
        assert!(home.path().starts_with(&homes));
        assert_eq!(mode(home.path()), 0o700);
        assert_eq!(mode(&homes), 0o700);
        assert_eq!(mode(&data.path().join("tmp")), 0o700);

        let (slot_a, a) = p.unpack_slot().unwrap();
        let (_slot_b, b) = p.unpack_slot().unwrap();
        assert_ne!(a, b, "concurrent probes never share an unpack dir");
        assert_eq!(mode(&a), 0o700);
        assert!(p.unpack_slot().is_err(), "one slot per probe permit");
        drop(slot_a);
        std::fs::write(a.join("leftover.txt"), "x").unwrap();
        let (_again, c) = p.unpack_slot().unwrap();
        assert_eq!(a, c, "a freed slot is reused");
        assert_eq!(
            std::fs::read_dir(&c).unwrap().count(),
            0,
            "a slot is emptied before the next probe uses it"
        );
    }

    #[cfg(unix)]
    #[test]
    fn startup_wipes_slot_dirs_without_following_symlinks() {
        let data = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("keep.txt"), "x").unwrap();
        let slot = data.path().join(PROBE_UNPACK_DIR).join("0");
        std::fs::create_dir_all(slot.join("unpacked_1/lib")).unwrap();
        std::fs::write(slot.join("cacerts_resource_1.txt"), "x").unwrap();
        std::os::unix::fs::symlink(outside.path(), slot.join("link")).unwrap();

        let cfg = ConfigStore::new(Default::default(), None).unwrap();
        let p = AntigravityPoller::new(cfg, data.path());
        assert_eq!(
            std::fs::read_dir(data.path().join(PROBE_UNPACK_DIR))
                .unwrap()
                .count(),
            0,
            "leftovers from an earlier run are removed"
        );
        assert!(
            outside.path().join("keep.txt").exists(),
            "symlink not followed"
        );
        let (_slot, dir) = p.unpack_slot().unwrap();
        assert_eq!(dir, slot, "the slot dir is recreated on use");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn tab_models_with_an_explicit_family_are_still_skipped() {
        let r = parse_antigravity_quota(&json!({"models": {
            "tab_flash_lite_preview": {"family": "gemini", "quotaInfo": {"remainingFraction": 0.0}},
            "mystery-model": {"family": "gemini", "recommended": false, "quotaInfo": {"remainingFraction": 0.5}}
        }}));
        // An explicit family keeps an unrecommended model; a tab_* key never counts.
        assert_eq!(r.buckets.len(), 1);
        assert_eq!(r.buckets[0].used_pct, 50.0);
    }

    #[test]
    fn probe_home_gets_settings_and_the_current_token_only() {
        let acct = tempfile::tempdir().unwrap();
        let probe = tempfile::tempdir().unwrap();
        let acp = acct.path().join(ANTIGRAVITY_ACP_DIR);
        std::fs::create_dir_all(&acp).unwrap();
        std::fs::write(acp.join("settings.json"), r#"{"theme": "dark"}"#).unwrap();
        std::fs::write(
            acct.path().join(ANTIGRAVITY_TOKEN_FILE),
            serde_json::to_vec(&json!({
                "type": "authorized_user",
                "token": "old-at",
                "refresh_token": "rt-1",
                "token_uri": "https://issuer.example/token",
                "client_id": "issuer-id",
                "client_secret": "issuer-secret",
                "project_id": "p-1",
                "scopes": ["openid", "https://www.googleapis.com/auth/cloud-platform"]
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::create_dir_all(acct.path().join("conversations")).unwrap();
        let expires = chrono::Utc::now() + chrono::Duration::hours(1);
        let cred = OAuthCredential {
            access_token: "fresh-at".into(),
            refresh_token: Some("rt-1".into()),
            expires_at: Some(expires),
            ..Default::default()
        };
        prepare_probe_home(probe.path(), acct.path(), &cred, None).unwrap();
        let read = |rel: &str| -> Value {
            serde_json::from_slice(&std::fs::read(probe.path().join(rel)).unwrap()).unwrap()
        };
        let settings = read(&format!("{ANTIGRAVITY_ACP_DIR}/settings.json"));
        assert_eq!(settings["theme"], "dark");
        assert_eq!(settings["auth"]["type"], "oauth-personal");
        let token = read(ANTIGRAVITY_TOKEN_FILE);
        assert_eq!(token["token"], "fresh-at");
        assert_eq!(token["client_id"], "issuer-id");
        assert_eq!(token["token_uri"], "https://issuer.example/token");
        // Everything the server needs to refresh with the issuing client.
        assert_eq!(token["refresh_token"], "rt-1");
        assert_eq!(token["client_secret"], "issuer-secret");
        assert_eq!(token["project_id"], "p-1");
        assert_eq!(
            token["scopes"],
            json!(["openid", "https://www.googleapis.com/auth/cloud-platform"])
        );
        let expiry = token["expiry"].as_str().unwrap();
        let parsed = chrono::DateTime::parse_from_rfc3339(expiry).unwrap();
        assert!((parsed.timestamp() - expires.timestamp()).abs() <= 1);
        assert!(!probe.path().join("conversations").exists());
    }
}
