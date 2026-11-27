//! SQLite store for comosd: registered endpoints and every message. DESIGN.md sections 3 and 6.
//!
//! Messages are kept in insertion order (`seq`). Reading a message through `take_unread`
//! marks it read in the same transaction, so two waiters never both receive it.

use std::path::Path;

use comos_proto::{AgentKind, Envelope};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("stored envelope is not valid json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("stored value is invalid: {0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// One agent session known to the daemon. DESIGN.md section 4.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub name: String,
    pub kind: AgentKind,
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub live: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub registered_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub last_seen: OffsetDateTime,
}

/// An envelope plus where the daemon routed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMessage {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub to_endpoint: String,
    pub read: bool,
}

pub struct NewEndpoint<'a> {
    pub kind: AgentKind,
    pub project: &'a str,
    pub session: Option<&'a str>,
    pub cwd: Option<&'a str>,
    /// Claim this exact name, as a woken turn does with the name comosd gave it.
    /// Ignored when that name is live already.
    pub name: Option<&'a str>,
}

pub struct Store {
    conn: Connection,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS endpoints (
    name          TEXT PRIMARY KEY,
    kind          TEXT NOT NULL,
    project       TEXT NOT NULL,
    session       TEXT,
    cwd           TEXT,
    live          INTEGER NOT NULL,
    registered_at TEXT NOT NULL,
    last_seen     TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS messages (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    id          TEXT NOT NULL UNIQUE,
    thread      TEXT NOT NULL,
    to_endpoint TEXT NOT NULL,
    read_at     TEXT,
    envelope    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS messages_inbox ON messages (to_endpoint, read_at);
CREATE INDEX IF NOT EXISTS messages_thread ON messages (thread);
";

fn ts(t: OffsetDateTime) -> Result<String> {
    t.format(&Rfc3339)
        .map_err(|e| StoreError::Invalid(e.to_string()))
}

fn parse_ts(s: &str) -> rusqlite::Result<OffsetDateTime> {
    OffsetDateTime::parse(s, &Rfc3339).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn endpoint_from_row(row: &Row<'_>) -> rusqlite::Result<Endpoint> {
    let kind: String = row.get("kind")?;
    Ok(Endpoint {
        name: row.get("name")?,
        kind: kind.parse().map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })?,
        project: row.get("project")?,
        session: row.get("session")?,
        cwd: row.get("cwd")?,
        live: row.get::<_, i64>("live")? != 0,
        registered_at: parse_ts(&row.get::<_, String>("registered_at")?)?,
        last_seen: parse_ts(&row.get::<_, String>("last_seen")?)?,
    })
}

/// Endpoint names are `kind.project.n`; keep the project part free of address separators.
pub fn clean_project(project: &str) -> String {
    let cleaned: String = project
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches(['.', '-']).to_owned();
    if cleaned.is_empty() {
        "default".to_owned()
    } else {
        cleaned
    }
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.execute_batch(SCHEMA)?;
        Ok(Store { conn })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Ok(Store { conn })
    }

    /// On daemon start no connection is open yet, so no endpoint can be live.
    pub fn mark_all_idle(&self) -> Result<usize> {
        Ok(self
            .conn
            .execute("UPDATE endpoints SET live = 0 WHERE live = 1", [])?)
    }

    /// Register a live endpoint. It claims `new.name` when that is given and not live; otherwise
    /// it takes the lowest `kind.project.n` that is neither live nor holding a resumable session
    /// (a woken endpoint keeps its session so a later ask can resume it).
    pub fn register(&mut self, new: NewEndpoint<'_>, now: OffsetDateTime) -> Result<Endpoint> {
        let project = clean_project(new.project);
        let tx = self.conn.transaction()?;
        let claimed = match new.name {
            Some(n) => tx
                .query_row(
                    "SELECT live FROM endpoints WHERE name = ?1",
                    params![n],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
                .is_none_or(|live| live == 0)
                .then(|| n.to_owned()),
            None => None,
        };
        let name = match claimed {
            Some(n) => n,
            None => {
                let taken: Vec<String> = {
                    let mut stmt = tx.prepare(
                        "SELECT name FROM endpoints
                         WHERE kind = ?1 AND project = ?2 AND (live = 1 OR session IS NOT NULL)",
                    )?;
                    stmt.query_map(params![new.kind.as_str(), project], |r| r.get(0))?
                        .collect::<rusqlite::Result<_>>()?
                };
                lowest_free(new.kind, &project, &taken)?
            }
        };
        let now_s = ts(now)?;
        tx.execute(
            "INSERT INTO endpoints (name, kind, project, session, cwd, live, registered_at, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?6)
             ON CONFLICT (name) DO UPDATE SET
                session = COALESCE(excluded.session, endpoints.session),
                cwd = COALESCE(excluded.cwd, endpoints.cwd), live = 1,
                registered_at = excluded.registered_at, last_seen = excluded.last_seen",
            params![name, new.kind.as_str(), project, new.session, new.cwd, now_s],
        )?;
        tx.commit()?;
        self.endpoint(&name)?
            .ok_or_else(|| StoreError::Invalid(format!("endpoint {name} vanished")))
    }

    /// Create an idle endpoint for a woken turn, under a name no endpoint has used.
    pub fn create_idle(
        &mut self,
        kind: AgentKind,
        project: &str,
        cwd: &str,
        session: Option<&str>,
        now: OffsetDateTime,
    ) -> Result<Endpoint> {
        let project = clean_project(project);
        let tx = self.conn.transaction()?;
        let taken: Vec<String> = {
            let mut stmt =
                tx.prepare("SELECT name FROM endpoints WHERE kind = ?1 AND project = ?2")?;
            stmt.query_map(params![kind.as_str(), project], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let name = lowest_free(kind, &project, &taken)?;
        let now_s = ts(now)?;
        tx.execute(
            "INSERT INTO endpoints (name, kind, project, session, cwd, live, registered_at, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?6)",
            params![name, kind.as_str(), project, session, cwd, now_s],
        )?;
        tx.commit()?;
        self.endpoint(&name)?
            .ok_or_else(|| StoreError::Invalid(format!("endpoint {name} vanished")))
    }

    pub fn set_session(&self, name: &str, session: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE endpoints SET session = ?2 WHERE name = ?1",
            params![name, session],
        )?;
        Ok(())
    }

    /// The most recent cwd any endpoint of `project` reported.
    pub fn project_cwd(&self, project: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT cwd FROM endpoints WHERE project = ?1 AND cwd IS NOT NULL
                 ORDER BY last_seen DESC LIMIT 1",
                params![clean_project(project)],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn mark_read(&self, id: Uuid, now: OffsetDateTime) -> Result<()> {
        self.conn.execute(
            "UPDATE messages SET read_at = ?2 WHERE id = ?1 AND read_at IS NULL",
            params![id.to_string(), ts(now)?],
        )?;
        Ok(())
    }

    pub fn set_live(&self, name: &str, live: bool, now: OffsetDateTime) -> Result<()> {
        self.conn.execute(
            "UPDATE endpoints SET live = ?2, last_seen = ?3 WHERE name = ?1",
            params![name, live as i64, ts(now)?],
        )?;
        Ok(())
    }

    pub fn endpoint(&self, name: &str) -> Result<Option<Endpoint>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM endpoints WHERE name = ?1",
                params![name],
                endpoint_from_row,
            )
            .optional()?)
    }

    pub fn endpoints(
        &self,
        kind: Option<AgentKind>,
        project: Option<&str>,
    ) -> Result<Vec<Endpoint>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM endpoints
             WHERE (?1 IS NULL OR kind = ?1) AND (?2 IS NULL OR project = ?2)
             ORDER BY live DESC, name",
        )?;
        let rows = stmt
            .query_map(
                params![kind.map(AgentKind::as_str), project],
                endpoint_from_row,
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The most recently registered live endpoint of `kind` (in `project` if given), never `exclude`.
    pub fn resolve_live(
        &self,
        kind: AgentKind,
        project: Option<&str>,
        exclude: &str,
    ) -> Result<Option<Endpoint>> {
        let project = project.map(clean_project);
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM endpoints
                 WHERE live = 1 AND kind = ?1 AND (?2 IS NULL OR project = ?2) AND name != ?3
                 ORDER BY registered_at DESC, name DESC LIMIT 1",
                params![kind.as_str(), project, exclude],
                endpoint_from_row,
            )
            .optional()?)
    }

    /// Store a routed message. Returns false when this id was already stored (dedupe).
    pub fn insert(&self, env: &Envelope, to_endpoint: &str) -> Result<bool> {
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO messages (id, thread, to_endpoint, envelope) VALUES (?1, ?2, ?3, ?4)",
            params![
                env.id.to_string(),
                env.thread.to_string(),
                to_endpoint,
                serde_json::to_string(env)?
            ],
        )?;
        Ok(n == 1)
    }

    pub fn message(&self, id: Uuid) -> Result<Option<StoredMessage>> {
        self.query_messages(
            "SELECT envelope, to_endpoint, read_at FROM messages WHERE id = ?1",
            params![id.to_string()],
        )
        .map(|mut v| v.pop())
    }

    /// Unread messages for `to` (only on `thread` if given), marked read before returning.
    pub fn take_unread(
        &mut self,
        to: &str,
        thread: Option<Uuid>,
        now: OffsetDateTime,
    ) -> Result<Vec<StoredMessage>> {
        let thread = thread.map(|t| t.to_string());
        let tx = self.conn.transaction()?;
        let mut out = {
            let mut stmt = tx.prepare(
                "SELECT envelope, to_endpoint, read_at FROM messages
                 WHERE to_endpoint = ?1 AND read_at IS NULL AND (?2 IS NULL OR thread = ?2)
                 ORDER BY seq",
            )?;
            stmt.query_map(params![to, thread], message_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.execute(
            "UPDATE messages SET read_at = ?3
             WHERE to_endpoint = ?1 AND read_at IS NULL AND (?2 IS NULL OR thread = ?2)",
            params![to, thread, ts(now)?],
        )?;
        tx.commit()?;
        let mut decoded = Vec::with_capacity(out.len());
        for (json, to_endpoint, _) in out.drain(..) {
            decoded.push(StoredMessage {
                envelope: serde_json::from_str(&json)?,
                to_endpoint,
                read: true,
            });
        }
        Ok(decoded)
    }

    /// All messages on a thread, or the most recent `limit` messages overall, oldest first.
    pub fn log(&self, thread: Option<Uuid>, limit: u32) -> Result<Vec<StoredMessage>> {
        self.query_messages(
            "SELECT envelope, to_endpoint, read_at FROM (
                SELECT seq, envelope, to_endpoint, read_at FROM messages
                WHERE (?1 IS NULL OR thread = ?1) ORDER BY seq DESC LIMIT ?2
             ) ORDER BY seq",
            params![thread.map(|t| t.to_string()), limit],
        )
    }

    fn query_messages(&self, sql: &str, args: impl rusqlite::Params) -> Result<Vec<StoredMessage>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt
            .query_map(args, message_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(json, to_endpoint, read_at)| {
                Ok(StoredMessage {
                    envelope: serde_json::from_str(&json)?,
                    to_endpoint,
                    read: read_at.is_some(),
                })
            })
            .collect()
    }
}

