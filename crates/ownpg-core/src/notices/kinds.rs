use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProblemLevel {
    DataLost,
    Damaged,
    Failed,
    Reduced,
    Recovered,
}

impl ProblemLevel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DataLost => "data_lost",
            Self::Damaged => "damaged",
            Self::Failed => "failed",
            Self::Reduced => "reduced",
            Self::Recovered => "recovered",
        }
    }

    pub(super) const fn is_told_in_every_session(self) -> bool {
        matches!(self, Self::DataLost | Self::Damaged)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WhoCanFix {
    Agent,
    Operator,
    ToolItself,
    Developer,
}

impl WhoCanFix {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Operator => "operator",
            Self::ToolItself => "tool_itself",
            Self::Developer => "developer",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Lifetime {
    UntilSolved,
    WithItsProcess,
    Hours(u64),
}

#[derive(Debug, PartialEq, Eq)]
pub struct ProblemKind {
    pub code: &'static str,
    pub area: &'static str,
    pub level: ProblemLevel,
    pub who_can_fix: WhoCanFix,
    pub effect: &'static str,
    pub remedy: &'static str,
    pub(super) remedy_over_http: Option<&'static str>,
    pub(super) lifetime: Lifetime,
}

impl ProblemKind {
    pub(super) fn is_news_only_when_it_changed(&self) -> bool {
        [&LOGIN_WARNING, &BACKUP_POLICY, &RUN_ONCE_DAMAGED].contains(&self)
    }
}

const fn kind(
    code: &'static str,
    area: &'static str,
    level: ProblemLevel,
    who_can_fix: WhoCanFix,
    effect: &'static str,
    remedy: &'static str,
) -> ProblemKind {
    ProblemKind {
        code,
        area,
        level,
        who_can_fix,
        effect,
        remedy,
        remedy_over_http: None,
        lifetime: Lifetime::UntilSolved,
    }
}

const fn lasting(kind: ProblemKind, lifetime: Lifetime) -> ProblemKind {
    ProblemKind { lifetime, ..kind }
}

const fn of_its_process(kind: ProblemKind) -> ProblemKind {
    lasting(kind, Lifetime::WithItsProcess)
}

const fn with_http_remedy(kind: ProblemKind, remedy: &'static str) -> ProblemKind {
    ProblemKind {
        remedy_over_http: Some(remedy),
        ..kind
    }
}

use ProblemLevel::{Damaged, DataLost, Failed, Reduced};
use WhoCanFix::{Agent, Developer, Operator, ToolItself};

const RIGHT_FILE: &str = "correct the file named here; the next call reads it again";

pub static ALERT_RULES: ProblemKind = kind(
    "alert_rules.unreadable",
    "alert rules",
    Damaged,
    Operator,
    "pg_alerts does not see the newest rules",
    RIGHT_FILE,
);
pub static AUDIT_FILE_GONE: ProblemKind = lasting(
    kind(
        "audit_log.gone",
        "audit log",
        DataLost,
        Operator,
        "the lines written before are no longer there; the log goes on from the last one",
        "find out who removed, moved, or emptied the file, and bring its lines back from a copy when they are needed; OwnPG closes and removes its audit files itself, so keep any other log rotation away from them",
    ),
    Lifetime::Hours(24 * 7),
);
pub static AUDIT_LOG: ProblemKind = kind(
    "audit_log.unwritten",
    "audit log",
    Reduced,
    Operator,
    "the log misses the calls made until then, and a line in it will count them",
    "make the folder of the audit log writable, or free space on its disk; writing resumes on its own",
);
pub static AUDIT_UPKEEP: ProblemKind = kind(
    "audit_log.upkeep",
    "audit log",
    Reduced,
    Operator,
    "calls are recorded, but the care of the log files does not work, so old files can stay",
    "check the owner and the permissions of the folder of the audit log",
);
pub static BACKUP: ProblemKind = kind(
    "backup.due",
    "backups",
    Reduced,
    Agent,
    "a loss now would cost everything since the last backup",
    "run the backup that the stored policy asks for",
);
pub static BACKUP_EMPTY: ProblemKind = kind(
    "backup.empty",
    "backups",
    Failed,
    Agent,
    "the newest backup brings no table back; older backups were kept",
    "take a backup of the whole database, or name the schema that holds the tables",
);
pub static BACKUP_FOLDER: ProblemKind = kind(
    "backup.folder_unreadable",
    "backups",
    Reduced,
    Operator,
    "nobody can tell whether a backup is due",
    "make the output folder readable for the user that runs OwnPG",
);
pub static BACKUP_POLICY: ProblemKind = kind(
    "backup_policy.damaged",
    "backups",
    Damaged,
    Agent,
    "no policy counts, so nothing reminds of a backup",
    "store the policy again with pg_backup_policy_set, with the numbers the user wants",
);
pub static CALLER_POLICY: ProblemKind = kind(
    "caller_policy.unreadable",
    "caller policy",
    Damaged,
    Operator,
    "nobody gets more access than before the edit",
    RIGHT_FILE,
);
pub static CALLER_POLICY_NAMES: ProblemKind = kind(
    "caller_policy.unknown_tool",
    "caller policy",
    Reduced,
    Operator,
    "the unknown name allows nothing, and the rest of the list counts",
    "write the tool name as tools/list shows it",
);
pub static DATABASE: ProblemKind = kind(
    "database.unreachable",
    "database connection",
    Failed,
    Operator,
    "no call that needs the database works",
    "start PostgreSQL, and the next call connects on its own; after a corrected address, role, or password, reconnect the server (/mcp in Claude Code) or restart `ownpg serve --http`",
);
pub static FILE_SWEEP: ProblemKind = kind(
    "files.left_behind",
    "temporary files",
    Reduced,
    Operator,
    "files of ended runs stay on the disk, and some can hold rows",
    "check the permissions of the files named here, or remove them",
);
pub static HOST_KEY: ProblemKind = of_its_process(kind(
    "ssh.host_key_unrecorded",
    "SSH tunnel",
    Reduced,
    Operator,
    "the next connection cannot notice when the bastion shows another key",
    "make the known hosts file writable, or connect once with ssh",
));
pub static HTTP_ACCEPT: ProblemKind = of_its_process(kind(
    "http.unaccepted",
    "HTTP server",
    Reduced,
    Operator,
    "new clients can wait or fail to connect",
    "raise the number of open files the process may have, or stop clients that hold connections",
));
pub static INTERNAL: ProblemKind = kind(
    "internal.error",
    "OwnPG itself",
    Failed,
    Developer,
    "the call that hit it did not do its work to the end; other calls go on",
    "report it with the code, the version, the time, the count, and the place",
);
pub static KEY_SET: ProblemKind = of_its_process(kind(
    "key_set.unreachable",
    "sign-in",
    Reduced,
    Operator,
    "the known keys count for up to 30 minutes; after that no token is accepted",
    "check that the key endpoint answers",
));
pub static LOGIN_WARNING: ProblemKind = lasting(
    kind(
        "login.warned",
        "database connection",
        Reduced,
        Operator,
        "calls work now, and what the warning names can stop or mislead them later",
        "for a password that ends soon or is stored as MD5, set a new one, stored as SCRAM, and give it to OwnPG; for a changed collation version, rebuild the indexes over text and run ALTER DATABASE ... REFRESH COLLATION VERSION",
    ),
    Lifetime::Hours(24),
);
pub static LOCK_LEFT: ProblemKind = of_its_process(kind(
    "lock.caller_gone",
    "locks",
    Reduced,
    Operator,
    "every session that wants this lock waits for it",
    "the caller releases it with the statement named here; without him, remove his token or restart the server",
));
pub static LOCK_LOST: ProblemKind = kind(
    "lock.lost",
    "locks",
    Failed,
    Agent,
    "the lock no longer protects the work it was taken for",
    "take the lock again before that work goes on",
);
pub static LOG_FILE: ProblemKind = of_its_process(kind(
    "log_file.unwritten",
    "log file",
    Reduced,
    Operator,
    "log lines reach stderr only",
    "make the log folder writable, or free space on its disk",
));
pub static MASKING_RULES: ProblemKind = kind(
    "masking_rules.unreadable",
    "masking",
    Damaged,
    Operator,
    "the last good rules stay in force; when none were read since the start, every read is refused",
    "the operator corrects the file named here; where pg_masking_rules_set is loaded, it writes the rules anew",
);
pub static METRICS_EXPORT: ProblemKind = of_its_process(kind(
    "metrics.unsent",
    "metrics",
    Reduced,
    Operator,
    "the collector misses the numbers of this time",
    "check that the collector answers at the address of the setting",
));
pub static PROBLEM_FILE: ProblemKind = kind(
    "problems.unwritten",
    "problem record",
    Reduced,
    Operator,
    "problems are told now, and forgotten at the next start",
    "make the data folder writable, or free space on its disk",
);
pub static PROBLEM_FILE_DAMAGED: ProblemKind = lasting(
    kind(
        "problems.damaged",
        "problem record",
        Damaged,
        ToolItself,
        "problems and cut-off calls from before are no longer listed",
        "nothing has to be done; the damaged file is kept for 30 days",
    ),
    Lifetime::Hours(24),
);
pub static PROGRAM: ProblemKind = of_its_process(with_http_remedy(
    kind(
        "program.replaced",
        "installation",
        Reduced,
        Operator,
        "this server goes on with the older version",
        "reconnect the server to load the new one (/mcp in Claude Code)",
    ),
    "the operator restarts `ownpg serve --http` to load the new one; a reconnect of the client reaches the same old process",
));
pub static RUN_ONCE_FILE: ProblemKind = of_its_process(kind(
    "run_once.unwritten",
    "run-once keys",
    Reduced,
    Operator,
    "a run_once_key protects a call only in this server, and only until it stops",
    "make the data folder writable, or free space on its disk",
));
pub static RUN_ONCE_DAMAGED: ProblemKind = lasting(
    kind(
        "run_once.damaged",
        "run-once keys",
        Damaged,
        Agent,
        "a key from before may no longer be known, so a repeated call could run twice",
        "look whether the work is done before you repeat a call from before",
    ),
    Lifetime::Hours(24),
);
pub static SAVED_TABLES: ProblemKind = of_its_process(kind(
    "saved_tables.old_form",
    "tables of OwnPG",
    Failed,
    Operator,
    "the migration and approval tools that write these tables can fail",
    "let the owner of the tables start OwnPG once with a mode that writes",
));
pub static SESSION_SWEEP: ProblemKind = kind(
    "sessions.unreleased",
    "database connection",
    Reduced,
    ToolItself,
    "an expired cursor or transaction can hold its locks a little longer",
    "nothing has to be done; the next sweep tries again",
);
pub static ACCESS_SETTINGS: ProblemKind = with_http_remedy(
    kind(
        "settings.access_ignored",
        "settings",
        Failed,
        Operator,
        "a limit or a sign-in that the operator set is not in force, so callers can have more access than he meant",
        "correct the name of the variable, give it a value, or remove it, then reconnect; pg_doctor shows the mode and schema that count now",
    ),
    "the operator corrects the name of the variable, gives it a value, or removes it, then restarts `ownpg serve --http`; pg_doctor shows the mode and schema that count now",
);
pub static SETTINGS: ProblemKind = with_http_remedy(
    kind(
        "settings.ignored",
        "settings",
        Reduced,
        Operator,
        "OwnPG works without the settings named here",
        "correct or remove them, then reconnect",
    ),
    "the operator corrects or removes them, then restarts `ownpg serve --http`",
);
pub static SETTINGS_UPDATED: ProblemKind = lasting(
    kind(
        "settings.updated",
        "settings",
        ProblemLevel::Recovered,
        ToolItself,
        "every other line stays as it was",
        "nothing has to be done; the old file lies beside the new one",
    ),
    Lifetime::Hours(24 * 7),
);
pub static SHUTDOWN: ProblemKind = kind(
    "shutdown.unfinished",
    "last stop of the server",
    Failed,
    Agent,
    "PostgreSQL rolled back what was open; the audit log can miss the last lines",
    "look at the last change of that session before you build on it",
);
pub static SKILL_INSTALL: ProblemKind = with_http_remedy(
    kind(
        "skill.not_installed",
        "agent skill",
        Reduced,
        Operator,
        "an agent can read an older skill file; the resource skill://ownpg/SKILL.md is current",
        "do what the message says, run `ownpg skill install`, then reconnect",
    ),
    "the operator does what the message says, runs `ownpg skill install`, and restarts `ownpg serve --http`",
);
pub static START: ProblemKind = kind(
    "server.start_failed",
    "start of the server",
    Failed,
    Operator,
    "no tool works until this is solved",
    "do what the message says; the next call tries again",
);
pub static TOKEN_LINES: ProblemKind = of_its_process(kind(
    "token_list.line_ignored",
    "sign-in",
    Reduced,
    Operator,
    "the other tokens work as before",
    "correct the lines named here; the next request reads the file again",
));
pub static TOKEN_LIST: ProblemKind = of_its_process(kind(
    "token_list.unreadable",
    "sign-in",
    Damaged,
    Operator,
    "no new token is accepted, and a removed one still opens its access",
    RIGHT_FILE,
));
pub static TRACE_EXPORT: ProblemKind = of_its_process(kind(
    "traces.unsent",
    "traces",
    Reduced,
    Operator,
    "the collector misses the traces of this time",
    "check that the collector answers at the address of the setting",
));
pub static WORK: ProblemKind = kind(
    "work.interrupted",
    "a call",
    Failed,
    Agent,
    "the work may be done in part",
    "look at what is there, then go on from it",
);

pub static KINDS: [&ProblemKind; 39] = [
    &ACCESS_SETTINGS,
    &ALERT_RULES,
    &AUDIT_FILE_GONE,
    &AUDIT_LOG,
    &AUDIT_UPKEEP,
    &BACKUP,
    &BACKUP_EMPTY,
    &BACKUP_FOLDER,
    &BACKUP_POLICY,
    &CALLER_POLICY,
    &CALLER_POLICY_NAMES,
    &DATABASE,
    &FILE_SWEEP,
    &HOST_KEY,
    &HTTP_ACCEPT,
    &INTERNAL,
    &KEY_SET,
    &LOCK_LEFT,
    &LOCK_LOST,
    &LOG_FILE,
    &LOGIN_WARNING,
    &MASKING_RULES,
    &METRICS_EXPORT,
    &PROBLEM_FILE,
    &PROBLEM_FILE_DAMAGED,
    &PROGRAM,
    &RUN_ONCE_FILE,
    &RUN_ONCE_DAMAGED,
    &SAVED_TABLES,
    &SESSION_SWEEP,
    &SETTINGS,
    &SETTINGS_UPDATED,
    &SHUTDOWN,
    &SKILL_INSTALL,
    &START,
    &TOKEN_LINES,
    &TOKEN_LIST,
    &TRACE_EXPORT,
    &WORK,
];
