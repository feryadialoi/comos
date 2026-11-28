//! Control plane, DESIGN.md section 9: persistent workers a supervisor spawns, dispatches tasks
//! to, watches, steers, approves for, cancels and kills.
//!
//! Lock order: `workers` is never held while taking `store`, and the reverse; each step takes
//! one, copies what it needs, and releases it.

use std::collections::VecDeque;

use comos_workers::{Command, Event, Mcp, Outcome, Spec, Usage};
use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};

use super::*;

/// The time limit of a done check on a task without `wall_s`.
const CHECK_TIMEOUT_S: u64 = 600;

pub(super) struct WorkerSlot {
    info: WorkerInfo,
    commands: mpsc::UnboundedSender<Command>,
    kill: Option<oneshot::Sender<()>>,
    ready: bool,
    queue: VecDeque<Uuid>,
    /// Wall-clock budget per queued or running task.
    walls: HashMap<Uuid, u64>,
    /// `wall_s` of the current task.
    current_wall: Option<u64>,
    /// Set while the current task's check runs: send to cancel it, drop to abandon it.
    check: Option<oneshot::Sender<()>>,
    /// Public approval id -> the open request.
    approvals: HashMap<String, Approval>,
}

struct Approval {
    /// The driver's own request id.
    request: String,
    task: Uuid,
    tool: String,
    detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct WorkerInfo {
    name: String,
    kind: AgentKind,
    project: String,
    cwd: String,
    model: Option<String>,
    supervisor: String,
    /// starting, idle, busy, checking, awaiting_approval, exited
    state: &'static str,
    current_task: Option<Uuid>,
    queued: usize,
    session: Option<String>,
    /// Summed over the turns of this worker; null until its CLI reports any.
    usage: Option<Usage>,
    #[serde(with = "time::serde::rfc3339")]
    started_at: OffsetDateTime,
}

/// The caller acting through the CLI, outside any agent session.
pub(super) const HUMAN: &str = "human";

/// Longest the `[notify]` command may run.
const NOTIFY_WALL: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
pub(super) struct SpawnParams {
    #[serde(rename = "as")]
    caller: String,
    kind: AgentKind,
    cwd: Option<String>,
    tier: Option<Tier>,
    model: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct DispatchParams {
    #[serde(rename = "as")]
    caller: String,
    worker: String,
    prompt: String,
    approvals: Option<String>,
    wall_s: Option<u64>,
    check: Option<String>,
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

/// The body of the supervisor mail for a worker event (DESIGN.md section 9.6): one line of
/// state, then the detail. `None` for an event the supervisor is not mailed about.
fn mail_text(task: Option<Uuid>, worker: &str, kind: &str, data: &Value) -> Option<String> {
    let field = |key: &str| data[key].as_str().unwrap_or("");
    let subject = match task {
        Some(id) => format!("task {id} on {worker}"),
        None => format!("worker {worker}"),
    };
    let (state, detail) = match kind {
        "turn_ended" => (field("outcome"), field("text").to_owned()),
        "approval_needed" => {
            let id = field("request_id");
            let answer = if field("approvals") == HUMAN || field("supervisor") == HUMAN {
                "Only the human can answer it, with `comos approve` on the CLI.".to_owned()
            } else {
                format!("Answer with comos_approve: request_id {id}, allow true or false.")
            };
            (
                "needs approval",
                format!(
                    "tool: {}\ndetail: {}\nrequest_id: {id}\n{answer}",
                    field("tool"),
                    field("detail"),
                ),
            )
        }
        "exited" => (
            "exited",
            format!("exit code {}: {}", data["code"], field("stderr")),
        ),
        _ => return None,
    };
    Some(format!("{subject}: {state}\n{detail}"))
}

/// Replace the prompt in a `dispatched` event's data with its length, `prompt_chars`.
fn shorten_prompt(event: &mut comos_store::TaskEvent) {
    if event.kind != "dispatched" {
        return;
    }
    let prompt = event.data.as_object_mut().and_then(|d| d.remove("prompt"));
    if let Some(prompt) = prompt.as_ref().and_then(Value::as_str) {
        event.data["prompt_chars"] = json!(prompt.chars().count());
    }
}

fn outcome_state(o: Outcome) -> &'static str {
    match o {
        Outcome::Done => "done",
        Outcome::Cancelled => "cancelled",
        Outcome::Failed => "failed",
    }
}

impl Daemon {
    fn workers(&self) -> MutexGuard<'_, HashMap<String, WorkerSlot>> {
        self.workers.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn event(self: &Arc<Self>, task: Option<Uuid>, worker: &str, kind: &str, data: Value) {
        if let Err(e) = self
            .store()
            .add_event(task, worker, kind, &data, OffsetDateTime::now_utc())
        {
            eprintln!("comosd: could not record {kind} for {worker}: {e}");
        }
        self.report(task, worker, kind, &data);
        self.notify.notify_waiters();
    }

