//! Live nudges, DESIGN.md section 8: an agent's hooks call `nudge` at turn boundaries so a live
//! session sees its mail without polling.
//!
//! A hook names no endpoint. It sends its process ancestry, and the endpoint whose `comos mcp`
//! shares the nearest ancestor (the agent process) is the one it belongs to.
//!
//! Events:
//! - `busy`: a turn is starting (the user submitted a prompt). Disarms any `idle` watch, so a
//!   reply the turn waits for with `comos_wait` is not taken from under it, and returns the
//!   unread mail for the hook to add to the turn.
//! - `stop`: the turn is ending. Returns the unread mail now, for a hook that can keep the turn
//!   going (codex, agy).
//! - `idle`: the session is idle. Blocks until mail arrives, then returns it, for a hook that can
//!   start a turn by itself (Claude's `asyncRewake`, pi and opencode extensions). One watch per
//!   endpoint: a newer `idle` or a `busy` ends the older watch with `superseded`.
//!
//! - `active`: a model call is starting (agy's PreInvocation). Marks the session busy and
//!   takes no mail, as it fires on every call within a turn.
//!
//! Every event that returns mail marks it read: the hook puts it in front of the agent.
//!
//! Pane nudges: an agent whose hooks cannot start a turn by themselves (agy runs its hooks
//! synchronously) would leave an ask unread while idle. When its `comos mcp` registered from a
//! Rex pane or a tmux pane, an ask to it while it is idle types one line into that pane, once
//! per idle period.

use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use tokio::sync::oneshot;

use super::*;
use crate::lineage;

/// Longest body of a nudged message or a supervisor mail, in characters (DESIGN.md 16.8).
pub(super) const BODY_MAX: usize = 2000;

/// `text` as it is, or cut so that what is kept and the note after it fit in `max`
/// characters. The note says how much is missing and where the whole text is.
pub(super) fn capped(text: &str, max: usize, pointer: &str) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_owned();
    }
    let note = |more: usize| format!("\n(cut, {more} more characters: {pointer})");
    // Room for the longest note this text can get.
    let keep = max.saturating_sub(note(total).chars().count());
    let kept: String = text.chars().take(keep).collect();
    format!("{kept}{}", note(total - keep))
}

/// Longest an `idle` watch blocks; a hook re-arms it at the next turn end.
pub const MAX_IDLE_S: u64 = 24 * 60 * 60;

#[derive(Default)]
pub(super) struct NudgeState {
    /// Live endpoint -> (registration order, its `comos mcp` ancestry).
    lineage: Mutex<HashMap<String, (u64, Vec<u32>)>>,
    order: AtomicU64,
    /// Endpoint -> the armed `idle` watch (its token, and dropping the sender ends it).
    armed: Mutex<HashMap<String, (u64, oneshot::Sender<()>)>>,
    /// Endpoint -> messages a nudge handed over cut. `comos_inbox` and `comos_wait` return
    /// them whole, once.
    kept: Mutex<HashMap<String, Vec<comos_store::StoredMessage>>>,
    /// Endpoint -> the terminal pane its agent runs in, for agents with no wake of their own.
    panes: Mutex<HashMap<String, Pane>>,
    /// Endpoints in a turn now (between a busy or active event and the stop that ends it).
    busy: Mutex<HashSet<String>>,
    /// Endpoints already nudged in this idle period.
    poked: Mutex<HashSet<String>>,
}

/// The terminal pane an agent runs in, read from its `comos mcp`'s environment.
#[derive(Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Pane {
    /// `REX_BLOCK`, with `REX_SERVER` when set.
    pub rex_block: Option<String>,
    pub rex_server: Option<String>,
    /// `TMUX_PANE`, with the server socket from `TMUX`.
    pub tmux_pane: Option<String>,
    pub tmux_socket: Option<String>,
}

