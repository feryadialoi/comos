//! The mesh side of comosd, DESIGN.md section 12.1: paired hosts, their connections, and the
//! outbox that carries envelopes to them.
//!
//! Host labels are local: this machine calls the VPS `vps`, the VPS calls this machine `mac`.
//! A receiver rewrites an envelope's `from` to its own label for the sender (so a reply finds
//! the way back) and drops the host from `to`. Only direct peers are reachable; no relaying.
//!
//! Every envelope to another host goes through the outbox: it stays there until the peer has
//! acked it, so a reply survives the connection dropping. A peer that refuses an envelope
//! (unknown endpoint, hop limit) gets it bounced to the local sender as an `error` message.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use comos_mesh::{Connection, Identity, Mesh, Trust};
use comos_proto::{Address, AgentKind, Envelope, MessageKind};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::{Daemon, RpcResult, ServeError, params, store_err, to_value};
use crate::paths::Paths;
use crate::rpc::RpcError;

pub(super) struct MeshState {
    net: Mesh,
    trust: Trust,
    listen: Option<SocketAddr>,
    listening: AtomicBool,
    /// label -> the open connection to that host, whichever side dialed.
    conns: Mutex<HashMap<String, Connection>>,
    /// label -> held while that host's outbox is being sent, so envelopes go in order.
    flushing: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Labels with a dial loop running.
    dialing: Mutex<std::collections::HashSet<String>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl MeshState {
    pub(super) fn new(paths: &Paths, listen: Option<SocketAddr>) -> Result<Self, ServeError> {
        let identity = Identity::load_or_create(&paths.mesh())
            .map_err(|e| ServeError::Config(format!("mesh identity: {e}")))?;
        let trust: Trust = Arc::default();
        let net = Mesh::new(identity, trust.clone())
            .map_err(|e| ServeError::Config(format!("mesh: {e}")))?;
        Ok(MeshState {
            net,
            trust,
            listen,
            listening: AtomicBool::new(false),
            conns: Mutex::new(HashMap::new()),
            flushing: Mutex::new(HashMap::new()),
            dialing: Mutex::new(Default::default()),
        })
    }

    pub(super) async fn close(&self) {
        self.net.close().await;
    }

    fn connection(&self, label: &str) -> Option<Connection> {
        lock(&self.conns)
            .get(label)
            .filter(|c| c.close_reason().is_none())
            .cloned()
    }

    /// Start accepting once a host is paired (DESIGN.md section 11: no listener before that).
    fn ensure_listening(&self) {
        let Some(addr) = self.listen else { return };
        if self.listening.swap(true, Ordering::SeqCst) {
            return;
        }
        match self.net.listen(addr) {
            Ok(()) => eprintln!("comosd: mesh listening on {addr}"),
            Err(e) => {
                self.listening.store(false, Ordering::SeqCst);
                eprintln!("comosd: mesh cannot listen on {addr}: {e}");
            }
        }
    }
}

#[derive(Deserialize)]
struct PairParams {
    label: String,
    fingerprint: String,
    addr: Option<String>,
}

#[derive(Deserialize)]
struct LabelParams {
    label: String,
}

/// A host label goes in addresses after `@`, so it must not contain `@` or `.`.
fn valid_label(l: &str) -> bool {
    !l.is_empty()
        && l.len() <= 32
        && l.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !l.starts_with('-')
}

fn refusal(e: &RpcError) -> Value {
    json!({ "ok": false, "reason": e.reason().unwrap_or("error"), "message": e.message })
}

impl Daemon {
    /// Load the paired hosts, start listening if configured, accept, and dial every host with
    /// an address.
    pub(super) fn start_mesh(self: &Arc<Self>) -> Result<(), ServeError> {
        let hosts = self.store().hosts()?;
        {
            let mut t = self.mesh.trust.write().unwrap_or_else(|p| p.into_inner());
            for h in &hosts {
                t.insert(h.fingerprint.clone(), h.label.clone());
            }
        }
        if !hosts.is_empty() {
            self.mesh.ensure_listening();
        }
        let d = self.clone();
        tokio::spawn(async move {
            while let Some((label, conn)) = d.mesh.net.accept().await {
                eprintln!("comosd: mesh host {label} connected");
                d.attach(label, conn);
            }
        });
        for h in hosts {
            if h.addr.is_some() {
                self.start_dialing(h.label);
            }
        }
        eprintln!("comosd: mesh fingerprint {}", self.mesh.net.fingerprint());
        Ok(())
    }