fn lowest_free(kind: AgentKind, project: &str, taken: &[String]) -> Result<String> {
    (1u32..)
        .map(|n| format!("{kind}.{project}.{n}"))
        .find(|n| !taken.contains(n))
        .ok_or_else(|| StoreError::Invalid("no free endpoint name".into()))
}

fn message_row(row: &Row<'_>) -> rusqlite::Result<(String, String, Option<String>)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use comos_proto::{Address, MessageKind};

    fn now() -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }

    fn reg(s: &mut Store, kind: AgentKind, project: &str) -> Endpoint {
        s.register(
            NewEndpoint {
                kind,
                project,
                session: None,
                cwd: None,
                name: None,
            },
            now(),
        )
        .expect("register")
    }

    fn ep(name: &str) -> Address {
        Address::Endpoint {
            name: name.into(),
            host: None,
        }
    }

    #[test]
    fn names_take_the_lowest_free_slot() {
        let mut s = Store::open_in_memory().expect("open");
        assert_eq!(
            reg(&mut s, AgentKind::Claude, "comos").name,
            "claude.comos.1"
        );
        assert_eq!(
            reg(&mut s, AgentKind::Claude, "comos").name,
            "claude.comos.2"
        );
        s.set_live("claude.comos.1", false, now()).expect("idle");
        assert_eq!(
            reg(&mut s, AgentKind::Claude, "comos").name,
            "claude.comos.1"
        );
        assert_eq!(
            reg(&mut s, AgentKind::Pi, "my project@x").name,
            "pi.my-project-x.1"
        );
    }

    #[test]
    fn resolve_skips_sender_and_idle_endpoints() {
        let mut s = Store::open_in_memory().expect("open");
        let a = reg(&mut s, AgentKind::Claude, "comos");
        assert!(
            s.resolve_live(AgentKind::Claude, Some("comos"), &a.name)
                .expect("q")
                .is_none()
        );
        let b = reg(&mut s, AgentKind::Claude, "comos");
        let got = s
            .resolve_live(AgentKind::Claude, Some("comos"), &a.name)
            .expect("q");
        assert_eq!(got.map(|e| e.name), Some(b.name.clone()));
        s.set_live(&b.name, false, now()).expect("idle");
        assert!(
            s.resolve_live(AgentKind::Claude, None, &a.name)
                .expect("q")
                .is_none()
        );
    }

    #[test]
    fn take_unread_marks_read_once_and_dedupes() {
        let mut s = Store::open_in_memory().expect("open");
        let ask = Envelope::new(
            ep("claude.comos.1"),
            ep("pi.comos.1"),
            MessageKind::Ask,
            "q",
        );
        assert!(s.insert(&ask, "pi.comos.1").expect("insert"));
        assert!(!s.insert(&ask, "pi.comos.1").expect("dedupe"));
        let first = s.take_unread("pi.comos.1", None, now()).expect("take");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].envelope, ask);
        assert!(
            s.take_unread("pi.comos.1", None, now())
                .expect("take")
                .is_empty()
        );
        let log = s.log(Some(ask.thread), 10).expect("log");
        assert_eq!(log.len(), 1);
        assert!(log[0].read);
    }

    #[test]
    fn take_unread_filters_by_thread() {
        let mut s = Store::open_in_memory().expect("open");
        let a = Envelope::new(ep("x.p.1"), ep("y.p.1"), MessageKind::Tell, "a");
        let b = Envelope::new(ep("x.p.1"), ep("y.p.1"), MessageKind::Tell, "b");
        s.insert(&a, "y.p.1").expect("insert");
        s.insert(&b, "y.p.1").expect("insert");
        let got = s.take_unread("y.p.1", Some(b.thread), now()).expect("take");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].envelope.body.text, "b");
        assert_eq!(s.take_unread("y.p.1", None, now()).expect("take").len(), 1);
    }

    #[test]
    fn woken_endpoints_keep_their_name_and_session() {
        let mut s = Store::open_in_memory().expect("open");
        let live = reg(&mut s, AgentKind::Codex, "comos");
        let woken = s
            .create_idle(AgentKind::Codex, "comos", "/w", Some("S1"), now())
            .expect("create");
        assert_eq!(woken.name, "codex.comos.2");
        assert!(!woken.live);
        // A plain registration after the live one leaves must not take the woken name.
        s.set_live(&live.name, false, now()).expect("idle");
        assert_eq!(reg(&mut s, AgentKind::Codex, "comos").name, "codex.comos.1");
        assert_eq!(reg(&mut s, AgentKind::Codex, "comos").name, "codex.comos.3");
        // The woken turn's MCP server claims its name and keeps the session.
        let claimed = s
            .register(
                NewEndpoint {
                    kind: AgentKind::Codex,
                    project: "comos",
                    session: None,
                    cwd: None,
                    name: Some("codex.comos.2"),
                },
                now(),
            )
            .expect("claim");
        assert_eq!(claimed.name, "codex.comos.2");
        assert_eq!(claimed.session.as_deref(), Some("S1"));
        assert!(claimed.live);
        assert_eq!(s.project_cwd("comos").expect("cwd").as_deref(), Some("/w"));
    }

    #[test]
    fn mark_all_idle_on_restart() {
        let mut s = Store::open_in_memory().expect("open");
        reg(&mut s, AgentKind::Codex, "comos");
        assert_eq!(s.mark_all_idle().expect("idle"), 1);
        assert!(!s.endpoints(None, None).expect("list")[0].live);
    }
}
