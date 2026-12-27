use std::fmt;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
#[repr(u8)]
pub enum ExitClass {
    Success = 0,
    Runtime = 1,
    Usage = 2,
    Refused = 4,
    External = 5,
    Interrupted = 130,
}

impl ExitClass {
    #[must_use]
    pub const fn code(self) -> u8 {
        self as u8
    }
}

impl fmt::Display for ExitClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.code())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorId {
    CommandUnknown,
    OutputUnwritable,
    InputUnreadable,
    AuditTampered,
    StatementUnparsable,
    StatementMultiple,
    StatementRefused,
    ConfigUnreadable,
    ConfigTooLarge,
    ConfigPermissions,
    ConfigMalformed,
    ConfigFormat,
    ConfigInvalid,
    ConfigUnwritable,
    ProfileUnknown,
    DatabaseMissing,
    DatabaseNotCreated,
    DsnInvalid,
    ConnectFailed,
    TlsFailed,
    RoleRefused,
    SshFailed,
    SshHostKeyUnknown,
    HandleState,
    AuditUnwritable,
    ProtocolFailed,
    SqlFailed,
    ExtensionMissing,
    ExtensionOutdated,
    HostBinaryMissing,
    SubprocessFailed,
    ArgumentInvalid,
    ConfirmationRequired,
    ScopeInsufficient,
    CallCancelled,
    CommitOutcomeUnknown,
    PoolExhausted,
    AuditDegraded,
    ServerNotReady,
    UpdateCheckFailed,
    PolicyRefused,
    BudgetSpent,
    ApprovalRequired,
    ConfirmationDeclined,
    RunOnceFull,
    RunOnceAnswered,
    PrivilegeMissing,
    ObjectBusy,
}

impl ErrorId {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CommandUnknown => "command.unknown",
            Self::OutputUnwritable => "output.unwritable",
            Self::InputUnreadable => "input.unreadable",
            Self::AuditTampered => "audit.tampered",
            Self::StatementUnparsable => "statement.unparsable",
            Self::StatementMultiple => "statement.multiple",
            Self::StatementRefused => "statement.refused",
            Self::ConfigUnreadable => "config.unreadable",
            Self::ConfigTooLarge => "config.too_large",
            Self::ConfigPermissions => "config.permissions",
            Self::ConfigMalformed => "config.malformed",
            Self::ConfigFormat => "config.format",
            Self::ConfigInvalid => "config.invalid",
            Self::ConfigUnwritable => "config.unwritable",
            Self::ProfileUnknown => "profile.unknown",
            Self::DatabaseMissing => "database.missing",
            Self::DsnInvalid => "dsn.invalid",
            Self::ConnectFailed => "connect.failed",
            Self::TlsFailed => "connect.tls",
            Self::DatabaseNotCreated => "database.not_created",
            Self::RoleRefused => "role.refused",
            Self::SshFailed => "ssh.failed",
            Self::SshHostKeyUnknown => "ssh.host_key_unknown",
            Self::HandleState => "handle.state",
            Self::AuditUnwritable => "audit.unwritable",
            Self::ProtocolFailed => "protocol.failed",
            Self::SqlFailed => "sql.failed",
            Self::ExtensionMissing => "extension.missing",
            Self::ExtensionOutdated => "extension.outdated",
            Self::HostBinaryMissing => "host_binary.missing",
            Self::SubprocessFailed => "subprocess.failed",
            Self::ArgumentInvalid => "argument.invalid",
            Self::ConfirmationRequired => "confirmation.required",
            Self::ScopeInsufficient => "scope.insufficient",
            Self::CallCancelled => "call.cancelled",
            Self::CommitOutcomeUnknown => "commit.outcome_unknown",
            Self::PoolExhausted => "pool.exhausted",
            Self::AuditDegraded => "audit.degraded",
            Self::ServerNotReady => "server.not_ready",
            Self::UpdateCheckFailed => "update.failed",
            Self::PolicyRefused => "policy.refused",
            Self::BudgetSpent => "policy.budget_spent",
            Self::ApprovalRequired => "approval.required",
            Self::ConfirmationDeclined => "confirmation.declined",
            Self::RunOnceFull => "run_once.full",
            Self::RunOnceAnswered => "run_once.answered",
            Self::PrivilegeMissing => "privilege.missing",
            Self::ObjectBusy => "object.busy",
        }
    }
}

impl fmt::Display for ErrorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementFile {
    pub file: String,
    pub statement: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandleTrouble {
    Ended,
    TimeLimit,
    Committed,
    OutcomeUnknown,
    UnknownHandle,
    ChangeLost,
    StillOpen,
    OfAnother,
    NoSavepoint,
    CursorGone,
    CursorsOpen,
    AtTheLimit,
    ChangeRunning,
    InUse,
}

impl HandleTrouble {
    #[must_use]
    pub const fn remedy(self) -> &'static str {
        match self {
            Self::Ended => {
                "Open a new handle with `begin` and send the statements again; what this one had not committed is gone."
            }
            Self::TimeLimit => {
                "What this one had not committed is gone, and the same work in one transaction would reach the limit again. Send it in smaller transactions, or let the operator raise `transaction_timeout_seconds`."
            }
            Self::Committed => {
                "Its changes are saved, so send none of them again. Open a new handle with `begin` only for further changes."
            }
            Self::OutcomeUnknown => {
                "Its changes may be saved or not. Ask for the state of the transaction or read the rows, and send only what is missing."
            }
            Self::UnknownHandle => {
                "It ended long ago, belongs to a server that was restarted, or was never opened here, so its changes may be saved or not. Read the rows before you send anything again."
            }
            Self::StillOpen => {
                "End it with pg_transaction `commit` or `rollback`, or pass it as `transaction` where the tool takes that argument, then send the call again."
            }
            Self::OfAnother => "Only the caller who opened it can use it. Open one of your own.",
            Self::NoSavepoint => {
                "The transaction itself is fine. pg_transaction `status` lists its savepoints."
            }
            Self::ChangeLost => {
                "The change that was running was rolled back. Read what is there, then send the same call again."
            }
            Self::CursorGone => {
                "Run the query again; it starts from the first page. A paged read also ends at `transaction_timeout_seconds`, so read a long one by its key, as in `WHERE id > LAST ORDER BY id`, or in larger pages with `row_cap`."
            }
            Self::CursorsOpen => {
                "Read the open cursors to the end, close them, or wait until they expire, then send the call again."
            }
            Self::AtTheLimit => {
                "Wait until another caller ends a transaction, or send the statements without a handle."
            }
            Self::ChangeRunning => {
                "A change that this server runs for another call ends on its own. Send the call again in a moment."
            }
            Self::InUse => {
                "Let the call, transaction, or cursor that works there finish, then send the call again. An advisory lock stays until its caller releases it."
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("`{name}` is not a command")]
    CommandUnknown {
        name: String,
        known_names: Vec<String>,
    },

    #[error("output could not be written to {target}")]
    OutputUnwritable {
        target: String,
        #[source]
        source: std::io::Error,
    },

    #[error("input could not be read from {stream}")]
    InputUnreadable {
        stream: String,
        #[source]
        source: std::io::Error,
    },

    #[error("the audit log at {path} does not verify: {detail}")]
    AuditTampered { path: PathBuf, detail: String },

    #[error("{}", statement_unparsable_message(file.as_ref(), reason))]
    StatementUnparsable {
        reason: String,
        file: Option<StatementFile>,
    },

    #[error("the input holds {count} statements, and one call runs one statement")]
    StatementMultiple { count: usize },

    #[error("{}", statement_refused_message(file.as_ref(), mode, rule))]
    StatementRefused {
        rule: String,
        mode: String,
        file: Option<StatementFile>,
    },

    #[error("{path} could not be read")]
    ConfigUnreadable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{path} is larger than the {cap_bytes} byte cap for a configuration file")]
    ConfigTooLarge { path: PathBuf, cap_bytes: u64 },

    #[error("{path} has mode {mode:o}, which lets other users read it")]
    ConfigPermissions { path: PathBuf, mode: u32 },

    #[error("{path} could not be parsed{}: {detail}", line.map_or(String::new(), |line| format!(" at line {line}")))]
    ConfigMalformed {
        path: PathBuf,
        line: Option<usize>,
        detail: String,
    },

    #[error("{path} is format {found}, and this build reads format {supported}")]
    ConfigFormat {
        path: PathBuf,
        found: u32,
        supported: u32,
    },

    #[error("{}", config_invalid_message(setting, value, detail))]
    ConfigInvalid {
        setting: String,
        value: String,
        detail: String,
    },

    #[error("{path} could not be written")]
    ConfigUnwritable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("`{name}` is not a profile in {path}")]
    ProfileUnknown {
        name: String,
        path: PathBuf,
        known_names: Vec<String>,
    },

