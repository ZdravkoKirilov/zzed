//! Zzed: subscription quota in the status bar, with a panel for the details.
//!
//! Numbers come from `acp_thread::zzed_quota`, which agents fill. Droid doesn't
//! report quota over ACP yet, so this file also reads Factory's limits, and
//! ChatGPT's limits through Codex's sign-in, for people who use their ChatGPT
//! plan from Droid and rarely open Codex, and asks Muse for its usage, which it
//! otherwise reports only at the end of a turn.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use acp_thread::zzed_quota::{QuotaSnapshot, QuotaStore};
use agent_client_protocol::v2::schema as acp;
use anyhow::{Context as _, Result, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use collections::HashMap;
use db::kvp::KeyValueStore;
use editor::Editor;
use futures::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, FutureExt as _};
use gpui::{
    Anchor, App, AppContext as _, AsyncApp, BackgroundExecutor, Context, DismissEvent, Entity,
    EventEmitter, FocusHandle, Focusable, Global, Render, SharedString, Subscription, Task, Window,
};
use http_client::{
    AsyncBody, HttpClient, HttpRequestExt as _, RedirectPolicy, Request, StatusCode,
};
use project::{AgentId, DisableAiSettings};
use serde::Deserialize;
use settings::Settings as _;
use ui::{ButtonLike, CircularProgress, PopoverMenu, ProgressBar, Tooltip, prelude::*};
use util::ResultExt as _;

const SNAPSHOTS_KEY: &str = "zzed_quota_snapshots";
const POLL_INTERVAL: Duration = Duration::from_secs(5 * 60);
const FACTORY_LIMITS_URL: &str = "https://api.factory.ai/api/billing/limits";
const FACTORY_CREDENTIALS_URL: &str = "https://api.factory.ai";
const FACTORY_KEYS_PAGE: &str = "https://app.factory.ai/settings/api-keys";
const DROID_AGENT: &str = "factory-droid";
const DROID_CORE_POOL: &str = "core";
const CHATGPT_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CHATGPT_AGENT: &str = "chatgpt";
const PROCESS_TIMEOUT: Duration = Duration::from_secs(30);
const MUSE_AGENT: &str = "muse";
/// Muse allows one fresh reading per minute, and each one makes a request to
/// Meta, so it isn't asked on every poll.
const MUSE_REFRESH_INTERVAL: Duration = Duration::from_secs(60 * 60);
const MUSE_MIN_INTERVAL: Duration = Duration::from_secs(60);
const WARNING_PERCENT: f64 = 80.;
const CRITICAL_PERCENT: f64 = 95.;

/// The subscriptions that are always listed, so the panel can say how to get
/// numbers for one that has none.
const SUBSCRIPTIONS: [(&str, &str); 4] = [
    ("Claude", "Open a Claude thread to see usage"),
    ("ChatGPT", "Sign in to Codex once to see usage"),
    ("Droid", "Add a Factory API key to see usage"),
    ("Muse Code", "Sign in to Muse Code to see usage"),
];

fn subscription_name(agent: &str) -> SharedString {
    match agent {
        "claude-acp" | "claude" => "Claude".into(),
        "codex-acp" | "codex" | CHATGPT_AGENT => "ChatGPT".into(),
        "factory-droid" | "droid" => "Droid".into(),
        "muse-acp" | "muse-code" | "muse" => "Muse Code".into(),
        other => other.to_string().into(),
    }
}

#[derive(Default)]
enum FactoryState {
    #[default]
    NoKey,
    Ready,
    Failed(SharedString),
}

/// Keeps the numbers fresh for every window: asks connected agents and Factory
/// on a timer, and saves the last snapshots for the next start.
struct QuotaTracker {
    http_client: Arc<dyn HttpClient>,
    factory: FactoryState,
    factory_task: Task<()>,
    chatgpt_error: Option<SharedString>,
    chatgpt_task: Task<()>,
    muse_error: Option<SharedString>,
    muse_task: Task<()>,
    muse_refreshed_at: Option<std::time::Instant>,
    save_task: Task<()>,
    _poll: Task<()>,
    _subscription: Subscription,
}

struct GlobalQuotaTracker(Entity<QuotaTracker>);

impl Global for GlobalQuotaTracker {}

impl QuotaTracker {
    fn global(cx: &mut App) -> Entity<Self> {
        if let Some(tracker) = cx.try_global::<GlobalQuotaTracker>() {
            return tracker.0.clone();
        }
        let tracker = cx.new(Self::new);
        cx.set_global(GlobalQuotaTracker(tracker.clone()));
        tracker
    }

    fn new(cx: &mut Context<Self>) -> Self {
        let store = QuotaStore::global(cx);
        let saved = KeyValueStore::global(cx)
            .read_kvp(SNAPSHOTS_KEY)
            .log_err()
            .flatten()
            .and_then(|json| serde_json::from_str(&json).log_err());
        if let Some(saved) = saved {
            store.update(cx, |store, cx| store.restore(saved, cx));
        }
        let subscription = cx.observe(&store, |this, store, cx| {
            let snapshots = store.read(cx).snapshots().clone();
            let key_value_store = KeyValueStore::global(cx);
            this.save_task = cx.background_spawn(async move {
                if let Some(json) = serde_json::to_string(&snapshots).log_err() {
                    key_value_store
                        .write_kvp(SNAPSHOTS_KEY.to_string(), json)
                        .await
                        .log_err();
                }
            });
            cx.notify();
        });
        let poll = cx.spawn(async move |this, cx| {
            while this.update(cx, |this, cx| this.refresh(false, cx)).is_ok() {
                cx.background_executor().timer(POLL_INTERVAL).await;
            }
        });
        Self {
            http_client: cx.http_client(),
            factory: FactoryState::default(),
            factory_task: Task::ready(()),
            chatgpt_error: None,
            chatgpt_task: Task::ready(()),
            muse_error: None,
            muse_task: Task::ready(()),
            muse_refreshed_at: None,
            save_task: Task::ready(()),
            _poll: poll,
            _subscription: subscription,
        }
    }

