//! Zzed: subscription quota reported by agents, one snapshot per agent.
//!
//! Every source ends up in the shape of ACP's draft `quota/status`. Agents that
//! support it are recorded by `agent_servers`, Muse's adapter reports the same
//! facts in its own metadata, and Droid has a reader in `agent_ui`.

use agent_client_protocol::v2::schema as acp;
use chrono::{DateTime, SecondsFormat, Utc};
use collections::HashMap;
use gpui::{App, AppContext as _, Context, Entity, Global};
use project::AgentId;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuotaSnapshot {
    pub pools: Vec<acp::QuotaPool>,
    pub observed_at: DateTime<Utc>,
}

#[derive(Default)]
pub struct QuotaStore {
    snapshots: HashMap<String, QuotaSnapshot>,
}

struct GlobalQuotaStore(Entity<QuotaStore>);

impl Global for GlobalQuotaStore {}

impl QuotaStore {
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(store) = cx.try_global::<GlobalQuotaStore>() {
            return store.0.clone();
        }
        let store = cx.new(|_| Self::default());
        cx.set_global(GlobalQuotaStore(store.clone()));
        store
    }

    pub fn snapshots(&self) -> &HashMap<String, QuotaSnapshot> {
        &self.snapshots
    }

    /// Fills in snapshots saved by an earlier run, without replacing live ones.
    pub fn restore(&mut self, saved: HashMap<String, QuotaSnapshot>, cx: &mut Context<Self>) {
        for (agent, snapshot) in saved {
            self.snapshots.entry(agent).or_insert(snapshot);
        }
        cx.notify();
    }

    /// The answer to a question we asked. Claude's adapter answers with an empty
    /// list until a session is open, so an empty answer keeps the last numbers.
    pub fn record_answer(
        &mut self,
        agent: &AgentId,
        pools: Vec<acp::QuotaPool>,
        cx: &mut Context<Self>,
    ) {
        if !pools.is_empty() {
            self.record(agent, pools, Utc::now(), cx);
        }
    }

    /// A snapshot the agent sent by itself. An empty one means the account
    /// changed, so the old numbers no longer apply.
    pub fn record_push(
        &mut self,
        agent: &AgentId,
        pools: Vec<acp::QuotaPool>,
        cx: &mut Context<Self>,
    ) {
        if pools.is_empty() {
            if self.snapshots.remove(agent.0.as_ref()).is_some() {
                cx.notify();
            }
        } else {
            self.record(agent, pools, Utc::now(), cx);
        }
    }

    fn record(
        &mut self,
        agent: &AgentId,
        pools: Vec<acp::QuotaPool>,
        observed_at: DateTime<Utc>,
        cx: &mut Context<Self>,
    ) {
        let key = agent.0.to_string();
        // Muse repeats its last observation in every open session.
        if self
            .snapshots
            .get(&key)
            .is_some_and(|known| known.observed_at >= observed_at)
        {
            return;
        }
        self.snapshots
            .insert(key, QuotaSnapshot { pools, observed_at });
        cx.notify();
    }
}

/// Records the subscription usage that `@brokkai/muse-acp` attaches to session
/// updates as `_meta.muse.subscriptionUsage`. Other metadata is ignored.
pub(crate) fn record_muse_usage(agent: &AgentId, meta: Option<&acp::Meta>, cx: &mut App) {
    let Some((pools, observed_at)) = meta.and_then(muse_quota) else {
        return;
    };
    QuotaStore::global(cx).update(cx, |store, cx| store.record(agent, pools, observed_at, cx));
}

