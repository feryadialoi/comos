//! Every worker driver against the real CLI on this machine. Opt-in, spends tokens:
//!
//!     cargo test -p comos-workers --test live -- --ignored --nocapture
//!
//! Models default to this Mac's fast tier; override with COMOS_WORKER_MODEL_<KIND>.

use std::time::Duration;

use comos_proto::AgentKind;
use comos_workers::{Command, Event, Outcome, Spec, asks_approval, spawn};
use tokio::time::timeout;

fn model(kind: AgentKind) -> Option<String> {
    if let Ok(m) = std::env::var(format!(
        "COMOS_WORKER_MODEL_{}",
        kind.as_str().to_uppercase()
    )) {
        return Some(m).filter(|m| !m.is_empty());
    }
    match kind {
        AgentKind::Claude => Some("claude-haiku-5-5".into()),
        AgentKind::Agy => Some("gemini-3.8-flash-low".into()),
        AgentKind::Opencode => Some("claude-agent/haiku".into()),
        AgentKind::Pi => Some("opencode-go/claude-haiku-5-5".into()),
        AgentKind::Codex => None,
    }
}

async fn next_end(
    h: &mut comos_workers::Handle,
    log: &mut Vec<String>,
    approve: bool,
) -> Option<(Outcome, String)> {
    loop {
        let ev = timeout(Duration::from_secs(240), h.events.recv())
            .await
            .ok()??;
        log.push(format!("{ev:?}"));
        match ev {
            Event::TurnEnded {
                outcome,
                text,
                usage,
            } => {
                eprintln!("captured real turn end: outcome={outcome:?} usage={usage:?}");
                return Some((outcome, text));
            }
            Event::ApprovalNeeded { request, .. } if approve => {
                let _ = h.commands.send(Command::Answer {
                    request,
                    allow: true,
                    note: None,
                });
            }
            Event::Exited { .. } => return None,
            _ => {}
        }
    }
}

async fn exercise(kind: AgentKind, root: std::path::PathBuf) -> Result<String, String> {
    let cwd = root.join(kind.as_str());
    std::fs::create_dir_all(&cwd).map_err(|e| e.to_string())?;
    let mut h = spawn(&Spec {
        kind,
        program: kind.as_str().into(),
        cwd: cwd.clone(),
        model: model(kind),
        effort: None,
        mcp: None,
    })
    .map_err(|e| e.to_string())?;
    let mut log = Vec::new();
    let token = format!("tok-{kind}-ok");
    h.commands
        .send(Command::Prompt(format!("Reply with exactly: {token}")))
        .map_err(|e| e.to_string())?;
    match next_end(&mut h, &mut log, false).await {
        Some((Outcome::Done, t)) if t.contains(&token) => {}
        other => return Err(format!("prompt: {other:?} log: {log:?}")),
    }
    let mut approvals = 0;
    if asks_approval(kind) {
        h.commands.send(Command::Prompt("Use your shell tool to run exactly this command: touch approved-file ; then reply DONE.".into()))
            .map_err(|e| e.to_string())?;
        let end = next_end(&mut h, &mut log, true).await;
        approvals = log
            .iter()
            .filter(|l| l.starts_with("ApprovalNeeded"))
            .count();
        if !cwd.join("approved-file").exists() || approvals == 0 {
            return Err(format!(
                "approval: {end:?} approvals={approvals} log: {log:?}"
            ));
        }
    }
    h.commands
        .send(Command::Prompt(
            "Do not use any tools. Write a 3000-word essay about the history of rivers, in plain text.".into(),
        ))
        .map_err(|e| e.to_string())?;
    tokio::time::sleep(Duration::from_secs(6)).await;
    h.commands
        .send(Command::Cancel)
        .map_err(|e| e.to_string())?;
    match next_end(&mut h, &mut log, false).await {
        Some((Outcome::Cancelled, _)) => {}
        other => {
            return Err(format!(
                "cancel: {other:?} log tail: {:?}",
                &log[log.len().saturating_sub(4)..]
            ));
        }
    }
    // The session survives a cancel.
    h.commands
        .send(Command::Prompt("Reply with exactly: after-cancel".into()))
        .map_err(|e| e.to_string())?;
    match next_end(&mut h, &mut log, false).await {
        Some((Outcome::Done, t)) if t.contains("after-cancel") => {}
        other => return Err(format!("after cancel: {other:?}")),
    }
    let _ = h.kill.send(());
    Ok(format!(
        "prompt ok, approvals {approvals}, cancel ok, next turn ok"
    ))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs real agent CLIs and spends tokens"]
async fn every_driver_against_its_real_cli() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kinds: Vec<AgentKind> = match std::env::var("COMOS_WORKER_KINDS") {
        Ok(v) if !v.is_empty() => v.split(',').map(|k| k.parse().expect("kind")).collect(),
        _ => AgentKind::ALL.to_vec(),
    };
    let tasks: Vec<_> = kinds
        .iter()
        .map(|k| (*k, tokio::spawn(exercise(*k, dir.path().to_path_buf()))))
        .collect();
    let mut failed = 0;
    for (k, t) in tasks {
        match t.await.expect("join") {
            Ok(s) => eprintln!("[ok] {k}: {s}"),
            Err(e) => {
                failed += 1;
                eprintln!("[FAIL] {k}: {}", e.chars().take(1500).collect::<String>());
            }
        }
    }
    assert_eq!(failed, 0);
}
