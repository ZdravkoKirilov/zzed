use std::path::PathBuf;

use gpui::TestAppContext;
use remote::SshConnectionOptions;
use workspace::PathList;

use super::*;

const PROJECT: &str = "/project";

fn ssh(password: Option<&str>) -> RemoteConnectionOptions {
    RemoteConnectionOptions::Ssh(SshConnectionOptions {
        host: "example.com".to_string().into(),
        password: password.map(str::to_string),
        ..Default::default()
    })
}

fn local_thread(session_id: &str, connection: Option<RemoteConnectionOptions>) -> ThreadMetadata {
    let now = DateTime::from_timestamp_millis(1_700_000_000_000).unwrap_or_default();
    ThreadMetadata {
        thread_id: ThreadId::new(),
        session_id: Some(acp::SessionId::new(session_id)),
        agent_id: AgentId::new("claude-acp"),
        title: Some("Title".into()),
        title_override: Some("Renamed".into()),
        updated_at: now,
        created_at: Some(now),
        interacted_at: None,
        worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(PROJECT)])),
        remote_connection: connection,
        archived: false,
    }
}

fn remote_session(thread: &ThreadMetadata, host_device: &str) -> RemoteSession {
    RemoteSession {
        session_id: thread
            .session_id
            .as_ref()
            .map(|id| id.0.to_string())
            .unwrap_or_default(),
        agent_id: thread.agent_id.to_string(),
        metadata: session_metadata(thread, host_device.to_string()),
        created_at_ms: thread.updated_at.timestamp_millis(),
        updated_at_ms: thread.updated_at.timestamp_millis(),
        owner_device: "other-device".to_string(),
        next_seq: 4,
        deleted: false,
    }
}

fn init_test(cx: &mut TestAppContext) -> (Entity<CloudSync>, Arc<SyncState>) {
    crate::conversation_view::tests::init_test(cx);
    // The store's first load replaces what was saved before it.
    cx.run_until_parked();
    cx.update(|cx| {
        let state = init_for_test(cx);
        (cx.global::<GlobalCloudSync>().0.clone(), state)
    })
}

fn store(cx: &mut TestAppContext) -> Entity<ThreadMetadataStore> {
    cx.update(|cx| ThreadMetadataStore::global(cx))
}

fn pull(sync: &Entity<CloudSync>, sessions: Vec<RemoteSession>, cx: &mut TestAppContext) {
    sync.update(cx, |sync, cx| {
        sync.state.merge(sessions, 1);
        sync.remote_changed(cx);
    });
}

fn listed(connection: Option<RemoteConnectionOptions>, cx: &mut TestAppContext) -> Vec<String> {
    let group = ProjectGroupKey::new(connection, PathList::new(&[PathBuf::from(PROJECT)]));
    cx.update(|cx| {
        cloud_threads(&group, cx)
            .iter()
            .filter_map(|row| row.session_id.as_ref().map(|id| id.0.to_string()))
            .collect()
    })
}

#[test]
fn metadata_survives_the_round_trip_without_the_ssh_password() {
    let thread = local_thread("s1", Some(ssh(Some("hunter2"))));
    let remote = remote_session(&thread, "laptop");
    assert!(!serde_json::to_string(&remote).is_ok_and(|json| json.contains("hunter2")));
    assert_eq!(
        thread_metadata(remote, thread.thread_id),
        ThreadMetadata {
            remote_connection: Some(ssh(None)),
            ..thread
        }
    );
}

#[test]
fn handoff_keeps_the_latest_turns() {
    let turns = ["aaaa".to_string(), "bbbb".to_string(), "cccc".to_string()];
    let all = latest_turns("T", &turns, 100);
    assert_eq!(all, "# Earlier thread: T\n\naaaabbbbcccc");
    let some = latest_turns("T", &turns, 9);
    assert_eq!(
        some,
        "# Earlier thread: T\n\n(1 earlier turns omitted)\n\nbbbbcccc"
    );
    let long = latest_turns("T", &["aé".repeat(50)], 4);
    assert!(long.ends_with("\n\naé") && long.contains("earlier text omitted"));
    assert_eq!(latest_turns("T", &[], 4), "# Earlier thread: T\n\n");
}