    /// Tell whoever must know about an event that needs the supervisor: an agent supervisor
    /// gets a `tell` from the worker in its inbox, on thread = the task id; the human gets the
    /// `[notify]` command, for a task with `human` approvals or a human supervisor. The caller
    /// wakes the waiters.
    fn report(self: &Arc<Self>, task: Option<Uuid>, worker: &str, kind: &str, data: &Value) {
        let Some(text) = mail_text(task, worker, kind, data) else {
            return;
        };
        // A task's mail goes to whoever dispatched it, the rest to the worker's supervisor.
        let found = match task {
            Some(id) => self
                .store()
                .task(id)
                .ok()
                .flatten()
                .map(|t| (t.supervisor, t.approvals == HUMAN)),
            None => self
                .workers()
                .get(worker)
                .map(|w| (w.info.supervisor.clone(), false)),
        };
        let Some((supervisor, human_approvals)) = found else {
            return;
        };
        if human_approvals || supervisor == HUMAN {
            let mut event = json!({ "worker": worker, "task": task, "kind": kind, "text": text });
            for key in ["request_id", "outcome"] {
                if let Some(v) = data.get(key) {
                    event[key] = v.clone();
                }
            }
            self.notify_human(event);
        }
        let mut env = Envelope::new(
            Address::Endpoint {
                name: worker.to_owned(),
                host: None,
            },
            Address::Endpoint {
                name: supervisor.clone(),
                host: None,
            },
            MessageKind::Tell,
            text,
        );
        if let Some(id) = task {
            env.thread = id;
        }
        self.mail_supervisor(&supervisor, env);
    }

    /// Run the `[notify]` command, if any, with `event` as JSON on its stdin. It runs on its
    /// own task, so it never blocks the daemon; a failure is only logged.
    fn notify_human(&self, event: Value) {
        let Some((program, args)) = self.cfg.notify.command.split_first() else {
            return;
        };
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .kill_on_drop(true);
        let program = program.clone();
        tokio::spawn(async move {
            let run = async {
                let mut child = command.spawn()?;
                if let Some(mut stdin) = child.stdin.take() {
                    // A command may exit without reading it all; its exit status decides.
                    let _ = stdin.write_all(event.to_string().as_bytes()).await;
                }
                child.wait().await
            };
            // Timing out drops `run`, which kills the child (kill_on_drop).
            match tokio::time::timeout(NOTIFY_WALL, run).await {
                Ok(Ok(status)) if status.success() => {}
                Ok(Ok(status)) => eprintln!("comosd: notify command {program}: {status}"),
                Ok(Err(e)) => eprintln!("comosd: notify command {program}: {e}"),
                Err(_) => eprintln!(
                    "comosd: notify command {program}: killed after {}s",
                    NOTIFY_WALL.as_secs()
                ),
            }
        });
    }