    #[error("no database was named")]
    DatabaseMissing,

    #[error("the database `{database}` does not exist on this server yet")]
    DatabaseNotCreated { database: String },

    #[error("the connection string could not be read: {detail}")]
    DsnInvalid { detail: String },

    #[error("PostgreSQL could not be reached")]
    ConnectFailed {
        tried_addresses: Vec<String>,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    #[error("the TLS setup for {target} failed: {detail}")]
    TlsFailed {
        target: String,
        detail: String,
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },

    #[error("the role `{role}` has {attribute}, which strict role checking refuses")]
    RoleRefused { role: String, attribute: String },

    #[error("the SSH connection to {host} failed: {detail}")]
    SshFailed {
        host: String,
        detail: String,
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },

    #[error("the host key of {host} is not in the known hosts file (fingerprint {fingerprint})")]
    SshHostKeyUnknown { host: String, fingerprint: String },

    #[error("the handle `{handle}` is {state}")]
    HandleState {
        handle: String,
        state: String,
        trouble: HandleTrouble,
    },

    #[error("the audit log at {path} could not be written")]
    AuditUnwritable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("the protocol layer failed: {detail}")]
    ProtocolFailed { detail: String },

    #[error("PostgreSQL refused the statement{}: {message}", sqlstate.as_deref().map_or(String::new(), |code| format!(" ({code})")))]
    SqlFailed {
        sqlstate: Option<String>,
        message: String,
    },

    #[error("the extension `{name}` is not installed in this database")]
    ExtensionMissing { name: String },

    #[error("the extension `{name}` is at version {installed}; this tool needs {needed} or newer")]
    ExtensionOutdated {
        name: String,
        installed: String,
        needed: String,
    },

    #[error("the program `{name}` was not found on this host")]
    HostBinaryMissing { name: String },

    #[error("`{program}` exited with {status}")]
    SubprocessFailed { program: String, status: String },

    #[error("the argument `{argument}` is not usable: {detail}")]
    ArgumentInvalid { argument: String, detail: String },

    #[error("{operation} needs confirmation: {reason}")]
    ConfirmationRequired {
        operation: String,
        reason: String,
        accepts_dry_run: bool,
    },

    #[error("the token does not carry the `{scope}` scope this tool needs")]
    ScopeInsufficient { scope: String },

    #[error(
        "the call was cancelled before its next statement started, so that statement did not run"
    )]
    CallCancelled,

    #[error("`{operation}` ended without a clear answer, so whether it took effect is unknown")]
    CommitOutcomeUnknown { operation: String },

    #[error("every pooled connection stayed busy for {waited_seconds} seconds")]
    PoolExhausted { waited_seconds: u64 },

    #[error(
        "the audit log cannot be written, so this call is refused under audit_on_failure = {policy}"
    )]
    AuditDegraded { policy: String, detail: String },

    #[error("the server at {url} is not ready: {detail}")]
    ServerNotReady { url: String, detail: String },

    #[error("OwnPG cannot work yet: {message}")]
    StartFailed {
        id: ErrorId,
        message: String,
        remedy: String,
    },

    #[error("the release check failed: {detail}")]
    UpdateCheckFailed { detail: String },

    #[error(
        "the server already remembers {capacity} run_once_key values, so this call did not run"
    )]
    RunOnceFull { capacity: usize, wait_seconds: u64 },

    #[error(
        "the call with this run_once_key already ran at {started_at}, before this server started or in another one, so nothing ran now"
    )]
    RunOnceAnswered { started_at: String },

    #[error(
        "the first call with this run_once_key, started at {started_at}, failed after a part of its work took effect, so nothing ran now"
    )]
    RunOnceStopped { started_at: String },

    #[error("the policy of this server refused the call: {reason}")]
    PolicyRefused { reason: String },

    #[error("the policy of this server refused the call: {reason}")]
    BudgetSpent { reason: String, wait_seconds: u64 },

    #[error(
        "the operator of this server requires an approval for `{subject}`, and `{tool}` got none"
    )]
    ApprovalRequired {
        tool: String,
        subject: String,
        checksum: String,
    },

    #[error("the person at the client said no to `{operation}`, so nothing ran: {reason}")]
    ConfirmationDeclined { operation: String, reason: String },

    #[error("the role `{role}` lacks a privilege for this: {privilege}")]
    PrivilegeMissing {
        role: String,
        privilege: String,
        statement: String,
    },

    #[error("{object} is in use by {}", sessions.join("; "))]
    ObjectBusy {
        object: String,
        sessions: Vec<String>,
        remedy: &'static str,
    },
}

impl Error {
    #[must_use]
    pub const fn leaves_outcome_unknown(&self) -> bool {
        matches!(self, Self::CommitOutcomeUnknown { .. })
    }

    #[must_use]
    pub const fn id(&self) -> ErrorId {
        match self {
            Self::CommandUnknown { .. } => ErrorId::CommandUnknown,
            Self::OutputUnwritable { .. } => ErrorId::OutputUnwritable,
            Self::InputUnreadable { .. } => ErrorId::InputUnreadable,
            Self::AuditTampered { .. } => ErrorId::AuditTampered,
            Self::StatementUnparsable { .. } => ErrorId::StatementUnparsable,
            Self::StatementMultiple { .. } => ErrorId::StatementMultiple,
            Self::StatementRefused { .. } => ErrorId::StatementRefused,
            Self::ConfigUnreadable { .. } => ErrorId::ConfigUnreadable,
            Self::ConfigTooLarge { .. } => ErrorId::ConfigTooLarge,
            Self::ConfigPermissions { .. } => ErrorId::ConfigPermissions,
            Self::ConfigMalformed { .. } => ErrorId::ConfigMalformed,
            Self::ConfigFormat { .. } => ErrorId::ConfigFormat,
            Self::ConfigInvalid { .. } => ErrorId::ConfigInvalid,
            Self::ConfigUnwritable { .. } => ErrorId::ConfigUnwritable,
            Self::ProfileUnknown { .. } => ErrorId::ProfileUnknown,
            Self::DatabaseMissing => ErrorId::DatabaseMissing,
            Self::DatabaseNotCreated { .. } => ErrorId::DatabaseNotCreated,
            Self::DsnInvalid { .. } => ErrorId::DsnInvalid,
            Self::ConnectFailed { .. } => ErrorId::ConnectFailed,
            Self::TlsFailed { .. } => ErrorId::TlsFailed,
            Self::RoleRefused { .. } => ErrorId::RoleRefused,
            Self::SshFailed { .. } => ErrorId::SshFailed,
            Self::SshHostKeyUnknown { .. } => ErrorId::SshHostKeyUnknown,
            Self::HandleState { .. } => ErrorId::HandleState,
            Self::AuditUnwritable { .. } => ErrorId::AuditUnwritable,
            Self::ProtocolFailed { .. } => ErrorId::ProtocolFailed,
            Self::SqlFailed { .. } => ErrorId::SqlFailed,
            Self::ExtensionMissing { .. } => ErrorId::ExtensionMissing,
            Self::ExtensionOutdated { .. } => ErrorId::ExtensionOutdated,
            Self::HostBinaryMissing { .. } => ErrorId::HostBinaryMissing,
            Self::SubprocessFailed { .. } => ErrorId::SubprocessFailed,
            Self::ArgumentInvalid { .. } => ErrorId::ArgumentInvalid,
            Self::ConfirmationRequired { .. } => ErrorId::ConfirmationRequired,
            Self::ScopeInsufficient { .. } => ErrorId::ScopeInsufficient,
            Self::CallCancelled => ErrorId::CallCancelled,
            Self::CommitOutcomeUnknown { .. } => ErrorId::CommitOutcomeUnknown,
            Self::PoolExhausted { .. } => ErrorId::PoolExhausted,
            Self::AuditDegraded { .. } => ErrorId::AuditDegraded,
            Self::ServerNotReady { .. } => ErrorId::ServerNotReady,
            Self::StartFailed { id, .. } => *id,
            Self::UpdateCheckFailed { .. } => ErrorId::UpdateCheckFailed,
            Self::PolicyRefused { .. } => ErrorId::PolicyRefused,
            Self::BudgetSpent { .. } => ErrorId::BudgetSpent,
            Self::ApprovalRequired { .. } => ErrorId::ApprovalRequired,
            Self::ConfirmationDeclined { .. } => ErrorId::ConfirmationDeclined,
            Self::RunOnceFull { .. } => ErrorId::RunOnceFull,
            Self::RunOnceAnswered { .. } => ErrorId::RunOnceAnswered,
            Self::RunOnceStopped { .. } => ErrorId::CommitOutcomeUnknown,
            Self::PrivilegeMissing { .. } => ErrorId::PrivilegeMissing,
            Self::ObjectBusy { .. } => ErrorId::ObjectBusy,
        }
    }