    /// `asked` is true when the user opened the panel or pressed refresh, which
    /// also asks Muse unless it was asked within the last minute.
    fn refresh(&mut self, asked: bool, cx: &mut Context<Self>) {
        if DisableAiSettings::get_global(cx).disable_ai {
            return;
        }
        crate::zzed_thread_reference::refresh_quota(cx);
        self.refresh_factory(cx);
        self.refresh_chatgpt(cx);
        let muse_interval = if asked {
            MUSE_MIN_INTERVAL
        } else {
            MUSE_REFRESH_INTERVAL
        };
        if self
            .muse_refreshed_at
            .is_none_or(|refreshed_at| refreshed_at.elapsed() >= muse_interval)
        {
            self.refresh_muse(cx);
        }
    }

    fn refresh_muse(&mut self, cx: &mut Context<Self>) {
        self.muse_refreshed_at = Some(std::time::Instant::now());
        let executor = cx.background_executor().clone();
        self.muse_task = cx.spawn(async move |this, cx| {
            let result = read_muse_usage(executor).await;
            this.update(cx, |this, cx| {
                this.muse_error = match result {
                    Ok(None) => None,
                    Ok(Some(usage)) => {
                        let recorded = acp_thread::zzed_quota::record_muse_subscription_usage(
                            &AgentId::new(MUSE_AGENT),
                            &usage,
                            cx,
                        );
                        (!recorded).then(|| "Muse Code sent usage in an unknown format".into())
                    }
                    Err(error) => {
                        log::warn!("Failed to read Muse Code usage: {error:#}");
                        Some(format!("{error}").into())
                    }
                };
                cx.notify();
            })
            .log_err();
        });
    }

    fn refresh_chatgpt(&mut self, cx: &mut Context<Self>) {
        let http_client = self.http_client.clone();
        let executor = cx.background_executor().clone();
        self.chatgpt_task = cx.spawn(async move |this, cx| {
            let result = read_chatgpt_quota(http_client, executor).await;
            this.update(cx, |this, cx| {
                this.chatgpt_error = match result {
                    Ok(None) => None,
                    Ok(Some(pools)) => {
                        QuotaStore::global(cx).update(cx, |store, cx| {
                            store.record_answer(&AgentId::new(CHATGPT_AGENT), pools, cx)
                        });
                        None
                    }
                    Err(error) => {
                        log::warn!("Failed to read ChatGPT limits: {error:#}");
                        Some(format!("{error}").into())
                    }
                };
                cx.notify();
            })
            .log_err();
        });
    }

    fn refresh_factory(&mut self, cx: &mut Context<Self>) {
        let http_client = self.http_client.clone();
        self.factory_task = cx.spawn(async move |this, cx| {
            let result = async {
                let Some(key) = factory_key(cx).await? else {
                    return Ok(None);
                };
                fetch_factory_quota(http_client, &key).await.map(Some)
            }
            .await;
            this.update(cx, |this, cx| {
                this.factory = match result {
                    Ok(None) => FactoryState::NoKey,
                    Ok(Some(pools)) => {
                        QuotaStore::global(cx).update(cx, |store, cx| {
                            store.record_answer(&AgentId::new(DROID_AGENT), pools, cx)
                        });
                        FactoryState::Ready
                    }
                    Err(error) => {
                        log::warn!("Failed to read Factory limits: {error:#}");
                        FactoryState::Failed(format!("{error}").into())
                    }
                };
                cx.notify();
            })
            .log_err();
        });
    }

    fn set_factory_key(&mut self, key: Option<String>, cx: &mut Context<Self>) {
        let provider = zed_credentials_provider::global(cx);
        self.factory_task = cx.spawn(async move |this, cx| {
            let result = match &key {
                Some(key) => {
                    provider
                        .write_credentials(FACTORY_CREDENTIALS_URL, "Bearer", key.as_bytes(), cx)
                        .await
                }
                None => {
                    provider
                        .delete_credentials(FACTORY_CREDENTIALS_URL, cx)
                        .await
                }
            };
            this.update(cx, |this, cx| match result {
                Ok(()) => {
                    if key.is_none() {
                        QuotaStore::global(cx).update(cx, |store, cx| {
                            store.record_push(&AgentId::new(DROID_AGENT), Vec::new(), cx)
                        });
                    }
                    this.refresh_factory(cx);
                }
                Err(error) => {
                    log::error!("Failed to save the Factory API key: {error:#}");
                    this.factory = FactoryState::Failed("Couldn't save the API key".into());
                    cx.notify();
                }
            })
            .log_err();
        });
    }
}

async fn factory_key(cx: &AsyncApp) -> Result<Option<String>> {
    let provider = cx.update(|cx| zed_credentials_provider::global(cx));
    let saved = provider
        .read_credentials(FACTORY_CREDENTIALS_URL, cx)
        .await?;
    match saved {
        Some((_, key)) => Ok(Some(
            String::from_utf8(key).context("the saved Factory API key isn't text")?,
        )),
        None => Ok(std::env::var("FACTORY_API_KEY")
            .ok()
            .filter(|key| !key.is_empty())),
    }
}

async fn fetch_factory_quota(
    http_client: Arc<dyn HttpClient>,
    key: &str,
) -> Result<Vec<acp::QuotaPool>> {
    // A redirect must never carry the key to another host.
    let request = Request::get(FACTORY_LIMITS_URL)
        .follow_redirects(RedirectPolicy::NoFollow)
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {}", key.trim()))
        .body(AsyncBody::default())?;
    let mut response = http_client
        .send(request)
        .await
        .context("Couldn't reach Factory")?;
    match response.status() {
        status if status.is_success() => {}
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => bail!("Factory rejected the API key"),
        status => bail!("Factory answered with status {}", status.as_u16()),
    }
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).await?;
    factory_pools(&body, Utc::now())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FactoryLimits {
    limits: Option<FactoryPools>,
    extra_usage_balance_cents: Option<f64>,
}