#[gpui::test]
async fn sidebar_lists_only_sessions_missing_here(cx: &mut TestAppContext) {
    let (sync, state) = init_test(cx);
    let here = local_thread("here", None);
    store(cx).update(cx, |store, cx| store.save(here.clone(), cx));
    let mut archived = local_thread("archived", None);
    archived.archived = true;
    pull(
        &sync,
        vec![
            remote_session(&here, "other-device"),
            remote_session(&local_thread("elsewhere", None), "other-device"),
            remote_session(&local_thread("on-ssh", Some(ssh(None))), "other-device"),
            remote_session(&archived, "other-device"),
        ],
        cx,
    );
    assert_eq!(listed(None, cx), ["elsewhere"]);
    assert_eq!(listed(Some(ssh(None)), cx), ["on-ssh"]);

    cx.update(|cx| {
        assert!(!is_cloud_only(&here, cx));
        assert!(!archive_cloud_thread(&acp::SessionId::new("here"), cx));
        assert!(archive_cloud_thread(&acp::SessionId::new("elsewhere"), cx));
    });
    assert!(listed(None, cx).is_empty());
    assert_eq!(state.waiting_jobs(), 1);
    let archived = state.remote("elsewhere").expect("session");
    assert_eq!(archived.owner_device, "other-device");

    sync.update(cx, |sync, cx| sync.disable(cx))
        .await
        .expect("disable");
    assert!(listed(Some(ssh(None)), cx).is_empty());
    assert_eq!(state.waiting_jobs(), 0);
    store(cx).read_with(cx, |store, _| {
        assert!(store.entry(here.thread_id).is_some(), "local threads stay");
    });
}

#[gpui::test]
async fn loads_natively_only_where_the_session_file_is(cx: &mut TestAppContext) {
    let (sync, _) = init_test(cx);
    sync.read_with(cx, |sync, _| {
        let loadable = |connection, host_device: &str, agent: &str| {
            let mut remote = remote_session(&local_thread("s", connection), host_device);
            remote.agent_id = agent.to_string();
            sync.is_loadable(&remote)
        };
        assert!(loadable(None, "this-device", "claude-acp"));
        assert!(!loadable(None, "other-device", "claude-acp"));
        assert!(loadable(Some(ssh(None)), "other-device", "claude-acp"));
        assert!(!loadable(
            Some(ssh(None)),
            "other-device",
            ZED_AGENT_ID.as_ref()
        ));
    });
}

#[gpui::test]
async fn an_adopted_session_continues_after_its_uploaded_turns(cx: &mut TestAppContext) {
    let (sync, state) = init_test(cx);
    let thread = local_thread("s1", Some(ssh(None)));
    let remote = remote_session(&thread, "other-device");
    pull(&sync, vec![remote.clone()], cx);
    assert_eq!(listed(Some(ssh(None)), cx), ["s1"]);
    sync.update(cx, |sync, cx| sync.adopt(thread.clone(), &remote, cx));
    assert!(listed(Some(ssh(None)), cx).is_empty());
    assert_eq!(state.next_seq("s1"), 4);

    // Adopting alone uploads nothing; renaming does, without taking the session over.
    cx.executor().advance_clock(METADATA_DELAY * 2);
    cx.run_until_parked();
    assert_eq!(state.waiting_jobs(), 0);
    store(cx).update(cx, |store, cx| {
        store.set_title_override(thread.thread_id, "New name".into(), cx)
    });
    cx.executor().advance_clock(METADATA_DELAY * 2);
    cx.run_until_parked();
    assert_eq!(state.waiting_jobs(), 1);
    let remote = state.remote("s1").expect("session");
    assert_eq!(remote.metadata.title_override.as_deref(), Some("New name"));
    assert_eq!(remote.owner_device, "other-device");
}

#[gpui::test]
async fn deleting_a_thread_only_touches_synced_sessions(cx: &mut TestAppContext) {
    let (sync, state) = init_test(cx);
    let remote = remote_session(&local_thread("synced", None), "this-device");
    pull(&sync, vec![remote], cx);
    cx.update(|cx| {
        thread_deleted(Some(&acp::SessionId::new("never-synced")), cx);
        assert_eq!(state.waiting_jobs(), 0);
        thread_deleted(Some(&acp::SessionId::new("synced")), cx);
    });
    assert_eq!(state.waiting_jobs(), 1);
    assert!(listed(None, cx).is_empty());
}