    #[must_use]
    pub const fn exit_class(&self) -> ExitClass {
        match self {
            Self::CommandUnknown { .. }
            | Self::ConfigUnreadable { .. }
            | Self::ConfigTooLarge { .. }
            | Self::ConfigPermissions { .. }
            | Self::ConfigMalformed { .. }
            | Self::ConfigFormat { .. }
            | Self::ConfigInvalid { .. }
            | Self::ConfigUnwritable { .. }
            | Self::ProfileUnknown { .. }
            | Self::DatabaseMissing
            | Self::DsnInvalid { .. }
            | Self::ArgumentInvalid { .. } => ExitClass::Usage,
            Self::OutputUnwritable { .. }
            | Self::InputUnreadable { .. }
            | Self::AuditTampered { .. }
            | Self::HandleState { .. }
            | Self::ProtocolFailed { .. }
            | Self::SqlFailed { .. }
            | Self::ExtensionMissing { .. }
            | Self::ExtensionOutdated { .. }
            | Self::CommitOutcomeUnknown { .. }
            | Self::RunOnceAnswered { .. }
            | Self::RunOnceStopped { .. }
            | Self::ObjectBusy { .. }
            | Self::StartFailed { .. }
            | Self::ServerNotReady { .. } => ExitClass::Runtime,
            Self::StatementUnparsable { .. }
            | Self::StatementMultiple { .. }
            | Self::StatementRefused { .. }
            | Self::RoleRefused { .. }
            | Self::SshHostKeyUnknown { .. }
            | Self::ConfirmationRequired { .. }
            | Self::ScopeInsufficient { .. }
            | Self::AuditDegraded { .. }
            | Self::PrivilegeMissing { .. }
            | Self::PolicyRefused { .. }
            | Self::BudgetSpent { .. }
            | Self::ApprovalRequired { .. }
            | Self::ConfirmationDeclined { .. } => ExitClass::Refused,
            Self::ConnectFailed { .. }
            | Self::DatabaseNotCreated { .. }
            | Self::TlsFailed { .. }
            | Self::SshFailed { .. }
            | Self::AuditUnwritable { .. }
            | Self::HostBinaryMissing { .. }
            | Self::SubprocessFailed { .. }
            | Self::PoolExhausted { .. }
            | Self::RunOnceFull { .. }
            | Self::UpdateCheckFailed { .. } => ExitClass::External,
            Self::CallCancelled => ExitClass::Interrupted,
        }
    }

    #[must_use]
    pub fn remedy(&self) -> String {
        match self {
            Self::CommandUnknown { .. }
            | Self::OutputUnwritable { .. }
            | Self::InputUnreadable { .. }
            | Self::ArgumentInvalid { .. } => self.remedy_cli(),
            Self::StatementUnparsable { .. }
            | Self::StatementMultiple { .. }
            | Self::StatementRefused { .. } => self.remedy_statement(),
            Self::ConfigUnreadable { .. }
            | Self::ConfigTooLarge { .. }
            | Self::ConfigPermissions { .. }
            | Self::ConfigMalformed { .. }
            | Self::ConfigFormat { .. }
            | Self::ConfigInvalid { .. }
            | Self::ConfigUnwritable { .. }
            | Self::ProfileUnknown { .. } => self.remedy_config(),
            Self::DatabaseMissing
            | Self::DatabaseNotCreated { .. }
            | Self::DsnInvalid { .. }
            | Self::ConnectFailed { .. }
            | Self::TlsFailed { .. }
            | Self::RoleRefused { .. }
            | Self::SshFailed { .. }
            | Self::SshHostKeyUnknown { .. }
            | Self::PoolExhausted { .. } => self.remedy_connection(),
            Self::AuditTampered { .. }
            | Self::AuditUnwritable { .. }
            | Self::AuditDegraded { .. } => self.remedy_audit(),
            Self::HandleState { .. }
            | Self::ProtocolFailed { .. }
            | Self::SqlFailed { .. }
            | Self::ExtensionMissing { .. }
            | Self::ExtensionOutdated { .. }
            | Self::CommitOutcomeUnknown { .. }
            | Self::ServerNotReady { .. }
            | Self::StartFailed { .. }
            | Self::RunOnceFull { .. }
            | Self::RunOnceAnswered { .. }
            | Self::RunOnceStopped { .. }
            | Self::PrivilegeMissing { .. }
            | Self::ObjectBusy { .. }
            | Self::CallCancelled => self.remedy_runtime(),
            Self::HostBinaryMissing { .. } | Self::SubprocessFailed { .. } => self.remedy_host(),
            Self::ConfirmationRequired { .. }
            | Self::ScopeInsufficient { .. }
            | Self::UpdateCheckFailed { .. }
            | Self::PolicyRefused { .. }
            | Self::BudgetSpent { .. }
            | Self::ApprovalRequired { .. }
            | Self::ConfirmationDeclined { .. } => self.remedy_policy(),
        }
    }

    fn remedy_cli(&self) -> String {
        match self {
            Self::CommandUnknown { known_names, .. } => {
                if known_names.is_empty() {
                    "Run `ownpg --help` to see every command.".to_owned()
                } else {
                    format!("Use one of: {}.", known_names.join(", "))
                }
            }
            Self::OutputUnwritable { .. } => {
                "Check that the target is writable and has free space.".to_owned()
            }
            Self::InputUnreadable { .. } => {
                "Pipe the value on stdin, or run the command in a terminal that can prompt for it."
                    .to_owned()
            }
            Self::ArgumentInvalid { argument, .. } => argument_remedy(argument),
            _ => String::new(),
        }
    }

    fn remedy_statement(&self) -> String {
        match self {
            Self::StatementUnparsable { file, .. } => {
                if file.is_some() {
                    "Fix the SQL of that statement in the named migration file, then run the call again."
                        .to_owned()
                } else {
                    "Check the statement against the PostgreSQL manual, and send one statement per call."
                        .to_owned()
                }
            }
            Self::StatementMultiple { .. } => {
                "Send each statement in its own call, or open a transaction handle to group them."
                    .to_owned()
            }
            Self::StatementRefused { mode, file, .. } => {
                if file.is_some() {
                    "Edit the named migration file to fix or move the statement the rule names, then run the call again."
                        .to_owned()
                } else {
                    format!(
                        "Follow the rule above: it names the tool family that runs this, or the mode that allows it. This server runs in {mode} mode."
                    )
                }
            }
            _ => String::new(),
        }
    }