/// The line typed into an idle agent's pane when an ask arrives.
pub(super) const POKE_TEXT: &str =
    "You have a ComOS message. Call comos_inbox and answer it with comos_reply.";

/// One program run to type into a pane.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct PaneCmd {
    prog: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
}

impl Pane {
    /// The commands that type `text` and Enter into the pane, or none when it is not known.
    pub(super) fn commands(&self, text: &str) -> Vec<PaneCmd> {
        let s = |v: &str| v.to_owned();
        if let Some(b) = &self.rex_block {
            let env = self
                .rex_server
                .iter()
                .map(|v| (s("REX_SERVER"), v.clone()))
                .collect::<Vec<_>>();
            // Text and Enter in one write: the agent sees a submitted line, not a draft.
            return vec![PaneCmd {
                prog: s("rex"),
                args: vec![s("send"), s("-b"), b.clone(), format!("{text}\r")],
                env,
            }];
        }
        if let Some(p) = &self.tmux_pane {
            let mut base = Vec::new();
            if let Some(sock) = &self.tmux_socket {
                base.extend([s("-S"), sock.clone()]);
            }
            let mut typed = base.clone();
            typed.extend([s("send-keys"), s("-t"), p.clone(), s("-l"), s(text)]);
            let mut enter = base;
            enter.extend([s("send-keys"), s("-t"), p.clone(), s("Enter")]);
            let cmd = |args| PaneCmd {
                prog: s("tmux"),
                args,
                env: Vec::new(),
            };
            return vec![cmd(typed), cmd(enter)];
        }
        Vec::new()
    }
}

