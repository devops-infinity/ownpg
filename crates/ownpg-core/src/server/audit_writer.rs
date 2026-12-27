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

fn counted(count: u64, one: &str, many: &str) -> String {
    let noun = if count == 1 { one } else { many };
    format!("{count} {noun}")
}

fn follow_the_log(sink: &Sink, notices: &NoticeBoard, failure: Option<&Error>) {
    match failure {
        Some(error) => tell_of_the_failure(sink, notices, error),
        None if notices.is_failing(&AUDIT_LOG) => tell_of_the_end(sink, notices),
        None => {}
    }
}

fn tell_of_the_end(sink: &Sink, notices: &NoticeBoard) {
    let missing = notices.take_missing_of_dead_runs(&AUDIT_LOG);
    sink.expect_missing(missing.lines, missing.changes);
    if let Err(error) = sink.tend() {
        tell_of_the_failure(sink, notices, &error);
        return;
    }
    if sink.is_degraded() {
        return;
    }
    let ended = if notices.missing_so_far(&AUDIT_LOG).is_nothing() {
        "the audit log is written again, and no call is missing in it"
    } else {
        "the audit log is written again, and a line in it counts the calls that are missing"
    };
    notices.recovered(&AUDIT_LOG, ended);
}

fn tell_that_the_log_is_off(notices: &NoticeBoard) {
    if notices.is_failing(&AUDIT_LOG) {
        let _ = notices.take_missing_of_dead_runs(&AUDIT_LOG);
        let missing = notices.missing_so_far(&AUDIT_LOG);
        let ended = if missing.is_nothing() {
            "the audit log is off now".to_owned()
        } else {
            format!(
                "the audit log is off now; {} not recorded, {} among them, and no line of the log counts them",
                counted(missing.lines, "call was", "calls were"),
                counted(missing.changes, "change", "changes")
            )
        };
        notices.recovered(&AUDIT_LOG, &ended);
    }
    notices.recovered(
        &AUDIT_UPKEEP,
        "the audit log is off now, so its files are left as they are",
    );
}