    fn remedy_config(&self) -> String {
        match self {
            Self::ConfigUnreadable { .. } => {
                "Check that the file exists and that you can read it.".to_owned()
            }
            Self::ConfigTooLarge { .. } => {
                "A profile file this large is not one OwnPG wrote; check the path.".to_owned()
            }
            Self::ConfigPermissions { path, .. } => {
                format!(
                    "Run `chmod 600 {}` so only you can read it.",
                    path.display()
                )
            }
            Self::ConfigMalformed { path, .. }
                if path.file_name().is_some_and(|name| name == CALLERS_FILE) =>
            {
                "Correct the file at the place named above, or write {\"callers\": {}} into it, which sets no limit for anybody.".to_owned()
            }
            Self::ConfigMalformed { .. } => {
                "Fix the line named above; `ownpg config init --dry-run` prints a fresh example."
                    .to_owned()
            }
            Self::ConfigFormat { .. } => {
                "Upgrade OwnPG to a version that reads this format.".to_owned()
            }
            Self::ConfigInvalid { setting, .. } => config_invalid_remedy(setting),
            Self::ConfigUnwritable { source, .. }
                if source.kind() == std::io::ErrorKind::AlreadyExists =>
            {
                "Look at the file that is there first. `--force` writes a new one and keeps the old one beside it.".to_owned()
            }
            Self::ConfigUnwritable { source, .. }
                if source.kind() == std::io::ErrorKind::ResourceBusy =>
            {
                "Another command or a person is changing this file. Try again when that has ended.".to_owned()
            }
            Self::ConfigUnwritable { .. } => {
                "Check that the directory exists, that you can write to it, and that its disk has free space.".to_owned()
            }
            Self::ProfileUnknown { known_names, .. } => {
                if known_names.is_empty() {
                    "Run `ownpg config init` to write a first profile.".to_owned()
                } else {
                    format!("Use one of: {}.", known_names.join(", "))
                }
            }
            _ => String::new(),
        }
    }

    fn remedy_connection(&self) -> String {
        match self {
            Self::DatabaseMissing => {
                "Pass `--database <name>`, or set OWNPG_DATABASE or PGDATABASE. A database that stands in a profile counts only when `--profile <name>` or OWNPG_PROFILE chooses that profile."
                    .to_owned()
            }
            Self::DsnInvalid { .. } => {
                "Use the `postgresql://user@host:port/database` form or `key=value` pairs.".to_owned()
            }
            Self::DatabaseNotCreated { database } => {
                format!(
                    "Create it with pg_database, operation create and name `{database}`; the next call finds it, and nothing has to restart. In read-only mode, create it with another client."
                )
            }
            Self::ConnectFailed { tried_addresses, .. } => {
                if crate::connect::names_no_database(self) {
                    "The server answers, but this database does not exist. Start with `--database postgres` and create it with pg_database, or name one that exists."
                        .to_owned()
                } else if let Some(remedy) =
                    crate::connect::refusal_state(self).and_then(connection_remedy)
                {
                    remedy.to_owned()
                } else if crate::connect::is_about_a_certificate(self) {
                    CERTIFICATE_REMEDY.to_owned()
                } else if tried_addresses.is_empty() {
                    "Run `ownpg doctor` to see what was tried.".to_owned()
                } else {
                    format!(
                        "Start PostgreSQL there, or correct the address, the role, or the password. Tried: {}. `ownpg doctor` shows the details.",
                        tried_addresses.join(", ")
                    )
                }
            }
            Self::TlsFailed { .. } => {
                CERTIFICATE_REMEDY.to_owned()
            }
            Self::RoleRefused { .. } => {
                "Connect as a role without that attribute, or set `strict_role = false` for a local database."
                    .to_owned()
            }
            Self::SshFailed { .. } => {
                "Take the step that the message names. When it names none, check the host, the user, the key or agent, and that `ssh <user>@<host>` works from this machine."
                    .to_owned()
            }
            Self::SshHostKeyUnknown { .. } => {
                "Connect once with `ssh` to record the key, or pass `--ssh-trust-new-host` to accept this fingerprint."
                    .to_owned()
            }
            Self::PoolExhausted { .. } => {
                "Retry in a moment, close transaction handles that are no longer needed, or raise the pool size.".to_owned()
            }
            _ => String::new(),
        }
    }

    fn remedy_audit(&self) -> String {
        match self {
            Self::AuditTampered { .. } => {
                "Treat every line from the named one onward as unverified, because a line was edited, removed, or cut off there."
                    .to_owned()
            }
            Self::AuditUnwritable { .. } => {
                "Check the audit path and its permissions, or set `audit = false` to turn the log off."
                    .to_owned()
            }
            Self::AuditDegraded { detail, .. } => {
                format!("Fix the audit log ({detail}); calls resume on their own once a line can be written.")
            }
            _ => String::new(),
        }
    }

    fn remedy_runtime(&self) -> String {
        match self {
            Self::HandleState { trouble, .. } => trouble.remedy().to_owned(),
            Self::ProtocolFailed { .. } => {
                "An `internal.error` under `problems` is a bug of OwnPG: report it with its version and place. Else send the call again, and check the protocol version and the request shape of the client.".to_owned()
            }
            Self::SqlFailed { sqlstate, message } => {
                sql_remedy(sqlstate.as_deref(), message).to_owned()
            }
            Self::ExtensionMissing { name } => {
                format!("Install it with pg_extension, operation create and name `{name}`, or let an administrator run `CREATE EXTENSION {name}`.")
            }
            Self::ExtensionOutdated { name, .. } => {
                format!("Update it with pg_extension, operation update and name `{name}`, or let an administrator run `ALTER EXTENSION {name} UPDATE`.")
            }
            Self::CommitOutcomeUnknown { .. } | Self::RunOnceStopped { .. } => {
                "Read the affected rows before you retry, or the cluster state after a cluster action: the change may have taken effect, and running it again could apply it twice. When it is missing, send it again with a new `run_once_key`, because the old key stays held.".to_owned()
            }
            Self::ServerNotReady { .. } => {
                "Start `ownpg serve --http`, or point --bind or OWNPG_BIND at the address it listens on; a 503 answer names the part that is not ready.".to_owned()
            }
            Self::StartFailed { remedy, .. } => remedy.clone(),
            Self::RunOnceFull { wait_seconds, .. } => {
                format!("Send the call again without `run_once_key`, once and only once, or wait {wait_seconds} seconds until the oldest key expires.")
            }
            Self::RunOnceAnswered { .. } => {
                "The work is done and does not have to run again; only its answer is gone. Read the rows or the object when you need the result, and use a new key for new work.".to_owned()
            }
            Self::PrivilegeMissing { statement, .. } => {
                format!("A database administrator runs: {statement}")
            }
            Self::ObjectBusy { remedy, .. } => (*remedy).to_owned(),
            Self::CallCancelled => {
                "Call the tool again if the work is still wanted; statements that finished before the cancel keep their effect.".to_owned()
            }
            _ => String::new(),
        }
    }

    fn remedy_host(&self) -> String {
        match self {
            Self::HostBinaryMissing { name } if name == "tar" || name == "gzip" => {
                format!("Install `{name}` on the machine that runs OwnPG, and see that it is on the PATH of the server.")
            }
            Self::HostBinaryMissing { name } => {
                let instead = match name.as_str() {
                    "pg_dump" => {
                        " Until then, pg_copy with direction out returns the rows of a table, and pg_describe shows its definition."
                    }
                    "pg_dumpall" => {
                        " Until then, pg_describe with target role shows one role at a time."
                    }
                    "pg_restore" => {
                        " Until then, pg_migration_apply runs a file of SQL statements, and pg_copy loads rows."
                    }
                    _ => "",
                };
                format!(
                    "Install the PostgreSQL client tools, or set `pg_bindir` to the directory that holds `{name}`.{instead}"
                )
            }
            Self::SubprocessFailed { status, .. } if names_an_older_program(status) => {
                "The PostgreSQL programs that ran are older than the server or the file. Install the client programs of the newer major version, and name their folder in `pg_bindir`. pg_doctor lists the programs with their versions.".to_owned()
            }
            Self::SubprocessFailed { program, status }
                if matches!(program.as_str(), "transfer" | "pg_upgrade")
                    && !status.contains(PROGRAM_TIMED_OUT)
                    && !status.contains("No space left on device") =>
            {
                "Remove the reason that the message names, then follow the steps it gives.".to_owned()
            }
            Self::SubprocessFailed { status, .. } => program_remedy(status).to_owned(),
            _ => String::new(),
        }
    }

