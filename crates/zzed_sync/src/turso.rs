//! Turso over HTTP (Hrana 3, `POST /v2/pipeline`), and the queries cloud sync needs.
//! The official `libsql` and `turso` crates bundle their own SQLite, whose symbols clash
//! with the one Zed links.

use crate::{
    EncryptionKey, RemoteSession, SessionMetadata, SessionUpload, SyncConfig, SyncError, crypto,
};
use anyhow::{Context as _, Result};
use base64::{
    Engine as _, alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
};
use futures::AsyncReadExt as _;
use http_client::{AsyncBody, HttpClient, Method, Request, StatusCode};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const SCHEMA_VERSION: &str = "1";
const PULL_PAGE: usize = 200;
const TRANSCRIPT_PAGE: usize = 50;

/// `revision` orders the changes of all devices. It's assigned by the database, one write
/// at a time, so a pull can't miss a change made by a device whose clock is wrong or
/// whose upload was delayed, which `updated_at` would allow.
const SCHEMA: [&str; 4] = [
    "CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value BLOB NOT NULL)",
    "CREATE TABLE IF NOT EXISTS sessions(\
        session_id TEXT PRIMARY KEY, \
        agent_id TEXT NOT NULL, \
        enc_metadata BLOB NOT NULL, \
        created_at INTEGER NOT NULL, \
        updated_at INTEGER NOT NULL, \
        owner_device TEXT NOT NULL, \
        owner_since INTEGER NOT NULL, \
        deleted INTEGER NOT NULL DEFAULT 0, \
        revision INTEGER NOT NULL)",
    "CREATE INDEX IF NOT EXISTS sessions_revision ON sessions(revision)",
    "CREATE TABLE IF NOT EXISTS transcript_chunks(\
        session_id TEXT NOT NULL, \
        seq INTEGER NOT NULL, \
        device_id TEXT NOT NULL, \
        created_at INTEGER NOT NULL, \
        enc_chunk BLOB NOT NULL, \
        PRIMARY KEY(session_id, seq))",
];

/// Turso's servers send base64 without padding.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum Value {
    Null,
    /// A string on the wire, since JSON numbers can't hold every 64-bit integer.
    Integer {
        value: String,
    },
    Float {
        value: f64,
    },
    Text {
        value: String,
    },
    Blob {
        base64: String,
    },
}

impl Value {
    pub(crate) fn integer(value: i64) -> Self {
        Self::Integer {
            value: value.to_string(),
        }
    }

    pub(crate) fn text(value: impl Into<String>) -> Self {
        Self::Text {
            value: value.into(),
        }
    }

    pub(crate) fn blob(bytes: &[u8]) -> Self {
        Self::Blob {
            base64: BASE64.encode(bytes),
        }
    }

    fn as_integer(&self) -> Result<i64> {
        match self {
            Self::Integer { value } => value.parse().context("not an integer"),
            _ => anyhow::bail!("expected an integer"),
        }
    }

    fn as_text(&self) -> Result<&str> {
        match self {
            Self::Text { value } => Ok(value),
            _ => anyhow::bail!("expected text"),
        }
    }

    pub(crate) fn as_blob(&self) -> Result<Vec<u8>> {
        match self {
            Self::Blob { base64 } => BASE64.decode(base64).context("invalid base64"),
            _ => anyhow::bail!("expected a blob"),
        }
    }
}

