//! Zzed: reads account quota over ACP's draft `quota/status` and records it in
//! `acp_thread::zzed_quota`. Both directions are optional for an agent, so a
//! failure here is logged and never affects the connection.

use super::ClientContext;
use acp_thread::zzed_quota::QuotaStore;
use agent_client_protocol::{v1::schema as v1, v2::schema as v2};
use anyhow::Result;
use gpui::{App, AsyncApp};
use project::AgentId;
use util::ResultExt as _;

pub(super) fn update_v1(
    update: v1::QuotaStatusUpdateNotification,
    cx: &mut AsyncApp,
    context: &ClientContext,
) {
    if let Some(pools) = pools_from_v1(update.pools).log_err() {
        record_push(pools, cx, context);
    }
}

pub(super) fn update_v2(
    update: v2::QuotaStatusUpdateNotification,
    cx: &mut AsyncApp,
    context: &ClientContext,
) {
    record_push(update.pools, cx, context);
}

pub(super) fn refresh(
    agent: &AgentId,
    response: impl Future<Output = Result<Vec<v2::QuotaPool>>> + 'static,
    cx: &App,
) {
    let agent = agent.clone();
    cx.spawn(async move |cx| {
        if let Some(pools) = response.await.log_err() {
            cx.update(|cx| {
                QuotaStore::global(cx)
                    .update(cx, |store, cx| store.record_answer(&agent, pools, cx))
            });
        }
    })
    .detach();
}

/// The two protocol versions define these types separately with one wire shape.
pub(super) fn pools_from_v1(pools: Vec<v1::QuotaPool>) -> Result<Vec<v2::QuotaPool>> {
    Ok(serde_json::from_value(serde_json::to_value(pools)?)?)
}

/// The context doesn't name its agent, but the agent's threads do. A push that
/// arrives with no thread open is dropped, and the next refresh covers it.
fn record_push(pools: Vec<v2::QuotaPool>, cx: &mut AsyncApp, context: &ClientContext) {
    let threads = context
        .sessions
        .borrow()
        .values()
        .map(|session| session.thread.clone())
        .collect::<Vec<_>>();
    cx.update(|cx| {
        let agent = threads
            .iter()
            .find_map(|thread| Some(thread.upgrade()?.read(cx).connection().agent_id()));
        if let Some(agent) = agent {
            QuotaStore::global(cx).update(cx, |store, cx| store.record_push(&agent, pools, cx));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_pools_keep_every_value() {
        let wire = serde_json::json!([{
            "poolId": "plan",
            "label": "Plan usage",
            "state": "available",
            "meters": [{
                "meterId": "five_hour",
                "usedPercent": 6.5,
                "window": "PT5H",
                "resetsAt": "2026-12-20T01:50:00.000Z",
                "status": "ok"
            }]
        }]);
        let pools: Vec<v1::QuotaPool> =
            serde_json::from_value(wire.clone()).expect("v1 quota pools");
        let converted = pools_from_v1(pools).expect("v2 quota pools");
        assert_eq!(
            serde_json::to_value(converted).expect("serialized pools"),
            wire
        );
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn quota_is_read_only_from_agents_that_advertise_it(cx: &mut gpui::TestAppContext) {
        use crate::acp::{connect, set_acp_beta};
        use collections::HashMap;
        use gpui::WeakEntity;
        use project::{
            Project,
            agent_server_store::{AgentServerCommand, ResolvedAgentServerCommand},
        };
        use serde_json::json;
        use std::time::Duration;

        cx.update(|cx| {
            let mut settings = settings::SettingsStore::test(cx);
            settings.register_setting::<feature_flags::FeatureFlagsSettings>();
            cx.set_global(settings);
            release_channel::init("0.0.0".parse().expect("version"), cx);
        });
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().expect("project");
        let project = Project::example([directory.path()], &mut cx.to_async()).await;
        for (version, advertised) in [(1, true), (2, true), (1, false), (2, false)] {
            cx.update(|cx| set_acp_beta(version == 2, cx));
            let name = format!("quota-test-{version}-{advertised}");
            let capabilities = if advertised {
                json!({"quota": {}})
            } else {
                json!({})
            };
            let init = if version == 1 {
                json!({"protocolVersion": 1, "agentCapabilities": capabilities})
            } else {
                json!({"protocolVersion": 2, "info": {"name": "test", "version": "1"}, "capabilities": capabilities})
            };
            // Exits on a request it didn't offer, which fails the connection.
            let script = r#"
while IFS= read -r request; do
    id=${request#*\"id\":}; id=${id%%,*}
    case "$request" in
        *'"method":"initialize"'*) result=$INIT ;;
        *'"method":"quota/status"'*)
            [ "$ADVERTISED" = true ] || exit 42
            result='{"pools":[{"poolId":"plan","meters":[{"meterId":"five_hour","usedPercent":6.5}]}]}' ;;
        *) exit 43 ;;
    esac
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;
            let command = AgentServerCommand {
                path: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                env: Some(HashMap::from_iter([
                    ("INIT".into(), init.to_string()),
                    ("ADVERTISED".into(), advertised.to_string()),
                ])),
            };
            let connection = cx
                .spawn({
                    let project = project.clone();
                    let agent = AgentId::new(name.clone());
                    async move |mut cx| {
                        connect(
                            agent,
                            project,
                            ResolvedAgentServerCommand::without_installation_lease(command),
                            WeakEntity::new_invalid(),
                            None,
                            HashMap::default(),
                            &mut cx,
                        )
                        .await
                    }
                })
                .await
                .expect("connection");
            let recorded = |cx: &mut gpui::TestAppContext| {
                cx.update(|cx| {
                    let store = QuotaStore::global(cx);
                    let snapshot = store.read(cx).snapshots().get(&name)?;
                    snapshot.pools.first()?.meters.first()?.used_percent
                })
            };
            let mut attempts = 0;
            while recorded(cx).is_none() && attempts < if advertised { 100 } else { 10 } {
                cx.background_executor
                    .timer(Duration::from_millis(50))
                    .await;
                attempts += 1;
            }
            assert_eq!(recorded(cx), advertised.then_some(6.5), "{name}");
            drop(connection);
        }
    }
}