#[derive(Deserialize)]
struct FactoryPools {
    standard: FactoryPool,
    core: Option<FactoryPool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FactoryPool {
    five_hour: FactoryWindow,
    weekly: FactoryWindow,
    monthly: FactoryWindow,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FactoryWindow {
    used_percent: f64,
    seconds_remaining: Option<f64>,
}

fn factory_pools(body: &[u8], now: DateTime<Utc>) -> Result<Vec<acp::QuotaPool>> {
    let response: FactoryLimits =
        serde_json::from_slice(body).context("Factory sent limits in an unknown format")?;
    let limits = response
        .limits
        .context("This Factory plan doesn't report rate limits")?;
    let meter = |id: &'static str, length: &str, window: &FactoryWindow| {
        acp::QuotaMeter::new(id)
            .used_percent(window.used_percent)
            .window(length.to_string())
            .resets_at(
                window
                    .seconds_remaining
                    .filter(|seconds| *seconds > 0.)
                    .map(|seconds| {
                        (now + chrono::Duration::seconds(seconds as i64))
                            .to_rfc3339_opts(SecondsFormat::Secs, true)
                    }),
            )
    };
    let pool = |id: &'static str, label: &str, pool: &FactoryPool| {
        acp::QuotaPool::new(
            id,
            vec![
                meter("five_hour", "PT5H", &pool.five_hour),
                meter("weekly", "P7D", &pool.weekly),
                meter("monthly", "P30D", &pool.monthly),
            ],
        )
        .label(label.to_string())
    };
    let mut pools = vec![pool("standard", "Standard usage", &limits.standard)];
    if let Some(core) = &limits.core {
        pools.push(pool(DROID_CORE_POOL, "Droid Core", core));
    }
    if let Some(cents) = response.extra_usage_balance_cents {
        pools.push(
            acp::QuotaPool::new(
                "extra_usage",
                vec![
                    acp::QuotaMeter::new("balance")
                        .remaining(cents / 100.)
                        .unit("USD".to_string()),
                ],
            )
            .label("Extra usage".to_string()),
        );
    }
    Ok(pools)
}

#[derive(Deserialize)]
struct CodexAuth {
    auth_mode: Option<String>,
    tokens: Option<CodexTokens>,
}

#[derive(Deserialize)]
struct CodexTokens {
    access_token: String,
    account_id: Option<String>,
}

#[derive(Deserialize)]
struct WhamUsage {
    rate_limit: Option<WhamRateLimit>,
}

#[derive(Deserialize)]
struct WhamRateLimit {
    primary_window: Option<WhamWindow>,
    secondary_window: Option<WhamWindow>,
}

#[derive(Deserialize)]
struct WhamWindow {
    used_percent: f64,
    limit_window_seconds: Option<i64>,
    reset_at: Option<i64>,
}

#[derive(Deserialize)]
struct CodexResponse {
    result: Option<CodexRateLimitsResult>,
    error: Option<CodexError>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexRateLimitsResult {
    rate_limits: CodexRateLimits,
}

#[derive(Deserialize)]
struct CodexRateLimits {
    primary: Option<CodexWindow>,
    secondary: Option<CodexWindow>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexWindow {
    used_percent: f64,
    window_duration_mins: Option<i64>,
    resets_at: Option<i64>,
}

#[derive(Deserialize)]
struct CodexError {
    message: String,
}

fn codex_home() -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::home_dir().join(".codex"))
}

/// ChatGPT's limits for the account Codex is signed in to, or `None` when
/// Codex isn't signed in with ChatGPT on this machine.
async fn read_chatgpt_quota(
    http_client: Arc<dyn HttpClient>,
    executor: BackgroundExecutor,
) -> Result<Option<Vec<acp::QuotaPool>>> {
    let auth_path = codex_home().join("auth.json");
    let auth = match executor
        .spawn(async move { std::fs::read(auth_path) })
        .await
    {
        Ok(auth) => auth,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Couldn't read Codex's sign-in"),
    };
    let auth: CodexAuth =
        serde_json::from_slice(&auth).context("Codex's sign-in file has an unknown format")?;
    let Some(tokens) = auth
        .tokens
        .filter(|_| auth.auth_mode.as_deref() == Some("chatgpt"))
    else {
        return Ok(None);
    };
    if let Some(pools) = fetch_chatgpt_usage(http_client, &tokens).await? {
        return Ok(Some(pools));
    }
    // The access token expired. Codex renews it and writes the new one back
    // when it runs, so let Codex do it: the refresh token can be used only once,
    // and renewing it here could race a running Codex and sign it out.
    let codex = executor
        .spawn(async move { find_codex_binary() })
        .await
        .context("Your Codex sign-in has expired. Run Codex once to renew it")?;
    codex_rate_limits(codex, executor).await.map(Some)
}

/// `None` when ChatGPT rejects the access token.
async fn fetch_chatgpt_usage(
    http_client: Arc<dyn HttpClient>,
    tokens: &CodexTokens,
) -> Result<Option<Vec<acp::QuotaPool>>> {
    let mut request = Request::get(CHATGPT_USAGE_URL)
        .follow_redirects(RedirectPolicy::NoFollow)
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {}", tokens.access_token));
    if let Some(account_id) = &tokens.account_id {
        request = request.header("ChatGPT-Account-Id", account_id.as_str());
    }
    let mut response = http_client
        .send(request.body(AsyncBody::default())?)
        .await
        .context("Couldn't reach ChatGPT")?;
    match response.status() {
        status if status.is_success() => {}
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Ok(None),
        status => bail!("ChatGPT answered with status {}", status.as_u16()),
    }
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).await?;
    let usage: WhamUsage =
        serde_json::from_slice(&body).context("ChatGPT sent limits in an unknown format")?;
    let limits = usage
        .rate_limit
        .context("This ChatGPT plan doesn't report rate limits")?;
    let window = |window: WhamWindow| CodexWindow {
        used_percent: window.used_percent,
        window_duration_mins: window.limit_window_seconds.map(|seconds| seconds / 60),
        resets_at: window.reset_at,
    };
    chatgpt_pools(CodexRateLimits {
        primary: limits.primary_window.map(window),
        secondary: limits.secondary_window.map(window),
    })
    .map(Some)
}

