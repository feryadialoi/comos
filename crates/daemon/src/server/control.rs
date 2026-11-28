//! Control plane, DESIGN.md section 9: persistent workers a supervisor spawns, dispatches tasks
//! to, watches, steers, approves for, cancels and kills.
//!
//! Lock order: `workers` is never held while taking `store`, and the reverse; each step takes
//! one, copies what it needs, and releases it.

use std::collections::VecDeque;

use comos_workers::{Command, Event, Mcp, Outcome, Spec};
use serde::Serialize;
use tokio::sync::{mpsc, oneshot};

use super::*;

pub(super) struct WorkerSlot {
    info: WorkerInfo,
    commands: mpsc::UnboundedSender<Command>,
    kill: Option<oneshot::Sender<()>>,
    ready: bool,
    queue: VecDeque<Uuid>,
    /// Wall-clock budget per queued or running task.
    walls: HashMap<Uuid, u64>,
    /// Public approval id -> (the driver's request id, task).
    approvals: HashMap<String, (String, Uuid)>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct WorkerInfo {
    name: String,
    kind: AgentKind,
    project: String,
    cwd: String,
    model: Option<String>,
    effort: Option<String>,
    worktree: Option<String>,
    branch: Option<String>,
    supervisor: String,
    /// starting, idle, busy, awaiting_approval, exited
    state: &'static str,
    current_task: Option<Uuid>,
    queued: usize,
    session: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    started_at: OffsetDateTime,
}

/// The caller acting through the CLI, outside any agent session.
const HUMAN: &str = "human";

/// Seconds to wait for a CLI to honor `Command::Cancel` before failing the task and killing the worker.
const CANCEL_ESCALATE_S: u64 = 30;

#[derive(Deserialize)]
pub(super) struct SpawnParams {
    #[serde(rename = "as")]
    caller: String,
    kind: AgentKind,
    cwd: Option<String>,
    tier: Option<Tier>,
    model: Option<String>,
    #[serde(default)]
    worktree: bool,
}

#[derive(Deserialize)]
pub(super) struct DispatchParams {
    #[serde(rename = "as")]
    caller: String,
    worker: String,
    prompt: String,
    approvals: Option<String>,
    wall_s: Option<u64>,
}

#[derive(Deserialize)]
pub(super) struct StatusParams {
    worker: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct TasksParams {
    limit: Option<u32>,
}

#[derive(Deserialize)]
pub(super) struct WatchParams {
    task: Uuid,
    #[serde(default)]
    since: i64,
    #[serde(default)]
    timeout_s: u64,
}

#[derive(Deserialize)]
pub(super) struct SteerParams {
    #[serde(rename = "as")]
    caller: String,
    task: Uuid,
    text: String,
}

#[derive(Deserialize)]
pub(super) struct ApproveParams {
    #[serde(rename = "as")]
    caller: String,
    request_id: String,
    allow: bool,
    note: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct TaskParams {
    #[serde(rename = "as")]
    caller: String,
    task: Uuid,
}

#[derive(Deserialize)]
pub(super) struct KillParams {
    #[serde(rename = "as")]
    caller: String,
    worker: String,
}

fn outcome_state(o: Outcome) -> &'static str {
    match o {
        Outcome::Done => "done",
        Outcome::Cancelled => "cancelled",
        Outcome::Failed => "failed",
    }
}

fn create_worktree(cwd: &str, worker: &str) -> Result<(String, String), RpcError> {
    let root = std::process::Command::new("git")
        .args(["-C", cwd, "rev-parse", "--show-toplevel"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .map_err(|e| RpcError::app("worktree_failed", format!("cannot run git: {e}")))?;
    if !root.status.success() {
        let stderr = String::from_utf8_lossy(&root.stderr).trim().to_owned();
        let message = if stderr.is_empty() {
            format!("git rev-parse failed with status {}", root.status)
        } else {
            stderr
        };
        return Err(RpcError::app(
            "worktree_failed",
            format!("cwd {cwd} is not in a git repository: {message}"),
        ));
    }
    let root = String::from_utf8_lossy(&root.stdout).trim().to_owned();
    let path = std::path::Path::new(&root)
        .join(".comos")
        .join("worktrees")
        .join(worker);
    let parent = path.parent().ok_or_else(|| {
        RpcError::app("worktree_failed", "worktree path has no parent directory")
    })?;
    std::fs::create_dir_all(parent).map_err(|e| {
        RpcError::app(
            "worktree_failed",
            format!("cannot create worktree parent: {e}"),
        )
    })?;
    let branch = format!("comos/{worker}");
    let output = std::process::Command::new("git")
        .args(["-C", &root, "worktree", "add"])
        .arg(&path)
        .args(["-b", &branch])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .map_err(|e| {
            RpcError::app(
                "worktree_failed",
                format!("cannot run git worktree add: {e}"),
            )
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let message = if stderr.is_empty() {
            format!("git worktree add failed with status {}", output.status)
        } else {
            stderr
        };
        return Err(RpcError::app("worktree_failed", message));
    }
    Ok((path.display().to_string(), branch))
}

impl Daemon {
    fn workers(&self) -> MutexGuard<'_, HashMap<String, WorkerSlot>> {
        self.workers.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn event(&self, task: Option<Uuid>, worker: &str, kind: &str, data: Value) {
        if let Err(e) = self
            .store()
            .add_event(task, worker, kind, &data, OffsetDateTime::now_utc())
        {
            eprintln!("comosd: could not record {kind} for {worker}: {e}");
        }
        self.notify.notify_waiters();
    }

    /// The live endpoint making the call, or `None` for the human at the CLI.
    fn actor(&self, caller: &str) -> Result<Option<comos_store::Endpoint>, RpcError> {
        if caller == HUMAN {
            return Ok(None);
        }
        let store = self.store();
        self.check_caller(&store, caller)?;
        store.endpoint(caller).map_err(store_err)
    }

    fn check_supervisor(supervisor: &str, caller: &str, worker: &str) -> Result<(), RpcError> {
        if caller == supervisor || caller == HUMAN {
            Ok(())
        } else {
            Err(RpcError::app(
                "not_supervisor",
                format!("{worker} is supervised by {supervisor}"),
            ))
        }
    }

    fn task_row(&self, id: Uuid) -> Result<comos_store::Task, RpcError> {
        self.store()
            .task(id)
            .map_err(store_err)?
            .ok_or_else(|| RpcError::app("unknown_task", format!("no task {id}")))
    }

    pub(super) fn spawn_worker(self: &Arc<Self>, p: SpawnParams) -> RpcResult {
        let me = self.actor(&p.caller)?;
        let cwd = p
            .cwd
            .clone()
            .or_else(|| me.as_ref().and_then(|e| e.cwd.clone()))
            .ok_or_else(|| RpcError::invalid_params("cwd is required"))?;
        if !std::path::Path::new(&cwd).is_dir() {
            return Err(RpcError::invalid_params(format!(
                "{cwd} is not a directory"
            )));
        }
        let project = comos_store::clean_project(
            std::path::Path::new(&cwd)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .as_deref()
                .unwrap_or("default"),
        );
        let model = self.cfg.model_for(
            p.kind,
            &ModelChoice {
                tier: p.tier,
                model: p.model.clone(),
            },
        );
        let name = {
            let workers = self.workers();
            (1u32..)
                .map(|n| format!("{}.{}.w{}", p.kind, project, n))
                .find(|n| workers.get(n).is_none_or(|w| w.info.state == "exited"))
                .unwrap_or_default()
        };
        let now = OffsetDateTime::now_utc();
        let (worker_cwd, worktree, branch) = if p.worktree {
            let (path, branch) = create_worktree(&cwd, &name)?;
            (path.clone(), Some(path), Some(branch))
        } else {
            (cwd, None, None)
        };
        let row = comos_store::Worker {
            name,
            kind: p.kind,
            project,
            cwd: worker_cwd,
            model: model.model.clone(),
            effort: model.effort.clone(),
            supervisor: p.caller,
            session: None,
            worktree,
            branch,
            exited: false,
            started_at: now,
        };
        self.store().insert_worker(&row).map_err(store_err)?;
        let info = match self.launch_worker(&row, None) {
            Ok(info) => info,
            Err(e) => {
                let _ = self.store().delete_worker(&row.name);
                return Err(e);
            }
        };
        to_value(info)
    }

    pub(super) fn restore_workers(self: &Arc<Self>, rows: Vec<comos_store::Worker>) {
        for row in rows {
            if row.exited {
                continue;
            }
            match self.launch_worker(&row, row.session.clone()) {
                Ok(_) => self.resumed_notice(&row),
                Err(e) => eprintln!("comosd: could not restore worker {}: {e:?}", row.name),
            }
        }
    }

    fn resumed_notice(self: &Arc<Self>, row: &comos_store::Worker) {
        if row.supervisor == HUMAN {
            return;
        }
        let env = Envelope::new(
            Address::Endpoint {
                name: row.name.clone(),
                host: None,
            },
            Address::Endpoint {
                name: row.supervisor.clone(),
                host: None,
            },
            MessageKind::Tell,
            format!("Worker {} resumed after daemon restart", row.name),
        );
        if let Err(e) = self.deliver_local(&env, None) {
            eprintln!(
                "comosd: could not notify {} that {} resumed: {e}",
                row.supervisor, row.name
            );
        }
    }

    pub(super) fn restore_queued(self: &Arc<Self>, tasks: Vec<comos_store::Task>) {
        let mut names = std::collections::HashSet::new();
        let mut workers = self.workers();
        for task in tasks {
            if let Some(w) = workers.get_mut(&task.worker) {
                names.insert(task.worker.clone());
                w.queue.push_back(task.id);
                w.info.queued = w.queue.len();
            }
        }
        drop(workers);
        for name in names {
            self.clone().start_next(&name);
        }
    }

    fn launch_worker(
        self: &Arc<Self>,
        row: &comos_store::Worker,
        resume: Option<String>,
    ) -> Result<WorkerInfo, RpcError> {
        // agy and opencode take MCP servers per ACP session; pi needs comos in its own config.
        let attach = self.cfg.wake.attach_mcp
            && (row.kind != AgentKind::Pi || self.cfg.wake.registered.contains(&AgentKind::Pi));
        let spec = Spec {
            kind: row.kind,
            program: self.cfg.program(row.kind),
            cwd: row.cwd.clone().into(),
            model: row.model.clone(),
            effort: row.effort.clone(),
            resume,
            mcp: attach.then(|| Mcp {
                exe: self.exe.clone(),
                env: vec![
                    ("COMOS_HOME".into(), self.home.display().to_string()),
                    ("COMOS_ENDPOINT".into(), row.name.clone()),
                    ("COMOS_HOPS".into(), "1".into()),
                ],
            }),
        };
        let handle = comos_workers::spawn(&spec).map_err(|e| {
            RpcError::app(
                "spawn_failed",
                format!("cannot start {}: {e}", spec.program),
            )
        })?;
        let info = WorkerInfo {
            name: row.name.clone(),
            kind: row.kind,
            project: row.project.clone(),
            cwd: row.cwd.clone(),
            model: row.model.clone(),
            effort: row.effort.clone(),
            worktree: row.worktree.clone(),
            branch: row.branch.clone(),
            supervisor: row.supervisor.clone(),
            state: "starting",
            current_task: None,
            queued: 0,
            session: row.session.clone(),
            started_at: row.started_at,
        };
        self.workers().insert(
            row.name.clone(),
            WorkerSlot {
                info: info.clone(),
                commands: handle.commands,
                kill: Some(handle.kill),
                ready: false,
                queue: VecDeque::new(),
                walls: HashMap::new(),
                approvals: HashMap::new(),
            },
        );
        eprintln!("comosd: spawned worker {} for {}", row.name, row.supervisor);
        self.event(None, &row.name, "spawned", to_value(&info)?);
        let d = self.clone();
        let mut events = handle.events;
        let worker = row.name.clone();
        tokio::spawn(async move {
            while let Some(ev) = events.recv().await {
                d.clone().on_worker_event(&worker, ev);
            }
        });
        Ok(info)
    }

    fn on_worker_event(self: Arc<Self>, name: &str, ev: Event) {
        let current = self.workers().get(name).and_then(|w| w.info.current_task);
        match ev {
            Event::Ready { session } => {
                if let Some(w) = self.workers().get_mut(name) {
                    w.ready = true;
                    if session.is_some() {
                        w.info.session = session.clone();
                    }
                    if w.info.state == "starting" {
                        w.info.state = "idle";
                    }
                }
                let _ = self.store().worker_session(name, session.as_deref());
                self.event(None, name, "ready", json!({ "session": session }));
                self.start_next(name);
            }
            Event::Tool { name: tool, detail } => {
                self.event(
                    current,
                    name,
                    "tool",
                    json!({ "name": tool, "detail": detail }),
                );
            }
            Event::ApprovalNeeded {
                request,
                tool,
                detail,
            } => {
                let Some(task) = current else {
                    eprintln!("comosd: {name} asked approval outside a task");
                    return;
                };
                let public = Uuid::now_v7().to_string();
                if let Some(w) = self.workers().get_mut(name) {
                    w.approvals.insert(public.clone(), (request, task));
                    w.info.state = "awaiting_approval";
                }
                let approvals = self
                    .store()
                    .task(task)
                    .ok()
                    .flatten()
                    .map(|t| t.approvals)
                    .unwrap_or_default();
                let _ = self.store().set_task_state(
                    task,
                    "awaiting_approval",
                    None,
                    OffsetDateTime::now_utc(),
                );
                self.event(
                    Some(task),
                    name,
                    "approval_needed",
                    json!({ "request_id": public, "tool": tool, "detail": detail, "approvals": approvals }),
                );
            }
            Event::TurnEnded { outcome, text } => {
                if let Some(w) = self.workers().get_mut(name) {
                    w.info.current_task = None;
                    w.info.state = "idle";
                    w.approvals.clear();
                }
                if let Some(task) = current {
                    let _ = self.store().set_task_state(
                        task,
                        outcome_state(outcome),
                        Some(&text),
                        OffsetDateTime::now_utc(),
                    );
                    self.event(
                        Some(task),
                        name,
                        "turn_ended",
                        json!({ "outcome": outcome, "text": text }),
                    );
                }
                self.start_next(name);
            }
            Event::Note { text } => self.event(current, name, "note", json!({ "text": text })),
            Event::Exited { code, stderr } => {
                let orphans: Vec<Uuid> = match self.workers().get_mut(name) {
                    Some(w) => {
                        w.info.state = "exited";
                        w.ready = false;
                        w.approvals.clear();
                        w.walls.clear();
                        w.info.queued = 0;
                        w.info
                            .current_task
                            .take()
                            .into_iter()
                            .chain(w.queue.drain(..))
                            .collect()
                    }
                    None => Vec::new(),
                };
                let tail: String = stderr
                    .trim()
                    .chars()
                    .rev()
                    .take(500)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                let why = format!("worker {name} exited (code {code:?}): {tail}");
                for t in orphans {
                    let _ = self.store().set_task_state(
                        t,
                        "failed",
                        Some(&why),
                        OffsetDateTime::now_utc(),
                    );
                    self.event(
                        Some(t),
                        name,
                        "turn_ended",
                        json!({ "outcome": "failed", "text": why }),
                    );
                }
                eprintln!("comosd: {why}");
                let _ = self.store().set_worker_exited(name, true);
                self.event(
                    None,
                    name,
                    "exited",
                    json!({ "code": code, "stderr": tail }),
                );
            }
        }
    }

    /// Start the next queued task if the worker is ready and idle.
    fn start_next(self: &Arc<Self>, name: &str) {
        let (task, wall, commands) = {
            let mut workers = self.workers();
            let Some(w) = workers.get_mut(name) else {
                return;
            };
            if !w.ready || w.info.state != "idle" {
                return;
            }
            let Some(task) = w.queue.pop_front() else {
                return;
            };
            w.info.current_task = Some(task);
            w.info.state = "busy";
            w.info.queued = w.queue.len();
            (task, w.walls.remove(&task), w.commands.clone())
        };
        let prompt = match self.store().task(task) {
            Ok(Some(t)) => t.prompt,
            _ => return,
        };
        let _ = self
            .store()
            .set_task_state(task, "running", None, OffsetDateTime::now_utc());
        self.event(Some(task), name, "started", json!({}));
        let _ = commands.send(Command::Prompt(prompt));
        if let Some(secs) = wall {
            let d = self.clone();
            let worker = name.to_owned();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(secs)).await;
                let running = d
                    .workers()
                    .get(&worker)
                    .is_some_and(|w| w.info.current_task == Some(task));
                if running {
                    d.event(
                        Some(task),
                        &worker,
                        "note",
                        json!({ "text": format!("wall time {secs}s exceeded, cancelling") }),
                    );
                    let _ = commands.send(Command::Cancel);
                }
            });
        }
    }

    pub(super) fn dispatch_task(self: &Arc<Self>, p: DispatchParams) -> RpcResult {
        self.actor(&p.caller)?;
        let approvals = p.approvals.clone().unwrap_or_else(|| "supervisor".into());
        if !matches!(approvals.as_str(), "supervisor" | "human") {
            return Err(RpcError::invalid_params(
                "approvals must be supervisor or human",
            ));
        }
        {
            let workers = self.workers();
            let w = workers.get(&p.worker).ok_or_else(|| {
                RpcError::app("unknown_worker", format!("no worker {}", p.worker))
            })?;
            Self::check_supervisor(&w.info.supervisor, &p.caller, &p.worker)?;
            if w.info.state == "exited" {
                return Err(RpcError::app(
                    "worker_exited",
                    format!("{} has exited", p.worker),
                ));
            }
        }
        let now = OffsetDateTime::now_utc();
        let task = comos_store::Task {
            id: Uuid::now_v7(),
            worker: p.worker.clone(),
            supervisor: p.caller.clone(),
            prompt: p.prompt.clone(),
            approvals,
            state: "queued".into(),
            result: None,
            created_at: now,
            updated_at: now,
        };
        self.store().insert_task(&task).map_err(store_err)?;
        self.event(
            Some(task.id),
            &p.worker,
            "dispatched",
            json!({ "by": p.caller, "prompt": p.prompt }),
        );
        if let Some(w) = self.workers().get_mut(&p.worker) {
            w.queue.push_back(task.id);
            w.info.queued = w.queue.len();
            if let Some(s) = p.wall_s {
                w.walls.insert(task.id, s);
            }
        }
        self.start_next(&p.worker);
        Ok(json!({ "task": task.id, "worker": p.worker }))
    }

    pub(super) fn status(&self, p: StatusParams) -> RpcResult {
        let workers = self.workers();
        let mut list: Vec<&WorkerInfo> = workers
            .values()
            .map(|w| &w.info)
            .filter(|i| p.worker.as_deref().is_none_or(|n| n == i.name))
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        to_value(list)
    }

    pub(super) fn tasks(&self, p: TasksParams) -> RpcResult {
        to_value(
            self.store()
                .tasks(p.limit.unwrap_or(50))
                .map_err(store_err)?,
        )
    }

    pub(super) async fn watch(&self, p: WatchParams) -> RpcResult {
        let deadline = Instant::now() + Duration::from_secs(p.timeout_s.min(MAX_WAIT_S));
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let task = self.task_row(p.task)?;
            let events = self
                .store()
                .events(p.task, p.since, 200)
                .map_err(store_err)?;
            if !events.is_empty() || task.is_finished() || Instant::now() >= deadline {
                let cursor = events.last().map(|e| e.seq).unwrap_or(p.since);
                return Ok(json!({ "task": task, "events": events, "cursor": cursor }));
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep_until(deadline) => {}
            }
        }
    }