    fn remedy_policy(&self) -> String {
        match self {
            Self::ConfirmationRequired {
                operation,
                accepts_dry_run,
                ..
            } => {
                if *accepts_dry_run {
                    format!(
                        "Call again with `confirm: true` to run `{operation}`, or with `dry_run: true` to see what it will do first."
                    )
                } else {
                    format!("Call again with `confirm: true` to run `{operation}`.")
                }
            }
            Self::ScopeInsufficient { scope } => {
                format!(
                    "Ask the operator of this server for a token that carries the `{scope}` scope. The same token is refused each time, so do not repeat the call with it."
                )
            }
            Self::BudgetSpent { wait_seconds, .. } => {
                format!("Wait {wait_seconds} seconds, then send the same call again.")
            }
            Self::ApprovalRequired { subject, .. } => {
                format!(
                    "Request one with pg_approval, operation request and subject `{subject}`. Another caller than the one who asks has to approve it. Then send this call again with the id as `approval_id`."
                )
            }
            Self::ConfirmationDeclined { .. } => {
                "Do not send it again in another form. Ask the person what they want in its place.".to_owned()
            }
            Self::UpdateCheckFailed { .. } => {
                "Take the step that the message names. When it names none, check the network, then run `ownpg update` again. The releases are at https://github.com/devops-infinity/ownpg-releases/releases.".to_owned()
            }
            Self::PolicyRefused { .. } => {
                "Ask the operator of this server to allow it, or make a call the policy allows."
                    .to_owned()
            }
            _ => String::new(),
        }
    }
}

pub const CALLERS_FILE: &str = "callers.json";

pub const END_THE_SESSIONS: &str =
    "End these sessions with pg_backend, or wait until they are gone, then send the call again.";

pub const CONNECTION_ENDED: &str = "the connection to PostgreSQL ended while the statement ran";

const CERTIFICATE_REMEDY: &str = "Check `sslmode` and `sslrootcert`; `verify-full` needs a certificate whose name matches the host. A server that already runs keeps the settings of its start, so reconnect it (/mcp in Claude Code) or restart `ownpg serve --http` after a change.";

fn connection_remedy(sqlstate: &str) -> Option<&'static str> {
    Some(match sqlstate {
        "28P01" | "28000" => {
            "PostgreSQL refused the sign-in. Correct the role, the password, or the pg_hba.conf of the server. An OwnPG server that already runs keeps the settings of its start, so reconnect it (/mcp in Claude Code) or restart `ownpg serve --http` after a change."
        }
        "53300" => {
            "PostgreSQL runs and has no free connection left for this role or for the whole server. End an open transaction or cursor, or send the call again later; the operator can raise `max_connections` or the CONNECTION LIMIT of the role."
        }
        "57P03" => {
            "PostgreSQL is starting, stopping, or recovering. Send the same call again in a moment."
        }
        "57P01" | "57P02" | "57P05" | "25P03" | "25P04" => {
            "The server ended this connection, and what was not committed on it is gone. The next call connects anew, so send the work again."
        }
        _ => return None,
    })
}

pub const MESSAGE_WITHHELD: &str = "the server's message is withheld";

fn names_an_older_program(status: &str) -> bool {
    status.contains("server version: ")
        || status.contains("incompatible server version")
        || status.contains("unsupported version (")
}

pub const PROGRAM_TIMED_OUT: &str = "it was stopped at the time limit of the call";

fn program_remedy(status: &str) -> &'static str {
    if status.contains(PROGRAM_TIMED_OUT) {
        "Send the call again with a larger `timeout_seconds`."
    } else if status.contains("No space left on device") {
        "Free space on the disk that is full, then send the call again."
    } else if status.contains("role \"") && status.contains("does not exist") {
        "The file names a role that this server does not have. Make it with pg_role, or restore with `no_owner: true`."
    } else if status.contains("schema \"") && status.contains("does not exist") {
        "Make the schema with pg_schema first, or restore into a new database."
    } else if status.contains("already exists") {
        "The target holds objects of the same name. Restore into a new database with `new_database`, or replace them with `clean: true`, which gives up what was written to them since."
    } else {
        "Read the program's own message above."
    }
}

fn sql_remedy(sqlstate: Option<&str>, message: &str) -> &'static str {
    match sqlstate {
        _ if message.contains(MESSAGE_WITHHELD) => {
            "The SQLSTATE code names the failure class, such as 23505 for a duplicate key. Compare the values you sent with the constraints that pg_describe shows."
        }
        Some("428C9") => {
            "The column makes its own value, so leave it out. To keep given numbers in an identity column, write OVERRIDING SYSTEM VALUE before VALUES or SELECT."
        }
        Some("2BP01") if message.starts_with("role ") => {
            "Hand over what it owns with `set_owner` of pg_table and the other object tools, and take back its rights with pg_grant (revoke, and default_revoke with for_role), in each database; or run REASSIGN OWNED and DROP OWNED from a migration file. pg_role alter with `can_login: off` locks it out at once."
        }
        Some("0A000") if message.contains("extension") && message.contains("not available") => {
            "Its package has to be installed on the database host first. pg_extension list_available shows what is there."
        }
        Some("58P01") if message.contains("extension control file") => {
            "Its package has to be installed on the database host first. pg_extension list_available shows what is there."
        }
        Some("42704") if message.contains("configuration parameter") => {
            "Find the exact name with pg_settings, then send the call again."
        }
        Some("2BP01") => {
            "Drop the objects that depend on it first, or send `cascade: true`; with `dry_run: true` beside it, the answer lists everything that would go too."
        }
        Some("42704") if message.starts_with("role ") => {
            "Read the role names in pg_roles, or make the role with pg_role, then send the call again."
        }
        Some("42704") if message.starts_with("user mapping ") => {
            "This role has no login for the foreign server. Make one with pg_user_mapping, operation create."
        }
        Some("42704") if message.starts_with("extension ") => {
            "pg_extension list_available shows what this server can install."
        }
        Some("42883") if message.starts_with("operator ") => {
            "The two sides have types that do not fit together. Cast one of them, such as `id::text`, then send the call again."
        }
        Some("42601") => {
            "Correct the syntax at the place the message names, then send the call again."
        }
        Some("42804" | "22P02") => {
            "A value does not have the type of its column. Read the types with pg_describe, then cast the value or send another one."
        }
        Some("3F000") => {
            "Name the schemas with pg_list_objects and object_types [\"schema\"], or make this one with pg_schema."
        }
        Some("42P01" | "42883" | "42704") => {
            "Look the name up with pg_list_objects, and pass `schema` or `database` when the object lives in another one."
        }
        Some("42703") => "Read the column names with pg_describe, then send the call again.",
        Some("55P03" | "40P01") => {
            "Another session holds the lock. See who with pg_locks, then send the call again."
        }
        Some("57014") if message.contains("user request") => {
            "Somebody cancelled the statement, here or with pg_backend. Send the call again when the work is still wanted."
        }
        Some("57014") => {
            "The statement ran out of time. Send a larger `timeout_seconds` where the tool takes it, narrow the statement, or look at its plan with pg_explain."
        }
        Some("25P02") => {
            "An earlier statement in this transaction failed. Roll back with pg_transaction, to a savepoint or as a whole."
        }
        Some("25006") => {
            "PostgreSQL itself refuses changes here: this server is a standby, or `default_transaction_read_only` is on for the role or the database. The access mode of OwnPG is not the reason. Connect to the primary, or have the setting turned off; pg_topology shows which server this is."
        }
        None if message == CONNECTION_ENDED => {
            "What was not committed on it is gone. The next call connects anew; read the rows before you send a change again."
        }
        Some(state) => connection_remedy(state).unwrap_or(
            "Read the PostgreSQL message above; the SQLSTATE code names the failure class.",
        ),
        None => "Read the PostgreSQL message above.",
    }
}

