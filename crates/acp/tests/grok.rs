//! Grok accounts end to end, on a stand-in for its CLI (`mock-grok`).

mod common;

use chrono::Utc;
use common::{Client, Env, chunk_texts, env_with, wait_until};
use futures::StreamExt;
use pill_router_acp::harness::provider_command;
use pill_router_acp::signin::SigninSettings;
use pill_router_acp::{
    AcpError, CatalogSync, GrokPoller, OAuthRefresher, PollerLoop, PollerRegistry, ProbeModels,
    PromptEvent, PromptEvents, QuotaPoller, RefreshScope, SigninKind, SigninManager, TurnUsage,
    TurnWishes, probe_account_with,
};
use pill_router_core::account_health::ProbeErrorClass;
use pill_router_core::catalog::{DiscoveredEntry, DiscoveredSourceKind};
use pill_router_core::config::{AccountConfig, HarnessBinary};
use pill_router_core::quota::BucketKind;
use pill_router_core::routing::{HarnessRejection, LockKind, account_key, account_model_key};
use pill_router_core::{
    CoreError, CredentialRefresher, OAuthCredential, OutboundClient, RouterConfig,
    SubscriptionProvider,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const GROK: SubscriptionProvider = SubscriptionProvider::Grok;
const MODEL: &str = "grok-9";

const MODELS: &str = r#"[
    {"modelId": "grok-9", "name": "Grok 9", "_meta": {"totalContextTokens": 300000,
     "agentType": "grok-build-plan", "reasoningEffort": "high",
     "reasoningEfforts": [{"value": "low"}, {"value": "medium"}, {"value": "high", "default": true}]}},
    {"modelId": "grok-9-mini", "name": "Grok 9 Mini", "_meta": {"totalContextTokens": 100000}}
]"#;

/// Three models that run at different efforts by themselves; the last one does
/// not say at which.
const EFFORT_MODELS: &str = r#"[
    {"modelId": "grok-9", "_meta": {"reasoningEffort": "low", "reasoningEfforts":
        [{"value": "low"}, {"value": "medium"}, {"value": "high", "default": true}]}},
    {"modelId": "grok-9-fast", "_meta": {"reasoningEffort": "high", "reasoningEfforts":
        [{"value": "low", "default": true}, {"value": "medium"}, {"value": "high"}]}},
    {"modelId": "grok-9-plain", "_meta": {"reasoningEffort": "low", "reasoningEfforts":
        [{"value": "low"}, {"value": "medium"}, {"value": "high"}]}}
]"#;

const WEEKLY: &str = r#"{"config": {"creditUsagePercent": 37.5, "currentPeriod":
    {"type": "USAGE_PERIOD_TYPE_WEEKLY", "end": "2030-01-07T00:00:00Z"}},
    "subscription_tier": "SuperGrok"}"#;

/// Accounts `g1` (signed in) and `g2` behind `grok-9`, on the mock CLI.
fn grok_env() -> Env {
    let mut cfg = RouterConfig::parse(
        r#"
        [[accounts]]
        id = "g1"
        provider = "grok"
        [[accounts]]
        id = "g2"
        provider = "grok"
        [[models]]
        model = "grok-9"
        [[models.tiers]]
        strategy = "strict_priority"
        target = { kind = "subscription_pool", provider = "grok", accounts = ["g1", "g2"], harness_model = "grok-9" }
        "#,
    )
    .unwrap();
    cfg.harness.binaries.insert(
        GROK,
        HarnessBinary {
            path: env!("CARGO_BIN_EXE_mock-grok").into(),
            args: GROK.default_harness_args(),
        },
    );
    let e = env_with(cfg);
    for id in ["g1", "g2"] {
        e.db.upsert_account(id, GROK, id, "active").unwrap();
    }
    set(&e, "g1", "mock-models", MODELS);
    set(&e, "g1", "mock-billing", WEEKLY);
    sign_in(&e, "g1", "at-1", "user-1");
    e
}

