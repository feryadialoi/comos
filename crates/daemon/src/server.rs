use std::fs::File;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use comos_proto::{Address, AgentKind, Envelope, Limits, MessageKind, ModelChoice, Tier};
use comos_store::{NewEndpoint, Store};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;
use tokio::time::Instant;
use uuid::Uuid;

use crate::paths::Paths;
use crate::rpc::{Request, Response, RpcError};

/// Longest a `wait` call blocks, so a tool call stays under MCP client timeouts (DESIGN.md 6).
pub const MAX_WAIT_S: u64 = 50;

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("another comosd already holds {0}")]
    AlreadyRunning(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("store: {0}")]
    Store(#[from] comos_store::StoreError),
}

struct Daemon {
    store: Mutex<Store>,
    notify: Notify,
    limits: Limits,
}

type RpcResult = Result<Value, RpcError>;

/// Run comosd until the process ends. Holds an exclusive lock so only one daemon serves a home.
pub async fn serve(paths: Paths) -> Result<(), ServeError> {
    paths.ensure_home()?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths.lock())?;
    if lock.try_lock().is_err() {
        return Err(ServeError::AlreadyRunning(
            paths.lock().display().to_string(),
        ));
    }
    {
        use std::io::Write;
        let mut l = &lock;
        l.set_len(0)?;
        write!(l, "{}", std::process::id())?;
    }

    let sock = paths.socket();
    if sock.exists() {
        std::fs::remove_file(&sock)?;
    }
    let listener = UnixListener::bind(&sock)?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
    }

    let store = Store::open(&paths.db())?;
    let stale = store.mark_all_idle()?;
    eprintln!(
        "comosd: listening on {} ({stale} stale endpoints marked idle)",
        sock.display()
    );

    let daemon = Arc::new(Daemon {
        store: Mutex::new(store),
        notify: Notify::new(),
        limits: Limits::default(),
    });

    loop {
        let (stream, _) = listener.accept().await?;
        let d = daemon.clone();
        tokio::spawn(async move {
            if let Err(e) = d.connection(stream).await {
                eprintln!("comosd: connection error: {e}");
            }
        });
    }
    // `lock` lives as long as this future; the loop above never breaks.
}

#[derive(Deserialize)]
struct RegisterParams {
    kind: AgentKind,
    project: String,
    session: Option<String>,
    cwd: Option<String>,
}

#[derive(Deserialize)]
struct PeersParams {
    kind: Option<AgentKind>,
    project: Option<String>,
}

#[derive(Deserialize)]
struct SendParams {
    #[serde(rename = "as")]
    caller: String,
    to: String,
    kind: MessageKind,
    text: String,
    tier: Option<Tier>,
    model: Option<String>,
}

#[derive(Deserialize)]
struct ReplyParams {
    #[serde(rename = "as")]
    caller: String,
    message_id: Uuid,
    text: String,
}

#[derive(Deserialize)]
struct WaitParams {
    #[serde(rename = "as")]
    caller: String,
    thread: Option<Uuid>,
    #[serde(default)]
    timeout_s: u64,
}

#[derive(Deserialize)]
struct LogParams {
    thread: Option<Uuid>,
    limit: Option<u32>,
}

fn params<T: for<'de> Deserialize<'de>>(v: Value) -> Result<T, RpcError> {
    let v = if v.is_null() { json!({}) } else { v };
    serde_json::from_value(v).map_err(|e| RpcError::invalid_params(e.to_string()))
}

fn to_value(v: impl serde::Serialize) -> RpcResult {
    serde_json::to_value(v).map_err(|e| RpcError::internal(e.to_string()))
}

fn store_err(e: comos_store::StoreError) -> RpcError {
    RpcError::internal(e.to_string())
}