    /// The worker slot's command channel, after checking the caller supervises it.
    fn controlled(
        &self,
        worker: &str,
        caller: &str,
    ) -> Result<mpsc::UnboundedSender<Command>, RpcError> {
        let workers = self.workers();
        let w = workers
            .get(worker)
            .ok_or_else(|| RpcError::app("unknown_worker", format!("no worker {worker}")))?;
        Self::check_supervisor(&w.info.supervisor, caller, worker)?;
        Ok(w.commands.clone())
    }

    pub(super) fn steer(&self, p: SteerParams) -> RpcResult {
        self.actor(&p.caller)?;
        let task = self.task_row(p.task)?;
        if !matches!(task.state.as_str(), "running" | "awaiting_approval") {
            return Err(RpcError::app(
                "not_running",
                format!("task {} is {}", task.id, task.state),
            ));
        }
        let commands = self.controlled(&task.worker, &p.caller)?;
        let kind = self.workers().get(&task.worker).map(|w| w.info.kind);
        let _ = commands.send(Command::Steer(p.text.clone()));
        let how = if kind.is_some_and(comos_workers::native_steer) {
            "in place"
        } else {
            "by interrupt"
        };
        self.event(
            Some(task.id),
            &task.worker,
            "steered",
            json!({ "by": p.caller, "text": p.text, "how": how }),
        );
        Ok(json!({ "ok": true, "how": how }))
    }