    /// Use `conn` for `label`: answer its requests and send it what is waiting.
    fn attach(self: &Arc<Self>, label: String, conn: Connection) {
        lock(&self.mesh.conns).insert(label.clone(), conn.clone());
        let d = self.clone();
        let from = label.clone();
        tokio::spawn(comos_mesh::serve(conn.clone(), move |req| {
            let d = d.clone();
            let from = from.clone();
            async move { d.on_request(&from, req) }
        }));
        let d = self.clone();
        tokio::spawn(async move {
            d.flush(&label).await;
            let reason = conn.closed().await;
            let mut conns = lock(&d.mesh.conns);
            if conns
                .get(&label)
                .is_some_and(|c| c.stable_id() == conn.stable_id())
            {
                conns.remove(&label);
            }
            drop(conns);
            eprintln!("comosd: mesh host {label} disconnected: {reason}");
        });
    }

    /// Keep a connection to `label` open while it is paired with an address.
    fn start_dialing(self: &Arc<Self>, label: String) {
        if !lock(&self.mesh.dialing).insert(label.clone()) {
            return;
        }
        let d = self.clone();
        tokio::spawn(async move {
            let mut backoff = Duration::from_secs(1);
            loop {
                let host = match d.store().host(&label) {
                    Ok(Some(h)) => h,
                    _ => break,
                };
                let Some(addr) = host.addr.as_deref() else {
                    break;
                };
                if let Some(conn) = d.mesh.connection(&label) {
                    conn.closed().await;
                    continue;
                }
                let dialed = match tokio::net::lookup_host(addr).await.map(|mut a| a.next()) {
                    Ok(Some(sa)) => d.mesh.net.connect(sa, &host.fingerprint).await,
                    Ok(None) => Err(comos_mesh::MeshError(format!("{addr} resolves to nothing"))),
                    Err(e) => Err(e.into()),
                };
                match dialed {
                    Ok(conn) => {
                        eprintln!("comosd: mesh dialed {label} at {addr}");
                        backoff = Duration::from_secs(1);
                        d.attach(label.clone(), conn);
                    }
                    Err(e) => {
                        eprintln!(
                            "comosd: mesh cannot reach {label} at {addr}: {e} (retry in {}s)",
                            backoff.as_secs()
                        );
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                    }
                }
            }
            lock(&d.mesh.dialing).remove(&label);
        });
    }

    /// Queue `env` for `host` and try to send it now.
    pub(super) fn forward(self: &Arc<Self>, host: &str, env: &Envelope) -> Result<(), RpcError> {
        {
            let store = self.store();
            if store.host(host).map_err(store_err)?.is_none() {
                return Err(RpcError::app(
                    "unknown_host",
                    format!("{host} is not a paired host (comos hosts)"),
                ));
            }
            store.outbox_push(host, env).map_err(store_err)?;
        }
        let d = self.clone();
        let host = host.to_owned();
        tokio::spawn(async move { d.flush(&host).await });
        Ok(())
    }

    /// Send `host` its outbox in order, while connected. An envelope leaves the outbox once the
    /// peer answered for it; a transport error leaves it for the next connection.
    async fn flush(self: &Arc<Self>, host: &str) {
        let gate = lock(&self.mesh.flushing)
            .entry(host.to_owned())
            .or_default()
            .clone();
        let _held = gate.lock().await;
        let Some(conn) = self.mesh.connection(host) else {
            return;
        };
        let queued = match self.store().outbox(host) {
            Ok(q) => q,
            Err(e) => {
                eprintln!("comosd: outbox for {host}: {e}");
                return;
            }
        };
        for env in queued {
            let resp = tokio::time::timeout(
                Duration::from_secs(30),
                comos_mesh::request(&conn, &json!({ "op": "deliver", "envelope": env })),
            )
            .await;
            match resp {
                Ok(Ok(v)) => {
                    if let Err(e) = self.store().outbox_remove(env.id) {
                        eprintln!("comosd: outbox remove: {e}");
                    }
                    if v["ok"] != json!(true) {
                        let reason = v["reason"].as_str().unwrap_or("refused");
                        let message = v["message"].as_str().unwrap_or("");
                        self.bounce(host, &env, reason, message);
                    }
                }
                Ok(Err(e)) => {
                    eprintln!("comosd: mesh send to {host} failed, kept in outbox: {e}");
                    return;
                }
                Err(_) => {
                    eprintln!("comosd: mesh send to {host} timed out, kept in outbox");
                    return;
                }
            }
        }
    }

