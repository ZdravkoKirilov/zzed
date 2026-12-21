use super::*;
use crate::turso::Value;
use db::kvp::KeyValueStore;
use db::sqlez::{
    connection::Connection,
    statement::{SqlType, Statement},
};
use futures::AsyncReadExt as _;
use http_client::{AsyncBody, FakeHttpClient, HttpClientWithUrl, Request, Response};
use parking_lot::Mutex;
use serde_json::json;
use std::sync::Arc;

#[derive(Default)]
struct Requests {
    status: Option<u16>,
    is_offline: bool,
    bodies: Vec<serde_json::Value>,
}

/// Turso's HTTP API over a real SQLite database, so the queries themselves are tested.
struct FakeTurso {
    connection: Arc<Mutex<Connection>>,
    requests: Arc<Mutex<Requests>>,
    http_client: Arc<HttpClientWithUrl>,
}

impl FakeTurso {
    fn new() -> Self {
        let connection = Arc::new(Mutex::new(Connection::open_memory(None)));
        let requests = Arc::new(Mutex::new(Requests::default()));
        let http_client = FakeHttpClient::create({
            let connection = connection.clone();
            let requests = requests.clone();
            move |request| answer(connection.clone(), requests.clone(), request)
        });
        Self {
            connection,
            requests,
            http_client,
        }
    }

    async fn connect(&self, passphrase: &str, device: &str) -> Result<SyncClient, SyncError> {
        let config = SyncConfig {
            database_url: "libsql://test.turso.io".to_string(),
            auth_token: "token".to_string(),
            passphrase: passphrase.to_string(),
        };
        SyncClient::connect(self.http_client.clone(), &config, device.to_string()).await
    }

    fn set_offline(&self, is_offline: bool) {
        self.requests.lock().is_offline = is_offline;
    }

    fn query(&self, sql: &str) -> Vec<Vec<Value>> {
        run_statement(&self.connection.lock(), sql, &[]).expect("query should run")
    }
}