fn set(e: &Env, id: &str, file: &str, text: &str) {
    let path = e.home(GROK, id).join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn auth_file(e: &Env, id: &str) -> PathBuf {
    e.home(GROK, id).join(".grok/auth.json")
}

/// What the CLI keeps for a sign-in, written the way no JSON writer would.
fn auth_text(key: &str, user: &str) -> String {
    format!(
        "{{ \"https://auth.x.ai::mock\":\n  {{\"key\":\"{key}\", \"auth_mode\":\"oidc\", \"user_id\":\"{user}\", \"email\":\"{user}@example.invalid\", \"refresh_token\":\"rt-{key}\"}} }}\n"
    )
}

fn sign_in(e: &Env, id: &str, key: &str, user: &str) {
    set(e, id, ".grok/auth.json", &auth_text(key, user));
}

/// `g2` signed in too, with the same models.
fn sign_in_second(e: &Env) {
    set(e, "g2", "mock-models", MODELS);
    sign_in(e, "g2", "at-2", "user-2");
}

/// Route `model` to `g1`, as configured by `more`.
fn add_route(e: &Env, model: &str, more: &str) {
    let parsed = RouterConfig::parse(&format!(
        r#"
        [[accounts]]
        id = "g1"
        provider = "grok"
        [[models]]
        model = "{model}"
        {more}
        [[models.tiers]]
        target = {{ kind = "subscription_pool", provider = "grok", accounts = ["g1"], harness_model = "{model}" }}
        "#
    ))
    .unwrap();
    e.config
        .update(|c| {
            c.models.extend(parsed.models.iter().cloned());
            Ok(())
        })
        .unwrap();
}

fn vault_text(e: &Env, id: &str) -> Option<String> {
    let secret = e.db.account_credential_secret(&e.vault, id).unwrap()?;
    let cred = OAuthCredential::from_secret(&secret).unwrap();
    Some(cred.access_token.expose().to_string())
}

fn account(e: &Env, id: &str) -> AccountConfig {
    e.config.current().account(id).cloned().unwrap()
}

/// The JSON lines the account's CLI wrote to `file`, without one it is still
/// writing.
fn lines(e: &Env, id: &str, file: &str) -> Vec<Value> {
    let text = std::fs::read_to_string(e.home(GROK, id).join(file)).unwrap_or_default();
    let whole = text.rsplit_once('\n').map_or("", |(whole, _)| whole);
    whole
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// The requests the account's CLI was sent, by method.
fn requests(e: &Env, id: &str, method: &str) -> Vec<Value> {
    lines(e, id, "mock-requests")
        .into_iter()
        .filter(|m| m["method"] == method)
        .map(|m| m["params"].clone())
        .collect()
}

fn text(t: &str) -> Vec<Value> {
    vec![json!({"type": "text", "text": t})]
}

async fn collect(mut events: PromptEvents) -> (String, PromptEvent) {
    let mut said = String::new();
    while let Some(ev) = events.next().await {
        match ev {
            PromptEvent::Update(u) => {
                assert_eq!(u["sessionUpdate"], "agent_message_chunk", "{u}");
                said.push_str(u["content"]["text"].as_str().unwrap());
            }
            end => return (said, end),
        }
    }
    panic!("the turn never ended");
}

async fn ask(e: &Env, id: &str, prompt: &str) -> (String, PromptEvent) {
    let turn = e.router.run_prompt_on_account(id, MODEL, text(prompt));
    collect(turn.await.unwrap()).await
}

fn grok_pollers(e: &Env) -> PollerRegistry {
    let mut pollers = PollerRegistry::new();
    PollerLoop::add_harness_pollers(&mut pollers, &e.harness);
    pollers
}

fn poller(e: &Env) -> Arc<dyn QuotaPoller> {
    grok_pollers(e)[&GROK].clone()
}

fn poll_loop(e: &Env) -> Arc<PollerLoop> {
    Arc::new(PollerLoop::new(
        e.config.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        grok_pollers(e),
    ))
}

// ------------------------------------------------------------------ sessions

#[tokio::test]
async fn a_turn_has_no_tools_and_its_text_stays_text() {
    let e = grok_env();
    let secret = e.dir.path().join("host-secret");
    std::fs::write(&secret, "HOST SECRET").unwrap();
    for prompt in [
        format!("read @{} please", secret.display()),
        "/compact now".to_string(),
        "!touch /tmp/x".to_string(),
    ] {
        let (said, end) = ask(&e, "g1", &prompt).await;
        assert_eq!(said, format!("[grok-9 high]  {prompt}"));
        let usage = TurnUsage {
            input_tokens: 100,
            output_tokens: 22,
            cache_read_tokens: 11,
            cache_write_tokens: 0,
            thought_tokens: 7,
        };
        let PromptEvent::Done { usage: counted, .. } = end else {
            panic!("{end:?}");
        };
        assert_eq!(counted, Some(usage));
    }
    // Asked for without tools, and nothing of a closed session stays behind.
    for p in requests(&e, "g1", "session/new") {
        assert_eq!(p["mcpServers"], json!([]));
        assert_eq!(p["_meta"]["agentProfile"]["injectDefaultTools"], false);
    }
    let sessions = e.home(GROK, "g1").join(".grok/sessions");
    wait_until("the sessions gone", || {
        std::fs::read_dir(&sessions).map_or(0, Iterator::count) == 0
    })
    .await;
}

/// A native client gets the same session: its own MCP servers and `_meta`
/// change nothing, and the CLI's private notifications never reach it.
#[tokio::test]
async fn a_native_client_brings_no_tools_either() {
    let e = grok_env();
    let mut c = Client::new(e.router.clone());
    let r = c
        .call(
            "session/new",
            json!({"cwd": "/tmp", "model": MODEL, "_meta": {"yoloMode": true},
                "mcpServers": [{"name": "m", "command": "/bin/true", "args": []}]}),
        )
        .await
        .unwrap();
    let sid = r["sessionId"].as_str().unwrap().to_string();
    let prompt = json!([{"type": "text", "text": "hi", "_meta": {"command": "id"}}]);
    c.call(
        "session/prompt",
        json!({"sessionId": sid, "prompt": prompt}),
    )
    .await
    .unwrap();
    let got = c.drain();
    assert_eq!(chunk_texts(&got), ["[grok-9 high]  hi"]);
    assert_eq!(got.len(), 1, "{got:?}");
    let opened = &requests(&e, "g1", "session/new")[0];
    assert_eq!(opened["mcpServers"], json!([]));
    assert_eq!(opened["_meta"]["yoloMode"], false);
    let sent = &requests(&e, "g1", "session/prompt")[0]["prompt"];
    assert!(!sent.to_string().contains("_meta"), "{sent}");
}

/// A session without tools has nothing to ask its client: each request is
/// refused at once, never shown, and the turn can still move elsewhere.
#[tokio::test]
async fn a_native_client_is_never_asked_anything() {
    let e = grok_env();
    sign_in_second(&e);
    set(&e, "g1", "mock-asks", "");
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    // Asked, this client would never answer.
    tokio::time::timeout(Duration::from_secs(20), c.prompt(&sid, "one"))
        .await
        .expect("the turn waits for nobody")
        .unwrap();
    let got = c.drain();
    assert_eq!(chunk_texts(&got), ["[grok-9 high]  one"]);
    assert_eq!(got.len(), 1, "{got:?}");
    let answers = lines(&e, "g1", "mock-answers");
    assert_eq!(answers.len(), 3, "{answers:?}");
    assert_eq!(answers[0]["result"]["outcome"]["outcome"], "cancelled");
    assert_eq!(answers[1]["error"]["code"], -32001);
    assert_eq!(answers[2]["error"]["code"], -32601);

    let spent = cli_error(429, "You have run out of included usage.");
    set(&e, "g1", "mock-prompt-error", &spent);
    c.prompt(&sid, "two").await.unwrap();
    assert!(chunk_texts(&c.drain())[0].ends_with("two"));
    assert_eq!(requests(&e, "g2", "session/prompt").len(), 1);
}

/// It could only read settings out of a client's directory.
#[tokio::test]
async fn a_client_directory_is_never_the_sessions() {
    let e = grok_env();
    e.config
        .update(|c| {
            c.acp.allow_client_cwd = true;
            Ok(())
        })
        .unwrap();
    let mine = tempfile::tempdir().unwrap();
    let mut c = Client::new(e.router.clone());
    let mut dirs = Vec::new();
    for _ in 0..2 {
        let params = json!({"cwd": mine.path(), "mcpServers": []});
        let r = c.call("session/new", params).await.unwrap();
        let sid = r["sessionId"].as_str().unwrap().to_string();
        let opened = requests(&e, "g1", "session/new");
        let cwd = PathBuf::from(opened.last().unwrap()["cwd"].as_str().unwrap());
        assert!(cwd.is_dir());
        let name = cwd.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("sess-"), "{name}");
        dirs.push((sid, cwd));
    }
    assert_ne!(dirs[0].1, dirs[1].1);
    for (sid, cwd) in dirs {
        assert!(e.router.close_session(&sid));
        wait_until("the directory gone", || !cwd.exists()).await;
    }
    assert!(mine.path().is_dir());
}

/// The router never takes the CLI's word for granted: a session that reports
/// a tool, or reports nothing, gets no prompt.
#[tokio::test(start_paused = false)]
async fn a_session_with_tools_or_without_a_report_is_never_prompted() {
    for (mode, why) in [
        ("some", "with tools"),
        ("silent", "did not say which tools"),
    ] {
        let e = grok_env();
        set(&e, "g1", "mock-tools", mode);
        let err = match e
            .router
            .run_prompt_on_account("g1", MODEL, text("hi"))
            .await
        {
            Err(e) => e.to_string(),
            Ok(_) => panic!("{mode}: served"),
        };
        assert!(err.contains(why), "{mode}: {err}");
        assert!(requests(&e, "g1", "session/prompt").is_empty(), "{mode}");
        assert_eq!(requests(&e, "g1", "session/close").len(), 1, "{mode}");
        // Nothing is held against the account.
        let key = account_key("g1");
        assert!(e.pool.locks().get(&key, e.pool.now()).is_none(), "{mode}");
    }
}

#[tokio::test]
async fn a_session_that_comes_by_a_tool_gets_no_further_prompt() {
    let e = grok_env();
    set(&e, "g1", "mock-tools", "late");
    let mut c = Client::new(e.router.clone());
    let r = c
        .call(
            "session/new",
            json!({"cwd": "/tmp", "model": MODEL, "mcpServers": []}),
        )
        .await
        .unwrap();
    let sid = r["sessionId"].as_str().unwrap().to_string();
    c.prompt(&sid, "one").await.unwrap();
    let err = c.prompt(&sid, "two").await.unwrap_err();
    assert!(err.message.contains("with tools"), "{err}");
    assert_eq!(requests(&e, "g1", "session/prompt").len(), 1);
}

/// Nobody waits for the report of a CLI that is gone.
#[tokio::test]
async fn a_cli_that_dies_before_its_report_fails_the_session_at_once() {
    let e = grok_env();
    set(&e, "g1", "mock-tools", "die");
    let child = e.harness.child(&account(&e, "g1")).await.unwrap();
    let began = std::time::Instant::now();
    let err = child
        .new_session(json!({"cwd": "/tmp", "mcpServers": []}))
        .await
        .unwrap_err();
    assert!(began.elapsed() < Duration::from_secs(5), "{err}");
    assert!(!err.message.contains("which tools"), "{err}");
}

#[tokio::test]
async fn an_older_cli_is_not_used() {
    let e = grok_env();
    set(&e, "g1", "mock-version", "1.0.121");
    let err = e.harness.child(&account(&e, "g1")).await.unwrap_err();
    assert!(err.to_string().contains("1.0.122 or newer"), "{err}");
}

/// What a host's own environment must not change.
const HOSTILE: [(&str, &str); 5] = [
    ("XAI_API_KEY", "xai-of-the-host"),
    ("GROK_MODEL", "model-of-the-host"),
    ("GROK_HOME", "/home-of-the-host"),
    ("GROK_MANAGED_CONFIG", "true"),
    ("GROK_FOLDER_TRUST", "0"),
];

/// Runs itself again with [`HOSTILE`] set: a test cannot change its own
/// environment without `unsafe`.
#[tokio::test]
async fn the_home_is_isolated_and_no_api_key_reaches_the_cli() {
    if std::env::var("XAI_API_KEY").as_deref() != Ok(HOSTILE[0].1) {
        let name = "the_home_is_isolated_and_no_api_key_reaches_the_cli";
        let out = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .envs(HOSTILE)
            .output()
            .await
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{said}");
        assert!(said.contains("1 passed"), "{said}");
        return;
    }
    let e = grok_env();
    ask(&e, "g1", "hi").await;
    let home = e.home(GROK, "g1");
    let env = std::fs::read_to_string(home.join("mock-env")).unwrap();
    let get = |k: &str| env.lines().find_map(|l| l.strip_prefix(&format!("{k}=")));
    assert_eq!(get("HOME"), home.to_str());
    assert_eq!(get("GROK_HOME"), home.join(".grok").to_str());
    assert_eq!(get("GROK_DISABLE_API_KEY_AUTH"), Some("1"));
    assert_eq!(get("GROK_TELEMETRY_ENABLED"), Some("false"));
    assert_eq!(get("GROK_MANAGED_CONFIG"), Some("false"));
    assert_eq!(get("GROK_FOLDER_TRUST"), Some("1"));
    for (name, value) in HOSTILE {
        assert!(!env.contains(&format!("{name}={value}")), "{name}");
    }
    assert!(!env.contains("XAI_API_KEY") && !env.contains("GROK_MODEL="));
    // The command itself starts from an empty environment.
    let cmd = provider_command(GROK, "grok", &home).unwrap();
    assert!(cmd.as_std().get_envs().all(|(k, _)| k != "XAI_API_KEY"));
    let starts = std::fs::read_to_string(home.join("mock-starts")).unwrap();
    assert_eq!(starts, "--no-auto-update agent --no-leader stdio\n");
    for f in ["config.toml", "requirements.toml"] {
        let text = std::fs::read_to_string(home.join(".grok").join(f)).unwrap();
        assert!(text.contains("\"Read\""), "{f}");
    }
}

#[tokio::test]
async fn effort_is_set_from_what_the_session_offers() {
    let e = grok_env();
    for (asked, runs) in [
        (Some("low"), "low"),
        // Not the one set on the session before.
        (None, "high"),
        (Some("medium"), "medium"),
        (Some("turbo"), "high"),
        (Some("none"), "low"),
        (Some("max"), "high"),
    ] {
        let wishes = TurnWishes {
            effort: asked.map(str::to_string),
            ..Default::default()
        };
        let (events, _) = e
            .router
            .run_prompt_on_account_as_wished("g1", MODEL, MODEL, wishes, text("hi"))
            .await
            .unwrap();
        let (said, _) = collect(events).await;
        assert_eq!(said, format!("[grok-9 {runs}]  hi"), "{asked:?}");
    }
}

/// The CLI starts a session at the effort last set on any other. None may
/// reach a request that did not ask for it, however the model is selected.
#[tokio::test]
async fn an_effort_never_carries_over_from_an_earlier_request() {
    for old_select in [false, true] {
        let e = grok_env();
        set(&e, "g1", "mock-models", EFFORT_MODELS);
        if old_select {
            set(&e, "g1", "mock-old-select", "");
        }
        add_route(&e, "grok-9-fast", "");
        add_route(&e, "grok-9-plain", "default_effort = \"high\"");
        for (model, asked, runs) in [
            (MODEL, Some("medium"), "medium"),
            ("grok-9-fast", None, "low"),
            (MODEL, None, "high"),
            ("grok-9-fast", Some("high"), "high"),
            ("grok-9-fast", None, "low"),
            // Only its route says what it runs at.
            ("grok-9-plain", None, "high"),
            ("grok-9-plain", Some("low"), "low"),
            ("grok-9-plain", None, "high"),
        ] {
            let said = ask_at(&e, model, asked).await;
            let want = format!("[{model} {runs}]  hi");
            assert_eq!(said, want, "{asked:?} old_select={old_select}");
        }
    }
}

/// A refused effort does not leave the one before it in place.
#[tokio::test]
async fn a_refused_effort_falls_back_to_the_default() {
    let e = grok_env();
    assert_eq!(
        ask_at(&e, MODEL, Some("medium")).await,
        "[grok-9 medium]  hi"
    );
    set(&e, "g1", "mock-effort-error", "low");
    assert_eq!(ask_at(&e, MODEL, Some("low")).await, "[grok-9 high]  hi");
}

/// An account check of `g1` on `model`.
async fn check(e: &Env, model: &str) {
    let m = ProbeModels::Exact(model.into());
    let r = probe_account_with(&e.harness, &account(e, "g1"), &m, Duration::from_secs(60)).await;
    assert!(r.ok, "{model}: {r:?}");
}

/// The efforts the account's CLI was asked to set.
fn efforts_set(e: &Env) -> Vec<String> {
    requests(e, "g1", "session/set_config_option")
        .iter()
        .filter(|p| p["configId"] == "reasoning_effort")
        .map(|p| p["value"].as_str().unwrap().to_string())
        .collect()
}

/// A check runs at the lowest effort of the model it selects. A later request
/// that names none does not, if its model or its route has a default. With
/// neither the CLI's own rule is left: the effort last set, here the check's.
#[tokio::test]
async fn a_check_runs_at_the_lowest_effort_and_later_requests_do_not() {
    for old_select in [false, true] {
        let e = grok_env();
        set(&e, "g1", "mock-models", EFFORT_MODELS);
        if old_select {
            set(&e, "g1", "mock-old-select", "");
        }
        add_route(&e, "grok-9-fast", "default_effort = \"medium\"");
        add_route(&e, "grok-9-plain", "");
        for (model, runs) in [
            (MODEL, "high"),
            ("grok-9-fast", "medium"),
            ("grok-9-plain", "low"),
        ] {
            // Away from the lowest, so that the check has to set it.
            ask_at(&e, model, Some("high")).await;
            let before = efforts_set(&e).len();
            check(&e, model).await;
            assert_eq!(efforts_set(&e)[before..], ["low"], "{model}");
            let said = ask_at(&e, model, None).await;
            assert_eq!(said, format!("[{model} {runs}]  hi"), "{old_select}");
        }
    }
}

/// Back on the model the session opened on, its effort is the one set for the
/// model tried in between.
#[tokio::test]
async fn a_check_that_returns_to_its_first_model_sets_the_effort_again() {
    let e = grok_env();
    set(
        &e,
        "g1",
        "mock-models",
        r#"[{"modelId": "grok-9", "_meta": {"reasoningEfforts": [{"value": "high"}]}},
            {"modelId": "x", "_meta": {"reasoningEfforts": [{"value": "low"}]}}]"#,
    );
    set(&e, "g1", "mock-refused-model", "x");
    let m = ProbeModels::Candidates(vec!["x".into(), MODEL.into()]);
    let r = probe_account_with(&e.harness, &account(&e, "g1"), &m, Duration::from_secs(20)).await;
    assert!(r.ok && r.model.as_deref() == Some(MODEL), "{r:?}");
    assert_eq!(efforts_set(&e), ["low", "high"]);
}