    /// The live local endpoint making the call, or `None` for the human at the CLI and for a
    /// caller on a paired host (`<endpoint>@<host>`, which `on_control` sets), as neither has
    /// an endpoint here.
    fn actor(&self, caller: &str) -> Result<Option<comos_store::Endpoint>, RpcError> {
        if caller == HUMAN || caller.contains('@') {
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
        // agy and opencode take MCP servers per ACP session; pi needs comos in its own config.
        let attach = self.cfg.wake.attach_mcp
            && (p.kind != AgentKind::Pi || self.cfg.wake.registered.contains(&AgentKind::Pi));
        let spec = Spec {
            kind: p.kind,
            program: self.cfg.program(p.kind),
            cwd: cwd.clone().into(),
            model: model.model.clone(),
            effort: model.effort.clone(),
            mcp: attach.then(|| Mcp {
                exe: self.exe.clone(),
                env: vec![
                    ("COMOS_HOME".into(), self.home.display().to_string()),
                    ("COMOS_ENDPOINT".into(), name.clone()),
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
            name: name.clone(),
            kind: p.kind,
            project,
            cwd,
            model: model.model,
            supervisor: p.caller.clone(),
            state: "starting",
            current_task: None,
            queued: 0,
            session: None,
            usage: None,
            started_at: OffsetDateTime::now_utc(),
        };
        self.workers().insert(
            name.clone(),
            WorkerSlot {
                info: info.clone(),
                commands: handle.commands,
                kill: Some(handle.kill),
                ready: false,
                queue: VecDeque::new(),
                walls: HashMap::new(),
                current_wall: None,
                check: None,
                approvals: HashMap::new(),
            },
        );
        eprintln!("comosd: spawned worker {name} for {}", p.caller);
        self.event(None, &name, "spawned", to_value(&info)?);
        let d = self.clone();
        let mut events = handle.events;
        let worker = name.clone();
        tokio::spawn(async move {
            while let Some(ev) = events.recv().await {
                d.clone().on_worker_event(&worker, ev);
            }
        });
        to_value(info)
    }

    fn on_worker_event(self: Arc<Self>, name: &str, ev: Event) {
        let current = self.workers().get(name).and_then(|w| w.info.current_task);
        match ev {
            Event::Ready { session } => {
                if let Some(w) = self.workers().get_mut(name) {
                    w.ready = true;
                    w.info.session = session.clone();
                    if w.info.state == "starting" {
                        w.info.state = "idle";
                    }
                }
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
                    w.approvals.insert(
                        public.clone(),
                        Approval {
                            request,
                            task,
                            tool: tool.clone(),
                            detail: detail.clone(),
                        },
                    );
                    w.info.state = "awaiting_approval";
                }
                let (approvals, supervisor) = self
                    .store()
                    .task(task)
                    .ok()
                    .flatten()
                    .map(|t| (t.approvals, t.supervisor))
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
                    json!({ "request_id": public, "tool": tool, "detail": detail, "approvals": approvals, "supervisor": supervisor }),
                );
            }
            Event::TurnEnded {
                outcome,
                text,
                usage,
            } => {
                let mut checking = false;
                if let Some(w) = self.workers().get_mut(name) {
                    Usage::merge(&mut w.info.usage, usage.clone());
                    checking = w.check.is_some();
                    if current.is_none() {
                        w.info.state = "idle";
                        w.approvals.clear();
                    }
                }
                let Some(task) = current else {
                    self.start_next(name);
                    return;
                };
                // A turn the CLI ends on its own while the check runs changes nothing.
                if checking {
                    return;
                }
                if let Some(u) = &usage
                    && let Err(e) = self.store().set_task_usage(task, &json!(u))
                {
                    eprintln!("comosd: could not store the usage of {task}: {e}");
                }
                // A statement of its own, so the store is unlocked before the next step.
                let row = self.store().task(task).ok().flatten();
                match row.and_then(|t| t.check) {
                    Some(command) if outcome == Outcome::Done => {
                        self.start_check(name, task, command, text, usage)
                    }
                    _ => self.finish_task(name, task, outcome_state(outcome), text, usage),
                }
            }
            Event::Note { text } => self.event(current, name, "note", json!({ "text": text })),
            Event::Exited { code, stderr } => {
                let orphans: Vec<Uuid> = match self.workers().get_mut(name) {
                    Some(w) => {
                        w.info.state = "exited";
                        w.ready = false;
                        w.approvals.clear();
                        w.walls.clear();
                        // Stops a running check; its task fails below with the others.
                        w.check = None;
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
                self.event(
                    None,
                    name,
                    "exited",
                    json!({ "code": code, "stderr": tail }),
                );
            }
        }
    }

    /// Put `env` in the inbox of `supervisor`: stored here, or for `<endpoint>@<host>` sent
    /// over the mesh like any other tell. phase6/mail calls this for the `tell` a worker sends
    /// its supervisor on thread = task id. A human supervisor, local or remote, gets no mail.
    pub(super) fn mail_supervisor(self: &Arc<Self>, supervisor: &str, mut env: Envelope) {
        let (name, host) = match supervisor.split_once('@') {
            Some((name, host)) => (name, Some(host)),
            None => (supervisor, None),
        };
        if name == HUMAN {
            return;
        }
        env.to = Address::Endpoint {
            name: name.to_owned(),
            host: host.map(str::to_owned),
        };
        let sent = match host {
            Some(h) => self.forward(h, &env),
            None => self.store().insert(&env, name).map(drop).map_err(store_err),
        };
        if let Err(e) = sent {
            eprintln!("comosd: could not mail {supervisor}: {}", e.message);
        }
        self.notify.notify_waiters();
    }

    /// Run the task's done check. The worker takes no other task until it has ended.
    fn start_check(
        self: &Arc<Self>,
        name: &str,
        task: Uuid,
        command: String,
        text: String,
        usage: Option<Usage>,
    ) {
        let (cancel, cancelled) = oneshot::channel();
        let (cwd, limit) = {
            let mut workers = self.workers();
            let Some(w) = workers.get_mut(name) else {
                return;
            };
            w.info.state = "checking";
            w.approvals.clear();
            w.check = Some(cancel);
            let limit = w.current_wall.unwrap_or(CHECK_TIMEOUT_S);
            (w.info.cwd.clone(), Duration::from_secs(limit))
        };
        let _ = self
            .store()
            .set_task_state(task, "checking", None, OffsetDateTime::now_utc());
        self.event(Some(task), name, "checking", json!({ "command": command }));
        let d = self.clone();
        let worker = name.to_owned();
        let log = self.home.join(format!("check-{task}.log"));
        tokio::spawn(async move {
            let report = tokio::select! {
                report = check::run(&command, &cwd, limit, &log) => Some(report),
                signal = cancelled => match signal {
                    Ok(()) => None,
                    // The worker exited, which has already failed the task.
                    Err(_) => return,
                },
            };
            let (state, result, data) = match report {
                Some(r) => {
                    let data = json!({ "passed": r.passed, "code": r.code, "output": r.output });
                    if r.passed {
                        ("done", text, data)
                    } else {
                        ("failed", format!("check failed: {}", r.output), data)
                    }
                }
                None => (
                    "cancelled",
                    text,
                    json!({ "passed": false, "code": null, "output": "cancelled" }),
                ),
            };
            d.event(Some(task), &worker, "check", data);
            d.finish_task(&worker, task, state, result, usage);
        });
    }

    /// End the worker's current task and start its next one. Does nothing when the task is no
    /// longer current, because the worker exited in the meantime.
    fn finish_task(
        self: &Arc<Self>,
        name: &str,
        task: Uuid,
        state: &str,
        text: String,
        usage: Option<Usage>,
    ) {
        match self.workers().get_mut(name) {
            Some(w) if w.info.current_task == Some(task) => {
                w.info.current_task = None;
                w.info.state = "idle";
                w.approvals.clear();
                w.check = None;
            }
            _ => return,
        }
        let _ = self
            .store()
            .set_task_state(task, state, Some(&text), OffsetDateTime::now_utc());
        self.event(
            Some(task),
            name,
            "turn_ended",
            json!({ "outcome": state, "text": text, "usage": usage }),
        );
        self.start_next(name);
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
            w.current_wall = w.walls.remove(&task);
            (task, w.current_wall, w.commands.clone())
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
                // A check has its own time limit, so only the turn is cancelled here.
                let running = d
                    .workers()
                    .get(&worker)
                    .is_some_and(|w| w.info.current_task == Some(task) && w.check.is_none());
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
            usage: None,
            check: p.check.clone(),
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

    /// Open approval requests across all workers, oldest first.
    pub(super) fn approvals(&self) -> RpcResult {
        let mut open: Vec<(String, String, Uuid, String, String)> = self
            .workers()
            .iter()
            .flat_map(|(name, w)| {
                w.approvals.iter().map(move |(id, a)| {
                    (
                        id.clone(),
                        name.clone(),
                        a.task,
                        a.tool.clone(),
                        a.detail.clone(),
                    )
                })
            })
            .collect();
        open.sort(); // request ids are UUIDv7, so this is by age
        let mut out = Vec::with_capacity(open.len());
        for (request_id, worker, task, tool, detail) in open {
            let approvals = self.task_row(task)?.approvals;
            out.push(json!({
                "request_id": request_id, "worker": worker, "task": task,
                "tool": tool, "detail": detail, "approvals": approvals,
            }));
        }
        Ok(Value::Array(out))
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
            let mut events = self
                .store()
                .events(p.task, p.since, 200)
                .map_err(store_err)?;
            if !events.is_empty() || task.is_finished() || Instant::now() >= deadline {
                let cursor = events.last().map(|e| e.seq).unwrap_or(p.since);
                // A supervisor polls this, so the prompt is not sent again and again.
                if p.since != 0 {
                    events.iter_mut().for_each(shorten_prompt);
                }
                let mut task = to_value(task)?;
                if let Some(fields) = task.as_object_mut() {
                    fields.remove("prompt");
                }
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

    pub(super) fn steer(self: &Arc<Self>, p: SteerParams) -> RpcResult {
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

    pub(super) fn approve(self: &Arc<Self>, p: ApproveParams) -> RpcResult {
        self.actor(&p.caller)?;
        let found = self.workers().iter().find_map(|(name, w)| {
            w.approvals.get(&p.request_id).map(|a| {
                (
                    name.clone(),
                    a.request.clone(),
                    a.task,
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
        let check = self
            .workers()
            .get_mut(&task.worker)
            .filter(|w| w.info.current_task == Some(task.id))
            .and_then(|w| w.check.take());
        match check {
            Some(check) => {
                let _ = check.send(());
            }
            None => {
                let _ = commands.send(Command::Cancel);
            }
        }
        self.event(
            Some(task.id),
            &task.worker,
            "cancel_requested",
            json!({ "by": p.caller }),
        );
        Ok(json!({ "ok": true, "state": "cancelling" }))
    }

    pub(super) fn kill_worker(self: &Arc<Self>, p: KillParams) -> RpcResult {
        self.actor(&p.caller)?;
        self.controlled(&p.worker, &p.caller)?;
        let kill = self
            .workers()
            .get_mut(&p.worker)
            .and_then(|w| w.kill.take());
        if let Some(k) = kill {
            let _ = k.send(());
        }
        self.event(None, &p.worker, "kill_requested", json!({ "by": p.caller }));
        Ok(json!({ "ok": true }))
    }
}