impl Daemon {
    fn store(&self) -> MutexGuard<'_, Store> {
        // A panic while holding the lock leaves SQLite consistent (each call is one statement
        // or one transaction), so a poisoned lock is safe to keep using.
        self.store.lock().unwrap_or_else(|p| p.into_inner())
    }

    async fn connection(self: Arc<Self>, stream: UnixStream) -> std::io::Result<()> {
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut registered: Option<String> = None;
        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            let resp = match serde_json::from_str::<Request>(&line) {
                Ok(req) => {
                    let id = req.id.clone();
                    let out = self.dispatch(req, &mut registered).await;
                    response(id, out)
                }
                Err(e) => response(
                    Value::Null,
                    Err(RpcError {
                        code: -32700,
                        message: e.to_string(),
                        data: None,
                    }),
                ),
            };
            let mut buf = serde_json::to_vec(&resp).map_err(std::io::Error::other)?;
            buf.push(b'\n');
            write.write_all(&buf).await?;
        }
        if let Some(name) = registered {
            if let Err(e) = self
                .store()
                .set_live(&name, false, OffsetDateTime::now_utc())
            {
                eprintln!("comosd: could not mark {name} idle: {e}");
            }
            eprintln!("comosd: {name} disconnected");
        }
        Ok(())
    }

    async fn dispatch(&self, req: Request, registered: &mut Option<String>) -> RpcResult {
        match req.method.as_str() {
            "ping" => Ok(json!("pong")),
            "register" => self.register(params(req.params)?, registered),
            "peers" => self.peers(params(req.params)?),
            "send" => self.send(params(req.params)?),
            "reply" => self.reply(params(req.params)?),
            "wait" => self.wait(params(req.params)?).await,
            "inbox" => {
                let mut p: WaitParams = params(req.params)?;
                p.timeout_s = 0;
                self.wait(p).await
            }
            "log" => self.log(params(req.params)?),
            other => Err(RpcError::method_not_found(other)),
        }
    }

    fn register(&self, p: RegisterParams, registered: &mut Option<String>) -> RpcResult {
        if let Some(name) = registered {
            return Err(RpcError::app(
                "already_registered",
                format!("this connection is already {name}"),
            ));
        }
        let ep = self
            .store()
            .register(
                NewEndpoint {
                    kind: p.kind,
                    project: &p.project,
                    session: p.session.as_deref(),
                    cwd: p.cwd.as_deref(),
                },
                OffsetDateTime::now_utc(),
            )
            .map_err(store_err)?;
        eprintln!("comosd: {} registered", ep.name);
        *registered = Some(ep.name.clone());
        to_value(ep)
    }

    fn peers(&self, p: PeersParams) -> RpcResult {
        let eps = self
            .store()
            .endpoints(p.kind, p.project.as_deref())
            .map_err(store_err)?;
        to_value(eps)
    }

    /// The caller must be a live endpoint: that is how replies find their way back.
    fn check_caller(&self, store: &Store, caller: &str) -> Result<(), RpcError> {
        match store.endpoint(caller).map_err(store_err)? {
            Some(ep) if ep.live => Ok(()),
            Some(_) => Err(RpcError::app(
                "caller_not_live",
                format!("{caller} is not live"),
            )),
            None => Err(RpcError::app(
                "unknown_caller",
                format!("no endpoint named {caller}"),
            )),
        }
    }

    fn resolve(&self, store: &Store, to: &Address, caller: &str) -> Result<String, RpcError> {
        match to {
            Address::Endpoint { host: Some(h), .. } => Err(RpcError::app(
                "unsupported",
                format!("remote host {h}: cross-machine mesh is phase 4"),
            )),
            Address::Endpoint { name, host: None } => {
                match store.endpoint(name).map_err(store_err)? {
                    Some(ep) if ep.live => Ok(ep.name),
                    Some(_) => Err(RpcError::app(
                        "no_live_endpoint",
                        format!("{name} is not live; waking idle agents is phase 2"),
                    )),
                    None => Err(RpcError::app(
                        "unknown_endpoint",
                        format!("no endpoint named {name}"),
                    )),
                }
            }
            Address::Kind { kind, project } => store
                .resolve_live(*kind, project.as_deref(), caller)
                .map_err(store_err)?
                .map(|ep| ep.name)
                .ok_or_else(|| {
                    RpcError::app(
                        "no_live_endpoint",
                        format!("no live endpoint for {to}; waking idle agents is phase 2"),
                    )
                }),
            Address::Alias(a) => Err(RpcError::app(
                "unsupported",
                format!("alias {a}: aliases are not built yet"),
            )),
        }
    }

    fn send(&self, p: SendParams) -> RpcResult {
        if !matches!(p.kind, MessageKind::Tell | MessageKind::Ask) {
            return Err(RpcError::invalid_params(
                "send kind must be tell or ask; use reply",
            ));
        }
        let to: Address =
            p.to.parse()
                .map_err(|e: comos_proto::ProtoError| RpcError::invalid_params(e.to_string()))?;
        let from = Address::Endpoint {
            name: p.caller.clone(),
            host: None,
        };
        let mut env = Envelope::new(from, to.clone(), p.kind, p.text);
        env.model = ModelChoice {
            tier: p.tier,
            model: p.model,
        };
        let to_endpoint = {
            let store = self.store();
            self.check_caller(&store, &p.caller)?;
            let to_endpoint = self.resolve(&store, &to, &p.caller)?;
            store.insert(&env, &to_endpoint).map_err(store_err)?;
            to_endpoint
        };
        self.notify.notify_waiters();
        Ok(json!({ "id": env.id, "thread": env.thread, "to_endpoint": to_endpoint }))
    }

    fn reply(&self, p: ReplyParams) -> RpcResult {
        let env = {
            let store = self.store();
            self.check_caller(&store, &p.caller)?;
            let orig = store
                .message(p.message_id)
                .map_err(store_err)?
                .ok_or_else(|| {
                    RpcError::app("unknown_message", format!("no message {}", p.message_id))
                })?;
            if orig.to_endpoint != p.caller {
                return Err(RpcError::app(
                    "not_addressed_to_you",
                    format!("message {} was sent to {}", p.message_id, orig.to_endpoint),
                ));
            }
            let back_to = match &orig.envelope.from {
                Address::Endpoint { name, host: None } => name.clone(),
                other => {
                    return Err(RpcError::app(
                        "unsupported",
                        format!("cannot reply to {other} on this machine"),
                    ));
                }
            };
            let env = orig.envelope.reply(
                Address::Endpoint {
                    name: p.caller.clone(),
                    host: None,
                },
                p.text,
            );
            self.limits
                .check_hops(&env)
                .map_err(|e| RpcError::app("hop_limit", e.to_string()))?;
            store.insert(&env, &back_to).map_err(store_err)?;
            env
        };
        self.notify.notify_waiters();
        Ok(json!({ "id": env.id, "thread": env.thread }))
    }

    async fn wait(&self, p: WaitParams) -> RpcResult {
        self.check_caller(&self.store(), &p.caller)?;
        let deadline = Instant::now() + Duration::from_secs(p.timeout_s.min(MAX_WAIT_S));
        loop {
            // Register for the wake-up before reading, so a message stored in between is not missed.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let msgs = self
                .store()
                .take_unread(&p.caller, p.thread, OffsetDateTime::now_utc())
                .map_err(store_err)?;
            if !msgs.is_empty() || Instant::now() >= deadline {
                return Ok(json!({ "pending": msgs.is_empty(), "messages": msgs }));
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep_until(deadline) => {}
            }
        }
    }

    fn log(&self, p: LogParams) -> RpcResult {
        let msgs = self
            .store()
            .log(p.thread, p.limit.unwrap_or(50))
            .map_err(store_err)?;
        to_value(msgs)
    }
}

fn response(id: Value, out: RpcResult) -> Response {
    match out {
        Ok(v) => Response {
            jsonrpc: "2.0",
            id,
            result: Some(v),
            error: None,
        },
        Err(e) => Response {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(e),
        },
    }
}
