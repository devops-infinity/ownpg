use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::kinds::{Lifetime, ProblemKind, ProblemLevel, WhoCanFix};
use crate::tied_programs::StartedProgram;

const MAX_TEXT_CHARS: usize = 400;
pub(super) const PROCESS_ENDED: &str = "its server process ended";
const OUTCOME_UNKNOWN: &str =
    "whether it took effect is not known, so look before you send it again";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum NoticeState {
    Running,
    Failing,
    Happened,
    Interrupted,
    Recovered,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NoticeCall {
    pub tool: String,
    pub arguments: Map<String, Value>,
    pub reason: String,
}

impl NoticeCall {
    #[must_use]
    pub fn new(tool: &str, arguments: &Value, reason: impl Into<String>) -> Self {
        Self {
            tool: tool.to_owned(),
            arguments: arguments.as_object().cloned().unwrap_or_default(),
            reason: reason.into(),
        }
    }

    fn after_a_program_that_went_on(self) -> Self {
        let new_database = (self.tool == crate::tool_specs::PG_DATABASE.name)
            .then(|| self.arguments.get("name").cloned())
            .flatten();
        match new_database {
            Some(name) => Self::new(
                crate::tool_specs::PG_LIST_OBJECTS.name,
                &serde_json::json!({"database": name}),
                "shows whether the new database is whole",
            ),
            None => self,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Problem {
    pub code: String,
    pub level: ProblemLevel,
    pub area: String,
    pub message: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub effect: String,
    pub is_open: bool,
    pub first_at: String,
    pub last_at: String,
    pub count: u64,
    pub who_can_fix: WhoCanFix,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub remedy: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    pub version: String,
    #[serde(rename = "nextCall", skip_serializing_if = "Option::is_none")]
    pub next_call: Option<NoticeCall>,
}

fn without_folders(text: &str) -> String {
    text.split_inclusive(char::is_whitespace)
        .map(|word| {
            let start = word.len() - word.trim_start_matches(['`', '\'', '"', '(']).len();
            let (lead, path) = word.split_at(start);
            if !path.starts_with('/') || path.matches('/').count() < 2 {
                return word.to_owned();
            }
            let name = path.rsplit('/').next().unwrap_or_default();
            format!("{lead}{name}")
        })
        .collect()
}

impl Problem {
    pub fn hide_local_folders(&mut self) {
        self.message = without_folders(&self.message);
        self.remedy = without_folders(&self.remedy);
    }

    #[must_use]
    pub fn line(&self) -> String {
        if self.level == ProblemLevel::Recovered {
            return format!("{} (recovered: {})", self.message, self.code);
        }
        let times = if self.count > 1 {
            format!(", {} times", self.count)
        } else {
            String::new()
        };
        let mut line = format!(
            "{} ({}: {}, since {}{times}).",
            self.message.trim_end_matches('.'),
            self.level.as_str(),
            self.code,
            self.first_at
        );
        if !self.effect.is_empty() {
            line.push_str(&format!(" Effect: {}.", self.effect));
        }
        if !self.remedy.is_empty() {
            line.push_str(&format!(
                " Fix ({}): {}.",
                self.who_can_fix.as_str(),
                self.remedy.trim_end_matches('.')
            ));
        }
        line
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct RunningCall {
    pub what: String,
    pub since: String,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub(super) kind: &'static ProblemKind,
    pub(super) topic: String,
    pub(super) message: String,
    pub(super) cause: Option<String>,
    pub(super) effect: String,
    pub(super) remedy: String,
    pub(super) place: Option<String>,
    pub(super) caller: Option<String>,
    pub(super) next_call: Option<NoticeCall>,
    pub(super) is_news: bool,
    who_can_fix: WhoCanFix,
}

fn over_at(kind: &ProblemKind, now: u64) -> Option<u64> {
    match kind.lifetime {
        Lifetime::Hours(hours) => Some(now.saturating_add(hours.saturating_mul(3_600))),
        Lifetime::UntilSolved | Lifetime::WithItsProcess => None,
    }
}

impl ProblemKind {
    #[must_use]
    pub fn report(&'static self, message: &str) -> Report {
        Report {
            kind: self,
            topic: self.code.to_owned(),
            message: cleaned(message),
            cause: None,
            effect: self.effect.to_owned(),
            remedy: self.remedy.to_owned(),
            place: None,
            caller: None,
            next_call: None,
            is_news: false,
            who_can_fix: self.who_can_fix,
        }
    }
}

impl Report {
    #[must_use]
    pub fn told_as_news(mut self) -> Self {
        self.is_news = true;
        self
    }

    #[must_use]
    pub fn because(mut self, cause: &str) -> Self {
        self.cause = Some(cleaned(cause)).filter(|cause| !cause.is_empty());
        self
    }

    #[must_use]
    pub fn with_effect(mut self, effect: &str) -> Self {
        effect.clone_into(&mut self.effect);
        self
    }

    #[must_use]
    pub fn with_remedy(mut self, remedy: &str) -> Self {
        self.remedy = cleaned(remedy);
        self
    }

    #[must_use]
    pub fn fixed_by(mut self, who: WhoCanFix) -> Self {
        self.who_can_fix = who;
        self
    }

    #[must_use]
    pub fn at_place(mut self, place: &str) -> Self {
        self.topic = format!("{}@{place}", self.kind.code);
        self.place = Some(place.to_owned());
        self
    }

    #[must_use]
    pub fn of_caller(mut self, caller: &str, what: &str) -> Self {
        self.topic = format!("{}@{caller}/{what}", self.kind.code);
        self.caller = Some(caller.to_owned());
        self
    }

    #[must_use]
    pub fn offering(mut self, next_call: NoticeCall) -> Self {
        self.next_call = Some(next_call);
        self
    }

    #[must_use]
    pub fn topic(&self) -> &str {
        &self.topic
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Record {
    #[serde(default)]
    id: String,
    pub(super) topic: String,
    pub(super) code: String,
    pub(super) area: String,
    pub(super) level: ProblemLevel,
    pub(super) who_can_fix: WhoCanFix,
    pub(super) state: NoticeState,
    pub(super) message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cause: Option<String>,
    #[serde(default)]
    pub(super) effect: String,
    #[serde(default)]
    pub(super) remedy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) place: Option<String>,
    pub(super) version: String,
    pub(super) first_at_seconds: u64,
    pub(super) last_at_seconds: u64,
    pub(super) changed_at_seconds: u64,
    pub(super) count: u64,
    #[serde(default)]
    pub(super) events: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) solved_at_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) is_over: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) is_folded: bool,
    #[serde(default)]
    pub(super) ends_with_its_process: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) caller: Option<String>,
    #[serde(skip)]
    pub(super) call: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) program: Option<StartedProgram>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) next_call: Option<NoticeCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) next_call_when_ended: Option<NoticeCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) audience: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) told: Vec<String>,
    #[serde(default, skip_serializing_if = "Missing::is_nothing")]
    pub(super) missing: Missing,
    #[serde(skip)]
    pub(super) uncounted: Missing,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Missing {
    pub lines: u64,
    pub changes: u64,
}

