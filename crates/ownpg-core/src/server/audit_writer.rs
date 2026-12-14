use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::audit::{Decision, Entry, Sink, Transport};
use crate::config::Settings;
use crate::engine::EndedHandle;
use crate::identity::PrincipalKind;
use crate::tool_specs;
use crate::tools::{Outcome, Reply};

use super::{HANDLE_OWNER_CAP, SERVER_REQUEST_ID};

#[derive(Clone)]
pub(super) struct AuditWriter {
    sink: Arc<Sink>,
    writes: tokio_util::task::TaskTracker,
    handle_owners: Arc<Mutex<VecDeque<(String, PrincipalKind)>>>,
    settings: Arc<Settings>,
    transport: Transport,
    is_superuser: bool,
    fallback_kind: PrincipalKind,
}

impl AuditWriter {
    pub(super) fn new(
        sink: Arc<Sink>,
        settings: Arc<Settings>,
        transport: Transport,
        is_superuser: bool,
        fallback_kind: PrincipalKind,
    ) -> Self {
        Self {
            sink,
            writes: tokio_util::task::TaskTracker::new(),
            handle_owners: Arc::new(Mutex::new(VecDeque::new())),
            settings,
            transport,
            is_superuser,
            fallback_kind,
        }
    }

    pub(super) fn write(&self, audit_entry: Entry) {
        let sink = Arc::clone(&self.sink);
        self.writes.spawn_blocking(move || {
            if let Err(error) = sink.record(&audit_entry) {
                tracing::error!(%error, "the audit line could not be written");
            }
        });
    }

    pub(super) fn follow_transaction(&self, outcome: &Outcome, kind: PrincipalKind) {
        let facts = match outcome {
            Ok(Reply::Output(output)) => &output.facts,
            Ok(Reply::InputRequired(_)) => return,
            Err(failure) => failure.facts(),
        };
        let Some(handle) = &facts.handle_id else {
            return;
        };
        let Ok(mut owners) = self.handle_owners.lock() else {
            return;
        };
        match facts.operation.as_deref() {
            Some("begin") if outcome.is_ok() => {
                while owners.len() >= HANDLE_OWNER_CAP {
                    owners.pop_front();
                }
                owners.push_back((handle.clone(), kind));
            }
            Some("commit" | "rollback") => owners.retain(|(id, _)| id != handle),
            _ => {}
        }
    }

    pub(super) fn record_ended(&self, ended_handles: Vec<EndedHandle>) {
        for handle in ended_handles {
            let kind = self
                .handle_owners
                .lock()
                .ok()
                .and_then(|mut owners| {
                    let index = owners.iter().position(|(id, _)| *id == handle.id)?;
                    owners.remove(index).map(|(_, kind)| kind)
                })
                .unwrap_or(self.fallback_kind);
            self.write(Entry {
                request_id: SERVER_REQUEST_ID.to_owned(),
                call_id: None,
                tool: tool_specs::PG_TRANSACTION.name.to_owned(),
                operation: Some(handle.state.as_str().to_owned()),
                mode: self.settings.mode.value,
                transport: self.transport,
                principal: handle.principal,
                principal_kind: kind,
                database: self.settings.database.value.clone(),
                schema: self.settings.schema.value.clone(),
                statement_class: None,
                statement_hash: None,
                statement: None,
                relations: Vec::new(),
                decision: Decision::Allowed,
                rule: Some(handle.reason.as_str().to_owned()),
                handle_id: Some(handle.id),
                cursor_id: None,
                duration_ms: 0,
                row_count: None,
                rows_affected: None,
                truncated: false,
                outcome: None,
                superuser: self.is_superuser,
            });
        }
    }

    pub(super) fn close(&self) {
        self.writes.close();
    }

    pub(super) async fn wait(&self) {
        self.writes.wait().await;
    }
}