    pub(super) fn approve(&self, p: ApproveParams) -> RpcResult {
        self.actor(&p.caller)?;
        let found = self.workers().iter().find_map(|(name, w)| {
            w.approvals.get(&p.request_id).map(|(req, task)| {
                (
                    name.clone(),
                    req.clone(),
                    *task,
                    w.info.supervisor.clone(),
                    w.commands.clone(),
                )
            })
        });
        let (worker, request, task, supervisor, commands) = found.ok_or_else(|| {
            RpcError::app(
                "unknown_request",
                format!("no open approval {}", p.request_id),
            )
        })?;
        Self::check_supervisor(&supervisor, &p.caller, &worker)?;
        let row = self.task_row(task)?;
        if row.approvals == HUMAN && p.caller != HUMAN {
            return Err(RpcError::app(
                "human_only",
                "this task's approvals go to the human: `comos approve` on the CLI",
            ));
        }
        if let Some(w) = self.workers().get_mut(&worker) {
            w.approvals.remove(&p.request_id);
            if w.approvals.is_empty() && w.info.state == "awaiting_approval" {
                w.info.state = "busy";
            }
        }
        let _ = commands.send(Command::Answer {
            request,
            allow: p.allow,
            note: p.note.clone(),
        });
        let _ = self
            .store()
            .set_task_state(task, "running", None, OffsetDateTime::now_utc());
        self.event(
            Some(task),
            &worker,
            "approval_answered",
            json!({ "request_id": p.request_id, "allow": p.allow, "by": p.caller, "note": p.note }),
        );
        Ok(json!({ "ok": true }))
    }