fn argument_remedy(argument: &str) -> String {
    if argument == crate::tools::run_once::ARGUMENT {
        return "Do what the message says: wait for the first call to finish, leave the key out for a tool that only reads, or send a new key of 8 to 128 characters for a different call.".to_owned();
    }
    "Check the tool's input schema for the accepted shape.".to_owned()
}

fn statement_unparsable_message(file: Option<&StatementFile>, reason: &str) -> String {
    match file {
        Some(context) => format!(
            "statement {} in migration file `{}` could not be parsed: {reason}",
            context.statement, context.file
        ),
        None => format!("the statement could not be parsed: {reason}"),
    }
}

fn statement_refused_message(file: Option<&StatementFile>, mode: &str, rule: &str) -> String {
    match file {
        Some(context) => format!(
            "statement {} in migration file `{}` is refused: {rule}",
            context.statement, context.file
        ),
        None => format!("the statement is refused in {mode} mode: {rule}"),
    }
}

fn config_invalid_message(setting: &str, value: &str, detail: &str) -> String {
    if value.trim().is_empty() {
        format!("{setting} is not set: {detail}")
    } else {
        format!("{setting} `{value}` is not usable: {detail}")
    }
}

fn config_invalid_remedy(setting: &str) -> String {
    let (flag, variable, key) = match setting {
        "mode" => ("--mode", "OWNPG_MODE", "mode"),
        "database" => ("--database", "OWNPG_DATABASE", "database"),
        "schema" => ("--schema", "OWNPG_SCHEMA", "schema"),
        "host" => ("--host", "OWNPG_HOST", "host"),
        "port" => ("--port", "OWNPG_PORT", "port"),
        "user" => ("--user", "OWNPG_USER", "user"),
        "sslmode" => ("--sslmode", "OWNPG_SSLMODE", "sslmode"),
        "sslrootcert" => ("--sslrootcert", "OWNPG_SSLROOTCERT", "sslrootcert"),
        "tools" | "tool group" => ("--tools", "OWNPG_TOOLS", "tools"),
        "output_dir" => ("--output-dir", "OWNPG_OUTPUT_DIR", "output_dir"),
        "pg_bindir" => ("--pg-bindir", "OWNPG_PG_BINDIR", "pg_bindir"),
        "audit_path" => ("--audit-path", "OWNPG_AUDIT_PATH", "audit_path"),
        "strict_role" => ("--strict-role", "OWNPG_STRICT_ROLE", "strict_role"),
        "ssh" => ("--ssh", "OWNPG_SSH", "ssh"),
        "ssh.trust_new_host" => (
            "--ssh-trust-new-host",
            "OWNPG_SSH_TRUST_NEW_HOST",
            "ssh.trust_new_host",
        ),
        "bind" | "auth" => {
            return format!(
                "Set it with `--{setting}` or `OWNPG_{}`, or the `{setting}` key in the `http` table of the profile.",
                setting.to_ascii_uppercase()
            );
        }
        "profile" | "config" => {
            return format!(
                "Set it with `--{setting}` or `OWNPG_{}`.",
                setting.to_ascii_uppercase()
            );
        }
        "hostaddr" => {
            return "Set PGHOSTADDR, or the `hostaddr` key of the profile.".to_owned();
        }
        "service" => {
            return "Correct the name in the `service` key of the profile or in PGSERVICE, or add the section to the service file; PGSERVICEFILE names another file.".to_owned();
        }
        "keychain" | "password_keychain" | "ssh.passphrase_keychain" => {
            return "This machine has no keychain that can be reached now. Unlock it, or name the password in another way: OWNPG_PASSWORD, `password_env` in the profile, or a `.pgpass` file. `ownpg config unset-password PROFILE` takes the setting out of the profile.".to_owned();
        }
        "ssh tunnel" => {
            return "Host programs such as pg_dump cannot use the SSH tunnel of OwnPG. Give OwnPG an address that it reaches directly, or run the program on the far host.".to_owned();
        }
        "masking" => {
            return "The operator corrects the JSON file named in the message. Where pg_masking_rules_set is loaded, it writes the rules anew over the damaged file.".to_owned();
        }
        "http.tokens_file" => {
            return "Write a file with one token per line, each as `TOKEN GRANT NAME`, for example a line that ends in `read-write agent`, and name it in OWNPG_BEARER_TOKENS_FILE or in the `tokens_file` key under `http` in the profile file.".to_owned();
        }
        "backup-policy" => {
            return "pg_backup_policy_set writes the policy anew, over the damaged file; or fix the JSON file named in the message by hand.".to_owned();
        }
        "alerts" => {
            return "Fix the JSON file named in the message; the alert rules are read from the data directory.".to_owned();
        }
        _ => {
            return format!(
                "Check the accepted values for `{setting}` in `ownpg man` and the profile reference."
            );
        }
    };
    format!("Set it with `{flag}` or `{variable}`, or the `{key}` key in the profile file.")
}

#[must_use]
pub fn cause_chain(error: &Error) -> Vec<String> {
    let mut causes = Vec::new();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        causes.push(cause.to_string());
        source = cause.source();
    }
    causes
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[cfg(test)]
mod tests {
    use super::*;