/// Agents whose hooks cannot start a turn while the session is idle, so an ask needs a pane
/// nudge. Claude (`asyncRewake`), pi and opencode (their extensions) wake themselves.
pub(super) fn needs_pane_nudge(kind: AgentKind) -> bool {
    matches!(kind, AgentKind::Agy)
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub(super) enum NudgeEvent {
    Busy,
    Stop,
    Idle,
    Active,
}

#[derive(Deserialize)]
pub(super) struct NudgeParams {
    /// The hook's ancestry, nearest first (crate::lineage::ancestry).
    pids: Vec<u32>,
    event: NudgeEvent,
    timeout_s: Option<u64>,
    /// The model this session is currently running, if the hook could read it.
    model: Option<String>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl NudgeState {
    pub(super) fn registered(&self, name: &str, pids: Vec<u32>, pane: Option<Pane>) {
        if let Some(pane) = pane.filter(|p| !p.commands("").is_empty()) {
            lock(&self.panes).insert(name.to_owned(), pane);
        }
        if pids.is_empty() {
            return;
        }
        let n = self.order.fetch_add(1, Ordering::Relaxed);
        lock(&self.lineage).insert(name.to_owned(), (n, pids));
    }

    /// The endpoint went away: forget it and end its watch.
    pub(super) fn disconnected(&self, name: &str) {
        lock(&self.lineage).remove(name);
        lock(&self.armed).remove(name);
        lock(&self.panes).remove(name);
        lock(&self.busy).remove(name);
        lock(&self.poked).remove(name);
    }

    /// A hook event: a turn starts or goes on (busy, active) or ends with nothing to keep it
    /// going (stop without mail). Either way the next idle period may be nudged again.
    fn turn(&self, name: &str, busy: bool) {
        lock(&self.poked).remove(name);
        if busy {
            lock(&self.busy).insert(name.to_owned());
        } else {
            lock(&self.busy).remove(name);
        }
    }

    /// The pane to nudge for `name` now: it has one, it is idle, and it was not nudged yet in
    /// this idle period. Taking it marks the period nudged.
    pub(super) fn take_poke(&self, name: &str) -> Option<Pane> {
        let pane = lock(&self.panes).get(name).cloned()?;
        if lock(&self.busy).contains(name) || !lock(&self.poked).insert(name.to_owned()) {
            return None;
        }
        Some(pane)
    }

    /// The messages a nudge cut for `name` (on `thread`, if given), whole, taken once.
    pub(super) fn take_kept(
        &self,
        name: &str,
        thread: Option<Uuid>,
    ) -> Vec<comos_store::StoredMessage> {
        let mut kept = lock(&self.kept);
        let Some(list) = kept.get_mut(name) else {
            return Vec::new();
        };
        let (out, rest) = std::mem::take(list)
            .into_iter()
            .partition(|m| thread.is_none_or(|t| m.envelope.thread == t));
        if Vec::is_empty(&rest) {
            kept.remove(name);
        } else {
            *list = rest;
        }
        out
    }

    fn endpoint_for(&self, pids: &[u32]) -> Option<String> {
        let map = lock(&self.lineage);
        let mut eps: Vec<_> = map.iter().collect();
        eps.sort_by_key(|(_, (n, _))| *n);
        lineage::nearest(
            pids,
            eps.iter()
                .map(|(name, (_, c))| (name.as_str(), c.as_slice())),
        )
        .map(str::to_owned)
    }
}

impl Daemon {
    pub(super) async fn nudge(self: &Arc<Self>, p: NudgeParams) -> RpcResult {
        let Some(name) = self.nudges.endpoint_for(&p.pids) else {
            return Err(RpcError::app(
                "no_endpoint",
                "no live comos mcp shares this hook's agent process",
            ));
        };
        if let Some(model) = p.model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
            self.store()
                .set_endpoint_model(&name, model)
                .map_err(store_err)?;
        }
        if p.event == NudgeEvent::Active {
            self.nudges.turn(&name, true);
            return Ok(json!({ "endpoint": name, "messages": [] }));
        }
        let token = self.nudges.order.fetch_add(1, Ordering::Relaxed);
        // Any event ends the previous watch; only `idle` arms a new one.
        let cancelled = if p.event == NudgeEvent::Idle {
            let (tx, rx) = oneshot::channel();
            lock(&self.nudges.armed).insert(name.clone(), (token, tx));
            Some(rx)
        } else {
            lock(&self.nudges.armed).remove(&name);
            None
        };
        let Some(mut cancelled) = cancelled else {
            let msgs = self.take_mail(&name)?;
            // A stop that hands over mail keeps the turn going.
            self.nudges
                .turn(&name, p.event == NudgeEvent::Busy || !msgs.is_empty());
            return Ok(json!({ "endpoint": name, "messages": msgs }));
        };

        let timeout = p.timeout_s.unwrap_or(MAX_IDLE_S).min(MAX_IDLE_S);
        let deadline = Instant::now() + Duration::from_secs(timeout);
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            // A newer event took over: leave the mail to it.
            if !matches!(
                cancelled.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ) {
                return Ok(json!({ "endpoint": name, "messages": [], "superseded": true }));
            }
            let msgs = self.take_mail(&name)?;
            if !msgs.is_empty() {
                let mut armed = lock(&self.nudges.armed);
                if armed.get(&name).is_some_and(|(t, _)| *t == token) {
                    armed.remove(&name);
                }
                return Ok(json!({ "endpoint": name, "messages": msgs }));
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = &mut cancelled => {
                    return Ok(json!({ "endpoint": name, "messages": [], "superseded": true }));
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let mut armed = lock(&self.nudges.armed);
                    if armed.get(&name).is_some_and(|(t, _)| *t == token) {
                        armed.remove(&name);
                    }
                    return Ok(json!({ "endpoint": name, "messages": [] }));
                }
            }
        }
    }

    /// The unread mail for a hook to put in front of the agent. A body over [`BODY_MAX`]
    /// characters is cut there, and the whole message kept for `comos_inbox`.
    fn take_mail(
        self: &Arc<Self>,
        name: &str,
    ) -> Result<Vec<comos_store::StoredMessage>, RpcError> {
        let mut msgs = self
            .store()
            .take_unread(name, None, OffsetDateTime::now_utc())
            .map_err(store_err)?;
        self.took(&msgs);
        for m in &mut msgs {
            let cut = capped(&m.envelope.body.text, BODY_MAX, "comos_inbox");
            if cut != m.envelope.body.text {
                lock(&self.nudges.kept)
                    .entry(name.to_owned())
                    .or_default()
                    .push(m.clone());
                m.envelope.body.text = cut;
            }
        }
        Ok(msgs)
    }
}