    pub(super) fn cancel(self: &Arc<Self>, p: TaskParams) -> RpcResult {
        self.actor(&p.caller)?;
        let task = self.task_row(p.task)?;
        let commands = self.controlled(&task.worker, &p.caller)?;
        if task.is_finished() {
            return Ok(json!({ "ok": true, "state": task.state }));
        }
        let was_queued = match self.workers().get_mut(&task.worker) {
            Some(w) => {
                let before = w.queue.len();
                w.queue.retain(|t| *t != task.id);
                w.walls.remove(&task.id);
                w.info.queued = w.queue.len();
                w.queue.len() != before
            }
            None => false,
        };
        if was_queued {
            let _ = self.store().set_task_state(
                task.id,
                "cancelled",
                Some(""),
                OffsetDateTime::now_utc(),
            );
            self.event(
                Some(task.id),
                &task.worker,
                "turn_ended",
                json!({ "outcome": "cancelled", "text": "" }),
            );
            return Ok(json!({ "ok": true, "state": "cancelled" }));
        }
        let _ = commands.send(Command::Cancel);
        self.event(
            Some(task.id),
            &task.worker,
            "cancel_requested",
            json!({ "by": p.caller }),
        );
        let d = self.clone();
        let worker = task.worker.clone();
        let task_id = task.id;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(CANCEL_ESCALATE_S)).await;
            let kill = {
                let mut workers = d.workers();
                match workers.get_mut(&worker) {
                    Some(w) if w.info.current_task == Some(task_id) => {
                        w.info.current_task = None;
                        w.approvals.clear();
                        w.kill.take()
                    }
                    _ => return,
                }
            };
            let why = "cancel not honored";
            let _ = d.store().set_task_state(
                task_id,
                "failed",
                Some(why),
                OffsetDateTime::now_utc(),
            );
            d.event(
                Some(task_id),
                &worker,
                "turn_ended",
                json!({ "outcome": "failed", "text": why }),
            );
            if let Some(k) = kill {
                let _ = k.send(());
            }
        });
        Ok(json!({ "ok": true, "state": "cancelling" }))
    }

    pub(super) fn kill_worker(&self, p: KillParams) -> RpcResult {
        self.actor(&p.caller)?;
        self.controlled(&p.worker, &p.caller)?;
        let kill = self
            .workers()
            .get_mut(&p.worker)
            .and_then(|w| w.kill.take());
        if let Some(k) = kill {
            let _ = k.send(());
        }
        self.store().delete_worker(&p.worker).map_err(store_err)?;
        self.event(None, &p.worker, "kill_requested", json!({ "by": p.caller }));
        Ok(json!({ "ok": true }))
    }
}