impl Missing {
    pub(crate) fn is_nothing(&self) -> bool {
        *self == Self::default()
    }

    pub(super) fn add(&mut self, other: Self) {
        self.lines = self.lines.saturating_add(other.lines);
        self.changes = self.changes.saturating_add(other.changes);
    }

    fn take_off(&mut self, other: Self) {
        self.lines = self.lines.saturating_sub(other.lines);
        self.changes = self.changes.saturating_sub(other.changes);
    }
}

pub(super) fn shown_time(seconds: u64) -> String {
    i64::try_from(seconds)
        .ok()
        .and_then(|seconds| time::OffsetDateTime::from_unix_timestamp(seconds).ok())
        .and_then(|moment| {
            moment
                .format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_default()
}

pub(super) fn cleaned(text: &str) -> String {
    let without_secrets = crate::secrets::text_without_secrets(text);
    crate::shape::cut_graphemes(&crate::shape::sanitize(&without_secrets), MAX_TEXT_CHARS)
}

impl Record {
    pub(super) fn new(report: Report, state: NoticeState, now: u64) -> Self {
        Self {
            id: super::new_run(),
            topic: report.topic,
            code: report.kind.code.to_owned(),
            area: report.kind.area.to_owned(),
            level: report.kind.level,
            who_can_fix: report.who_can_fix,
            state,
            message: report.message,
            cause: report.cause,
            effect: report.effect,
            remedy: report.remedy,
            place: report.place,
            version: crate::VERSION.to_owned(),
            first_at_seconds: now,
            last_at_seconds: now,
            changed_at_seconds: now,
            count: 1,
            events: 1,
            solved_at_seconds: over_at(report.kind, now),
            is_over: false,
            is_folded: false,
            ends_with_its_process: report.kind.lifetime == Lifetime::WithItsProcess,
            run: None,
            caller: report.caller,
            call: None,
            program: None,
            next_call: report.next_call,
            next_call_when_ended: None,
            audience: None,
            told: Vec::new(),
            missing: Missing::default(),
            uncounted: Missing::default(),
        }
    }

    pub(super) fn repeat(&mut self, report: Report, now: u64) -> bool {
        let is_known = self.cause == report.cause && self.message == report.message;
        self.count = self.count.saturating_add(1);
        self.last_at_seconds = now;
        self.level = report.kind.level;
        self.who_can_fix = report.who_can_fix;
        self.solved_at_seconds = over_at(report.kind, now);
        self.message = report.message;
        self.cause = report.cause;
        self.effect = report.effect;
        self.remedy = report.remedy;
        self.next_call = report.next_call;
        crate::VERSION.clone_into(&mut self.version);
        if !is_known {
            self.changed_at_seconds = now;
        }
        is_known
    }

    pub(super) fn tell_again(&mut self, now: u64) {
        self.told.clear();
        self.audience = None;
        self.is_over = false;
        self.events = self.events.saturating_add(1);
        self.changed_at_seconds = now;
    }

    pub(super) fn run_out(&mut self, now: u64) {
        if self.state == NoticeState::Happened && self.solved_at_seconds.is_some_and(|at| at <= now)
        {
            self.is_over = true;
            self.solved_at_seconds = None;
            self.audience = Some(Vec::new());
        }
    }

    pub(super) fn adopt(&mut self, run: &str) {
        if self.run.as_deref() != Some(run) {
            self.run = Some(run.to_owned());
            self.uncounted = self.missing;
        }
    }

    pub(super) fn leave_to_the_other_run(&mut self) {
        self.missing.take_off(self.uncounted);
        self.uncounted = Missing::default();
        self.id = super::new_run();
    }

    pub(super) fn fold(&mut self, now: u64) -> Missing {
        let missing = self.missing;
        let message = self.message.clone();
        self.end(&message, now);
        self.is_folded = true;
        missing
    }

    pub(super) fn follow_the_stored(&mut self, mut stored: Self, own_run: &str) {
        let is_own = |record: &Self| record.run.as_deref() == Some(own_run);
        if self.state != stored.state {
            if !is_own(&stored) && stored.is_later_than(self) {
                *self = stored;
            }
            return;
        }
        if stored.events > self.events && !is_own(self) {
            *self = stored;
            return;
        }
        if stored.events < self.events {
            return;
        }
        let has_an_owner = self.run.is_some() || stored.run.is_some();
        let is_newer = stored.last_at_seconds > self.last_at_seconds;
        if !is_own(self) && (has_an_owner || is_newer) {
            std::mem::swap(self, &mut stored);
        }
        for name in stored.told {
            if !self.told.contains(&name) {
                self.told.push(name);
            }
        }
    }

    pub(super) fn is_same_event(&self, other: &Self) -> bool {
        self.id == other.id
            && self.topic == other.topic
            && self.first_at_seconds == other.first_at_seconds
            && self.caller == other.caller
    }

    pub(super) fn is_later_than(&self, other: &Self) -> bool {
        let order = |record: &Self| {
            let has_ended = matches!(
                record.state,
                NoticeState::Interrupted | NoticeState::Recovered
            );
            (record.changed_at_seconds, has_ended)
        };
        order(self) > order(other)
    }

    pub(super) fn is_told_in_every_session(&self) -> bool {
        self.level.is_told_in_every_session() || self.code == super::ACCESS_SETTINGS.code
    }

    pub(super) fn is_open(&self) -> bool {
        match self.state {
            NoticeState::Failing => true,
            NoticeState::Happened => !self.is_over && self.is_told_in_every_session(),
            NoticeState::Running | NoticeState::Interrupted | NoticeState::Recovered => false,
        }
    }

    pub(super) fn may_be_seen_by(&self, caller: &str) -> bool {
        !self.is_folded && self.caller.as_deref().is_none_or(|owner| owner == caller)
    }

    pub(super) fn is_known_only_here(&self) -> bool {
        (self.state == NoticeState::Happened && self.is_open()) || !self.missing.is_nothing()
    }

    pub(super) fn waits_for_its_end(&self) -> bool {
        self.is_open() && super::KINDS.iter().any(|kind| kind.code == self.code)
    }

    pub(super) fn concerns(&self, caller: &str) -> bool {
        self.may_be_seen_by(caller)
            && self
                .audience
                .as_ref()
                .is_none_or(|audience| audience.iter().any(|name| name == caller))
    }

    pub(super) fn is_untold_to(&self, caller: &str) -> bool {
        self.state != NoticeState::Running
            && self.concerns(caller)
            && !self.told.iter().any(|name| name == caller)
    }

    pub(super) fn end(&mut self, message: &str, now: u64) {
        self.state = NoticeState::Recovered;
        self.level = ProblemLevel::Recovered;
        self.message = cleaned(message);
        self.cause = None;
        self.changed_at_seconds = now;
        self.last_at_seconds = now;
        self.solved_at_seconds = None;
        if !self.ends_with_its_process {
            self.run = None;
        }
        self.next_call = None;
        self.missing = Missing::default();
        self.uncounted = Missing::default();
        self.audience = Some(std::mem::take(&mut self.told));
    }

    pub(super) fn close_after_its_process(&mut self) {
        if self.state == NoticeState::Failing && self.code == super::START.code {
            self.state = NoticeState::Happened;
        }
    }

    pub(super) fn cut_off(&mut self, cause: &str, now: u64) {
        self.state = NoticeState::Interrupted;
        self.message = format!(
            "{}, started at {}, was cut off",
            self.message,
            shown_time(self.first_at_seconds)
        );
        if self.next_call.is_none() && self.code == super::WORK.code && cause == PROCESS_ENDED {
            OUTCOME_UNKNOWN.clone_into(&mut self.effect);
        }
        self.cause = Some(cause.to_owned());
        self.changed_at_seconds = now;
        self.last_at_seconds = now;
        self.run = None;
        self.told.clear();
        if cause == PROCESS_ENDED {
            self.follow_its_program(now);
        } else {
            self.program = None;
        }
    }

    pub(super) fn follow_its_program(&mut self, now: u64) -> bool {
        if self.state != NoticeState::Interrupted {
            return false;
        }
        let Some(program) = &self.program else {
            return false;
        };
        let name = &program.name;
        if program.is_running() {
            let cause = if program.is_tied {
                format!(
                    "{PROCESS_ENDED}; {name} was told to end with it and still runs as process {}",
                    program.pid
                )
            } else {
                format!(
                    "{PROCESS_ENDED}, and {name} still runs by itself as process {}",
                    program.pid
                )
            };
            if self.cause.as_ref() == Some(&cause) {
                return false;
            }
            self.cause = Some(cause);
            self.effect = format!("{name} goes on with the work, so its result can change");
            "wait until it has ended, then look at what is there; do not start the same work beside it"
                .clone_into(&mut self.remedy);
            self.next_call_when_ended = self.next_call.replace(NoticeCall::new(
                crate::tool_specs::PG_ACTIVITY.name,
                &serde_json::json!({}),
                format!("shows what {name} does in the database"),
            ));
            return true;
        }
        if let Some(next_call) = self.next_call_when_ended.take() {
            self.next_call = Some(next_call);
            super::WORK.effect.clone_into(&mut self.effect);
            super::WORK.remedy.clone_into(&mut self.remedy);
        }
        if program.is_tied {
            self.cause = Some(format!("{PROCESS_ENDED}, and {name} was ended with it"));
        } else {
            self.cause = Some(format!(
                "{PROCESS_ENDED}, and {name} went on by itself and has ended since"
            ));
            self.effect = format!("{name} can have finished the work, or not");
            self.next_call = self
                .next_call
                .take()
                .map(NoticeCall::after_a_program_that_went_on);
        }
        self.program = None;
        self.changed_at_seconds = now;
        self.last_at_seconds = now;
        self.events = self.events.saturating_add(1);
        self.told.clear();
        true
    }

    pub(super) fn sentence(&self) -> String {
        match &self.cause {
            Some(cause) => format!("{}: {cause}", self.message),
            None => self.message.clone(),
        }
    }

    pub(super) fn problem(&self) -> Problem {
        let has_ended = self.state == NoticeState::Recovered;
        let unless_ended = |text: &str| {
            if has_ended {
                String::new()
            } else {
                text.to_owned()
            }
        };
        Problem {
            code: self.code.clone(),
            level: self.level,
            area: self.area.clone(),
            message: self.sentence(),
            effect: unless_ended(&self.effect),
            is_open: self.is_open(),
            first_at: shown_time(self.first_at_seconds),
            last_at: shown_time(self.last_at_seconds),
            count: self.count,
            who_can_fix: self.who_can_fix,
            remedy: unless_ended(&self.remedy),
            place: self.place.clone(),
            version: self.version.clone(),
            next_call: self.next_call.clone(),
        }
    }

    pub(super) fn running_call(&self) -> RunningCall {
        RunningCall {
            what: self.message.clone(),
            since: shown_time(self.first_at_seconds),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_cut_off_call_says_what_became_of_its_program() {
        let cut_off = |pid: u32, is_tied: bool, started_at: Option<&str>| {
            let mut record = Record::new(
                super::super::WORK.report("pg_restore (new_database copy)"),
                NoticeState::Running,
                1,
            );
            record.program = Some(StartedProgram {
                name: "pg_restore".to_owned(),
                pid,
                started_at: started_at.map(str::to_owned),
                is_tied,
            });
            record.next_call = Some(NoticeCall::new(
                "pg_database",
                &serde_json::json!({"operation": "drop", "name": "copy"}),
                "removes the half-filled database",
            ));
            record.cut_off(PROCESS_ENDED, 2);
            record
        };
        let tied = cut_off(1, true, None).problem();
        assert!(tied.message.contains("was ended with it"), "{tied:?}");
        assert_eq!(tied.next_call.unwrap().tool, "pg_database");
        let free = cut_off(1, false, None).problem();
        assert!(free.message.contains("has ended since"), "{free:?}");
        let look = free.next_call.unwrap();
        assert_eq!(look.tool, "pg_list_objects");
        assert_eq!(look.arguments["database"], "copy");

        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap();
        let mark = stat
            .rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .nth(19)
            .unwrap();
        let mut running = cut_off(child.id(), false, Some(mark));
        let told = running.problem();
        assert!(
            told.message.contains(&format!("process {}", child.id())),
            "{told:?}"
        );
        assert_eq!(told.next_call.unwrap().tool, "pg_activity");
        running.told.push("ana".to_owned());
        assert!(!running.follow_its_program(3), "nothing changed");
        assert!(!running.is_untold_to("ana"));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(running.follow_its_program(4));
        assert!(running.is_untold_to("ana"), "its end is news");
        assert_eq!(running.problem().next_call.unwrap().tool, "pg_list_objects");
    }

    #[test]
    fn a_remote_caller_reads_the_file_name_and_not_its_folder() {
        for (text, shown) in [
            (
                "run chmod 600 `/home/ana/.pgpass` now",
                "run chmod 600 `.pgpass` now",
            ),
            ("(/srv/data/a.json) is damaged", "(a.json) is damaged"),
            (
                "reconnect (/mcp in Claude Code)",
                "reconnect (/mcp in Claude Code)",
            ),
            ("a/b and 1/2", "a/b and 1/2"),
        ] {
            assert_eq!(without_folders(text), shown);
        }
    }
}