/// The Codex that Zzed installed with the Codex agent. A Codex on `PATH` is
/// often a version manager's shim, which fails outside a project.
fn find_codex_binary() -> Option<PathBuf> {
    let binary = if cfg!(windows) { "codex.exe" } else { "codex" };
    let packages = paths::external_agents_dir().join("registry/npx/codex-acp/node_modules/@openai");
    std::fs::read_dir(packages)
        .ok()?
        .flatten()
        .filter(|package| package.file_name().to_string_lossy().starts_with("codex-"))
        .flat_map(|package| {
            std::fs::read_dir(package.path().join("vendor"))
                .into_iter()
                .flatten()
        })
        .flatten()
        .map(|target| target.path().join("bin").join(binary))
        .find(|path| path.is_file())
}

/// Asks `codex app-server` for the limits, which renews an expired sign-in.
async fn codex_rate_limits(
    codex: PathBuf,
    executor: BackgroundExecutor,
) -> Result<Vec<acp::QuotaPool>> {
    let mut command = util::command::new_command(&codex);
    command.arg("app-server");
    let message = json_rpc_answer(
        command,
        vec![
            serde_json::json!({"id": 1, "method": "initialize", "params": {"clientInfo": {"name": "zzed", "title": "Zzed", "version": env!("CARGO_PKG_VERSION")}}}),
            serde_json::json!({"method": "initialized"}),
            serde_json::json!({"id": 2, "method": "account/rateLimits/read"}),
        ],
        2,
        executor,
    )
    .await
    .context("Codex couldn't read the limits")?;
    let response: CodexResponse =
        serde_json::from_value(message).context("Codex sent limits in an unknown format")?;
    if let Some(error) = response.error {
        bail!("Codex couldn't read the limits: {}", error.message);
    }
    let result = response.result.context("Codex sent no limits")?;
    chatgpt_pools(result.rate_limits)
}

/// Starts a program that speaks JSON-RPC over stdin and stdout, sends the
/// requests and returns the message that answers `answer_id`. The program is
/// stopped when this returns.
async fn json_rpc_answer(
    mut command: util::command::Command,
    requests: Vec<serde_json::Value>,
    answer_id: u64,
    executor: BackgroundExecutor,
) -> Result<serde_json::Value> {
    let mut child = command
        .stdin(util::command::Stdio::piped())
        .stdout(util::command::Stdio::piped())
        .stderr(util::command::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("couldn't start it")?;
    let mut stdin = child.stdin.take().context("couldn't write to it")?;
    let stdout = child.stdout.take().context("couldn't read from it")?;
    for request in requests {
        stdin.write_all(format!("{request}\n").as_bytes()).await?;
    }
    stdin.flush().await?;
    let answer = async {
        let mut lines = futures::io::BufReader::new(stdout).lines();
        while let Some(line) = futures::StreamExt::next(&mut lines).await {
            let line = line?;
            let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if message.get("method").is_none()
                && message.get("id") == Some(&serde_json::json!(answer_id))
            {
                return Ok(message);
            }
        }
        bail!("it stopped before answering")
    };
    let mut timeout = executor.timer(PROCESS_TIMEOUT).fuse();
    let answer = answer.fuse();
    futures::pin_mut!(answer);
    futures::select_biased! {
        answer = answer => answer,
        _ = timeout => bail!("it didn't answer in time"),
    }
}

/// Muse's launcher, which keeps its sign-in with the system keychain. On WSL or
/// a remote host it may be signed in too, but the account is the same.
fn find_muse_binary() -> Option<PathBuf> {
    // Tests mustn't ask the real account for a reading.
    if cfg!(test) {
        return None;
    }
    let muse = paths::home_dir().join(".local").join("bin").join("muse");
    muse.is_file().then_some(muse)
}

#[derive(Deserialize)]
struct MuseResponse {
    result: Option<MuseRefreshResult>,
    error: Option<MuseError>,
}

#[derive(Deserialize)]
struct MuseRefreshResult {
    usage: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct MuseError {
    message: String,
    data: Option<MuseErrorData>,
}

#[derive(Deserialize)]
struct MuseErrorData {
    kind: Option<String>,
}

/// Asks Muse for a fresh usage reading. That makes no model call: Muse fetches
/// the subscription's existing key, and the answer carries the usage. Muse
/// itself reports usage only when a turn ends, so a long turn leaves it stale.
/// `None` when Muse isn't installed or signed in here.
async fn read_muse_usage(executor: BackgroundExecutor) -> Result<Option<serde_json::Value>> {
    let Some(muse) = executor.spawn(async move { find_muse_binary() }).await else {
        return Ok(None);
    };
    let mut command = util::command::new_command(&muse);
    command
        .arg("serve")
        .env("MUSE_NO_AUTO_UPDATE", "1")
        .current_dir(paths::home_dir());
    let message = json_rpc_answer(
        command,
        vec![
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": {"experimentalApi": true}, "clientInfo": {"name": "zzed", "version": env!("CARGO_PKG_VERSION")}}}),
            serde_json::json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "usage/refresh"}),
        ],
        2,
        executor,
    )
    .await
    .context("Muse Code couldn't read its usage")?;
    let response: MuseResponse =
        serde_json::from_value(message).context("Muse Code sent usage in an unknown format")?;
    if let Some(error) = response.error {
        let kind = error.data.and_then(|data| data.kind);
        return match kind.as_deref() {
            Some("usageRefreshUnavailable") => Ok(None),
            _ => Err(anyhow::anyhow!(
                "Muse Code couldn't read its usage: {}",
                error.message
            )),
        };
    }
    Ok(response.result.and_then(|result| result.usage))
}

fn chatgpt_pools(limits: CodexRateLimits) -> Result<Vec<acp::QuotaPool>> {
    let meter = |id: &'static str, window: CodexWindow| {
        acp::QuotaMeter::new(id)
            .used_percent(window.used_percent)
            .window(window.window_duration_mins.and_then(iso_window))
            .resets_at(
                window
                    .resets_at
                    .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
                    .map(|time| time.to_rfc3339_opts(SecondsFormat::Secs, true)),
            )
    };
    let meters = [("primary", limits.primary), ("secondary", limits.secondary)]
        .into_iter()
        .filter_map(|(id, window)| Some(meter(id, window?)))
        .collect::<Vec<_>>();
    if meters.is_empty() {
        bail!("ChatGPT didn't report any limits");
    }
    Ok(vec![acp::QuotaPool::new("codex", meters)])
}