fn tell_of_the_failure(sink: &Sink, notices: &NoticeBoard, error: &Error) {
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
    if let Some(loss) = sink.take_loss() {
        notices.happened(AUDIT_FILE_GONE.report(&loss));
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
            if !sink.is_enabled() {
                return Ok(());
            }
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
        if self.sink.is_enabled() {
            let missing = self.notices.take_missing_of_dead_runs(&AUDIT_LOG);
            self.sink.expect_missing(missing.lines, missing.changes);
        }
        self.tend();
    }

    pub(super) fn tend(&self) {
        if !self.sink.is_enabled() {
            tell_that_the_log_is_off(&self.notices);
            return;
        }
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::config::{AppPaths, Environment, FlagLayer, Sources, resolve};
    use crate::notices::Problem;

    fn settings(folder: &Path, log: &Path, is_on: bool) -> Arc<Settings> {
        let env = Environment::default()
            .with_var("OWNPG_DATABASE", "app")
            .with_var("OWNPG_HOST", "127.0.0.1")
            .with_var("OWNPG_USER", "tester")
            .with_var("OWNPG_AUDIT", if is_on { "true" } else { "false" })
            .with_var("OWNPG_AUDIT_PATH", log.to_str().unwrap());
        let settings = resolve(
            FlagLayer::default(),
            Sources {
                env: &env,
                paths: AppPaths::from_base(folder.join("config"), folder.join("data")),
                keychain: None,
            },
        )
        .unwrap()
        .0;
        Arc::new(settings)
    }

    fn started(settings: &Arc<Settings>) -> AuditWriter {
        let sink = Sink::open(&settings.audit, &settings.paths.data_dir, None).unwrap();
        let writer = AuditWriter::new(
            Arc::new(sink),
            Arc::clone(settings),
            Transport::Stdio,
            false,
            PrincipalKind::Local,
            Arc::new(NoticeBoard::open(settings)),
        );
        writer.start();
        writer
    }

    fn lose(writer: &AuditWriter, changes: &[bool]) {
        for is_change in changes {
            let failure = Error::AuditUnwritable {
                path: "audit.jsonl".into(),
                source: std::io::ErrorKind::StorageFull.into(),
            };
            follow_the_log(&writer.sink, &writer.notices, Some(&failure));
            writer.notices.count_missing(&AUDIT_LOG, *is_change);
        }
    }

    fn told(writer: &AuditWriter) -> Vec<Problem> {
        writer.notices.take_news_for("ana", &[])
    }

    fn gaps(log: &Path) -> Vec<(u64, u64)> {
        std::fs::read_to_string(log)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|line| line["marker"] == "gap")
            .map(|line| {
                (
                    line["dropped"].as_u64().unwrap(),
                    line["dropped_changes"].as_u64().unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn a_log_that_is_switched_off_says_how_many_calls_it_lost_and_claims_no_line() {
        let folder = tempfile::tempdir().unwrap();
        let log = folder.path().join("audit.jsonl");
        let first = started(&settings(folder.path(), &log, true));
        lose(&first, &[true, true, false]);
        assert_eq!(told(&first).len(), 1);
        drop(first);
        let second = started(&settings(folder.path(), &log, false));
        let news = told(&second);
        assert_eq!(news.len(), 1, "{news:?}");
        assert!(!news[0].is_open);
        assert!(
            news[0]
                .message
                .contains("3 calls were not recorded, 2 changes among them"),
            "{news:?}"
        );
        assert!(!news[0].message.contains("written again"), "{news:?}");
        assert!(gaps(&log).is_empty());
    }

    #[test]
    fn the_calls_that_dead_servers_lost_reach_one_line_of_the_server_that_goes_on() {
        let folder = tempfile::tempdir().unwrap();
        let log = |name: &str| folder.path().join(format!("{name}.jsonl"));
        let of = |name: &str| started(&settings(folder.path(), &log(name), true));
        let (first, second, third) = (of("a"), of("b"), of("c"));
        lose(&first, &[true, false]);
        lose(&second, &[true]);
        third.tend();
        assert!(gaps(&log("c")).is_empty(), "both servers still run");
        drop(first);
        drop(second);
        third.notices.refresh();
        third.tend();
        assert_eq!(gaps(&log("c")), [(3, 2)]);
        third.tend();
        assert_eq!(gaps(&log("c")).len(), 1, "each call is counted once");
        assert!(third.notices.opening_problems("ana").is_empty());
        let fourth = of("d");
        assert!(gaps(&log("d")).is_empty());
        drop(fourth);
    }

    #[test]
    fn a_restart_counts_the_calls_that_the_dead_run_lost() {
        let folder = tempfile::tempdir().unwrap();
        let log = folder.path().join("audit.jsonl");
        let settings = settings(folder.path(), &log, true);
        let first = started(&settings);
        lose(&first, &[true]);
        assert_eq!(told(&first).len(), 1);
        drop(first);
        let second = started(&settings);
        assert_eq!(gaps(&log), [(1, 1)]);
        let news = told(&second);
        assert!(
            news[0]
                .message
                .contains("a line in it counts the calls that are missing"),
            "{news:?}"
        );
    }

    #[test]
    fn a_failure_that_cost_no_line_ends_without_a_word_about_missing_calls() {
        let folder = tempfile::tempdir().unwrap();
        let log = folder.path().join("audit.jsonl");
        let writer = started(&settings(folder.path(), &log, true));
        let failure = Error::AuditUnwritable {
            path: "audit.jsonl".into(),
            source: std::io::ErrorKind::StorageFull.into(),
        };
        follow_the_log(&writer.sink, &writer.notices, Some(&failure));
        assert_eq!(told(&writer).len(), 1);
        writer.tend();
        let news = told(&writer);
        assert!(news[0].message.contains("no call is missing"), "{news:?}");
    }
}