#[derive(Serialize)]
struct Pipeline {
    requests: Vec<StreamRequest>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum StreamRequest {
    Execute { stmt: Statement },
    Close,
}

#[derive(Clone, Serialize)]
pub(crate) struct Statement {
    sql: String,
    args: Vec<Value>,
}

impl Statement {
    fn new(sql: impl Into<String>, args: Vec<Value>) -> Self {
        Self {
            sql: sql.into(),
            args,
        }
    }
}

#[derive(Deserialize)]
struct PipelineResponse {
    results: Vec<StreamResult>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum StreamResult {
    Ok { response: StreamResponse },
    Error { error: DatabaseError },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum StreamResponse {
    Execute {
        result: StatementResult,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct DatabaseError {
    message: String,
    #[serde(default)]
    code: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct StatementResult {
    pub(crate) rows: Vec<Vec<Value>>,
    #[serde(default)]
    pub(crate) affected_row_count: u64,
}

/// Accepts what `turso db show --url` prints and what the dashboard shows.
pub fn normalize_database_url(input: &str) -> Result<String> {
    let input = input.trim().trim_end_matches('/');
    let url = match input.split_once("://") {
        Some(("libsql" | "https" | "wss", rest)) => format!("https://{rest}"),
        Some(("http", _)) => input.to_string(),
        Some((scheme, _)) => anyhow::bail!("{scheme}:// isn't a Turso database URL"),
        None => format!("https://{input}"),
    };
    let parsed = url::Url::parse(&url).context("That isn't a valid URL")?;
    let host = parsed.host_str().context("The URL has no host")?;
    // The token goes in a header, so plain HTTP is only for a local `turso dev`.
    anyhow::ensure!(
        parsed.scheme() == "https" || matches!(host, "localhost" | "127.0.0.1"),
        "The URL must use libsql:// or https://"
    );
    Ok(format!("{}://{}", parsed.scheme(), parsed.authority()))
}

pub(crate) struct Database {
    http_client: Arc<dyn HttpClient>,
    pipeline_url: String,
    auth_token: String,
}

impl Database {
    pub(crate) fn new(http_client: Arc<dyn HttpClient>, url: &str, auth_token: &str) -> Self {
        Self {
            http_client,
            pipeline_url: format!("{url}/v2/pipeline"),
            auth_token: auth_token.trim().to_string(),
        }
    }

    /// Runs the statements in order. Each commits on its own: a failure leaves the
    /// earlier ones applied, so every write here is safe to repeat.
    pub(crate) async fn execute(
        &self,
        statements: Vec<Statement>,
    ) -> Result<Vec<StatementResult>, SyncError> {
        let expected = statements.len();
        let requests = statements
            .into_iter()
            .map(|stmt| StreamRequest::Execute { stmt })
            .chain([StreamRequest::Close])
            .collect();
        let body = serde_json::to_string(&Pipeline { requests })
            .map_err(|error| SyncError::Rejected(error.to_string()))?;
        let request = Request::builder()
            .method(Method::POST)
            .uri(&self.pipeline_url)
            .header("Authorization", format!("Bearer {}", self.auth_token))
            .header("Content-Type", "application/json")
            .body(AsyncBody::from(body))
            .map_err(|_| {
                SyncError::Unauthorized("the token contains invalid characters".to_string())
            })?;

        let unavailable = |error: anyhow::Error| SyncError::Unavailable(format!("{error:#}"));
        let mut response = self.http_client.send(request).await.map_err(unavailable)?;
        let mut body = String::new();
        response
            .body_mut()
            .read_to_string(&mut body)
            .await
            .map_err(|error| unavailable(error.into()))?;

        let status = response.status();
        if !status.is_success() {
            let message = format!("{status} {}", error_message(&body));
            return Err(match status {
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    SyncError::Unauthorized(message)
                }
                StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS => {
                    SyncError::Unavailable(message)
                }
                _ if status.is_server_error() => SyncError::Unavailable(message),
                _ => SyncError::Rejected(message),
            });
        }

        let response: PipelineResponse = serde_json::from_str(&body)
            .map_err(|error| SyncError::Unavailable(format!("unexpected answer: {error}")))?;
        let mut results = Vec::with_capacity(expected);
        for result in response.results.into_iter().take(expected) {
            match result {
                StreamResult::Ok {
                    response: StreamResponse::Execute { result },
                } => results.push(result),
                StreamResult::Ok { .. } => {
                    return Err(SyncError::Unavailable("unexpected answer".to_string()));
                }
                StreamResult::Error { error } => return Err(database_error(error)),
            }
        }
        if results.len() != expected {
            return Err(SyncError::Unavailable("incomplete answer".to_string()));
        }
        Ok(results)
    }

    async fn execute_one(&self, statement: Statement) -> Result<StatementResult, SyncError> {
        let mut results = self.execute(vec![statement]).await?;
        Ok(results.pop().unwrap_or_default())
    }
}

fn error_message(body: &str) -> String {
    #[derive(Deserialize)]
    struct ErrorBody {
        #[serde(alias = "error")]
        message: String,
    }
    serde_json::from_str::<ErrorBody>(body)
        .map(|body| body.message)
        .unwrap_or_else(|_| body.chars().take(200).collect())
}

fn database_error(error: DatabaseError) -> SyncError {
    // Blocked means the plan's quota is used up, which passes, so uploads must be kept.
    let is_temporary = error
        .code
        .as_deref()
        .is_some_and(|code| code.contains("BUSY") || code.contains("BLOCKED"));
    if is_temporary {
        SyncError::Unavailable(error.message)
    } else {
        SyncError::Rejected(error.message)
    }
}

pub struct SyncClient {
    database: Database,
    key: EncryptionKey,
    device_id: String,
}

impl SyncClient {
    /// Creates the tables on first use, and checks the token and the passphrase.
    /// Derives the key, which is slow, so run it on a background thread.
    pub async fn connect(
        http_client: Arc<dyn HttpClient>,
        config: &SyncConfig,
        device_id: String,
    ) -> Result<Self, SyncError> {
        let rejected = |error: anyhow::Error| SyncError::Rejected(format!("{error:#}"));
        let url = normalize_database_url(&config.database_url).map_err(rejected)?;
        let database = Database::new(http_client, &url, &config.auth_token);
        database
            .execute(SCHEMA.map(|sql| Statement::new(sql, Vec::new())).to_vec())
            .await?;

        let mut meta = read_meta(&database).await?;
        if meta.is_none() {
            let salt = crypto::new_salt();
            let key_check = EncryptionKey::derive(&config.passphrase, &salt)
                .and_then(|key| key.key_check())
                .map_err(rejected)?;
            // One statement, so that two devices starting at once can't mix one's salt
            // with the other's key check. The loser reads the winner's row below.
            database
                .execute_one(Statement::new(
                    "INSERT INTO meta(key, value) \
                     SELECT column1, column2 FROM (VALUES ('salt', ?1), ('key_check', ?2), ('schema_version', ?3)) \
                     WHERE NOT EXISTS (SELECT 1 FROM meta)",
                    vec![
                        Value::blob(&salt),
                        Value::blob(&key_check),
                        Value::text(SCHEMA_VERSION),
                    ],
                ))
                .await?;
            meta = read_meta(&database).await?;
        }
        let Some(meta) = meta else {
            return Err(SyncError::Rejected(
                "the database didn't keep its encryption settings".to_string(),
            ));
        };
        if meta.schema_version != SCHEMA_VERSION {
            return Err(SyncError::Rejected(
                "this database was set up by a newer version of Zzed".to_string(),
            ));
        }
        let key = EncryptionKey::derive(&config.passphrase, &meta.salt).map_err(rejected)?;
        if !key.matches_key_check(&meta.key_check) {
            return Err(SyncError::WrongPassphrase);
        }
        Ok(Self {
            database,
            key,
            device_id,
        })
    }

    /// Returns `false`, writing nothing, when another device already wrote this position.
    pub async fn push_chunk(
        &self,
        session_id: &str,
        seq: u32,
        text: &str,
        created_at_ms: i64,
    ) -> Result<bool, SyncError> {
        let chunk = self
            .key
            .encrypt(&chunk_label(session_id, seq), text.as_bytes())
            .map_err(|error| SyncError::Rejected(format!("{error:#}")))?;
        let encrypted_bytes = chunk.len();
        let result = self
            .database
            .execute_one(Statement::new(
                "INSERT INTO transcript_chunks(session_id, seq, device_id, created_at, enc_chunk) \
                 VALUES (?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT(session_id, seq) DO UPDATE SET \
                    created_at = excluded.created_at, enc_chunk = excluded.enc_chunk \
                 WHERE device_id = excluded.device_id",
                vec![
                    Value::text(session_id),
                    Value::integer(seq.into()),
                    Value::text(&self.device_id),
                    Value::integer(created_at_ms),
                    Value::blob(&chunk),
                ],
            ))
            .await?;
        log::info!(
            "cloud sync: turn {seq} of {session_id}: {} bytes, {encrypted_bytes} compressed and encrypted",
            text.len(),
        );
        Ok(result.affected_row_count > 0)
    }

    pub async fn next_seq(&self, session_id: &str) -> Result<u32, SyncError> {
        let result = self
            .database
            .execute_one(Statement::new(
                "SELECT COALESCE(MAX(seq) + 1, 0) FROM transcript_chunks WHERE session_id = ?1",
                vec![Value::text(session_id)],
            ))
            .await?;
        result
            .rows
            .first()
            .and_then(|row| row.first())
            .context("no row")
            .and_then(|value| Ok(u32::try_from(value.as_integer()?)?))
            .map_err(unexpected_row)
    }

    pub async fn push_session(&self, session: &SessionUpload) -> Result<(), SyncError> {
        let metadata = serde_json::to_vec(&session.metadata)
            .map_err(anyhow::Error::from)
            .and_then(|json| self.key.encrypt(&session_label(&session.session_id), &json))
            .map_err(|error| SyncError::Rejected(format!("{error:#}")))?;
        // A change that isn't a new message (a rename, say) neither takes the session over
        // nor brings it back after it was deleted on another device.
        self.database
            .execute_one(Statement::new(
                "INSERT INTO sessions(session_id, agent_id, enc_metadata, created_at, updated_at, \
                    owner_device, owner_since, deleted, revision) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, \
                    (SELECT COALESCE(MAX(revision), 0) + 1 FROM sessions)) \
                 ON CONFLICT(session_id) DO UPDATE SET \
                    enc_metadata = excluded.enc_metadata, \
                    updated_at = MAX(updated_at, excluded.updated_at), \
                    owner_since = CASE WHEN ?8 AND owner_device <> excluded.owner_device \
                        THEN excluded.owner_since ELSE owner_since END, \
                    owner_device = CASE WHEN ?8 THEN excluded.owner_device ELSE owner_device END, \
                    deleted = CASE WHEN ?8 THEN 0 ELSE deleted END, \
                    revision = excluded.revision",
                vec![
                    Value::text(&session.session_id),
                    Value::text(&session.agent_id),
                    Value::blob(&metadata),
                    Value::integer(session.created_at_ms),
                    Value::integer(session.updated_at_ms),
                    Value::text(&self.device_id),
                    Value::integer(now_ms()),
                    Value::integer(session.claim_ownership.into()),
                ],
            ))
            .await?;
        Ok(())
    }

    /// Hides the session on every device. Its encrypted rows stay.
    pub async fn delete_session(&self, session_id: &str) -> Result<(), SyncError> {
        self.database
            .execute_one(Statement::new(
                "UPDATE sessions SET deleted = 1, \
                    revision = (SELECT COALESCE(MAX(revision), 0) + 1 FROM sessions) \
                 WHERE session_id = ?1",
                vec![Value::text(session_id)],
            ))
            .await?;
        Ok(())
    }

    /// One page of the sessions changed after `revision`, the revision it reaches, and
    /// whether it's the last page.
    pub(crate) async fn pull_sessions(
        &self,
        revision: i64,
    ) -> Result<(Vec<RemoteSession>, i64, bool), SyncError> {
        let result = self
            .database
            .execute_one(Statement::new(
                format!(
                    "SELECT revision, session_id, agent_id, enc_metadata, created_at, updated_at, \
                        owner_device, deleted, \
                        (SELECT COALESCE(MAX(seq) + 1, 0) FROM transcript_chunks \
                            WHERE transcript_chunks.session_id = sessions.session_id) \
                     FROM sessions WHERE revision > ?1 ORDER BY revision LIMIT {PULL_PAGE}"
                ),
                vec![Value::integer(revision)],
            ))
            .await?;
        let is_last_page = result.rows.len() < PULL_PAGE;
        let mut reached = revision;
        let mut sessions = Vec::with_capacity(result.rows.len());
        for row in &result.rows {
            reached = row
                .first()
                .context("no revision")
                .and_then(Value::as_integer)
                .map_err(unexpected_row)?;
            // One unreadable row must not hide every later one.
            match self.read_session(row) {
                Ok(session) => sessions.push(session),
                Err(error) => log::error!("cloud sync: skipping a session: {error:#}"),
            }
        }
        Ok((sessions, reached, is_last_page))
    }

    fn read_session(&self, row: &[Value]) -> Result<RemoteSession> {
        let [
            _,
            session_id,
            agent_id,
            metadata,
            created_at,
            updated_at,
            owner_device,
            deleted,
            next_seq,
        ] = row
        else {
            anyhow::bail!("expected 9 columns, got {}", row.len());
        };
        let session_id = session_id.as_text()?;
        let metadata = self
            .key
            .decrypt(&session_label(session_id), &metadata.as_blob()?)?;
        let metadata: SessionMetadata = serde_json::from_slice(&metadata)?;
        Ok(RemoteSession {
            session_id: session_id.to_string(),
            agent_id: agent_id.as_text()?.to_string(),
            metadata,
            created_at_ms: created_at.as_integer()?,
            updated_at_ms: updated_at.as_integer()?,
            owner_device: owner_device.as_text()?.to_string(),
            next_seq: next_seq.as_integer()?.try_into()?,
            deleted: deleted.as_integer()? != 0,
        })
    }

    /// The turns of a session, oldest first.
    pub async fn transcript(&self, session_id: &str) -> Result<Vec<String>, SyncError> {
        let mut turns = Vec::new();
        let mut after = -1;
        loop {
            let result = self
                .database
                .execute_one(Statement::new(
                    format!(
                        "SELECT seq, enc_chunk FROM transcript_chunks \
                         WHERE session_id = ?1 AND seq > ?2 ORDER BY seq LIMIT {TRANSCRIPT_PAGE}"
                    ),
                    vec![Value::text(session_id), Value::integer(after)],
                ))
                .await?;
            for row in &result.rows {
                let [seq, chunk] = row.as_slice() else {
                    return Err(unexpected_row(anyhow::anyhow!("expected 2 columns")));
                };
                after = seq.as_integer().map_err(unexpected_row)?;
                let text = u32::try_from(after)
                    .map_err(anyhow::Error::from)
                    .and_then(|seq| {
                        self.key
                            .decrypt(&chunk_label(session_id, seq), &chunk.as_blob()?)
                    })
                    .and_then(|bytes| Ok(String::from_utf8(bytes)?));
                turns.push(text.unwrap_or_else(|error| {
                    log::error!("cloud sync: turn {after} of {session_id}: {error:#}");
                    "(This turn could not be decrypted.)\n\n".to_string()
                }));
            }
            if result.rows.len() < TRANSCRIPT_PAGE {
                return Ok(turns);
            }
        }
    }
}

struct Meta {
    salt: Vec<u8>,
    key_check: Vec<u8>,
    schema_version: String,
}

async fn read_meta(database: &Database) -> Result<Option<Meta>, SyncError> {
    let result = database
        .execute_one(Statement::new("SELECT key, value FROM meta", Vec::new()))
        .await?;
    if result.rows.is_empty() {
        return Ok(None);
    }
    let value = |name: &str| {
        result
            .rows
            .iter()
            .find_map(|row| match row.as_slice() {
                [key, value] if key.as_text().is_ok_and(|key| key == name) => Some(value),
                _ => None,
            })
            .with_context(|| format!("the database has no {name}"))
    };
    let read = || {
        anyhow::Ok(Meta {
            salt: value("salt")?.as_blob()?,
            key_check: value("key_check")?.as_blob()?,
            schema_version: value("schema_version")?.as_text()?.to_string(),
        })
    };
    read()
        .map(Some)
        .map_err(|error| SyncError::Rejected(format!("{error:#}")))
}

fn unexpected_row(error: anyhow::Error) -> SyncError {
    SyncError::Rejected(format!("unexpected row: {error:#}"))
}

fn session_label(session_id: &str) -> String {
    format!("session:{session_id}")
}

fn chunk_label(session_id: &str, seq: u32) -> String {
    format!("chunk:{session_id}:{seq}")
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}