fn iso_window(minutes: i64) -> Option<String> {
    const DAY: i64 = 24 * 60;
    match minutes {
        minutes if minutes <= 0 => None,
        minutes if minutes % DAY == 0 => Some(format!("P{}D", minutes / DAY)),
        minutes if minutes % 60 == 0 => Some(format!("PT{}H", minutes / 60)),
        minutes => Some(format!("PT{minutes}M")),
    }
}

struct SubscriptionUsage {
    name: SharedString,
    snapshot: Option<QuotaSnapshot>,
}

/// One entry per subscription. Two agents can use the same one, for example a
/// registry and a custom install, and then the newest numbers win.
fn subscriptions(snapshots: &HashMap<String, QuotaSnapshot>) -> Vec<SubscriptionUsage> {
    let mut usages = SUBSCRIPTIONS
        .iter()
        .map(|(name, _)| SubscriptionUsage {
            name: (*name).into(),
            snapshot: None,
        })
        .collect::<Vec<_>>();
    let mut agents = snapshots.iter().collect::<Vec<_>>();
    agents.sort_by_key(|(agent, _)| agent.as_str());
    for (agent, snapshot) in agents {
        let name = subscription_name(agent);
        match usages.iter_mut().find(|usage| usage.name == name) {
            Some(usage) => {
                if usage
                    .snapshot
                    .as_ref()
                    .is_none_or(|known| known.observed_at < snapshot.observed_at)
                {
                    usage.snapshot = Some(snapshot.clone());
                }
            }
            None => usages.push(SubscriptionUsage {
                name,
                snapshot: Some(snapshot.clone()),
            }),
        }
    }
    usages
}

fn resets_at(meter: &acp::QuotaMeter) -> Option<DateTime<Utc>> {
    let time = meter.resets_at.as_deref()?;
    Some(DateTime::parse_from_rfc3339(time).ok()?.to_utc())
}

/// The used percentage, unless the window has reset since it was reported.
fn current_percent(meter: &acp::QuotaMeter, now: DateTime<Utc>) -> Option<f64> {
    if resets_at(meter).is_some_and(|reset| reset <= now) {
        return None;
    }
    meter.used_percent
}

/// The highest percentage in a snapshot. Meter and pool states are not used:
/// Codex reports an account without extra credits as an exceeded credits meter.
fn tightest_percent(snapshot: &QuotaSnapshot, now: DateTime<Utc>) -> Option<f64> {
    snapshot
        .pools
        .iter()
        .flat_map(|pool| &pool.meters)
        .filter_map(|meter| current_percent(meter, now))
        .max_by(f64::total_cmp)
}

fn window_minutes(window: &str) -> Option<u64> {
    let duration = window.strip_prefix('P')?;
    let (date, time) = duration.split_once('T').unwrap_or((duration, ""));
    let amount = |part: &str, unit: char| part.strip_suffix(unit)?.parse::<u64>().ok();
    if time.is_empty() {
        amount(date, 'D').map(|days| days * 24 * 60)
    } else if date.is_empty() {
        amount(time, 'H')
            .map(|hours| hours * 60)
            .or_else(|| amount(time, 'M'))
    } else {
        None
    }
}

fn meter_label(meter: &acp::QuotaMeter) -> SharedString {
    if let Some(label) = &meter.label {
        return label.clone().into();
    }
    const DAY: u64 = 24 * 60;
    match meter.window.as_deref().and_then(window_minutes) {
        Some(minutes) if minutes == 7 * DAY => "Weekly limit".into(),
        Some(minutes) if minutes == 30 * DAY => "Monthly limit".into(),
        Some(minutes) if minutes > 0 && minutes % DAY == 0 => {
            format!("{}-day limit", minutes / DAY).into()
        }
        Some(minutes) if minutes > 0 && minutes % 60 == 0 => {
            format!("{}-hour limit", minutes / 60).into()
        }
        _ if meter.window.as_deref() == Some("P1M") => "Monthly limit".into(),
        _ if meter.remaining.is_some() => "Balance".into(),
        _ => "Limit".into(),
    }
}

fn format_duration(duration: chrono::Duration) -> String {
    let minutes = duration.num_minutes().max(0);
    let (days, hours, minutes) = (minutes / (24 * 60), minutes / 60 % 24, minutes % 60);
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{}m", minutes.max(1))
    }
}

fn format_amount(amount: f64, unit: Option<&str>) -> String {
    match unit {
        Some("USD") => format!("${amount:.2}"),
        Some(unit) => format!("{amount} {unit}"),
        None => amount.to_string(),
    }
}

fn percent_color(percent: f64) -> Color {
    if percent >= CRITICAL_PERCENT {
        Color::Error
    } else if percent >= WARNING_PERCENT {
        Color::Warning
    } else {
        Color::Muted
    }
}

pub struct QuotaStatusItem {
    tracker: Entity<QuotaTracker>,
    _subscription: Subscription,
}

impl QuotaStatusItem {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let tracker = QuotaTracker::global(cx);
        let subscription = cx.observe(&tracker, |_, _, cx| cx.notify());
        Self {
            tracker,
            _subscription: subscription,
        }
    }
}

impl Render for QuotaStatusItem {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if DisableAiSettings::get_global(cx).disable_ai {
            return div().into_any_element();
        }
        let now = Utc::now();
        let store = QuotaStore::global(cx);
        let summary = subscriptions(store.read(cx).snapshots())
            .into_iter()
            .map(|usage| {
                let percent = usage
                    .snapshot
                    .as_ref()
                    .and_then(|snapshot| tightest_percent(snapshot, now));
                (usage.name, percent)
            })
            .collect::<Vec<_>>();
        let tightest = summary
            .iter()
            .filter_map(|(name, percent)| Some((name.clone(), (*percent)?)))
            .max_by(|(_, left), (_, right)| left.total_cmp(right));
        let (label, percent) = match tightest {
            Some((name, percent)) => (format!("{name} {percent:.0}%"), percent),
            None => ("Usage".to_string(), 0.),
        };
        let color = percent_color(percent);
        let tracker = self.tracker.clone();