    /// Tell the local sender that `host` refused its message.
    fn bounce(&self, host: &str, env: &Envelope, reason: &str, message: &str) {
        eprintln!("comosd: {host} refused {}: {reason}: {message}", env.id);
        if !matches!(env.kind, MessageKind::Ask | MessageKind::Tell) {
            return;
        }
        let Address::Endpoint { name, host: None } = &env.from else {
            return;
        };
        let mut err = env.reply(
            env.to.clone(),
            format!("{host} refused it: {reason}: {message}"),
        );
        err.kind = MessageKind::Error;
        if let Err(e) = self.store().insert(&err, name) {
            eprintln!("comosd: could not store bounce: {e}");
        }
        self.notify.notify_waiters();
    }

    /// One request from the paired host `from`.
    fn on_request(self: &Arc<Self>, from: &str, req: Value) -> Value {
        match req["op"].as_str() {
            Some("deliver") => match serde_json::from_value::<Envelope>(req["envelope"].clone()) {
                Ok(env) => match self.receive(from, env) {
                    Ok(v) => v,
                    Err(e) => refusal(&e),
                },
                Err(e) => {
                    json!({ "ok": false, "reason": "bad_envelope", "message": e.to_string() })
                }
            },
            Some("peers") => {
                let kind = req["kind"]
                    .as_str()
                    .and_then(|k| k.parse::<AgentKind>().ok());
                match self.store().endpoints(kind, req["project"].as_str()) {
                    Ok(eps) => json!({ "ok": true, "peers": eps }),
                    Err(e) => refusal(&store_err(e)),
                }
            }
            Some("ping") => json!({ "ok": true }),
            other => {
                json!({ "ok": false, "reason": "unknown_op", "message": format!("{other:?}") })
            }
        }
    }

    /// An envelope from a paired host, for this machine.
    fn receive(self: &Arc<Self>, from: &str, mut env: Envelope) -> RpcResult {
        let Address::Endpoint { .. } = env.from else {
            return Err(RpcError::app(
                "bad_envelope",
                "from must be an endpoint name",
            ));
        };
        env.from = env.from.with_host(Some(from));
        env.to = env.to.with_host(None);
        if env.is_expired(OffsetDateTime::now_utc()) {
            return Err(RpcError::app(
                "expired",
                format!("message {} expired", env.id),
            ));
        }
        self.cfg
            .limits
            .check_hops(&env)
            .map_err(|e| RpcError::app("hop_limit", e.to_string()))?;
        match env.kind {
            MessageKind::Reply | MessageKind::Error => {
                let Address::Endpoint { name, .. } = &env.to else {
                    return Err(RpcError::app(
                        "bad_envelope",
                        "a reply goes to an endpoint name",
                    ));
                };
                let store = self.store();
                if store.endpoint(name).map_err(store_err)?.is_none() {
                    return Err(RpcError::app(
                        "unknown_endpoint",
                        format!("no endpoint named {name}"),
                    ));
                }
                store.insert(&env, name).map_err(store_err)?;
                drop(store);
                self.notify.notify_waiters();
                Ok(json!({ "ok": true, "to_endpoint": name }))
            }
            MessageKind::Ask | MessageKind::Tell => {
                if self.store().message(env.id).map_err(store_err)?.is_some() {
                    // Sent again after a lost ack: delivered already.
                    return Ok(json!({ "ok": true, "duplicate": true }));
                }
                let (to_endpoint, woken) = self.deliver_local(&env, None)?;
                Ok(json!({ "ok": true, "to_endpoint": to_endpoint, "woken": woken }))
            }
        }
    }