async fn answer(
    connection: Arc<Mutex<Connection>>,
    requests: Arc<Mutex<Requests>>,
    mut request: Request<AsyncBody>,
) -> anyhow::Result<Response<AsyncBody>> {
    anyhow::ensure!(!requests.lock().is_offline, "offline");
    assert_eq!(
        request.uri().to_string(),
        "https://test.turso.io/v2/pipeline"
    );
    assert_eq!(
        request
            .headers()
            .get("Authorization")
            .and_then(|value| value.to_str().ok()),
        Some("Bearer token")
    );
    let mut body = String::new();
    request.body_mut().read_to_string(&mut body).await?;
    let body: serde_json::Value = serde_json::from_str(&body)?;
    requests.lock().bodies.push(body.clone());
    if let Some(status) = requests.lock().status {
        return Ok(Response::builder()
            .status(status)
            .body(AsyncBody::from(r#"{"error":"refused"}"#))?);
    }

    let connection = connection.lock();
    let mut results = Vec::new();
    for request in body["requests"].as_array().into_iter().flatten() {
        if request["type"] == "close" {
            results.push(json!({"type": "ok", "response": {"type": "close"}}));
            continue;
        }
        let sql = request["stmt"]["sql"].as_str().unwrap_or_default();
        let args: Vec<Value> = serde_json::from_value(request["stmt"]["args"].clone())?;
        results.push(match run_statement(&connection, sql, &args) {
            Ok(rows) => {
                let changes = run_statement(&connection, "SELECT changes()", &[])?;
                let changes = match changes.first().and_then(|row| row.first()) {
                    Some(Value::Integer { value }) => value.parse::<u64>()?,
                    _ => 0,
                };
                json!({"type": "ok", "response": {"type": "execute", "result": {
                    "cols": [], "rows": rows, "affected_row_count": changes, "last_insert_rowid": null,
                }}})
            }
            Err(error) => json!({"type": "error", "error": {
                "message": format!("{error:#}"), "code": "SQL_INPUT_ERROR",
            }}),
        });
    }
    let body = json!({"baton": null, "base_url": null, "results": results});
    Ok(Response::builder()
        .status(200)
        .body(AsyncBody::from(body.to_string()))?)
}

fn run_statement(
    connection: &Connection,
    sql: &str,
    args: &[Value],
) -> anyhow::Result<Vec<Vec<Value>>> {
    const MAX_COLUMNS: i32 = 12;
    let mut statement = Statement::prepare(connection, sql)?;
    for (index, value) in (1..).zip(args) {
        match value {
            Value::Null => statement.bind_null(index)?,
            Value::Integer { value } => statement.bind_int64(index, value.parse()?)?,
            Value::Float { value } => statement.bind_double(index, *value)?,
            Value::Text { value } => statement.bind_text(index, value)?,
            Value::Blob { .. } => statement.bind_blob(index, &value.as_blob()?)?,
        }
    }
    statement.map(|statement| {
        let mut row = Vec::new();
        for index in 0..MAX_COLUMNS {
            // sqlez doesn't expose the column count; asking past the end is an error.
            let Ok(column_type) = statement.column_type(index) else {
                break;
            };
            row.push(match column_type {
                SqlType::Integer => Value::integer(statement.column_int64(index)?),
                SqlType::Text => Value::text(statement.column_text(index)?),
                SqlType::Blob => Value::blob(statement.column_blob(index)?),
                SqlType::Float => Value::Float {
                    value: statement.column_double(index)?,
                },
                SqlType::Null => Value::Null,
            });
        }
        Ok(row)
    })
}

fn session(session_id: &str, title: &str) -> SessionUpload {
    SessionUpload {
        session_id: session_id.to_string(),
        agent_id: "claude-acp".to_string(),
        metadata: SessionMetadata {
            title: Some(title.to_string()),
            folder_paths: Some("/secret/project".to_string()),
            host_device: "laptop".to_string(),
            ..Default::default()
        },
        created_at_ms: 1,
        updated_at_ms: 2,
        claim_ownership: true,
    }
}

fn chunk(session_id: &str, seq: u32, text: &str) -> Job {
    Job::Chunk {
        session_id: session_id.to_string(),
        seq,
        text: text.to_string(),
        created_at_ms: 5,
    }
}

async fn state(name: &'static str) -> SyncState {
    SyncState::load(KeyValueStore::open_test_db(name).await).expect("state should load")
}

async fn upload_all(client: &SyncClient, state: &SyncState) {
    while upload_next(client, state)
        .await
        .expect("upload should succeed")
    {}
}

#[test]
fn encryption_round_trip() {
    let salt = [7; 16];
    let key = EncryptionKey::derive("correct horse", &salt).expect("key");
    let blob = key.encrypt("session:a", b"hello").expect("encrypt");
    assert!(!blob.windows(5).any(|window| window == b"hello"));
    assert_eq!(key.decrypt("session:a", &blob).expect("decrypt"), b"hello");
    assert_ne!(blob, key.encrypt("session:a", b"hello").expect("encrypt"));

    // The same passphrase and salt give the same key on another device.
    let other_device = EncryptionKey::derive("correct horse", &salt).expect("key");
    assert_eq!(
        other_device.decrypt("session:a", &blob).expect("decrypt"),
        b"hello"
    );

    let wrong = EncryptionKey::derive("wrong horse", &salt).expect("key");
    assert!(wrong.decrypt("session:a", &blob).is_err());
    assert!(key.decrypt("session:b", &blob).is_err());
    let mut damaged = blob;
    if let Some(last) = damaged.last_mut() {
        *last ^= 1;
    }
    assert!(key.decrypt("session:a", &damaged).is_err());
    assert!(key.decrypt("session:a", &[1, 2, 3]).is_err());
    assert!(key.decrypt("session:a", &[]).is_err());
}

#[test]
fn database_urls() {
    for input in [
        "libsql://zzed-sync-me.turso.io",
        " https://zzed-sync-me.turso.io/ ",
        "zzed-sync-me.turso.io",
    ] {
        assert_eq!(
            normalize_database_url(input).expect(input),
            "https://zzed-sync-me.turso.io"
        );
    }
    assert_eq!(
        normalize_database_url("http://127.0.0.1:8080").expect("local"),
        "http://127.0.0.1:8080"
    );
    for input in ["", "http://example.com", "file:///etc/passwd", "ftp://a.b"] {
        assert!(normalize_database_url(input).is_err(), "{input}");
    }
}

#[test]
fn hrana_values() {
    let values = vec![
        Value::Null,
        Value::integer(i64::MAX),
        Value::text("héllo"),
        Value::blob(&[0, 255, 1]),
    ];
    assert_eq!(
        serde_json::to_value(&values).expect("encode"),
        json!([
            {"type": "null"},
            {"type": "integer", "value": "9223372036854775807"},
            {"type": "text", "value": "héllo"},
            {"type": "blob", "base64": "AP8B"},
        ])
    );
    for base64 in ["AA", "AA=="] {
        let value: Value =
            serde_json::from_value(json!({"type": "blob", "base64": base64})).expect("decode");
        assert_eq!(value.as_blob().expect("blob"), [0]);
    }
}

#[test]
fn retry_delays_grow_to_a_limit() {
    let seconds = |attempt| retry_delay(attempt, 0.).as_secs();
    assert_eq!([1, 2, 3, 7, 100].map(seconds), [5, 10, 20, 300, 300]);
    assert_eq!(retry_delay(7, 1.).as_secs(), 150);
}

#[test]
fn turns_to_upload() {
    let plan = |turn_count, next_seq, last: Option<(usize, u32)>| {
        plan_turn_upload(
            turn_count,
            next_seq,
            last.map(|(turn, seq)| TurnUpload { turn, seq }),
        )
        .into_iter()
        .map(|upload| (upload.turn, upload.seq))
        .collect::<Vec<_>>()
    };
    assert_eq!(plan(0, 0, None), []);
    // First upload of a long chat takes all of it.
    assert_eq!(plan(3, 0, None), [(0, 0), (1, 1), (2, 2)]);
    // A reopened chat whose last turns were never uploaded.
    assert_eq!(plan(4, 2, None), [(2, 2), (3, 3)]);
    // A reopened chat that the agent had compacted: nothing already uploaded is replaced.
    assert_eq!(plan(2, 10, None), [(1, 10)]);
    assert_eq!(plan(3, 11, Some((1, 10))), [(2, 11)]);
    // The same turn stopped again.
    assert_eq!(plan(3, 3, Some((2, 2))), [(2, 2)]);
    // An earlier message was edited, dropping later turns.
    assert_eq!(plan(2, 5, Some((4, 4))), [(1, 5)]);
}

#[gpui::test]
async fn connecting_checks_token_and_passphrase() {
    let turso = FakeTurso::new();
    turso.connect("right", "laptop").await.expect("first use");
    turso
        .connect("right", "desktop")
        .await
        .expect("second device");
    let error = turso.connect("wrong", "desktop").await.err();
    assert!(matches!(error, Some(SyncError::WrongPassphrase)));
    turso
        .connect("right", "desktop")
        .await
        .expect("a wrong passphrase must not damage the database");

    let status = |status| turso.requests.lock().status = Some(status);
    status(401);
    let error = turso.connect("right", "laptop").await.err();
    assert!(error.as_ref().is_some_and(SyncError::needs_user));
    assert!(error.is_some_and(|error| error.to_string().contains("refused")));
    status(503);
    let error = turso.connect("right", "laptop").await.err();
    assert!(matches!(error, Some(SyncError::Unavailable(_))));
    turso.set_offline(true);
    let error = turso.connect("right", "laptop").await.err();
    assert!(matches!(error, Some(SyncError::Unavailable(_))));
}

#[gpui::test]
async fn sessions_reach_another_device_encrypted() {
    let turso = FakeTurso::new();
    let laptop = turso.connect("passphrase", "laptop").await.expect("laptop");
    let desktop = turso
        .connect("passphrase", "desktop")
        .await
        .expect("desktop");
    let laptop_state = state("sessions_reach_laptop").await;
    let desktop_state = state("sessions_reach_desktop").await;

    laptop_state.enqueue(Job::Session(session("s1", "Secret title")));
    laptop_state.enqueue(chunk("s1", 0, "## User\n\nsecret question\n\n"));
    laptop_state.enqueue(chunk("s1", 1, "## User\n\nmore\n\n"));
    upload_all(&laptop, &laptop_state).await;

    assert!(pull(&desktop, &desktop_state).await.expect("pull"));
    assert!(!pull(&desktop, &desktop_state).await.expect("pull again"));
    let remote = desktop_state.remote("s1").expect("pulled session");
    assert_eq!(remote.metadata.title.as_deref(), Some("Secret title"));
    assert_eq!(remote.owner_device, "laptop");
    assert_eq!(remote.next_seq, 2);
    assert_eq!(desktop_state.next_seq("s1"), 2);
    assert_eq!(
        desktop.transcript("s1").await.expect("transcript").concat(),
        "## User\n\nsecret question\n\n## User\n\nmore\n\n"
    );

    let sent = turso
        .requests
        .lock()
        .bodies
        .iter()
        .map(|body| body.to_string())
        .collect::<String>();
    for secret in ["Secret title", "secret question", "/secret/project"] {
        assert!(!sent.contains(secret), "{secret} was sent in plain text");
    }
}

#[gpui::test]
async fn a_long_transcript_and_many_sessions_take_several_pages() {
    let turso = FakeTurso::new();
    let client = turso.connect("passphrase", "laptop").await.expect("client");
    let state = state("several_pages").await;
    for seq in 0..120 {
        state.enqueue(chunk("long", seq, &format!("{seq},")));
    }
    for index in 0..230 {
        state.enqueue(Job::Session(session(&format!("s{index}"), "title")));
    }
    upload_all(&client, &state).await;
    let transcript = client.transcript("long").await.expect("transcript");
    let expected: Vec<String> = (0..120).map(|seq| format!("{seq},")).collect();
    assert_eq!(transcript, expected);
    pull(&client, &state).await.expect("pull");
    assert_eq!(state.remote_sessions().len(), 230);
}

#[gpui::test]
async fn owner_changes_only_when_the_session_is_continued() {
    let turso = FakeTurso::new();
    let laptop = turso.connect("passphrase", "laptop").await.expect("laptop");
    let desktop = turso
        .connect("passphrase", "desktop")
        .await
        .expect("desktop");
    laptop
        .push_session(&session("s1", "one"))
        .await
        .expect("push");

    let rename = SessionUpload {
        claim_ownership: false,
        ..session("s1", "renamed")
    };
    desktop.push_session(&rename).await.expect("rename");
    let state = state("owner_changes").await;
    pull(&laptop, &state).await.expect("pull");
    let remote = state.remote("s1").expect("session");
    assert_eq!(remote.owner_device, "laptop");
    assert_eq!(remote.metadata.title.as_deref(), Some("renamed"));

    desktop
        .push_session(&session("s1", "renamed"))
        .await
        .expect("continue");
    pull(&laptop, &state).await.expect("pull");
    assert_eq!(state.remote("s1").expect("session").owner_device, "desktop");
}

#[gpui::test]
async fn a_deleted_session_disappears_until_it_is_continued() {
    let turso = FakeTurso::new();
    let laptop = turso.connect("passphrase", "laptop").await.expect("laptop");
    let state = state("deleted_session").await;
    state.enqueue(Job::Session(session("s1", "one")));
    upload_all(&laptop, &state).await;
    pull(&laptop, &state).await.expect("pull");
    state.enqueue(chunk("s1", 0, "never uploaded"));
    state.enqueue(Job::Delete {
        session_id: "s1".to_string(),
    });
    assert_eq!(state.waiting_jobs(), 1);
    assert!(state.remote("s1").is_none());
    upload_all(&laptop, &state).await;
    pull(&laptop, &state).await.expect("pull");
    assert!(state.remote("s1").is_none());

    let rename = SessionUpload {
        claim_ownership: false,
        ..session("s1", "renamed")
    };
    laptop.push_session(&rename).await.expect("rename");
    pull(&laptop, &state).await.expect("pull");
    assert!(state.remote("s1").is_none());

    laptop
        .push_session(&session("s1", "one"))
        .await
        .expect("continue");
    pull(&laptop, &state).await.expect("pull");
    assert!(state.remote("s1").is_some());
}

#[gpui::test]
async fn queue_survives_restart_and_failures() {
    let turso = FakeTurso::new();
    let client = turso.connect("passphrase", "laptop").await.expect("client");
    let store = KeyValueStore::open_test_db("queue_survives_restart").await;
    let state = SyncState::load(store.clone()).expect("state");
    turso.set_offline(true);
    state.enqueue(chunk("s1", 0, "first"));
    state.enqueue(Job::Session(session("s1", "one")));
    // Replaces the waiting row, but keeps its claim.
    state.enqueue(Job::Session(SessionUpload {
        claim_ownership: false,
        ..session("s1", "two")
    }));
    state.track(
        "s1".to_string(),
        TrackedSession {
            next_seq: 1,
            ..Default::default()
        },
    );
    for _ in 0..10 {
        let error = upload_next(&client, &state).await.err();
        assert!(matches!(error, Some(SyncError::Unavailable(_))));
    }
    let pending = std::collections::BTreeMap::from([("s2".to_string(), 1)]);
    state.set_backfill(pending.clone());
    state.flush_writes().await;

    let restarted = SyncState::load(store.clone()).expect("state");
    assert_eq!(restarted.backfill(), Some(pending));
    assert_eq!(restarted.waiting_jobs(), 2);
    assert_eq!(restarted.next_seq("s1"), 1);
    turso.set_offline(false);
    upload_all(&client, &restarted).await;
    assert_eq!(client.transcript("s1").await.expect("read"), ["first"]);
    pull(&client, &restarted).await.expect("pull");
    let remote = restarted.remote("s1").expect("session");
    assert_eq!(remote.metadata.title.as_deref(), Some("two"));
    restarted.flush_writes().await;

    let restarted = SyncState::load(store.clone()).expect("state");
    assert_eq!(restarted.waiting_jobs(), 0);
    assert!(restarted.remote("s1").is_some());
    assert!(!pull(&client, &restarted).await.expect("nothing new"));

    restarted.clear();
    restarted.flush_writes().await;
    let cleared = SyncState::load(store).expect("state");
    assert!(cleared.remote_sessions().is_empty() && cleared.tracked_sessions().is_empty());
}

#[gpui::test]
async fn a_change_made_during_an_upload_is_uploaded_next() {
    let state = state("change_during_upload").await;
    state.enqueue(Job::Session(session("s1", "one")));
    let (key, version, _) = state.next_job().expect("job");
    state.enqueue(Job::Session(session("s1", "two")));
    state.finish_job(&key, version);
    assert_eq!(state.waiting_jobs(), 1);
}

#[gpui::test]
async fn turns_from_two_devices_are_both_kept() {
    let turso = FakeTurso::new();
    let laptop = turso.connect("passphrase", "laptop").await.expect("laptop");
    let desktop = turso
        .connect("passphrase", "desktop")
        .await
        .expect("desktop");
    let laptop_state = state("two_devices_laptop").await;
    let desktop_state = state("two_devices_desktop").await;
    for seq in 0..3 {
        desktop_state.enqueue(chunk("s1", seq, &format!("desktop {seq}")));
    }
    upload_all(&desktop, &desktop_state).await;

    laptop_state.track(
        "s1".to_string(),
        TrackedSession {
            next_seq: 3,
            ..Default::default()
        },
    );
    laptop_state.enqueue(chunk("s1", 1, "laptop 1"));
    laptop_state.enqueue(chunk("s1", 2, "laptop 2"));
    upload_all(&laptop, &laptop_state).await;
    assert_eq!(
        laptop.transcript("s1").await.expect("transcript"),
        [
            "desktop 0",
            "desktop 1",
            "desktop 2",
            "laptop 1",
            "laptop 2"
        ]
    );
    assert_eq!(laptop_state.next_seq("s1"), 5);

    // Uploading one's own turn again, as after a lost answer, replaces it.
    assert!(
        laptop
            .push_chunk("s1", 4, "laptop 2, longer", 9)
            .await
            .expect("push")
    );
    assert_eq!(
        turso.query("SELECT COUNT(*) FROM transcript_chunks"),
        [[Value::integer(5)]]
    );
}

#[gpui::test]
async fn a_refused_job_does_not_block_the_others() {
    let turso = FakeTurso::new();
    let client = turso.connect("passphrase", "laptop").await.expect("client");
    turso.query("DROP TABLE transcript_chunks");
    let state = state("refused_job").await;
    state.enqueue(chunk("s1", 0, "text"));
    state.enqueue(Job::Session(session("s1", "one")));
    for _ in 0..4 {
        let error = upload_next(&client, &state).await.err();
        assert!(matches!(error, Some(SyncError::Rejected(_))));
    }
    upload_all(&client, &state).await;
    assert_eq!(state.waiting_jobs(), 0);
    assert_eq!(
        turso.query("SELECT COUNT(*) FROM sessions"),
        [[Value::integer(1)]]
    );
}
