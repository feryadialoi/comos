//! ComOS wire types. See `docs/DESIGN.md` sections 4, 5, 9.5 and 10.
//!
//! This crate does no IO. The daemon, adapters and MCP server all share these types.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

/// Envelope version written by this crate.
pub const PROTOCOL_VERSION: u8 = 1;

/// The coding agents ComOS can talk to and control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    Claude,
    Codex,
    Agy,
    Opencode,
    Pi,
}

impl AgentKind {
    pub const ALL: [AgentKind; 5] = [
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Agy,
        AgentKind::Opencode,
        AgentKind::Pi,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
            AgentKind::Agy => "agy",
            AgentKind::Opencode => "opencode",
            AgentKind::Pi => "pi",
        }
    }
}

impl fmt::Display for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AgentKind {
    type Err = ProtoError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        AgentKind::ALL
            .into_iter()
            .find(|k| k.as_str() == s)
            .ok_or_else(|| ProtoError::UnknownKind(s.to_owned()))
    }
}

/// What kind of thinking a task needs. The daemon maps it to a model per agent kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    /// Design, planning, review, hard debugging. Claude: Opus.
    Deep,
    /// Normal implementation. Claude: Sonnet.
    #[default]
    Standard,
    /// Search, summarize, format, run tests and report. Claude: Haiku.
    Fast,
}

/// Model choice carried by a call: an explicit model wins over the tier.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelChoice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<Tier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Where a message goes. Parsed from the forms in DESIGN.md section 4.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Address {
    /// `claude.comos.1` or `claude.comos.1@vps`: one exact session.
    Endpoint { name: String, host: Option<String> },
    /// `codex@comos` or `pi`: any live session of that kind, else wake one.
    /// `pi@comos@vps` or `pi@@vps`: the same on the paired host `vps`.
    Kind {
        kind: AgentKind,
        project: Option<String>,
        host: Option<String>,
    },
    /// `reviewer`: a user-defined alias, resolved by the daemon.
    Alias(String),
}

impl FromStr for Address {
    type Err = ProtoError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if s.is_empty() {
            return Err(ProtoError::BadAddress(s.to_owned()));
        }
        let bad = || ProtoError::BadAddress(s.to_owned());
        let parts: Vec<&str> = s.split('@').collect();
        let (left, right, host) = match parts.as_slice() {
            [l] => (*l, None, None),
            [l, r] if !l.is_empty() && !r.is_empty() => (*l, Some(*r), None),
            // Only a kind takes three parts; the project may be empty: `pi@@vps`.
            [l, p, h] if !l.is_empty() && !h.is_empty() && !l.contains('.') => {
                (*l, (!p.is_empty()).then_some(*p), Some(*h))
            }
            _ => return Err(bad()),
        };
        if left.contains('.') {
            return Ok(Address::Endpoint {
                name: left.to_owned(),
                host: right.map(str::to_owned),
            });
        }
        match left.parse::<AgentKind>() {
            Ok(kind) => Ok(Address::Kind {
                kind,
                project: right.map(str::to_owned),
                host: host.map(str::to_owned),
            }),
            Err(_) if right.is_none() && host.is_none() => Ok(Address::Alias(left.to_owned())),
            Err(_) => Err(bad()),
        }
    }
}

impl Address {
    /// The paired host this address names, if any.
    pub fn host(&self) -> Option<&str> {
        match self {
            Address::Endpoint { host, .. } | Address::Kind { host, .. } => host.as_deref(),
            Address::Alias(_) => None,
        }
    }

    /// The same address with its host replaced (`None` makes it local).
    pub fn with_host(&self, h: Option<&str>) -> Address {
        let h = h.map(str::to_owned);
        match self.clone() {
            Address::Endpoint { name, .. } => Address::Endpoint { name, host: h },
            Address::Kind { kind, project, .. } => Address::Kind {
                kind,
                project,
                host: h,
            },
            a @ Address::Alias(_) => a,
        }
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Address::Endpoint { name, host: None } => f.write_str(name),
            Address::Endpoint {
                name,
                host: Some(h),
            } => write!(f, "{name}@{h}"),
            Address::Kind {
                kind,
                project,
                host,
            } => {
                write!(f, "{kind}")?;
                match (project, host) {
                    (None, None) => Ok(()),
                    (Some(p), None) => write!(f, "@{p}"),
                    (p, Some(h)) => write!(f, "@{}@{h}", p.as_deref().unwrap_or("")),
                }
            }
            Address::Alias(a) => f.write_str(a),
        }
    }
}