    pub(super) fn pair(self: &Arc<Self>, p: Value) -> RpcResult {
        let p: PairParams = params(p)?;
        if !valid_label(&p.label) || p.label.parse::<AgentKind>().is_ok() {
            return Err(RpcError::invalid_params(
                "a host label is lowercase letters, digits and '-', and not an agent kind",
            ));
        }
        let fp = comos_mesh::normalize_fingerprint(&p.fingerprint).ok_or_else(|| {
            RpcError::invalid_params("fingerprint must be 64 hex digits (comos hosts shows it)")
        })?;
        if fp == self.mesh.net.fingerprint() {
            return Err(RpcError::invalid_params(
                "that is this machine's own fingerprint",
            ));
        }
        let host = self
            .store()
            .pair_host(&p.label, &fp, p.addr.as_deref(), OffsetDateTime::now_utc())
            .map_err(|e| RpcError::app("pair_failed", e.to_string()))?;
        {
            let mut t = self.mesh.trust.write().unwrap_or_else(|p| p.into_inner());
            t.retain(|_, l| *l != p.label);
            t.insert(fp, p.label.clone());
        }
        self.mesh.ensure_listening();
        if host.addr.is_some() {
            self.start_dialing(p.label.clone());
        }
        eprintln!("comosd: paired host {}", p.label);
        to_value(host)
    }

    pub(super) fn unpair(&self, p: Value) -> RpcResult {
        let p: LabelParams = params(p)?;
        let removed = self.store().unpair_host(&p.label).map_err(store_err)?;
        self.mesh
            .trust
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|_, l| *l != p.label);
        if let Some(c) = lock(&self.mesh.conns).remove(&p.label) {
            c.close(0u32.into(), b"unpaired");
        }
        Ok(json!({ "unpaired": removed }))
    }

    pub(super) fn hosts(&self) -> RpcResult {
        let hosts = self.store().hosts().map_err(store_err)?;
        let list: Vec<Value> = hosts
            .into_iter()
            .map(|h| {
                let connected = self.mesh.connection(&h.label).is_some();
                let queued = self.store().outbox(&h.label).map(|q| q.len()).unwrap_or(0);
                json!({
                    "label": h.label, "fingerprint": h.fingerprint, "addr": h.addr,
                    "paired_at": h.paired_at.unix_timestamp(), "connected": connected, "queued": queued,
                })
            })
            .collect();
        let listen = if self.mesh.listening.load(Ordering::SeqCst) {
            self.mesh.net.local_addr().ok().map(|a| a.to_string())
        } else {
            None
        };
        Ok(json!({
            "fingerprint": self.mesh.net.fingerprint(),
            "listen": listen,
            "hosts": list,
        }))
    }

    /// Live endpoints on a paired host.
    pub(super) async fn remote_peers(
        &self,
        host: &str,
        kind: Option<AgentKind>,
        project: Option<&str>,
    ) -> RpcResult {
        let conn = self
            .mesh
            .connection(host)
            .ok_or_else(|| RpcError::app("host_unreachable", format!("{host} is not connected")))?;
        let req = json!({ "op": "peers", "kind": kind, "project": project });
        let v = tokio::time::timeout(Duration::from_secs(15), comos_mesh::request(&conn, &req))
            .await
            .map_err(|_| RpcError::app("host_unreachable", format!("{host} did not answer")))?
            .map_err(|e| RpcError::app("host_unreachable", e.to_string()))?;
        if v["ok"] != json!(true) {
            return Err(RpcError::app(
                v["reason"].as_str().unwrap_or("refused"),
                v["message"].as_str().unwrap_or("").to_owned(),
            ));
        }
        let mut peers = v["peers"].as_array().cloned().unwrap_or_default();
        for p in &mut peers {
            if let Some(name) = p["name"].as_str() {
                p["address"] = json!(format!("{name}@{host}"));
            }
        }
        Ok(Value::Array(peers))
    }
}

#[cfg(test)]
mod tests {
    use super::valid_label;

    #[test]
    fn host_labels() {
        for ok in ["vps", "mac-mini", "h2"] {
            assert!(valid_label(ok), "{ok}");
        }
        for bad in ["", "VPS", "a.b", "a@b", "-x", "a b"] {
            assert!(!valid_label(bad), "{bad}");
        }
    }
}