impl Daemon {
    /// An ask reached `name`'s inbox: when its agent cannot wake itself and sits idle in a
    /// known pane, type the nudge line there. Best effort: a failure leaves the ask unread, as
    /// it would be without the pane.
    pub(super) fn poke_pane(&self, name: &str) {
        let kind = match self.store().endpoint(name) {
            Ok(Some(ep)) if ep.live => ep.kind,
            _ => return,
        };
        if !needs_pane_nudge(kind) {
            return;
        }
        let Some(pane) = self.nudges.take_poke(name) else {
            return;
        };
        let name = name.to_owned();
        tokio::spawn(async move {
            for PaneCmd { prog, args, env } in pane.commands(POKE_TEXT) {
                let out = tokio::process::Command::new(&prog)
                    .args(&args)
                    .envs(env)
                    .stdin(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .output();
                match tokio::time::timeout(Duration::from_secs(10), out).await {
                    Ok(Ok(o)) if o.status.success() => {}
                    Ok(Ok(o)) => {
                        eprintln!(
                            "comosd: nudging {name}'s pane: {prog} exited {}: {}",
                            o.status,
                            String::from_utf8_lossy(&o.stderr).trim()
                        );
                        return;
                    }
                    Ok(Err(e)) => {
                        eprintln!("comosd: nudging {name}'s pane: cannot run {prog}: {e}");
                        return;
                    }
                    Err(_) => {
                        eprintln!("comosd: nudging {name}'s pane: {prog} timed out");
                        return;
                    }
                }
            }
            eprintln!("comosd: nudged {name}'s pane");
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tmux_pane_gets_the_text_literally_then_enter_on_its_own_server() {
        let pane = Pane {
            tmux_pane: Some("%3".into()),
            tmux_socket: Some("/tmp/tmux-501/default".into()),
            ..Pane::default()
        };
        let cmds = pane.commands("hi; rm -rf x");
        let args: Vec<_> = cmds
            .iter()
            .map(|c| (c.prog.as_str(), c.args.join(" ")))
            .collect();
        assert_eq!(
            args,
            [
                (
                    "tmux",
                    "-S /tmp/tmux-501/default send-keys -t %3 -l hi; rm -rf x".to_owned()
                ),
                (
                    "tmux",
                    "-S /tmp/tmux-501/default send-keys -t %3 Enter".to_owned()
                ),
            ]
        );
        assert!(Pane::default().commands("x").is_empty());
        assert!(needs_pane_nudge(AgentKind::Agy));
        assert!(!needs_pane_nudge(AgentKind::Claude));
    }

    #[test]
    fn a_short_text_is_left_alone_and_a_long_one_fits_the_cap_with_its_note() {
        assert_eq!(capped("short", 2000, "comos_inbox"), "short");
        let exact = "é".repeat(2000);
        assert_eq!(capped(&exact, 2000, "comos_inbox"), exact);

        let long = "é".repeat(5000);
        let cut = capped(&long, 2000, "comos_inbox");
        assert!(cut.chars().count() <= 2000, "{}", cut.chars().count());
        let (kept, note) = cut.split_once('\n').expect("note on its own line");
        let more = 5000 - kept.chars().count();
        assert_eq!(note, format!("(cut, {more} more characters: comos_inbox)"));
        assert!(long.starts_with(kept));
        // Nearly all of the cap is the text itself.
        assert!(kept.chars().count() > 1900, "{}", kept.chars().count());
    }
}
