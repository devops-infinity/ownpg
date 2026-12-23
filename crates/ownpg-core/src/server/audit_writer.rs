use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::audit::{Decision, Entry, Sink, Transport, reason_of};
use crate::config::{AuditFailure, Settings};
use crate::engine::EndedHandle;
use crate::error::Error;
use crate::identity::PrincipalKind;
use crate::notices::{AUDIT_FILE_GONE, AUDIT_LOG, AUDIT_UPKEEP, NoticeBoard};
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
    notices: Arc<NoticeBoard>,
}

pub(super) type Unrecorded = String;

fn follow_the_log(sink: &Sink, notices: &NoticeBoard, failure: Option<&Error>) {
    let Some(error) = failure else {
        notices.recovered(
            &AUDIT_LOG,
            "the audit log is written again, and a line in it counts the calls that are missing",
        );
        return;
    };
    let effect = match sink.on_failure() {
        AuditFailure::Continue => "calls go on and are not recorded",
        AuditFailure::RefuseWrites => "the tools that can change something are refused",
        AuditFailure::RefuseAll => "every tool is refused",
    };
    notices.failing(
        AUDIT_LOG
            .report(&format!("the audit log cannot be written, so {effect}"))
            .because(&reason_of(error)),
    );
}

fn follow_the_upkeep(sink: &Sink, notices: &NoticeBoard) {
    if let Some(file) = sink.take_lost_file() {
        notices.happened(AUDIT_FILE_GONE.report(&format!(
            "the audit file {file} was removed or moved while the server wrote to it"
        )));
    }
    match sink.upkeep_trouble() {
        None => notices.recovered(&AUDIT_UPKEEP, "the audit files are cared for again"),
        Some(cause) => notices.failing(
            AUDIT_UPKEEP
                .report("the audit log is written, but its files cannot be cared for")
                .because(&cause),
        ),
    }
}

impl AuditWriter {
    pub(super) fn new(
        sink: Arc<Sink>,
        settings: Arc<Settings>,
        transport: Transport,
        is_superuser: bool,
        fallback_kind: PrincipalKind,
        notices: Arc<NoticeBoard>,
    ) -> Self {
        Self {
            sink,
            writes: tokio_util::task::TaskTracker::new(),
            handle_owners: Arc::new(Mutex::new(VecDeque::new())),
            settings,
            transport,
            is_superuser,
            fallback_kind,
            notices,
        }
    }

    pub(super) fn write(
        &self,
        audit_entry: Entry,
    ) -> tokio::task::JoinHandle<Result<(), Unrecorded>> {
        let sink = Arc::clone(&self.sink);
        let notices = Arc::clone(&self.notices);
        self.writes.spawn_blocking(move || {
            let recorded = sink.record(&audit_entry);
            follow_the_log(&sink, &notices, recorded.as_ref().err());
            follow_the_upkeep(&sink, &notices);
            if recorded.is_err() {
                notices.count_missing(&AUDIT_LOG, audit_entry.is_change);
            }
            recorded.map_err(|error| {
                tracing::error!(%error, "the audit line could not be written");
                reason_of(&error)
            })
        })
    }

    pub(super) fn start(&self) {
        let missing = self.notices.missing_of_an_earlier_run(&AUDIT_LOG);
        self.sink.expect_missing(missing.lines, missing.changes);
        self.tend();
    }

    pub(super) fn tend(&self) {
        let tended = self.sink.tend();
        follow_the_log(&self.sink, &self.notices, tended.as_ref().err());
        follow_the_upkeep(&self.sink, &self.notices);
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
                database: handle.database,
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
                is_change: false,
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