/// Records the `usage` member of Muse's own `usage/read` or `usage/refresh`
/// answer, which has the same shape. Returns whether it could be read.
pub fn record_muse_subscription_usage(
    agent: &AgentId,
    usage: &serde_json::Value,
    cx: &mut App,
) -> bool {
    let Some((pools, observed_at)) = muse_usage_quota(usage) else {
        return false;
    };
    QuotaStore::global(cx).update(cx, |store, cx| store.record(agent, pools, observed_at, cx));
    true
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MuseUsage {
    observed_at_ms: i64,
    window: MuseWindow,
    weekly: MuseWindow,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MuseWindow {
    resets_at_ms: i64,
    used_percent: f64,
    window_duration_mins: Option<u64>,
}

fn muse_quota(meta: &acp::Meta) -> Option<(Vec<acp::QuotaPool>, DateTime<Utc>)> {
    muse_usage_quota(meta.get("muse")?.get("subscriptionUsage")?.get("usage")?)
}

fn muse_usage_quota(usage: &serde_json::Value) -> Option<(Vec<acp::QuotaPool>, DateTime<Utc>)> {
    let usage = MuseUsage::deserialize(usage).ok()?;
    let meter = |id: &'static str, window: &MuseWindow, length: String| {
        acp::QuotaMeter::new(id)
            .used_percent(window.used_percent)
            .window(length)
            .resets_at(
                DateTime::from_timestamp_millis(window.resets_at_ms)
                    .map(|time| time.to_rfc3339_opts(SecondsFormat::Secs, true)),
            )
    };
    let window_minutes = usage.window.window_duration_mins?;
    let pool = acp::QuotaPool::new(
        "plan",
        vec![
            meter("window", &usage.window, format!("PT{window_minutes}M")),
            meter("weekly", &usage.weekly, "P7D".to_string()),
        ],
    );
    Some((
        vec![pool],
        DateTime::from_timestamp_millis(usage.observed_at_ms)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use serde_json::json;

    fn pools(used_percent: f64) -> Vec<acp::QuotaPool> {
        vec![acp::QuotaPool::new(
            "plan",
            vec![acp::QuotaMeter::new("five_hour").used_percent(used_percent)],
        )]
    }

    #[gpui::test]
    fn empty_answer_keeps_numbers_but_empty_push_clears_them(cx: &mut TestAppContext) {
        let agent = AgentId::new("claude-acp");
        let store = cx.update(QuotaStore::global);
        store.update(cx, |store, cx| {
            store.record_answer(&agent, pools(40.), cx);
            store.record_answer(&agent, Vec::new(), cx);
            assert_eq!(store.snapshots()["claude-acp"].pools, pools(40.));
            store.record_push(&agent, Vec::new(), cx);
            assert!(store.snapshots().is_empty());
        });
    }

    #[gpui::test]
    fn muse_metadata_becomes_a_snapshot_and_older_repeats_are_ignored(cx: &mut TestAppContext) {
        let agent = AgentId::new("muse-acp");
        let meta = |observed_at_ms: i64, used_percent: u64| {
            acp::Meta::from_iter([(
                "muse".to_string(),
                json!({"subscriptionUsage": {"billing": false, "usage": {
                    "observedAtMs": observed_at_ms,
                    "tier": "high",
                    "window": {"resetsAtMs": 1_797_736_923_000_i64, "usedPercent": used_percent, "windowDurationMins": 300},
                    "weekly": {"resetsAtMs": 1_798_323_723_000_i64, "usedPercent": 3},
                }}}),
            )])
        };
        cx.update(|cx| {
            record_muse_usage(&agent, Some(&meta(2_000, 12)), cx);
            record_muse_usage(&agent, Some(&meta(1_000, 99)), cx);
            record_muse_usage(&agent, Some(&acp::Meta::default()), cx);
            record_muse_usage(&agent, None, cx);
            let store = QuotaStore::global(cx);
            let meters = &store.read(cx).snapshots()["muse-acp"].pools[0].meters;
            assert_eq!(meters[0].used_percent, Some(12.));
            assert_eq!(meters[0].window.as_deref(), Some("PT300M"));
            assert_eq!(meters[0].resets_at.as_deref(), Some("2026-12-20T03:22:03Z"));
            assert_eq!(meters[1].used_percent, Some(3.));
        });
    }
}