impl Serialize for Address {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Address {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageKind {
    Tell,
    Ask,
    Reply,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub path: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Body {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
}

/// One message, local or remote. DESIGN.md section 5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub v: u8,
    pub id: Uuid,
    pub thread: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<Uuid>,
    pub from: Address,
    pub to: Address,
    pub kind: MessageKind,
    pub hops: u8,
    pub ttl_s: u32,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(default, skip_serializing_if = "is_default_model")]
    pub model: ModelChoice,
    pub body: Body,
}

fn is_default_model(m: &ModelChoice) -> bool {
    m.tier.is_none() && m.model.is_none()
}

impl Envelope {
    /// Start a new thread: the first message's id is the thread id.
    pub fn new(from: Address, to: Address, kind: MessageKind, text: impl Into<String>) -> Self {
        let id = Uuid::now_v7();
        Envelope {
            v: PROTOCOL_VERSION,
            id,
            thread: id,
            reply_to: None,
            from,
            to,
            kind,
            hops: 0,
            ttl_s: Limits::default().ttl_s,
            created_at: OffsetDateTime::now_utc(),
            model: ModelChoice::default(),
            body: Body {
                text: text.into(),
                attachments: Vec::new(),
            },
        }
    }

    /// A reply on the same thread, addressed back to the sender, one hop further.
    pub fn reply(&self, from: Address, text: impl Into<String>) -> Self {
        Envelope {
            v: PROTOCOL_VERSION,
            id: Uuid::now_v7(),
            thread: self.thread,
            reply_to: Some(self.id),
            from,
            to: self.from.clone(),
            kind: MessageKind::Reply,
            hops: self.hops.saturating_add(1),
            ttl_s: self.ttl_s,
            created_at: OffsetDateTime::now_utc(),
            model: ModelChoice::default(),
            body: Body {
                text: text.into(),
                attachments: Vec::new(),
            },
        }
    }

    pub fn is_expired(&self, now: OffsetDateTime) -> bool {
        now - self.created_at > time::Duration::seconds(i64::from(self.ttl_s))
    }
}

/// Hard limits from DESIGN.md section 10, enforced by the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    pub max_hops: u8,
    pub max_wakes_per_thread: u16,
    pub max_concurrent_wakes: u16,
    pub wake_wall_s: u32,
    pub ttl_s: u32,
    /// How deep workers may supervise workers: 1 is a worker whose supervisor is not one.
    pub max_depth: u16,
    /// Live workers one supervisor may have.
    pub max_workers_per_supervisor: u16,
    /// Live workers on this machine.
    pub max_workers: u16,
    /// Tokens the workers under one root supervisor may use before it gets no more spawns or
    /// dispatches. `None` is no budget.
    pub subtree_token_budget: Option<u64>,
    /// What the budget is of: a day's tokens, or all a root supervisor ever used.
    pub budget_window: BudgetWindow,
}

/// The time `subtree_token_budget` covers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BudgetWindow {
    /// The turns that ended since local midnight: the budget is per day.
    #[default]
    Day,
    /// Every turn the store holds: the usage never resets.
    Total,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_hops: 6,
            max_wakes_per_thread: 10,
            max_concurrent_wakes: 2,
            wake_wall_s: 15 * 60,
            ttl_s: 60 * 60,
            max_depth: 3,
            max_workers_per_supervisor: 6,
            max_workers: 10,
            subtree_token_budget: None,
            budget_window: BudgetWindow::Day,
        }
    }
}

