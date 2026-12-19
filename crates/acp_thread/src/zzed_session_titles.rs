//! Zzed: Muse names every session with a random codename ("canyon-adara") and sends it as
//! the session title, which would replace the title taken from the first message.

use agent_client_protocol::schema::MaybeUndefined;
use serde_json::{Map, Value};

/// Returns the title to apply for a session update carrying `meta`. Updates without Muse
/// metadata, and names the user picked with `/rename`, pass through unchanged.
pub(crate) fn without_codename(
    title: MaybeUndefined<String>,
    meta: Option<&Map<String, Value>>,
) -> MaybeUndefined<String> {
    let Some(muse) = meta.and_then(|meta| meta.get("muse")) else {
        return title;
    };
    match title {
        // Muse sends a null title along with unrelated changes, such as switching the model.
        MaybeUndefined::Null => MaybeUndefined::Undefined,
        MaybeUndefined::Value(_)
            if muse.get("nameOrigin").and_then(Value::as_str) == Some("automatic") =>
        {
            muse.get("generatedName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map_or(MaybeUndefined::Undefined, |name| {
                    MaybeUndefined::Value(name.to_string())
                })
        }
        title => title,
    }
}

#[cfg(test)]
mod tests {
    use crate::{AgentSessionInfo, AgentSessionInfoUpdate};
    use agent_client_protocol::{v1::schema as acp_v1, v2::schema as acp_v2};
    use serde_json::{Value, json};

    fn updates(update: Value) -> [AgentSessionInfoUpdate; 2] {
        let v1: acp_v1::SessionInfoUpdate =
            serde_json::from_value(update.clone()).expect("v1 update");
        let v2: acp_v2::SessionInfoUpdate = serde_json::from_value(update).expect("v2 update");
        [v1.into(), v2.into()]
    }

    #[track_caller]
    fn assert_title(update: Value, replaces_title: bool, expected: Option<&str>) {
        for update in updates(update) {
            assert_eq!(update.has_title(), replaces_title);
            let mut info = AgentSessionInfo::new("session");
            info.title = Some("Fix the login page".into());
            info.apply_update(update);
            assert_eq!(info.title.as_deref(), expected);
        }
    }

    #[test]
    fn test_muse_codenames_do_not_replace_the_title() {
        let kept = Some("Fix the login page");
        assert_title(
            json!({"title": "natural-penumbra", "_meta": {"muse": {"status": "idle", "nameOrigin": "automatic"}}}),
            false,
            kept,
        );
        assert_title(
            json!({"title": null, "_meta": {"muse": {"status": "idle"}}}),
            false,
            kept,
        );
    }

    #[test]
    fn test_real_titles_still_apply() {
        assert_title(
            json!({"title": "natural-penumbra", "_meta": {"muse": {"nameOrigin": "automatic", "generatedName": "Login redirect bug"}}}),
            true,
            Some("Login redirect bug"),
        );
        assert_title(
            json!({"title": "my-name", "_meta": {"muse": {"nameOrigin": "custom"}}}),
            true,
            Some("my-name"),
        );
        assert_title(json!({"title": "Other agent"}), true, Some("Other agent"));
        assert_title(json!({"title": null}), true, None);
    }
}