    fn io_error() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::PermissionDenied, "no")
    }

    fn every_error() -> Vec<Error> {
        vec![
            Error::CommandUnknown {
                name: "nope".to_owned(),
                known_names: vec!["man".to_owned()],
            },
            Error::OutputUnwritable {
                target: "stdout".to_owned(),
                source: io_error(),
            },
            Error::InputUnreadable {
                stream: "stdin".to_owned(),
                source: io_error(),
            },
            Error::AuditTampered {
                path: PathBuf::from("/tmp/audit.jsonl"),
                detail: "line 3".to_owned(),
            },
            Error::StatementUnparsable {
                reason: "syntax error".to_owned(),
                file: None,
            },
            Error::StatementMultiple { count: 2 },
            Error::StatementRefused {
                rule: "write in read-only".to_owned(),
                mode: "read-only".to_owned(),
                file: None,
            },
            Error::ConfigUnreadable {
                path: "/tmp/p".into(),
                source: io_error(),
            },
            Error::ConfigTooLarge {
                path: "/tmp/p".into(),
                cap_bytes: 1_048_576,
            },
            Error::ConfigPermissions {
                path: "/tmp/p".into(),
                mode: 0o644,
            },
            Error::ConfigMalformed {
                path: "/tmp/p".into(),
                line: Some(3),
                detail: "unknown field".to_owned(),
            },
            Error::ConfigFormat {
                path: "/tmp/p".into(),
                found: 2,
                supported: 1,
            },
            Error::ConfigInvalid {
                setting: "mode".to_owned(),
                value: "x".to_owned(),
                detail: "not one of read-only, write-only, read-write".to_owned(),
            },
            Error::ConfigUnwritable {
                path: "/tmp/p".into(),
                source: io_error(),
            },
            Error::ProfileUnknown {
                name: "x".to_owned(),
                path: "/tmp/p".into(),
                known_names: vec![],
            },
            Error::DatabaseMissing,
            Error::DatabaseNotCreated {
                database: "app".to_owned(),
            },
            Error::DsnInvalid {
                detail: "x".to_owned(),
            },
            Error::ConnectFailed {
                tried_addresses: vec!["/tmp".to_owned()],
                source: "refused".into(),
            },
            Error::TlsFailed {
                target: "db".to_owned(),
                detail: "x".to_owned(),
                source: None,
            },
            Error::RoleRefused {
                role: "postgres".to_owned(),
                attribute: "SUPERUSER".to_owned(),
            },
            Error::SshFailed {
                host: "bastion".to_owned(),
                detail: "x".to_owned(),
                source: None,
            },
            Error::SshHostKeyUnknown {
                host: "bastion".to_owned(),
                fingerprint: "SHA256:abc".to_owned(),
            },
            Error::HandleState {
                handle: "h1".to_owned(),
                state: "expired".to_owned(),
                trouble: HandleTrouble::Ended,
            },
            Error::AuditUnwritable {
                path: "/tmp/a".into(),
                source: io_error(),
            },
            Error::ProtocolFailed {
                detail: "x".to_owned(),
            },
            Error::SqlFailed {
                sqlstate: Some("25006".to_owned()),
                message: "read-only".to_owned(),
            },
            Error::ExtensionMissing {
                name: "pg_stat_statements".to_owned(),
            },
            Error::ExtensionOutdated {
                name: "pg_stat_statements".to_owned(),
                installed: "1.7".to_owned(),
                needed: "1.8".to_owned(),
            },
            Error::HostBinaryMissing {
                name: "pg_dump".to_owned(),
            },
            Error::SubprocessFailed {
                program: "pg_dump".to_owned(),
                status: "exit 1".to_owned(),
            },
            Error::ArgumentInvalid {
                argument: "row_cap".to_owned(),
                detail: "above 1000".to_owned(),
            },
            Error::ConfirmationRequired {
                operation: "pg_delete".to_owned(),
                reason: "DELETE without a narrowing WHERE clause removes every row".to_owned(),
                accepts_dry_run: true,
            },
            Error::ScopeInsufficient {
                scope: "ownpg:write".to_owned(),
            },
            Error::CallCancelled,
            Error::CommitOutcomeUnknown {
                operation: "COMMIT".to_owned(),
            },
            Error::PoolExhausted { waited_seconds: 10 },
            Error::AuditDegraded {
                policy: "refuse-writes".to_owned(),
                detail: "no space left on device".to_owned(),
            },
            Error::ServerNotReady {
                url: "http://127.0.0.1:8765/healthz/ready".to_owned(),
                detail: "503 not ready: PostgreSQL is not reachable".to_owned(),
            },
            Error::UpdateCheckFailed {
                detail: "the request timed out".to_owned(),
            },
            Error::BudgetSpent {
                reason: "ana has used its 60 calls for this minute".to_owned(),
                wait_seconds: 12,
            },
            Error::ApprovalRequired {
                tool: "pg_migration_apply".to_owned(),
                subject: "0001".to_owned(),
                checksum: "abc".to_owned(),
            },
            Error::ConfirmationDeclined {
                operation: "pg_table".to_owned(),
                reason: "it drops a table".to_owned(),
            },
            Error::PolicyRefused {
                reason: "the caller policy does not allow this tool".to_owned(),
            },
            Error::RunOnceFull {
                capacity: 4_096,
                wait_seconds: 60,
            },
            Error::RunOnceAnswered {
                started_at: "2026-12-22T00:00:00Z".to_owned(),
            },
            Error::PrivilegeMissing {
                role: "app".to_owned(),
                privilege: "CREATEDB".to_owned(),
                statement: "ALTER ROLE \"app\" CREATEDB".to_owned(),
            },
            Error::ObjectBusy {
                object: "the database `app`".to_owned(),
                sessions: vec!["pid 42".to_owned()],
                remedy: END_THE_SESSIONS,
            },
        ]
    }

    #[test]
    fn exit_codes_are_the_documented_contract() {
        assert_eq!(ExitClass::Success.code(), 0);
        assert_eq!(ExitClass::Runtime.code(), 1);
        assert_eq!(ExitClass::Usage.code(), 2);
        assert_eq!(ExitClass::Refused.code(), 4);
        assert_eq!(ExitClass::External.code(), 5);
        assert_eq!(ExitClass::Interrupted.code(), 130);
        assert_eq!(
            [
                ExitClass::Success,
                ExitClass::Runtime,
                ExitClass::Usage,
                ExitClass::Refused,
                ExitClass::External,
                ExitClass::Interrupted,
            ]
            .len(),
            6,
            "the documented contract is exactly these six codes"
        );
    }

    #[test]
    fn every_exit_class_displays_as_its_code() {
        assert_eq!(ExitClass::Refused.to_string(), "4");
        assert_eq!(ExitClass::Interrupted.to_string(), "130");
    }

    #[test]
    fn a_common_sql_error_names_the_next_step() {
        for (state, message, word) in [
            ("2BP01", "cannot drop table t", "cascade: true"),
            ("42P01", "relation \"t\" does not exist", "pg_list_objects"),
            ("42703", "column \"c\" does not exist", "pg_describe"),
            (
                "42704",
                "unrecognized configuration parameter \"x\"",
                "pg_settings",
            ),
            (
                "0A000",
                "extension \"http\" is not available",
                "list_available",
            ),
            (
                "58P01",
                "could not open extension control file \"/x/http.control\": No such file or directory",
                "list_available",
            ),
            (
                "55P03",
                "canceling statement due to lock timeout",
                "pg_locks",
            ),
            (
                "57014",
                "canceling statement due to statement timeout",
                "timeout_seconds",
            ),
            ("25P02", "current transaction is aborted", "pg_transaction"),
            ("42704", "role \"x\" does not exist", "pg_role"),
            ("42883", "operator does not exist: text = integer", "Cast"),
            ("42601", "syntax error at or near \"x\"", "syntax"),
            (
                "57014",
                "canceling statement due to user request",
                "cancelled",
            ),
            ("23505", "duplicate key", "SQLSTATE"),
        ] {
            let error = Error::SqlFailed {
                sqlstate: Some(state.to_owned()),
                message: message.to_owned(),
            };
            assert!(error.remedy().contains(word), "{state}: {}", error.remedy());
        }
        let busy = Error::ObjectBusy {
            object: "the tablespace `fast`".to_owned(),
            sessions: vec!["objects of the database `shop`".to_owned()],
            remedy: "Move the objects out first.",
        };
        assert_eq!(busy.remedy(), "Move the objects out first.");
    }

    #[test]
    fn every_error_has_a_distinct_id_and_a_remedy() {
        let errors = every_error();
        let mut ids: Vec<&str> = errors.iter().map(|case| case.id().as_str()).collect();
        ids.sort_unstable();
        let before = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), before, "two errors share an id");
        for case in &errors {
            assert!(case.id().as_str().contains('.'), "{case:?}");
            assert!(!case.remedy().is_empty(), "{case:?}");
            assert!(!case.to_string().is_empty(), "{case:?}");
            assert_eq!(case.id().to_string(), case.id().as_str());
        }
    }

    #[test]
    fn the_exit_class_follows_the_documented_grouping() {
        for case in every_error() {
            let expected = match case.id() {
                ErrorId::CommandUnknown
                | ErrorId::ConfigUnreadable
                | ErrorId::ConfigTooLarge
                | ErrorId::ConfigPermissions
                | ErrorId::ConfigMalformed
                | ErrorId::ConfigFormat
                | ErrorId::ConfigInvalid
                | ErrorId::ConfigUnwritable
                | ErrorId::ProfileUnknown
                | ErrorId::DatabaseMissing
                | ErrorId::DsnInvalid
                | ErrorId::ArgumentInvalid => ExitClass::Usage,
                ErrorId::OutputUnwritable
                | ErrorId::InputUnreadable
                | ErrorId::AuditTampered
                | ErrorId::HandleState
                | ErrorId::ProtocolFailed
                | ErrorId::SqlFailed
                | ErrorId::ExtensionMissing
                | ErrorId::ExtensionOutdated
                | ErrorId::CommitOutcomeUnknown
                | ErrorId::RunOnceAnswered
                | ErrorId::ObjectBusy
                | ErrorId::ServerNotReady => ExitClass::Runtime,
                ErrorId::StatementUnparsable
                | ErrorId::StatementMultiple
                | ErrorId::StatementRefused
                | ErrorId::RoleRefused
                | ErrorId::SshHostKeyUnknown
                | ErrorId::ConfirmationRequired
                | ErrorId::ScopeInsufficient
                | ErrorId::AuditDegraded
                | ErrorId::PrivilegeMissing
                | ErrorId::PolicyRefused
                | ErrorId::BudgetSpent
                | ErrorId::ApprovalRequired
                | ErrorId::ConfirmationDeclined => ExitClass::Refused,
                ErrorId::ConnectFailed
                | ErrorId::DatabaseNotCreated
                | ErrorId::TlsFailed
                | ErrorId::SshFailed
                | ErrorId::AuditUnwritable
                | ErrorId::HostBinaryMissing
                | ErrorId::SubprocessFailed
                | ErrorId::PoolExhausted
                | ErrorId::RunOnceFull
                | ErrorId::UpdateCheckFailed => ExitClass::External,
                ErrorId::CallCancelled => ExitClass::Interrupted,
            };
            assert_eq!(case.exit_class(), expected, "{case:?}");
        }
    }

    #[test]
    fn error_id_strings_are_the_stable_contract() {
        assert_eq!(ErrorId::CommandUnknown.as_str(), "command.unknown");
        assert_eq!(ErrorId::StatementRefused.as_str(), "statement.refused");
        assert_eq!(ErrorId::ConfigPermissions.as_str(), "config.permissions");
        assert_eq!(ErrorId::SshHostKeyUnknown.as_str(), "ssh.host_key_unknown");
        assert_eq!(
            ErrorId::ConfirmationRequired.as_str(),
            "confirmation.required"
        );
    }

    #[test]
    fn messages_name_the_line_and_the_sqlstate_when_they_exist() {
        let malformed = Error::ConfigMalformed {
            path: "/tmp/p".into(),
            line: Some(7),
            detail: "unknown field `strict_rol`".to_owned(),
        };
        assert_eq!(
            malformed.to_string(),
            "/tmp/p could not be parsed at line 7: unknown field `strict_rol`"
        );
        let no_line = Error::ConfigMalformed {
            path: "/tmp/p".into(),
            line: None,
            detail: "empty".to_owned(),
        };
        assert_eq!(no_line.to_string(), "/tmp/p could not be parsed: empty");
        let sql = Error::SqlFailed {
            sqlstate: Some("25006".to_owned()),
            message: "cannot execute UPDATE in a read-only transaction".to_owned(),
        };
        assert!(sql.to_string().contains("(25006)"));
    }

    #[test]
    fn a_confirmation_reads_as_one_sentence_and_offers_only_what_the_tool_takes() {
        let with_dry_run = Error::ConfirmationRequired {
            operation: "pg_delete".to_owned(),
            reason: "DELETE without a WHERE clause removes every row".to_owned(),
            accepts_dry_run: true,
        };
        assert_eq!(
            with_dry_run.to_string(),
            "pg_delete needs confirmation: DELETE without a WHERE clause removes every row"
        );
        assert!(with_dry_run.remedy().contains("`confirm: true`"));
        assert!(with_dry_run.remedy().contains("`dry_run: true`"));
        let without_dry_run = Error::ConfirmationRequired {
            operation: "pg_backup_policy_set".to_owned(),
            reason: "writing the policy replaces the stored schedule".to_owned(),
            accepts_dry_run: false,
        };
        assert!(!without_dry_run.remedy().contains("dry_run"));
        assert!(without_dry_run.remedy().contains("`confirm: true`"));
    }

    #[test]
    fn a_config_problem_names_the_flag_and_the_environment_variable() {
        let unset = Error::ConfigInvalid {
            setting: "output_dir".to_owned(),
            value: String::new(),
            detail: "no directory is configured for dump and backup files".to_owned(),
        };
        assert_eq!(
            unset.to_string(),
            "output_dir is not set: no directory is configured for dump and backup files"
        );
        assert!(unset.remedy().contains("--output-dir"));
        assert!(unset.remedy().contains("OWNPG_OUTPUT_DIR"));
        let tools = Error::ConfigInvalid {
            setting: "tool group".to_owned(),
            value: "write".to_owned(),
            detail: "expected write, transactions, ddl, roles, maintenance, monitoring, or host"
                .to_owned(),
        };
        assert_eq!(
            tools.to_string(),
            "tool group `write` is not usable: expected write, transactions, ddl, roles, maintenance, monitoring, or host"
        );
        assert!(tools.remedy().contains("--tools"));
        assert!(tools.remedy().contains("OWNPG_TOOLS"));
    }

    #[test]
    fn a_remedy_names_a_way_that_is_there() {
        let malformed = |name: &str| Error::ConfigMalformed {
            path: PathBuf::from("/data").join(name),
            line: None,
            detail: "EOF".to_owned(),
        };
        assert!(!malformed(CALLERS_FILE).remedy().contains("config init"));
        assert!(malformed("profiles.toml").remedy().contains("config init"));
        let failed = |state: &str, message: &str| {
            Error::SqlFailed {
                sqlstate: Some(state.to_owned()),
                message: message.to_owned(),
            }
            .remedy()
        };
        let role = failed("2BP01", "role \"x\" cannot be dropped");
        assert!(
            role.contains("set_owner") && !role.contains("cascade"),
            "{role}"
        );
        assert!(failed("2BP01", "cannot drop table t").contains("cascade"));
        let hidden = failed("23505", &format!("{MESSAGE_WITHHELD}, because"));
        assert!(!hidden.contains("message above"), "{hidden}");
        let tokens = Error::ConfigInvalid {
            setting: "http.tokens_file".to_owned(),
            value: String::new(),
            detail: "bearer mode needs a file of tokens".to_owned(),
        };
        assert!(tokens.remedy().contains("OWNPG_BEARER_TOKENS_FILE"));
    }

    #[test]
    fn a_bad_migration_file_is_a_statement_error_with_its_file_name() {
        let unparsable = Error::StatementUnparsable {
            reason: "syntax error".to_owned(),
            file: Some(StatementFile {
                file: "0001_two.sql".to_owned(),
                statement: 2,
            }),
        };
        assert_eq!(unparsable.id().as_str(), "statement.unparsable");
        assert!(unparsable.to_string().contains("0001_two.sql"));
        assert!(unparsable.to_string().contains("statement 2"));
        assert!(unparsable.remedy().contains("migration file"));
        let refused = Error::StatementRefused {
            rule: "a statement cannot run inside a transaction".to_owned(),
            mode: "read-write".to_owned(),
            file: Some(StatementFile {
                file: "0001_two.sql".to_owned(),
                statement: 1,
            }),
        };
        assert_eq!(refused.id().as_str(), "statement.refused");
        assert!(refused.to_string().contains("0001_two.sql"));
        assert!(refused.remedy().contains("migration file"));
    }

    #[test]
    fn a_bad_field_points_at_the_tool_schema() {
        let invalid = |argument: &str| Error::ArgumentInvalid {
            argument: argument.to_owned(),
            detail: "not usable".to_owned(),
        };
        assert!(invalid("row_cap").remedy().contains("input schema"));
        assert!(
            invalid("run_once_key")
                .remedy()
                .contains("wait for the first call")
        );
        let stopped = Error::RunOnceStopped {
            started_at: "2026-12-22T00:00:00Z".to_owned(),
        };
        assert_eq!(stopped.id(), ErrorId::CommitOutcomeUnknown);
        assert!(stopped.remedy().contains("new `run_once_key`"));
    }

    #[test]
    fn an_unwritable_output_keeps_its_cause() {
        let error = Error::OutputUnwritable {
            target: "stdout".to_owned(),
            source: io_error(),
        };
        assert!(std::error::Error::source(&error).is_some());
    }
}