impl Limits {
    pub fn check_hops(&self, env: &Envelope) -> Result<(), ProtoError> {
        if env.hops > self.max_hops {
            return Err(ProtoError::HopLimit {
                hops: env.hops,
                max: self.max_hops,
            });
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProtoError {
    #[error("unknown agent kind: {0}")]
    UnknownKind(String),
    #[error("bad address: {0:?}")]
    BadAddress(String),
    #[error("hop limit: {hops} > {max}")]
    HopLimit { hops: u8, max: u8 },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> Address {
        s.parse().expect("valid address")
    }

    #[test]
    fn parses_every_address_form() {
        assert_eq!(
            addr("claude.comos.1"),
            Address::Endpoint {
                name: "claude.comos.1".into(),
                host: None
            }
        );
        assert_eq!(
            addr("opencode.x.2@vps"),
            Address::Endpoint {
                name: "opencode.x.2".into(),
                host: Some("vps".into())
            }
        );
        assert_eq!(
            addr("codex@comos"),
            Address::Kind {
                kind: AgentKind::Codex,
                project: Some("comos".into()),
                host: None
            }
        );
        assert_eq!(
            addr("pi"),
            Address::Kind {
                kind: AgentKind::Pi,
                project: None,
                host: None
            }
        );
        assert_eq!(
            addr("pi@@vps"),
            Address::Kind {
                kind: AgentKind::Pi,
                project: None,
                host: Some("vps".into())
            }
        );
        assert_eq!(addr("pi@comos@vps").host(), Some("vps"));
        assert_eq!(addr("reviewer"), Address::Alias("reviewer".into()));
    }

    #[test]
    fn rejects_bad_addresses() {
        for bad in [
            "",
            "@x",
            "pi@",
            "a@b@c",
            "reviewer@comos",
            "pi@x@",
            "a.b@c@d",
            "pi@a@b@c",
        ] {
            assert!(bad.parse::<Address>().is_err(), "{bad:?} should fail");
        }
    }

    #[test]
    fn address_display_round_trips() {
        for s in [
            "claude.comos.1",
            "opencode.x.2@vps",
            "codex@comos",
            "pi",
            "pi@@vps",
            "pi@comos@vps",
            "reviewer",
        ] {
            assert_eq!(addr(s).to_string(), s);
        }
    }

    #[test]
    fn envelope_json_round_trips() {
        let mut env = Envelope::new(
            addr("claude.comos.1"),
            addr("codex@comos"),
            MessageKind::Ask,
            "review",
        );
        env.model.tier = Some(Tier::Fast);
        let json = serde_json::to_string(&env).expect("serialize");
        assert!(json.contains(r#""to":"codex@comos""#), "{json}");
        assert!(json.contains(r#""tier":"fast""#), "{json}");
        let back: Envelope = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, env);
    }

    #[test]
    fn reply_stays_on_thread_and_counts_a_hop() {
        let ask = Envelope::new(addr("claude.comos.1"), addr("pi"), MessageKind::Ask, "q");
        let rep = ask.reply(addr("pi.comos.1"), "a");
        assert_eq!(rep.thread, ask.thread);
        assert_eq!(rep.reply_to, Some(ask.id));
        assert_eq!(rep.to, ask.from);
        assert_eq!(rep.hops, 1);
        assert_eq!(rep.kind, MessageKind::Reply);
    }

    #[test]
    fn hop_limit_rejects_runaway_threads() {
        let limits = Limits::default();
        let mut env = Envelope::new(addr("pi"), addr("claude"), MessageKind::Ask, "q");
        env.hops = limits.max_hops;
        assert!(limits.check_hops(&env).is_ok());
        env.hops += 1;
        assert_eq!(
            limits.check_hops(&env),
            Err(ProtoError::HopLimit { hops: 7, max: 6 })
        );
    }

    #[test]
    fn expiry_uses_ttl() {
        let env = Envelope::new(addr("pi"), addr("claude"), MessageKind::Tell, "x");
        assert!(!env.is_expired(env.created_at));
        let later = env.created_at + time::Duration::seconds(i64::from(env.ttl_s) + 1);
        assert!(env.is_expired(later));
    }
}
