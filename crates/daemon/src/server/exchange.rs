//! The message plane beyond send and reply, DESIGN.md sections 5.1 and 5.2: where an ask is
//! (its state and progress), and the receipts that carry both back to the host that asked.

use comos_proto::AskState;
use comos_store::StoredMessage;

use super::*;

impl Daemon {
    /// What a waiter on `thread` learns about its asks there that are still open: their
    /// `state`, for one ask (DESIGN.md section 5.1).
    pub(super) fn ask_status(
        &self,
        caller: &str,
        thread: Uuid,
    ) -> Result<serde_json::Map<String, Value>, RpcError> {
        let asks = self.store().asks_from(thread, caller).map_err(store_err)?;
        let open: Vec<&StoredMessage> = asks
            .iter()
            .filter(|m| m.state.is_some_and(AskState::is_open))
            .collect();
        let mut out = serde_json::Map::new();
        if let [one] = open.as_slice() {
            out.insert("state".into(), json!(one.state));
        }
        Ok(out)
    }

    /// The target took these messages (a wait, an inbox, a nudge): an ask among them that came
    /// from a paired host is `read` there too.
    pub(super) fn took(self: &Arc<Self>, msgs: &[StoredMessage]) {
        for m in msgs {
            if m.envelope.kind == MessageKind::Ask {
                self.receipt(&m.envelope, Some(AskState::Read), None);
            }
        }
    }

    /// Tell the host an ask came from that it moved (DESIGN.md section 5.1). Nothing for a
    /// local ask; best effort for a remote one.
    pub(super) fn receipt(
        self: &Arc<Self>,
        ask: &Envelope,
        state: Option<AskState>,
        progress: Option<&str>,
    ) {
        let Address::Endpoint {
            host: Some(host), ..
        } = &ask.from
        else {
            return;
        };
        let mut r = json!({ "op": "receipt", "id": ask.id });
        if let Some(s) = state {
            r["state"] = json!(s);
        }
        if let Some(p) = progress {
            r["progress"] = json!(p);
        }
        self.send_receipt(host, r);
    }
}