/// A model without efforts has none set, and one the CLI refuses or never
/// answers for does not fail the check.
#[tokio::test]
async fn a_check_passes_whatever_becomes_of_its_effort() {
    let e = grok_env();
    check(&e, "grok-9-mini").await;
    assert!(efforts_set(&e).is_empty());
    set(&e, "g1", "mock-effort-error", "low");
    check(&e, MODEL).await;
    set(&e, "g1", "mock-effort-silent", "");
    check(&e, MODEL).await;
    assert_eq!(efforts_set(&e), ["low", "low"]);
}

async fn ask_at(e: &Env, model: &str, effort: Option<&str>) -> String {
    let wishes = TurnWishes {
        effort: effort.map(str::to_string),
        ..Default::default()
    };
    let turn = e
        .router
        .run_prompt_on_account_as_wished("g1", model, model, wishes, text("hi"));
    collect(turn.await.unwrap().0).await.0
}

// -------------------------------------------------------------------- errors

fn cli_error(status: u16, text: &str) -> String {
    let code = if status == 429 { -32003 } else { -32603 };
    let message = format!("API error (status {status} X): {text}\n\n  Model: x");
    json!({"code": code, "message": "Internal error",
        "data": {"message": message, "http_status": status}})
    .to_string()
}

#[tokio::test]
async fn limits_and_missing_models_are_told_apart() {
    let e = grok_env();
    for (status, says, kind) in [
        (
            429,
            "You have run out of included usage.",
            Some(LockKind::Hard),
        ),
        (
            429,
            "subscription:free-usage-exhausted: Come back later.",
            Some(LockKind::Hard),
        ),
        (429, "Too many requests", Some(LockKind::Transient)),
        (402, "Payment required", Some(LockKind::Hard)),
        (
            403,
            "Your plan does not include this model yet (beta access)",
            None,
        ),
        (
            403,
            "The model 'grok-9' requires a Grok subscription.",
            None,
        ),
        (
            403,
            "You have run out of credits. Add more to keep access to this model",
            Some(LockKind::Hard),
        ),
        (500, "upstream broke", None),
    ] {
        set(&e, "g1", "mock-prompt-error", &cli_error(status, says));
        let (_, end) = ask(&e, "g1", "hi").await;
        let PromptEvent::Error {
            lock_kind, message, ..
        } = end
        else {
            panic!("{end:?}");
        };
        assert_eq!(lock_kind, kind, "{status} {says}");
        assert!(!message.contains("Model: x"), "{message}");
        if status == 403 && kind.is_none() {
            assert_eq!(message, "unknown model grok-9: not available for your plan");
            assert_eq!(
                HarnessRejection::classify(&message),
                HarnessRejection::Excluded
            );
        }
    }
    assert!(!needs_signin(&e, "g1"));
}

/// On a 403 the bare words say nothing of a spent plan: one names the model
/// or a feature as often. On a 402 and a 429 they still do.
#[tokio::test]
async fn credits_and_quota_alone_rest_no_account_on_a_403() {
    let e = grok_env();
    let limit = async |status: u16, says: &str| {
        set(&e, "g1", "mock-prompt-error", &cli_error(status, says));
        match ask(&e, "g1", "hi").await.1 {
            PromptEvent::Error {
                lock_kind, message, ..
            } => (lock_kind, message),
            end => panic!("{end:?}"),
        }
    };
    let model = "This model is not available on your plan. Buy credits to use it.";
    let (kind, message) = limit(403, model).await;
    assert_eq!(kind, None, "{message}");
    assert_eq!(message, "unknown model grok-9: not available for your plan");
    for says in ["Buy credits to use this feature.", "This needs a quota."] {
        assert_eq!(limit(403, says).await, (None, says.to_string()));
        assert_eq!(limit(429, says).await.0, Some(LockKind::Hard), "{says}");
        assert_eq!(limit(402, says).await.0, Some(LockKind::Hard), "{says}");
    }
    for says in [
        "You have run out of credits. Add more to keep access to this model",
        "Your included usage of this model is not available until Monday",
        "You are over your weekly limit, and your quota is used up",
    ] {
        assert_eq!(limit(403, says).await.0, Some(LockKind::Hard), "{says}");
    }
}

/// The two ways the CLI says that xAI refused the sign-in.
fn sign_in_refusals() -> [String; 2] {
    let own = json!({"code": -32000, "message": "Authentication required", "data": "bad token"});
    [cli_error(401, "invalid token"), own.to_string()]
}

/// Nothing but the sign-in flag is held against `g1`.
fn assert_only_flagged(e: &Env) {
    assert!(needs_signin(e, "g1") && !needs_signin(e, "g2"));
    let (locks, now) = (e.pool.locks(), e.pool.now());
    assert!(locks.get(&account_key("g1"), now).is_none());
    assert!(locks.get(&account_model_key("g1", MODEL), now).is_none());
}

/// Refused on a turn with no output yet: the next account answers it, and a
/// later good poll clears the flag.
#[tokio::test]
async fn a_sign_in_refused_by_a_turn_flags_the_account_and_the_next_one_answers() {
    for refusal in sign_in_refusals() {
        let e = grok_env();
        sign_in_second(&e);
        set(&e, "g1", "mock-prompt-error", &refusal);
        let mut c = Client::new(e.router.clone());
        let (sid, _) = c.new_session().await;
        assert!(!needs_signin(&e, "g1"));
        c.prompt(&sid, "hi").await.unwrap();
        assert_eq!(chunk_texts(&c.drain()), ["[grok-9 high]  hi"]);
        assert_eq!(requests(&e, "g2", "session/prompt").len(), 1);
        assert_only_flagged(&e);

        // A new session skips it.
        c.new_session().await;
        assert_eq!(requests(&e, "g1", "session/new").len(), 1);
        let h = poll_loop(&e).account_health_check("g1").await.unwrap();
        assert!(!h.needs_signin && !needs_signin(&e, "g1"), "{h:?}");
    }
}