        PopoverMenu::new("zzed-quota-status")
            .trigger_with_tooltip(
                ButtonLike::new("zzed-quota-status-button").child(
                    h_flex()
                        .gap_1()
                        .child(
                            CircularProgress::new(percent as f32, 100., px(12.), cx)
                                .stroke_width(px(2.))
                                .progress_color(color.color(cx)),
                        )
                        .child(Label::new(label).size(LabelSize::Small).color(color)),
                ),
                Tooltip::element(move |_, _| {
                    v_flex()
                        .gap_0p5()
                        .child(Label::new("Subscription Usage"))
                        .children(summary.iter().map(|(name, percent)| {
                            let percent = match percent {
                                Some(percent) => format!("{percent:.0}%"),
                                None => "unknown".to_string(),
                            };
                            h_flex()
                                .gap_4()
                                .justify_between()
                                .child(Label::new(name.clone()).size(LabelSize::Small))
                                .child(
                                    Label::new(percent)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                        }))
                        .into_any_element()
                }),
            )
            .anchor(Anchor::BottomRight)
            .menu(move |window, cx| {
                let tracker = tracker.clone();
                tracker.update(cx, |tracker, cx| tracker.refresh(true, cx));
                Some(cx.new(|cx| QuotaPanel::new(tracker, window, cx)))
            })
            .into_any_element()
    }
}

impl workspace::StatusItemView for QuotaStatusItem {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn workspace::ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<workspace::HideStatusItem> {
        None
    }
}

struct QuotaPanel {
    tracker: Entity<QuotaTracker>,
    key_editor: Entity<Editor>,
    focus_handle: FocusHandle,
    droid_core_expanded: bool,
    _subscription: Subscription,
}

impl EventEmitter<DismissEvent> for QuotaPanel {}

impl Focusable for QuotaPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl QuotaPanel {
    fn new(tracker: Entity<QuotaTracker>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let key_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Factory API key", window, cx);
            editor.set_masked(true, cx);
            editor
        });
        let subscription = cx.observe(&tracker, |_, _, cx| cx.notify());
        Self {
            tracker,
            key_editor,
            focus_handle: cx.focus_handle(),
            droid_core_expanded: false,
            _subscription: subscription,
        }
    }

    fn save_factory_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.key_editor.read(cx).text(cx).trim().to_string();
        if key.is_empty() {
            return;
        }
        self.key_editor
            .update(cx, |editor, cx| editor.set_text("", window, cx));
        self.tracker
            .update(cx, |tracker, cx| tracker.set_factory_key(Some(key), cx));
    }

    fn render_factory_key(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_1()
            .on_action(
                cx.listener(|this, _: &menu::Confirm, window, cx| {
                    this.save_factory_key(window, cx)
                }),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(cx.theme().colors().border)
                            .bg(cx.theme().colors().editor_background)
                            .child(self.key_editor.clone()),
                    )
                    .child(Button::new("zzed-quota-save-key", "Save").on_click(
                        cx.listener(|this, _, window, cx| this.save_factory_key(window, cx)),
                    )),
            )
            .child(
                Button::new("zzed-quota-get-key", "Create a key on factory.ai")
                    .label_size(LabelSize::Small)
                    .on_click(|_, _, cx| cx.open_url(FACTORY_KEYS_PAGE)),
            )
    }

    fn render_meter(
        &self,
        id: SharedString,
        meter: &acp::QuotaMeter,
        now: DateTime<Utc>,
        cx: &App,
    ) -> Option<AnyElement> {
        let label = Label::new(meter_label(meter)).size(LabelSize::Small);
        let muted = |text: String| Label::new(text).size(LabelSize::Small).color(Color::Muted);
        let Some(reported) = meter.used_percent else {
            let remaining = meter.remaining.filter(|remaining| *remaining > 0.)?;
            let remaining = format_amount(remaining, meter.unit.as_deref());
            return Some(
                h_flex()
                    .justify_between()
                    .child(label)
                    .child(muted(format!("{remaining} left")))
                    .into_any_element(),
            );
        };
        let Some(percent) = current_percent(meter, now) else {
            return Some(
                h_flex()
                    .justify_between()
                    .child(label)
                    .child(muted(format!("Was {reported:.0}%, has reset since")))
                    .into_any_element(),
            );
        };
        let detail = match resets_at(meter) {
            Some(reset) => format!("{percent:.0}%, resets in {}", format_duration(reset - now)),
            None => format!("{percent:.0}%"),
        };
        let bar_color = match percent_color(percent) {
            Color::Muted => Color::Info,
            color => color,
        };
        Some(
            v_flex()
                .gap_0p5()
                .child(h_flex().justify_between().child(label).child(muted(detail)))
                .child(ProgressBar::new(id, percent as f32, 100., cx).fg_color(bar_color.color(cx)))
                .into_any_element(),
        )
    }

    fn render_subscription(
        &self,
        usage: SubscriptionUsage,
        now: DateTime<Utc>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_droid = usage.name == "Droid";
        let factory = &self.tracker.read(cx).factory;
        let factory_error = match factory {
            FactoryState::Failed(error) if is_droid => Some(error.clone()),
            _ => None,
        };
        let chatgpt_error = self
            .tracker
            .read(cx)
            .chatgpt_error
            .clone()
            .filter(|_| usage.name == "ChatGPT")
            .or_else(|| {
                self.tracker
                    .read(cx)
                    .muse_error
                    .clone()
                    .filter(|_| usage.name == "Muse Code")
            });
        let has_factory_key = is_droid && matches!(factory, FactoryState::Ready);
        let needs_key = is_droid && !has_factory_key;
        let age = usage.snapshot.as_ref().map(|snapshot| {
            let age = now - snapshot.observed_at;
            if age.num_minutes() < 1 {
                "Updated just now".to_string()
            } else {
                format!("Updated {} ago", format_duration(age))
            }
        });
        let url = usage
            .snapshot
            .iter()
            .flat_map(|snapshot| &snapshot.pools)
            .find_map(|pool| pool.url.clone())
            .filter(|url| url.starts_with("https://"));

        let mut rows = Vec::new();
        for pool in usage.snapshot.iter().flat_map(|snapshot| &snapshot.pools) {
            let meters = pool
                .meters
                .iter()
                .filter_map(|meter| {
                    let id = format!("{}-{}-{}", usage.name, pool.pool_id.0, meter.meter_id.0);
                    self.render_meter(id.into(), meter, now, cx)
                })
                .collect::<Vec<_>>();
            if meters.is_empty() {
                continue;
            }
            if is_droid && pool.pool_id.0.as_ref() == DROID_CORE_POOL {
                let expanded = self.droid_core_expanded;
                // Shown while folded, so a limit that is nearly used up isn't hidden.
                let percent = pool
                    .meters
                    .iter()
                    .filter_map(|meter| current_percent(meter, now))
                    .max_by(f64::total_cmp);
                let toggle = cx.listener(|this: &mut Self, _: &gpui::ClickEvent, _, cx| {
                    this.droid_core_expanded = !this.droid_core_expanded;
                    cx.notify();
                });
                rows.push(
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .id("zzed-quota-droid-core")
                                .cursor_pointer()
                                .justify_between()
                                .on_click(toggle)
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .child(
                                            Icon::new(if expanded {
                                                IconName::ChevronDown
                                            } else {
                                                IconName::ChevronRight
                                            })
                                            .size(IconSize::XSmall)
                                            .color(Color::Muted),
                                        )
                                        .children(pool.label.clone().map(|label| {
                                            Label::new(label)
                                                .size(LabelSize::XSmall)
                                                .color(Color::Muted)
                                        })),
                                )
                                .children(percent.filter(|_| !expanded).map(|percent| {
                                    Label::new(format!("{percent:.0}%"))
                                        .size(LabelSize::Small)
                                        .color(percent_color(percent))
                                })),
                        )
                        .when(expanded, |this| this.children(meters)),
                );
                continue;
            }
            rows.push(
                v_flex()
                    .gap_1()
                    .children(pool.label.clone().map(|label| {
                        Label::new(label)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                    }))
                    .children(meters),
            );
        }
        let hint = SUBSCRIPTIONS
            .iter()
            .find(|(name, _)| usage.snapshot.is_none() && usage.name == *name)
            .map(|(_, hint)| *hint);

        v_flex()
            .gap_1p5()
            .child(
                h_flex()
                    .justify_between()
                    .child(Label::new(usage.name.clone()))
                    .children(
                        age.map(|age| Label::new(age).size(LabelSize::XSmall).color(Color::Muted)),
                    ),
            )
            .children(rows)
            .children(hint.map(|hint| Label::new(hint).size(LabelSize::Small).color(Color::Muted)))
            .children(
                factory_error
                    .or(chatgpt_error)
                    .map(|error| Label::new(error).size(LabelSize::Small).color(Color::Error)),
            )
            .when(needs_key, |this| this.child(self.render_factory_key(cx)))
            .when(has_factory_key, |this| {
                this.child(
                    Button::new("zzed-quota-remove-key", "Remove API key")
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.tracker
                                .update(cx, |tracker, cx| tracker.set_factory_key(None, cx))
                        })),
                )
            })
            .children(url.map(|url| {
                Button::new(format!("zzed-quota-open-{}", usage.name), "Open usage page")
                    .label_size(LabelSize::Small)
                    .on_click(move |_, _, cx| cx.open_url(&url))
            }))
            .into_any_element()
    }
}