/// With nobody left to answer, the client learns why.
#[tokio::test]
async fn a_client_learns_that_the_last_account_needs_a_sign_in() {
    let e = grok_env();
    set(&e, "g1", "mock-prompt-error", &sign_in_refusals()[0]);
    let mut c = Client::new(e.router.clone());
    let (sid, _) = c.new_session().await;
    let err = c.prompt(&sid, "hi").await.unwrap_err();
    assert!(err.message.contains("needs sign-in"), "{err}");
    assert!(!err.message.contains("g1"), "{err}");
}

/// Refused while the model is selected, it says nothing about the model.
#[tokio::test]
async fn a_sign_in_refused_at_model_selection_is_no_model_refusal() {
    for refusal in sign_in_refusals() {
        let e = grok_env();
        sign_in_second(&e);
        // Opens on another model, so one has to be selected.
        set(
            &e,
            "g1",
            "mock-models",
            r#"[{"modelId": "x"}, {"modelId": "grok-9"}]"#,
        );
        set(&e, "g1", "mock-select-error", &refusal);
        let mut c = Client::new(e.router.clone());
        let (sid, _) = c.new_session().await;
        c.prompt(&sid, "hi").await.unwrap();
        assert_eq!(requests(&e, "g2", "session/prompt").len(), 1);
        assert_only_flagged(&e);

        e.pool.quotas().set_flags("g1", Some(false), None);
        let turn = e.router.run_prompt_on_account("g1", MODEL, text("hi"));
        match turn.await {
            Err(AcpError::NeedsSignin { .. }) => {}
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("served"),
        }
        assert_only_flagged(&e);
    }
}

/// After output was shown the turn cannot move, but the next one does.
#[tokio::test]
async fn a_sign_in_refused_after_output_fails_the_turn_and_flags_the_account() {
    for refusal in sign_in_refusals() {
        let e = grok_env();
        sign_in_second(&e);
        set(&e, "g1", "mock-prompt-error", &refusal);
        set(&e, "g1", "mock-fail-late", "");
        let mut c = Client::new(e.router.clone());
        let (sid, _) = c.new_session().await;
        let err = c.prompt(&sid, "one").await.unwrap_err();
        assert!(err.message.contains("needs sign-in"), "{err}");
        assert_eq!(chunk_texts(&c.drain()), ["partly"]);
        assert!(requests(&e, "g2", "session/new").is_empty());
        assert_only_flagged(&e);
        c.prompt(&sid, "two").await.unwrap();
        assert!(chunk_texts(&c.drain())[0].ends_with("two"));
        assert_eq!(requests(&e, "g2", "session/prompt").len(), 1);
    }
}

/// The proxy is told, whether or not output came first; the lock is its own.
#[tokio::test]
async fn a_pinned_turn_reports_a_refused_sign_in() {
    for late in [false, true] {
        for refusal in sign_in_refusals() {
            let e = grok_env();
            set(&e, "g1", "mock-prompt-error", &refusal);
            if late {
                set(&e, "g1", "mock-fail-late", "");
            }
            let (said, end) = ask(&e, "g1", "hi").await;
            assert_eq!(said, if late { "partly" } else { "" });
            let PromptEvent::Error {
                needs_signin: told,
                quota,
                ..
            } = end
            else {
                panic!("{end:?}");
            };
            assert!(told && !quota);
            assert_only_flagged(&e);
        }
    }
}

/// The usage requests xAI refuses for their token, as the CLI passes them on.
fn usage_refusals() -> Vec<String> {
    let says = |text: &str| {
        let data = format!("Billing service error: {text}");
        json!({"code": -32603, "message": "Internal error", "data": data}).to_string()
    };
    vec![
        cli_error(401, "invalid token"),
        says("HTTP 401"),
        says("Token refused [WKE=unauthenticated:bad-credentials]"),
        says("Unauthorized: billing is managed by your team admin"),
    ]
}

/// A loop whose Grok poller looks at a sign-in again after `wait`.
fn poll_loop_waiting(e: &Env, wait: Duration) -> Arc<PollerLoop> {
    let mut pollers = PollerRegistry::new();
    let poller = GrokPoller::new(e.harness.clone()).with_second_look_after(wait);
    pollers.insert(GROK, Arc::new(poller));
    Arc::new(PollerLoop::new(
        e.config.clone(),
        e.pool.clone(),
        e.db.clone(),
        e.vault.clone(),
        pollers,
    ))
}

/// The CLI asks for the usage with a token it may still renew: refused again
/// and again, it says nothing about a sign-in the CLI still has.
#[tokio::test]
async fn a_refused_usage_request_leaves_a_signed_in_account_in_use() {
    for refusal in usage_refusals() {
        for renewal in [None, Some("broken"), Some("at-2")] {
            let e = grok_env();
            sign_in_second(&e);
            let l = poll_loop_waiting(&e, Duration::from_millis(50));
            set(&e, "g1", "mock-billing-error", &refusal);
            if let Some(r) = renewal {
                set(&e, "g1", "mock-renewal", r);
            }
            for _ in 0..3 {
                let h = l.account_health_check("g1").await.unwrap();
                assert!(!h.needs_signin && !needs_signin(&e, "g1"), "{h:?}");
                let why = h.error.expect("a failed poll");
                assert!(why.contains("could not read the Grok usage"), "{why}");
                // What the CLI renewed after its answer is kept at once.
                let kept = vault_text(&e, "g1").unwrap();
                let key = if renewal == Some("at-2") {
                    "at-2"
                } else {
                    "at-1"
                };
                assert!(kept.contains(key), "{renewal:?}: {kept}");
            }
            assert_eq!(requests(&e, "g1", "_x.ai/billing").len(), 3);
            assert_eq!(requests(&e, "g1", "_x.ai/auth/info").len(), 6);
            let (locks, now) = (e.pool.locks(), e.pool.now());
            assert!(locks.get(&account_key("g1"), now).is_none());

            let mut c = Client::new(e.router.clone());
            let (sid, _) = c.new_session().await;
            c.prompt(&sid, "hi").await.unwrap();
            assert_eq!(requests(&e, "g1", "session/prompt").len(), 1);
            assert!(matches!(
                ask(&e, "g1", "hi").await.1,
                PromptEvent::Done { .. }
            ));
            assert!(requests(&e, "g2", "session/new").is_empty());
        }
    }
}

/// The renewal was refused as well: by the second look the sign-in is gone.
#[tokio::test]
async fn a_refused_usage_request_of_an_ended_sign_in_flags_the_account() {
    for refusal in usage_refusals() {
        let e = grok_env();
        let l = poll_loop_waiting(&e, Duration::from_millis(50));
        set(&e, "g1", "mock-billing-error", &refusal);
        set(&e, "g1", "mock-renewal", "refused");
        let h = l.account_health_check("g1").await.unwrap();
        assert!(h.needs_signin && needs_signin(&e, "g1"), "{h:?}");

        std::fs::remove_file(e.home(GROK, "g1").join("mock-billing-error")).unwrap();
        sign_in(&e, "g1", "at-3", "user-1");
        let h = l.account_health_check("g1").await.unwrap();
        assert!(!h.needs_signin && !needs_signin(&e, "g1"), "{h:?}");
    }
}

/// The CLI's own word needs no second look.
#[tokio::test]
async fn a_cli_that_says_it_is_signed_out_is_believed_at_once() {
    let e = grok_env();
    let l = poll_loop_waiting(&e, Duration::from_secs(600));
    set(&e, "g1", "mock-billing-error", &sign_in_refusals()[1]);
    let h = tokio::time::timeout(Duration::from_secs(20), l.account_health_check("g1"));
    let h = h.await.expect("no wait").unwrap();
    assert!(h.needs_signin && needs_signin(&e, "g1"), "{h:?}");
    assert_eq!(requests(&e, "g1", "_x.ai/auth/info").len(), 1);
}

/// While one account waits for its second look, the others are polled and it
/// serves requests itself.
#[tokio::test]
async fn waiting_for_a_second_look_holds_nobody_up() {
    let e = grok_env();
    sign_in_second(&e);
    set(&e, "g2", "mock-billing", WEEKLY);
    set(&e, "g1", "mock-billing-error", &usage_refusals()[1]);
    let l = poll_loop_waiting(&e, Duration::from_secs(600));
    let pass = tokio::spawn(async move { l.poll_accounts(None, false).await });
    wait_until("g1 refused and g2 polled", || {
        let polled = e.pool.quotas().get("g2");
        polled.is_some_and(|q| !q.buckets.is_empty())
            && requests(&e, "g1", "_x.ai/billing").len() == 1
    })
    .await;
    assert!(matches!(
        ask(&e, "g1", "hi").await.1,
        PromptEvent::Done { .. }
    ));
    e.harness.save_home_credential(&account(&e, "g1")).unwrap();
    assert!(!pass.is_finished());
    assert_eq!(requests(&e, "g1", "_x.ai/auth/info").len(), 1);
    pass.abort();
}

fn needs_signin(e: &Env, id: &str) -> bool {
    e.pool.quotas().get(id).is_some_and(|q| q.needs_signin)
}

/// A model the plan lacks is that pair's problem: the account still serves.
#[tokio::test]
async fn a_model_the_account_lacks_leaves_the_account_alone() {
    let e = grok_env();
    e.config
        .update(|c| {
            let mut m = c.models[0].clone();
            m.model = "grok-10-beta".into();
            m.tiers = RouterConfig::parse(
                r#"
                [[accounts]]
                id = "g1"
                provider = "grok"
                [[models]]
                model = "x"
                [[models.tiers]]
                target = { kind = "subscription_pool", provider = "grok", accounts = ["g1"], harness_model = "grok-10-beta" }
                "#,
            )
            .unwrap()
            .models[0]
                .tiers
                .clone();
            c.models.push(m);
            Ok(())
        })
        .unwrap();
    let beta = e
        .router
        .run_prompt_on_account("g1", "grok-10-beta", text("hi"));
    match beta.await {
        Err(AcpError::ModelUnsupported(..)) => {}
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("served"),
    }
    assert!(!needs_signin(&e, "g1"));
    assert!(matches!(
        ask(&e, "g1", "hi").await.1,
        PromptEvent::Done { .. }
    ));
    let acct = account(&e, "g1");
    let probe = |m: &str| {
        let (harness, acct) = (e.harness.clone(), acct.clone());
        let m = ProbeModels::Exact(m.into());
        async move { probe_account_with(&harness, &acct, &m, Duration::from_secs(20)).await }
    };
    let r = probe("grok-10-beta").await;
    assert_eq!(r.error_class, Some(ProbeErrorClass::ModelDisabled), "{r:?}");
    assert!(probe(MODEL).await.ok);
}

#[tokio::test]
async fn a_signed_out_account_is_flagged_and_the_next_one_serves() {
    let e = grok_env();
    set(&e, "g2", "mock-models", MODELS);
    sign_in(&e, "g2", "at-2", "user-2");
    set(&e, "g1", ".grok/auth.json", "{}");
    let mut c = Client::new(e.router.clone());
    c.call(
        "session/new",
        json!({"cwd": "/tmp", "model": MODEL, "mcpServers": []}),
    )
    .await
    .unwrap();
    assert!(needs_signin(&e, "g1"));
    assert!(!needs_signin(&e, "g2"));
    assert_eq!(requests(&e, "g2", "session/new").len(), 1);
    let r = probe_account_with(
        &e.harness,
        &account(&e, "g1"),
        &ProbeModels::HarnessDefault,
        Duration::from_secs(20),
    )
    .await;
    assert_eq!(r.error_class, Some(ProbeErrorClass::Auth), "{r:?}");
}

// ---------------------------------------------------------- usage and models

#[tokio::test]
async fn usage_comes_from_the_cli_and_never_from_a_prompt() {
    let e = grok_env();
    let p = poller(&e);
    let a = account(&e, "g1");
    let r = p.poll(&a, None).await.unwrap();
    assert_eq!(r.buckets.len(), 1);
    assert_eq!(r.buckets[0].key.kind, BucketKind::SevenDay);
    assert_eq!(r.buckets[0].used_pct, 37.5);
    assert!(r.buckets[0].resets_at.is_some());
    assert_eq!(r.plan_tier.as_deref(), Some("SuperGrok"));
    assert_eq!(r.models.unwrap().len(), 2);

    let monthly = WEEKLY.replace("WEEKLY", "MONTHLY");
    set(&e, "g1", "mock-billing", &monthly);
    let r = p.poll(&a, None).await.unwrap();
    assert_eq!(r.buckets[0].key.kind, BucketKind::SpendCap);

    let unknown = WEEKLY.replace("WEEKLY", "FORTNIGHTLY");
    set(&e, "g1", "mock-billing", &unknown);
    let r = p.poll(&a, None).await.unwrap();
    assert!(r.buckets.is_empty() && !r.needs_signin, "{r:?}");

    let broken = json!({"code": -32603, "message": "Internal error", "data": "Billing service error: HTTP 503"});
    set(&e, "g1", "mock-billing-error", &broken.to_string());
    let err = p.poll(&a, None).await.unwrap_err().to_string();
    assert!(err.contains("HTTP 503"), "{err}");

    assert!(requests(&e, "g1", "session/new").is_empty());
    assert!(requests(&e, "g1", "session/prompt").is_empty());
    let starts = std::fs::read_to_string(e.home(GROK, "g1").join("mock-starts")).unwrap();
    assert_eq!(starts.lines().count(), 1, "one CLI for every poll");
}

#[tokio::test]
async fn a_signed_out_account_needs_a_sign_in_and_lists_no_model() {
    let e = grok_env();
    let l = poll_loop(&e);
    let a = account(&e, "g2");
    let h = l.account_health_check("g2").await.unwrap();
    assert!(h.needs_signin, "{h:?}");
    assert!(l.list_account_models(&a).await.is_err());
    assert_eq!(e.pool.catalog().discovered_model_count(), 0);
}

/// Signed in, but the CLI could not read the account's list: what it offers
/// instead is built in, and is never taken for the account's.
#[tokio::test]
async fn built_in_models_are_never_listed() {
    let e = grok_env();
    std::fs::remove_file(e.home(GROK, "g1").join("mock-models")).unwrap();
    let l = poll_loop(&e);
    assert!(l.list_account_models(&account(&e, "g1")).await.is_err());
    // Waited for once: a later poll is as quick as ever.
    let began = std::time::Instant::now();
    assert!(!l.account_health_check("g1").await.unwrap().needs_signin);
    assert!(began.elapsed() < Duration::from_secs(3));
    let mut c = Client::new(e.router.clone());
    let _ = c
        .call(
            "session/new",
            json!({"cwd": "/tmp", "model": MODEL, "mcpServers": []}),
        )
        .await;
    assert_eq!(e.pool.catalog().discovered_model_count(), 0);
}

/// The models a health check of `g1` leaves listed.
async fn listed_after_a_poll(e: &Env, l: &PollerLoop) -> Vec<String> {
    let h = l.account_health_check("g1").await.unwrap();
    assert!(h.error.is_none() && !h.needs_signin, "{h:?}");
    let mut ids: Vec<String> =
        e.db.list_discovered_models()
            .unwrap()
            .into_iter()
            .map(|m| m.model_id)
            .collect();
    ids.sort();
    ids
}

/// A new account's CLI answers before it has read the account's models: one
/// poll lists them all the same, and none of those built in, not even one the
/// account has too.
#[tokio::test]
async fn the_first_poll_of_a_new_account_lists_its_models() {
    let e = grok_env();
    set(&e, "g1", "mock-models-late", "1000");
    let with_built_in = MODELS.replace("grok-9-mini", "grok-built-in");
    set(&e, "g1", "mock-models", &with_built_in);
    let listed = listed_after_a_poll(&e, &poll_loop(&e)).await;
    assert_eq!(listed, ["grok-9", "grok-built-in"]);
}

/// How often `g1`'s CLI was asked for its models.
fn asked_for_models(e: &Env) -> usize {
    requests(e, "g1", "_x.ai/models/list").len()
}