impl Render for QuotaPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = Utc::now();
        let store = QuotaStore::global(cx);
        let usages = subscriptions(store.read(cx).snapshots());
        let sections = usages
            .into_iter()
            .map(|usage| self.render_subscription(usage, now, cx))
            .collect::<Vec<_>>();
        v_flex()
            .key_context("ZzedQuotaPanel")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .elevation_2(cx)
            .w(rems(22.))
            .p_3()
            .gap_3()
            .child(
                h_flex()
                    .justify_between()
                    .child(Headline::new("Subscription Usage").size(HeadlineSize::XSmall))
                    .child(
                        IconButton::new("zzed-quota-refresh", IconName::RotateCw)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Refresh"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.tracker
                                    .update(cx, |tracker, cx| tracker.refresh(true, cx))
                            })),
                    ),
            )
            .child(
                v_flex()
                    .id("zzed-quota-subscriptions")
                    .max_h(rems(32.))
                    .overflow_y_scroll()
                    .gap_4()
                    .children(sections),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_client::{FakeHttpClient, Response};

    fn time(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("valid time")
            .to_utc()
    }

    fn snapshot(observed_at: &str, meters: Vec<acp::QuotaMeter>) -> QuotaSnapshot {
        QuotaSnapshot {
            pools: vec![acp::QuotaPool::new("plan", meters)],
            observed_at: time(observed_at),
        }
    }

    #[test]
    fn tightest_percent_skips_reset_windows_and_empty_credit_balances() {
        let snapshot = snapshot(
            "2026-12-20T00:00:00Z",
            vec![
                acp::QuotaMeter::new("five_hour")
                    .used_percent(95.)
                    .resets_at("2026-12-20T01:00:00Z".to_string()),
                acp::QuotaMeter::new("seven_day")
                    .used_percent(14.)
                    .resets_at("2026-12-24T11:00:00Z".to_string()),
                acp::QuotaMeter::new("balance")
                    .remaining(0.)
                    .status(acp::QuotaMeterStatus::Exceeded),
            ],
        );
        let before_reset = time("2026-12-20T00:30:00Z");
        let after_reset = time("2026-12-20T01:30:00Z");
        assert_eq!(tightest_percent(&snapshot, before_reset), Some(95.));
        assert_eq!(tightest_percent(&snapshot, after_reset), Some(14.));
    }

    #[test]
    fn chatgpt_limits_become_a_five_hour_and_a_weekly_meter() {
        let response: CodexResponse = serde_json::from_str(
            r#"{"id":2,"result":{"rateLimits":{
                "primary":{"usedPercent":22,"windowDurationMins":300,"resetsAt":1797816016},
                "secondary":{"usedPercent":4,"windowDurationMins":10080,"resetsAt":1798323723},
                "credits":{"hasCredits":false,"balance":"0"}}}}"#,
        )
        .expect("valid response");
        let result = response.result.expect("result");
        let pools = chatgpt_pools(result.rate_limits).expect("pools");
        let meters = &pools[0].meters;
        assert_eq!(meters.len(), 2);
        assert_eq!(meter_label(&meters[0]), "5-hour limit");
        assert_eq!(meter_label(&meters[1]), "Weekly limit");
        assert_eq!(meters[0].used_percent, Some(22.));
        assert_eq!(meters[1].resets_at.as_deref(), Some("2026-12-26T22:22:03Z"));

        let empty = CodexRateLimits {
            primary: None,
            secondary: None,
        };
        assert!(chatgpt_pools(empty).is_err());
    }

    #[gpui::test]
    async fn chatgpt_usage_is_read_with_the_codex_token(cx: &mut gpui::TestAppContext) {
        let client = FakeHttpClient::create(|request| async move {
            let authorized = request
                .headers()
                .get("Authorization")
                .is_some_and(|value| value == "Bearer valid");
            let account = request
                .headers()
                .get("ChatGPT-Account-Id")
                .is_some_and(|value| value == "account");
            if !(authorized && account) {
                return Ok(Response::builder().status(401).body("".into())?);
            }
            Ok(Response::builder().status(200).body(
                r#"{"plan_type":"plus","rate_limit":{"primary_window":{"used_percent":22,"limit_window_seconds":18000,"reset_at":1797816016},"secondary_window":null}}"#.into(),
            )?)
        });
        let tokens = |token: &str| CodexTokens {
            access_token: token.to_string(),
            account_id: Some("account".to_string()),
        };
        let pools = fetch_chatgpt_usage(client.clone(), &tokens("valid"))
            .await
            .expect("usage")
            .expect("accepted");
        assert_eq!(pools[0].meters.len(), 1);
        assert_eq!(meter_label(&pools[0].meters[0]), "5-hour limit");
        assert!(
            fetch_chatgpt_usage(client, &tokens("expired"))
                .await
                .expect("answer")
                .is_none()
        );
        cx.run_until_parked();
    }

    #[gpui::test]
    fn panel_closes_on_a_click_outside_only(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        struct Root(Entity<QuotaPanel>);
        impl Render for Root {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.0.clone())
            }
        }
        let (root, cx) = cx.add_window_view(|window, cx| {
            let tracker = QuotaTracker::global(cx);
            Root(cx.new(|cx| QuotaPanel::new(tracker, window, cx)))
        });
        let panel = root.read_with(cx, |root, _| root.0.clone());
        let dismissed = std::rc::Rc::new(std::cell::Cell::new(0));
        let _subscription = cx.update(|_, cx| {
            let dismissed = dismissed.clone();
            cx.subscribe(&panel, move |_, _: &DismissEvent, _| {
                dismissed.set(dismissed.get() + 1)
            })
        });
        cx.simulate_resize(gpui::size(px(900.), px(900.)));
        cx.run_until_parked();

        cx.simulate_click(gpui::point(px(40.), px(20.)), gpui::Modifiers::default());
        assert_eq!(dismissed.get(), 0);
        cx.simulate_click(gpui::point(px(800.), px(20.)), gpui::Modifiers::default());
        assert_eq!(dismissed.get(), 1);
    }

    #[test]
    fn agents_sharing_a_subscription_show_the_newest_numbers() {
        let meter = |percent: f64| vec![acp::QuotaMeter::new("primary").used_percent(percent)];
        let snapshots = HashMap::from_iter([
            (
                "codex-acp".to_string(),
                snapshot("2026-12-20T02:00:00Z", meter(20.)),
            ),
            (
                "codex".to_string(),
                snapshot("2026-12-20T01:00:00Z", meter(10.)),
            ),
        ]);
        let usages = subscriptions(&snapshots);
        assert_eq!(usages.len(), SUBSCRIPTIONS.len());
        let chatgpt = usages
            .iter()
            .find(|usage| usage.name == "ChatGPT")
            .and_then(|usage| usage.snapshot.as_ref())
            .expect("ChatGPT usage");
        assert_eq!(chatgpt.pools[0].meters[0].used_percent, Some(20.));
    }

    #[test]
    fn windows_without_a_label_are_named_by_their_length() {
        let label =
            |window: &str| meter_label(&acp::QuotaMeter::new("primary").window(window.to_string()));
        assert_eq!(label("PT300M"), "5-hour limit");
        assert_eq!(label("PT5H"), "5-hour limit");
        assert_eq!(label("P7D"), "Weekly limit");
        assert_eq!(label("P30D"), "Monthly limit");
        assert_eq!(label("nonsense"), "Limit");
    }

    #[gpui::test]
    async fn factory_key_goes_only_to_factory_and_limits_are_parsed() {
        let client = FakeHttpClient::create(|request| async move {
            assert_eq!(request.uri().to_string(), FACTORY_LIMITS_URL);
            assert_eq!(
                request.extensions().get::<RedirectPolicy>(),
                Some(&RedirectPolicy::NoFollow)
            );
            let accepted = request
                .headers()
                .get("Authorization")
                .is_some_and(|value| value == "Bearer good");
            let body = r#"{
                "usesTokenRateLimitsBilling": true,
                "extraUsageBalanceCents": 1250,
                "limits": {"standard": {
                    "fiveHour": {"usedPercent": 30, "secondsRemaining": 3600},
                    "weekly": {"usedPercent": 41.5, "secondsRemaining": 7200},
                    "monthly": {"usedPercent": 0, "secondsRemaining": null}
                }}
            }"#;
            Ok(Response::builder()
                .status(if accepted { 200 } else { 401 })
                .body(body.into())?)
        });
        let pools = fetch_factory_quota(client.clone(), "good\n")
            .await
            .expect("Factory limits");
        assert_eq!(pools.len(), 2);
        assert_eq!(pools[0].meters[1].used_percent, Some(41.5));
        assert!(pools[0].meters[0].resets_at.is_some());
        assert!(pools[0].meters[2].resets_at.is_none());
        assert_eq!(pools[1].meters[0].remaining, Some(12.5));

        let error = fetch_factory_quota(client, "bad")
            .await
            .expect_err("a rejected key");
        assert_eq!(error.to_string(), "Factory rejected the API key");
    }
}