/// End `g1`'s CLI as soon as no request is open on it.
async fn end_cli(e: &Env) {
    let child = e.harness.current("g1").unwrap();
    while !e.harness.retire_if_idle("g1", &child).await {
        assert!(child.is_alive());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The file is there before the CLI is first asked, and its answer is still
/// the built-in list: the one model both have is not all there is.
#[tokio::test]
async fn a_poll_waits_for_an_answer_that_is_behind_the_file() {
    let e = grok_env();
    set(&e, "g1", "mock-models-late", "0");
    let with_built_in = MODELS.replace("grok-9-mini", "grok-built-in");
    set(&e, "g1", "mock-models", &with_built_in);
    let cache = r#"{"models": {"grok-9": {}, "grok-built-in": {}}}"#;
    set(&e, "g1", ".grok/models_cache.json", cache);
    let listed = listed_after_a_poll(&e, &poll_loop(&e)).await;
    assert_eq!(listed, ["grok-9", "grok-built-in"]);
}

/// Read while the first question is answered: that answer is right, and the
/// model the router leaves out of it is no reason to wait.
#[tokio::test]
async fn a_first_answer_that_is_right_is_not_waited_for() {
    let e = grok_env();
    set(&e, "g1", "mock-models-late", "0");
    set(&e, "g1", "mock-models-behind", "0");
    let mut models: Value = serde_json::from_str(MODELS).unwrap();
    let other = json!({"modelId": "grok-other", "_meta": {"agentType": "codex"}});
    models.as_array_mut().unwrap().push(other);
    set(&e, "g1", "mock-models", &models.to_string());
    let listed = listed_after_a_poll(&e, &poll_loop(&e)).await;
    assert_eq!(listed, ["grok-9", "grok-9-mini"]);
    assert_eq!(asked_for_models(&e), 1);
}

/// The file names a model the CLI never answers with: waited for once, and
/// the latest answer counts.
#[tokio::test]
async fn an_answer_that_never_holds_every_model_is_waited_for_once() {
    let e = grok_env();
    set(&e, "g1", "mock-models-late", "0");
    set(&e, "g1", "mock-models-extra", "grok-hidden");
    let l = poll_loop(&e);
    let listed = listed_after_a_poll(&e, &l).await;
    assert_eq!(listed, ["grok-9", "grok-9-mini"]);
    let asked = asked_for_models(&e);
    assert!(asked > 2, "{asked}");
    assert_eq!(listed_after_a_poll(&e, &l).await, listed);
    // Not another wait: one more question, and maybe the last of the first
    // poll, cut off at its limit and written down late.
    let again = asked_for_models(&e) - asked;
    assert!(again <= 2, "{again}");
}

/// A file still being written is no list: the built-in models are not taken
/// for the account's, and the whole one is waited for.
#[tokio::test]
async fn a_half_written_model_file_is_not_read_yet() {
    for half in ["", r#"{"models": {"gro"#] {
        let e = grok_env();
        set(&e, "g1", "mock-models-late", "1000");
        set(&e, "g1", ".grok/models_cache.json", half);
        let listed = listed_after_a_poll(&e, &poll_loop(&e)).await;
        assert_eq!(listed, ["grok-9", "grok-9-mini"], "{half:?}");
    }
}

/// The CLI ends while its models are waited for: the poll fails at once, and
/// the next one waits as the first would have.
#[tokio::test]
async fn a_cli_that_ends_during_the_wait_ends_the_poll() {
    let e = grok_env();
    set(&e, "g1", "mock-models-late", "600000");
    let l = poll_loop(&e);
    let polled = {
        let l = l.clone();
        tokio::spawn(async move { l.account_health_check("g1").await.unwrap() })
    };
    wait_until("the wait began", || asked_for_models(&e) > 0).await;
    end_cli(&e).await;
    let h = polled.await.unwrap();
    let why = h.error.expect("a failed poll");
    assert!(why.contains("ended while its models were read"), "{why}");
    assert!(h.buckets.is_empty() && h.plan_tier.is_none());
    assert_eq!(e.pool.catalog().discovered_model_count(), 0);

    set(&e, "g1", "mock-models-late", "1000");
    let listed = listed_after_a_poll(&e, &l).await;
    assert_eq!(listed, ["grok-9", "grok-9-mini"]);
}

/// A wait in vain counts until the models are read, not for good.
#[tokio::test]
async fn models_once_read_are_waited_for_again() {
    let e = grok_env();
    std::fs::remove_file(e.home(GROK, "g1").join("mock-models")).unwrap();
    let l = poll_loop(&e);
    assert!(listed_after_a_poll(&e, &l).await.is_empty());
    set(&e, "g1", "mock-models", MODELS);
    assert_eq!(listed_after_a_poll(&e, &l).await.len(), 2);

    // A new CLI that has to read them again, and a third model with them.
    end_cli(&e).await;
    std::fs::remove_file(e.home(GROK, "g1").join(".grok/models_cache.json")).unwrap();
    let mut models: Value = serde_json::from_str(MODELS).unwrap();
    let third = json!({"modelId": "grok-10"});
    models.as_array_mut().unwrap().push(third);
    set(&e, "g1", "mock-models", &models.to_string());
    set(&e, "g1", "mock-models-late", "1000");
    let listed = listed_after_a_poll(&e, &l).await;
    assert_eq!(listed, ["grok-10", "grok-9", "grok-9-mini"]);
}

#[tokio::test]
async fn listed_models_keep_their_context_window_and_efforts() {
    let e = grok_env();
    let sync = CatalogSync::new(
        e.config.clone(),
        e.db.clone(),
        e.pool.clone(),
        e.vault.clone(),
        poll_loop(&e),
    );
    e.config
        .update(|c| {
            c.models.clear();
            c.accounts.retain(|a| a.id == "g1");
            Ok(())
        })
        .unwrap();
    let s = sync.refresh(&RefreshScope::default()).await.unwrap();
    assert_eq!(s.discovered_models, 2, "{s:?}");
    assert!(s.passive_sources.is_empty(), "{s:?}");
    let cfg = e.config.current();
    let now = e.pool.now();
    let catalog = e.pool.catalog();
    assert_eq!(
        catalog.discovered_context_window(&cfg, &["g1"], MODEL, now),
        Some(300_000)
    );
    assert_eq!(
        catalog.discovered_efforts(&cfg, &[MODEL], now),
        (
            vec!["low".into(), "medium".into(), "high".into()],
            Some("high".into())
        )
    );
    let mini = catalog.resolve(&cfg, "grok-9-mini", now).unwrap();
    assert_eq!(mini.route.context_window, Some(100_000));
    // Kept across a restart.
    let stored = e.db.list_discovered_models().unwrap();
    let kept = stored.iter().find(|m| m.model_id == MODEL).unwrap();
    assert_eq!(kept.context_window, Some(300_000));
}

// ------------------------------------------------------------------- sign-in

#[tokio::test]
async fn tokens_the_cli_renews_are_kept_verbatim_and_never_put_back() {
    let e = grok_env();
    let p = poller(&e);
    let a = account(&e, "g1");
    p.poll(&a, None).await.unwrap();
    assert_eq!(vault_text(&e, "g1"), Some(auth_text("at-1", "user-1")));

    // The CLI renews its tokens.
    set(&e, "g1", "mock-rotate", "at-2");
    p.poll(&a, None).await.unwrap();
    let renewed = std::fs::read_to_string(auth_file(&e, "g1")).unwrap();
    assert!(renewed.contains("at-2"));
    assert_eq!(vault_text(&e, "g1").as_deref(), Some(renewed.as_str()));

    // An old date on the newer file changes nothing.
    let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    sign_in(&e, "g1", "at-3", "user-1");
    let f = std::fs::File::options()
        .write(true)
        .open(auth_file(&e, "g1"))
        .unwrap();
    f.set_modified(old).unwrap();
    e.harness.prepare_home(&a).unwrap();
    let kept = std::fs::read_to_string(auth_file(&e, "g1")).unwrap();
    assert_eq!(kept, auth_text("at-3", "user-1"));
    assert_eq!(vault_text(&e, "g1"), Some(kept));

    // Its refresh token was refused: the CLI emptied the file, and the dead
    // tokens in the vault stay out of it.
    std::fs::remove_file(e.home(GROK, "g1").join("mock-rotate")).unwrap();
    set(&e, "g1", "mock-revoke", "");
    assert!(p.poll(&a, None).await.unwrap().needs_signin);
    e.harness.prepare_home(&a).unwrap();
    assert_eq!(std::fs::read_to_string(auth_file(&e, "g1")).unwrap(), "{}");

    // Only a home without the file (a restored data directory) gets it.
    std::fs::remove_file(auth_file(&e, "g1")).unwrap();
    e.harness.prepare_home(&a).unwrap();
    let restored = std::fs::read_to_string(auth_file(&e, "g1")).unwrap();
    assert_eq!(restored, auth_text("at-3", "user-1"));
}

/// The manager under test; `mock-login` in the data directory steers the CLI.
fn logins(e: &Env) -> SigninManager {
    let mut settings = SigninSettings {
        device_wait_secs: 1,
        ..Default::default()
    };
    let dir = format!("--mock-dir={}", e.dir.path().display());
    assert_eq!(
        settings.grok_login_args,
        ["--no-auto-update", "login", "--device-auth"]
    );
    settings.grok_login_args.push(dir);
    SigninManager::new(
        e.config.clone(),
        e.db.clone(),
        e.vault.clone(),
        e.pool.clone(),
        e.dir.path(),
        OutboundClient::new(Duration::from_secs(5)),
        settings,
        grok_pollers(e),
    )
}

fn login_mode(e: &Env, mode: &str) {
    std::fs::write(e.dir.path().join("mock-login"), mode).unwrap();
}

/// Finish a login whose CLI may still be on its way out.
async fn complete(
    m: &SigninManager,
    flow: &str,
) -> Result<pill_router_acp::SigninResult, AcpError> {
    for _ in 0..30 {
        match m.complete_signin(flow, "").await {
            Err(AcpError::Signin(why)) if why.contains("still waiting") => {}
            done => return done,
        }
    }
    panic!("the login never ended");
}

#[tokio::test]
async fn a_device_sign_in_reads_the_code_from_stderr() {
    let e = grok_env();
    let m = logins(&e);
    let s = m.start_signin(GROK, "Laptop").await.unwrap();
    assert_eq!(s.kind, SigninKind::DeviceCode);
    assert_eq!(
        s.auth_url,
        "https://accounts.x.ai/oauth2/device?user_code=ABCD-1234"
    );
    assert_eq!(s.user_code.as_deref(), Some("ABCD-1234"));
    let r = complete(&m, &s.flow_id).await.unwrap();
    assert_eq!(
        (r.account_id.as_str(), r.status.as_str()),
        ("grok-laptop", "active")
    );
    assert_eq!(r.email.as_deref(), Some("user-1@example.invalid"));
    let a = account(&e, "grok-laptop");
    assert!(!a.http_oauth_enabled);
    let file = std::fs::read_to_string(auth_file(&e, "grok-laptop")).unwrap();
    assert_eq!(vault_text(&e, "grok-laptop"), Some(file));
    // The login ran in a home already set up for it.
    let settings = e.home(GROK, "grok-laptop").join(".grok/requirements.toml");
    assert!(settings.exists());
}

/// The portal's **Add account**: its own poll is the account's first, and
/// what that lists is there once the sign-in is done.
#[tokio::test]
async fn a_sign_in_ends_with_the_accounts_models_listed() {
    let e = grok_env();
    let m = logins(&e);
    let s = m.start_signin(GROK, "Laptop").await.unwrap();
    set(&e, "grok-laptop", "mock-models", MODELS);
    set(&e, "grok-laptop", "mock-models-late", "1000");
    let r = complete(&m, &s.flow_id).await.unwrap();
    assert_eq!(r.status, "active", "{r:?}");
    let listed = e.db.list_discovered_models().unwrap();
    let mut ids: Vec<&str> = listed.iter().map(|m| m.model_id.as_str()).collect();
    ids.sort();
    assert_eq!(ids, ["grok-9", "grok-9-mini"]);

    // Signing in again leaves the list to the polls.
    let other = MODELS.replace("grok-9-mini", "grok-10");
    set(&e, "grok-laptop", "mock-models", &other);
    let s = m.start(GROK, "", Some("grok-laptop")).await.unwrap();
    complete(&m, &s.flow_id).await.unwrap();
    assert_eq!(e.db.list_discovered_models().unwrap(), listed);
}

/// An API provider may have the id a new account gets: its models are not the
/// account's.
#[tokio::test]
async fn a_sign_in_lists_its_models_beside_a_provider_of_the_same_id() {
    let e = grok_env();
    let parsed = RouterConfig::parse(
        r#"
        [[api_providers]]
        id = "grok-laptop"
        dialect = "openai_chat"
        base_url = "https://api.example.invalid/v1"
        "#,
    )
    .unwrap();
    e.config
        .update(|c| {
            c.api_providers.extend(parsed.api_providers.iter().cloned());
            Ok(())
        })
        .unwrap();
    let entry = DiscoveredEntry::new("house-model".to_string());
    let api = DiscoveredSourceKind::ApiProvider;
    e.pool
        .catalog()
        .replace_discovery(&e.db, api, "grok-laptop", vec![entry], e.pool.now())
        .unwrap();

    let m = logins(&e);
    let s = m.start_signin(GROK, "Laptop").await.unwrap();
    set(&e, "grok-laptop", "mock-models", MODELS);
    let r = complete(&m, &s.flow_id).await.unwrap();
    assert_eq!(
        (r.account_id.as_str(), r.status.as_str()),
        ("grok-laptop", "active")
    );
    let listed = e.db.list_discovered_models().unwrap();
    let of = |kind: DiscoveredSourceKind| {
        let mut ids: Vec<&str> = listed
            .iter()
            .filter(|m| m.source_kind == kind)
            .map(|m| m.model_id.as_str())
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(
        of(DiscoveredSourceKind::Subscription),
        ["grok-9", "grok-9-mini"]
    );
    assert_eq!(of(api), ["house-model"]);
}

#[tokio::test]
async fn a_login_that_fails_or_ends_signed_out_adds_no_account() {
    let e = grok_env();
    let m = logins(&e);
    for (mode, why) in [
        ("fail", "device login failed"),
        ("empty", "without a sign-in"),
    ] {
        login_mode(&e, mode);
        let s = m.start_signin(GROK, mode).await.unwrap();
        let err = complete(&m, &s.flow_id).await.unwrap_err().to_string();
        assert!(err.contains(why), "{mode}: {err}");
        assert_eq!(e.config.current().accounts.len(), 2, "{mode}");
    }
}

#[tokio::test]
async fn an_unapproved_login_waits_and_ends_with_its_account() {
    let e = grok_env();
    login_mode(&e, "hang");
    let m = logins(&e);
    let s = m.start(GROK, "", Some("g1")).await.unwrap();
    let err = m.complete_signin(&s.flow_id, "").await.unwrap_err();
    assert!(err.to_string().contains("still waiting"), "{err}");
    assert_eq!(m.pending().await, 1);
    e.config
        .update(|c| {
            c.models.clear();
            c.accounts.retain(|a| a.id != "g1");
            Ok(())
        })
        .unwrap();
    m.end_logins_of("g1").await;
    assert_eq!(m.pending().await, 0);
    assert!(m.complete_signin(&s.flow_id, "").await.is_err());
}

/// A sign-in without a user id is still someone's.
#[tokio::test]
async fn another_person_gets_a_new_cli_even_without_a_user_id() {
    let e = grok_env();
    let a = account(&e, "g1");
    let sign_in_as = |email: &str, key: &str| {
        let auth = json!({"https://auth.x.ai::mock": {"key": key, "auth_mode": "oidc",
            "user_id": "", "email": email, "refresh_token": format!("rt-{key}")}});
        set(&e, "g1", ".grok/auth.json", &auth.to_string());
    };
    sign_in_as("one@example.invalid", "at-1");
    let first = e.harness.child(&a).await.unwrap();
    sign_in_as("one@example.invalid", "at-2");
    let renewed = e.harness.child(&a).await.unwrap();
    assert!(Arc::ptr_eq(&first, &renewed));
    sign_in_as("two@example.invalid", "at-3");
    let second = e.harness.child(&a).await.unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
}

/// Signing in again as someone else ends the CLI that ran as the first.
#[tokio::test]
async fn signing_in_again_moves_new_sessions_to_the_new_account() {
    let e = grok_env();
    ask(&e, "g1", "hi").await;
    let first = e.harness.current("g1").unwrap();
    e.pool.quotas().set_flags("g1", Some(true), None);

    login_mode(&e, "user-9");
    let m = logins(&e);
    let s = m.start(GROK, "", Some("g1")).await.unwrap();
    let r = complete(&m, &s.flow_id).await.unwrap();
    assert_eq!((r.account_id.as_str(), r.status.as_str()), ("g1", "active"));
    assert!(!needs_signin(&e, "g1"));
    let second = e.harness.current("g1").unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
    wait_until("the first CLI ended", || !first.is_alive()).await;
    assert!(vault_text(&e, "g1").unwrap().contains("user-9"));

    // The same person again: the running CLI reads its own file.
    let s = m.start(GROK, "", Some("g1")).await.unwrap();
    complete(&m, &s.flow_id).await.unwrap();
    assert!(Arc::ptr_eq(&second, &e.harness.current("g1").unwrap()));
}

// -------------------------------------------- connected to xAI directly

/// `g1` connected directly, with a token that ends in `left` seconds.
fn direct_env(left: i64) -> Env {
    let e = grok_env();
    e.config
        .update(|c| {
            c.accounts[0].http_oauth_enabled = true;
            Ok(())
        })
        .unwrap();
    token_ends(&e, "at-1", left);
    e
}

fn token_ends(e: &Env, key: &str, left: i64) {
    let ends = Utc::now() + chrono::Duration::seconds(left);
    let with = format!("\"expires_at\":\"{}\", \"auth_mode\"", ends.to_rfc3339());
    let text = auth_text(key, "user-1").replace("\"auth_mode\"", &with);
    set(e, "g1", ".grok/auth.json", &text);
}

/// The refresher as the server sets it up. Every token endpoint it knows is
/// one that fails the test.
fn refresher(e: &Env) -> OAuthRefresher {
    let mut s = SigninSettings::default();
    for ep in [&mut s.claude_code, &mut s.codex, &mut s.antigravity] {
        ep.token_url = "http://127.0.0.1:9/never".into();
    }
    let http = OutboundClient::new(Duration::from_secs(5));
    let (config, db, vault) = (e.config.clone(), e.db.clone(), e.vault.clone());
    let rf = OAuthRefresher::new(config, db, vault, e.dir.path(), http, s);
    let harness = Arc::downgrade(&e.harness);
    rf.set_cli_renewal(Arc::new(move |id: String| {
        let harness = harness.upgrade().unwrap();
        Box::pin(async move { pill_router_acp::grok::renew_sign_in(&harness, &id).await })
    }));
    rf
}

/// The access token in a credential: what a request would be sent with.
fn key_of(c: &OAuthCredential) -> String {
    let t = pill_router_core::grok::token(c.access_token.expose()).unwrap();
    t.key.expose().to_string()
}

fn asked(e: &Env) -> usize {
    requests(e, "g1", "_x.ai/auth/getBearerToken").len()
}

fn renewed(e: &Env) -> usize {
    let text = std::fs::read_to_string(e.home(GROK, "g1").join("mock-renewals"));
    text.unwrap_or_default().lines().count()
}

/// The CLI is up, whatever becomes of its token then.
async fn start_cli(e: &Env) {
    e.harness.child(&account(e, "g1")).await.unwrap();
}

#[tokio::test]
async fn a_token_with_time_left_is_used_without_the_cli() {
    for left in [3600, 301 + 30] {
        let e = direct_env(left);
        assert_eq!(key_of(&refresher(&e).fresh("g1").await.unwrap()), "at-1");
        assert!(!e.home(GROK, "g1").join("mock-starts").exists());
    }
    // One that does not say when it ends counts until xAI refuses it.
    let e = direct_env(3600);
    sign_in(&e, "g1", "at-1", "user-1");
    assert_eq!(key_of(&refresher(&e).fresh("g1").await.unwrap()), "at-1");
    assert!(!e.home(GROK, "g1").join("mock-starts").exists());
}

#[tokio::test]
async fn a_token_about_to_end_is_renewed_by_the_cli_and_read_from_its_file() {
    for left in [240, -60] {
        // A CLI that runs is asked; one that starts renews it by itself.
        for running in [true, false] {
            let e = direct_env(3600);
            if running {
                start_cli(&e).await;
            }
            token_ends(&e, "at-1", left);
            let c = refresher(&e).fresh("g1").await.unwrap();
            assert_eq!(key_of(&c), "at-renewed", "{left} {running}");
            assert_eq!((asked(&e), renewed(&e)), (1, 1), "{left} {running}");
            let file = std::fs::read_to_string(auth_file(&e, "g1")).unwrap();
            assert_eq!(c.access_token.expose(), file);
            assert_eq!(vault_text(&e, "g1"), Some(file));
        }
    }
}

/// The CLI renews by its own clock. A token it keeps is used while it counts,
/// and it is not asked again for every request.
#[tokio::test]
async fn a_token_the_cli_keeps_is_used_and_not_asked_about_again() {
    let e = direct_env(240);
    set(&e, "g1", "mock-bearer", "keep");
    let rf = refresher(&e);
    for _ in 0..3 {
        assert_eq!(key_of(&rf.fresh("g1").await.unwrap()), "at-1");
    }
    assert_eq!((asked(&e), renewed(&e)), (1, 0));
    // Another token is another question.
    token_ends(&e, "at-2", 200);
    assert_eq!(key_of(&rf.fresh("g1").await.unwrap()), "at-2");
    assert_eq!(asked(&e), 2);
    // So is the same one of an account that was removed since.
    rf.forget("g1");
    rf.fresh("g1").await.unwrap();
    assert_eq!(asked(&e), 3);
}

#[tokio::test]
async fn a_token_the_cli_only_names_is_never_used() {
    let e = direct_env(240);
    set(&e, "g1", "mock-bearer", "lies");
    assert_eq!(key_of(&refresher(&e).fresh("g1").await.unwrap()), "at-1");
    token_ends(&e, "at-2", -60);
    let err = refresher(&e).fresh("g1").await.unwrap_err();
    assert!(!err.to_string().contains("at-"), "{err}");
}

/// Only a CLI that is signed out makes for a needed sign-in. Until then a
/// token that still counts is used, and one that has ended never is.
#[tokio::test]
async fn a_failed_renewal_uses_what_still_counts_and_nothing_else() {
    for mode in ["down", "missing", "no cli"] {
        for left in [240, -60] {
            let e = direct_env(left);
            set(&e, "g1", "mock-bearer", mode);
            if mode == "no cli" {
                e.config
                    .update(|c| {
                        c.harness.binaries.get_mut(&GROK).unwrap().path = "/no/such/grok".into();
                        Ok(())
                    })
                    .unwrap();
            }
            let got = refresher(&e).fresh("g1").await;
            if left > 0 {
                assert_eq!(key_of(&got.unwrap()), "at-1", "{mode}");
                continue;
            }
            let err = got.unwrap_err();
            assert!(matches!(err, CoreError::Invalid(_)), "{mode}: {err}");
            assert!(!err.to_string().contains("at-1"), "{mode}: {err}");
            assert_eq!(err.to_string().contains("update it"), mode == "missing");
        }
    }
    for left in [240, -60] {
        let e = direct_env(left);
        set(&e, "g1", "mock-bearer", "refused");
        let rf = refresher(&e);
        for _ in 0..2 {
            let err = rf.fresh("g1").await.unwrap_err();
            assert!(matches!(err, CoreError::NoCredential(_)), "{err}");
        }
        // The dead sign-in in the vault is not put back.
        assert_eq!(std::fs::read_to_string(auth_file(&e, "g1")).unwrap(), "{}");
    }
}

#[tokio::test]
async fn a_file_without_a_plan_token_of_xai_gives_none_and_says_nothing_of_the_sign_in() {
    let e = direct_env(3600);
    let rf = refresher(&e);
    for text in [
        auth_text("at-1", "u").replace("https://auth.x.ai", "https://auth.example.test"),
        "{\"https://auth.x.ai::mock\": {\"key\": \"at".to_string(),
    ] {
        set(&e, "g1", ".grok/auth.json", &text);
        let err = rf.fresh("g1").await.unwrap_err();
        assert!(matches!(err, CoreError::Invalid(_)), "{text}: {err}");
    }
    // Nor does one that is there and cannot be read.
    std::fs::write(auth_file(&e, "g1"), b"{\"\xff\": 1}").unwrap();
    let err = rf.fresh("g1").await.unwrap_err();
    assert!(matches!(err, CoreError::Invalid(_)), "{err}");
    std::fs::remove_file(auth_file(&e, "g1")).unwrap();
    std::fs::create_dir(auth_file(&e, "g1")).unwrap();
    let err = rf.fresh("g1").await.unwrap_err();
    assert!(matches!(err, CoreError::Invalid(_)), "{err}");
    std::fs::remove_dir(auth_file(&e, "g1")).unwrap();
    let api_key = r#"{"xai::api_key": {"key": "xai-1", "auth_mode": "api_key"}}"#;
    set(&e, "g1", ".grok/auth.json", api_key);
    let err = rf.fresh("g1").await.unwrap_err();
    assert!(matches!(err, CoreError::NoCredential(_)), "{err}");
}

#[tokio::test]
async fn six_requests_at_once_ask_the_cli_once() {
    for mode in [None, Some("down")] {
        let e = direct_env(3600);
        start_cli(&e).await;
        token_ends(&e, "at-1", -60);
        set(&e, "g1", "mock-bearer-ms", "300");
        if let Some(mode) = mode {
            set(&e, "g1", "mock-bearer", mode);
        }
        let rf = refresher(&e);
        let all = futures::future::join_all((0..6).map(|_| rf.fresh("g1"))).await;
        for got in all {
            assert_eq!(got.is_ok(), mode.is_none(), "{got:?}");
        }
        assert_eq!(asked(&e), 1, "{mode:?}");
    }
}

#[tokio::test]
async fn a_renewal_ends_without_its_caller() {
    let e = direct_env(3600);
    start_cli(&e).await;
    token_ends(&e, "at-1", 240);
    set(&e, "g1", "mock-bearer-ms", "400");
    let rf = refresher(&e);
    let caller = {
        let rf = rf.clone();
        tokio::spawn(async move { rf.fresh("g1").await })
    };
    wait_until("the question", || asked(&e) == 1).await;
    caller.abort();
    // The next one waits for its answer, and needs no other.
    assert_eq!(key_of(&rf.fresh("g1").await.unwrap()), "at-renewed");
    assert_eq!((asked(&e), renewed(&e)), (1, 1));
    let file = std::fs::read_to_string(auth_file(&e, "g1")).unwrap();
    assert_eq!(vault_text(&e, "g1"), Some(file));
}

#[tokio::test]
async fn what_becomes_of_the_account_wins_over_its_renewal() {
    // Signed in again meanwhile: the new sign-in is used.
    let e = direct_env(3600);
    start_cli(&e).await;
    token_ends(&e, "at-1", -60);
    set(&e, "g1", "mock-bearer", "keep");
    set(&e, "g1", "mock-bearer-ms", "400");
    let rf = refresher(&e);
    let ask = |rf: &OAuthRefresher| {
        let rf = rf.clone();
        tokio::spawn(async move { rf.fresh("g1").await })
    };
    let caller = ask(&rf);
    wait_until("the question", || asked(&e) == 1).await;
    token_ends(&e, "at-new", 3600);
    assert_eq!(key_of(&caller.await.unwrap().unwrap()), "at-new");

    // Removed meanwhile: no token, and nothing is stored for it again.
    token_ends(&e, "at-2", -60);
    set(&e, "g1", "mock-bearer", "at-3");
    let caller = ask(&rf);
    wait_until("the question", || asked(&e) == 2).await;
    e.config
        .update(|c| {
            c.accounts.retain(|a| a.id != "g1");
            c.models.clear();
            Ok(())
        })
        .unwrap();
    let before = vault_text(&e, "g1");
    let err = caller.await.unwrap().unwrap_err();
    assert!(matches!(err, CoreError::NotFound(_)), "{err}");
    assert_eq!(vault_text(&e, "g1"), before);
}

#[tokio::test]
async fn a_refused_token_is_read_again_then_asked_about_once() {
    let e = direct_env(3600);
    let rf = refresher(&e);
    let sent = rf.fresh("g1").await.unwrap();
    let sent = sent.access_token.expose();
    // The CLI wrote a new one meanwhile: no question.
    token_ends(&e, "at-2", 3600);
    let c = rf.refresh_after_unauthorized("g1", sent).await.unwrap();
    assert_eq!((key_of(&c).as_str(), asked(&e)), ("at-2", 0));
    // One that has ended meanwhile is no better than the refused one.
    token_ends(&e, "at-old", -60);
    let err = rf.refresh_after_unauthorized("g1", sent).await.unwrap_err();
    assert!(matches!(err, CoreError::Invalid(_)), "{err}");
    token_ends(&e, "at-2", 3600);
    // It has no other: one question, however many requests were refused. The
    // file around the same token does not count as another.
    let sent = c.access_token.expose().replace("\n", " ");
    for _ in 0..3 {
        let c = rf.refresh_after_unauthorized("g1", &sent).await.unwrap();
        assert_eq!((key_of(&c).as_str(), asked(&e)), ("at-2", 1));
    }
    // A CLI that does have another gives it.
    let e = direct_env(3600);
    set(&e, "g1", "mock-bearer", "at-9");
    let rf = refresher(&e);
    let sent = rf.fresh("g1").await.unwrap();
    let c = rf
        .refresh_after_unauthorized("g1", sent.access_token.expose())
        .await
        .unwrap();
    assert_eq!(key_of(&c), "at-9");
}

#[tokio::test]
async fn an_account_behind_its_cli_is_never_asked_about_its_token() {
    let e = direct_env(-60);
    e.config
        .update(|c| {
            c.accounts[0].http_oauth_enabled = false;
            Ok(())
        })
        .unwrap();
    let rf = refresher(&e);
    let before = vault_text(&e, "g1");
    // Nor is its token given out, or anything stored for it.
    for got in [
        rf.fresh("g1").await,
        rf.refresh_after_unauthorized("g1", &auth_text("at-1", "user-1"))
            .await,
    ] {
        let err = got.unwrap_err();
        assert!(matches!(err, CoreError::Compliance(_)), "{err}");
    }
    assert_eq!(vault_text(&e, "g1"), before);
    assert!(!e.home(GROK, "g1").join("mock-starts").exists());
}

#[tokio::test]
async fn a_sign_in_connects_directly_only_when_the_caller_says_so() {
    let e = grok_env();
    let m = logins(&e);
    for (label, choice, want) in [
        ("Plain", None, false),
        ("Off", Some(false), false),
        ("On", Some(true), true),
    ] {
        let s = m.start_with(GROK, label, None, choice).await.unwrap();
        let r = complete(&m, &s.flow_id).await.unwrap();
        assert_eq!(account(&e, &r.account_id).http_oauth_enabled, want);
    }
}
