use rmcp::model::ToolAnnotations;

use crate::config::{Mode, Settings, ToolGroup};
use crate::error::{Error, ErrorId};

pub const SCOPE_READ: &str = "ownpg:read";
pub const SCOPE_WRITE: &str = "ownpg:write";
pub const SCOPE_DDL: &str = "ownpg:ddl";
pub const SCOPE_ROLES: &str = "ownpg:roles";
pub const SCOPE_MAINTENANCE: &str = "ownpg:maintenance";
pub const SCOPE_HOST: &str = "ownpg:host";

const ALL_MODES: &[Mode] = &[Mode::ReadOnly, Mode::WriteOnly, Mode::ReadWrite];
const READ_MODES: &[Mode] = &[Mode::ReadOnly, Mode::ReadWrite];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolSpec {
    pub name: &'static str,
    pub title: &'static str,
    pub group: Option<ToolGroup>,
    pub modes: &'static [Mode],
    pub scope: &'static str,
    pub is_read_only: bool,
    pub is_destructive: bool,
    pub is_repeat_safe: bool,
    pub program: Option<&'static str>,
    pub target_level: TargetLevel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetLevel {
    Server,
    Database,
    Schema,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Absence {
    Mode,
    Group(ToolGroup),
    MaskingSwitch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    Open,
    NotLoaded(Absence),
    DeniedByPolicy,
    NoScope(&'static str),
}

impl Standing {
    #[must_use]
    pub const fn of(
        absence: Option<Absence>,
        is_permitted: bool,
        missing_scope: Option<&'static str>,
    ) -> Self {
        match (absence, is_permitted, missing_scope) {
            (Some(absence), ..) => Self::NotLoaded(absence),
            (None, false, _) => Self::DeniedByPolicy,
            (None, true, Some(scope)) => Self::NoScope(scope),
            (None, true, None) => Self::Open,
        }
    }
}

pub const TOOL_NOT_LOADED: &str = "tool.not_loaded";
pub const TOOL_NOT_FOUND: &str = "tool.not_found";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Obstacle {
    pub standing: Standing,
    pub code: &'static str,
    pub reason: String,
    pub remedy: String,
}

impl Obstacle {
    #[must_use]
    pub fn sentence(&self) -> String {
        format!("{}. {}", self.reason, self.remedy)
    }

    #[must_use]
    pub fn into_error(self, argument: &str) -> Error {
        match self.standing {
            Standing::NoScope(scope) => Error::ScopeInsufficient {
                scope: scope.to_owned(),
            },
            Standing::DeniedByPolicy => Error::PolicyRefused {
                reason: self.reason,
            },
            Standing::NotLoaded(_) | Standing::Open => Error::ArgumentInvalid {
                argument: argument.to_owned(),
                detail: self.sentence(),
            },
        }
    }
}

#[must_use]
pub fn version_triple(text: &str) -> Option<(u64, u64, u64)> {
    let core = text.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|part| part.parse::<u64>().ok());
    let major = parts.next()??;
    let minor = parts.next()??;
    let patch = parts.next()??;
    parts.next().is_none().then_some((major, minor, patch))
}

impl ToolSpec {
    #[must_use]
    pub const fn at_level(mut self, target_level: TargetLevel) -> Self {
        self.target_level = target_level;
        self
    }

    #[must_use]
    pub fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::with_title(self.title)
            .read_only(self.is_read_only)
            .destructive(self.is_destructive)
            .idempotent(self.is_repeat_safe)
            .open_world(false)
    }

    #[must_use]
    pub fn allowed_in(&self, mode: Mode) -> bool {
        self.modes.contains(&mode)
    }

    #[must_use]
    pub fn loads_for(&self, settings: &Settings) -> bool {
        self.absence(settings).is_none()
    }

    #[must_use]
    pub fn absence(&self, settings: &Settings) -> Option<Absence> {
        if !self.allowed_in(settings.mode.value) {
            return Some(Absence::Mode);
        }
        if self.name == PG_MASKING_RULES_SET.name && !settings.allow_masking_changes.value {
            return Some(Absence::MaskingSwitch);
        }
        self.group
            .filter(|group| !settings.loaded_groups().contains(group))
            .map(Absence::Group)
    }

    #[must_use]
    pub fn needed_scope(&self) -> Option<&'static str> {
        (self.name != PG_GUIDE.name).then_some(self.scope)
    }

    #[must_use]
    pub fn obstacle(&self, standing: Standing, mode: Mode) -> Option<Obstacle> {
        let name = self.name;
        let (code, reason, remedy) = match standing {
            Standing::Open => return None,
            Standing::NotLoaded(absence) => {
                let (reason, change) = self.absence_texts(absence, mode);
                (
                    TOOL_NOT_LOADED,
                    reason,
                    format!(
                        "The operator of this server can {change} and start it again; until then, go on without this tool."
                    ),
                )
            }
            Standing::DeniedByPolicy => (
                ErrorId::PolicyRefused.as_str(),
                format!("the caller policy of this server does not allow `{name}` for this caller"),
                format!(
                    "The operator of this server can add `{name}` to the tools of this caller in callers.json; it counts at the next call."
                ),
            ),
            Standing::NoScope(scope) => (
                ErrorId::ScopeInsufficient.as_str(),
                format!("`{name}` needs the scope `{scope}`, which the token does not carry"),
                Error::ScopeInsufficient {
                    scope: scope.to_owned(),
                }
                .remedy(),
            ),
        };
        Some(Obstacle {
            standing,
            code,
            reason,
            remedy,
        })
    }

    fn absence_texts(&self, absence: Absence, mode: Mode) -> (String, String) {
        let name = self.name;
        match absence {
            Absence::Mode => {
                let modes: Vec<&str> = self.modes.iter().map(|mode| mode.as_str()).collect();
                let modes = modes.join(" or ");
                (
                    format!(
                        "the tool `{name}` exists, and this server does not load it: it works in {modes} mode, and this server runs in {mode} mode"
                    ),
                    "choose another mode with `--mode` or OWNPG_MODE".to_owned(),
                )
            }
            Absence::Group(group) => {
                let group = group.as_str();
                (
                    format!(
                        "the tool `{name}` exists, and this server does not load it: it belongs to the group `{group}`, which is left out"
                    ),
                    format!("add `{group}` to `--tools` or OWNPG_TOOLS"),
                )
            }
            Absence::MaskingSwitch => (
                format!(
                    "the tool `{name}` exists, and this server does not load it: the operator turned changes of the masking rules off"
                ),
                "set OWNPG_ALLOW_MASKING_CHANGES to true".to_owned(),
            ),
        }
    }
}

const WRITE_MODES: &[Mode] = &[Mode::WriteOnly, Mode::ReadWrite];

const fn read_tool(name: &'static str, title: &'static str, modes: &'static [Mode]) -> ToolSpec {
    ToolSpec {
        name,
        title,
        group: None,
        modes,
        scope: SCOPE_READ,
        is_read_only: true,
        is_destructive: false,
        is_repeat_safe: true,
        program: None,
        target_level: TargetLevel::Schema,
    }
}

const fn write_tool(
    name: &'static str,
    title: &'static str,
    group: ToolGroup,
    is_destructive: bool,
    is_repeat_safe: bool,
) -> ToolSpec {
    ToolSpec {
        name,
        title,
        group: Some(group),
        modes: WRITE_MODES,
        scope: scope_for(Some(group)),
        is_read_only: false,
        is_destructive,
        is_repeat_safe,
        program: None,
        target_level: TargetLevel::Schema,
    }
}

pub const PG_LIST_OBJECTS: ToolSpec =
    read_tool("pg_list_objects", "List the objects of a schema", ALL_MODES);
pub const PG_DESCRIBE: ToolSpec =
    read_tool("pg_describe", "Describe one database object", ALL_MODES);
pub const PG_RUN_QUERY: ToolSpec = read_tool("pg_run_query", "Run one read statement", READ_MODES);
pub const PG_COUNT: ToolSpec = read_tool("pg_count", "Count rows in a table", READ_MODES);
pub const PG_EXPLAIN: ToolSpec = read_tool("pg_explain", "Explain a statement's plan", READ_MODES);
pub const PG_HEALTH: ToolSpec = read_tool("pg_health", "Summarize server health", ALL_MODES);
pub const PG_DOCTOR: ToolSpec = read_tool(
    "pg_doctor",
    "Report the connection and its settings",
    ALL_MODES,
);
pub const PG_GUIDE: ToolSpec =
    read_tool("pg_guide", "Read the guide of a tool or a plan", ALL_MODES)
        .at_level(TargetLevel::Server);
pub const PG_MASKING_RULES: ToolSpec = read_tool(
    "pg_masking_rules",
    "Read the column masking rules",
    ALL_MODES,
)
.at_level(TargetLevel::Server);
pub const PG_TRIAGE: ToolSpec = read_tool(
    "pg_triage",
    "Diagnose the database with a bounded check plan",
    READ_MODES,
);

pub const PG_INSERT: ToolSpec =
    write_tool("pg_insert", "Insert rows", ToolGroup::Write, false, false);
pub const PG_UPDATE: ToolSpec =
    write_tool("pg_update", "Update rows", ToolGroup::Write, true, false);
pub const PG_DELETE: ToolSpec =
    write_tool("pg_delete", "Delete rows", ToolGroup::Write, true, false);
pub const PG_MERGE: ToolSpec = write_tool(
    "pg_merge",
    "Upsert rows with MERGE",
    ToolGroup::Write,
    true,
    false,
);
pub const PG_RUN_WRITE: ToolSpec = write_tool(
    "pg_run_write",
    "Run one write statement",
    ToolGroup::Write,
    true,
    false,
);
pub const PG_COPY: ToolSpec = write_tool(
    "pg_copy",
    "Load or return rows in bulk",
    ToolGroup::Write,
    false,
    false,
);
pub const PG_TRANSACTION: ToolSpec = write_tool(
    "pg_transaction",
    "Open, commit, or roll back a transaction",
    ToolGroup::Transactions,
    true,
    false,
)
.at_level(TargetLevel::Database);

const fn ddl_tool(name: &'static str, title: &'static str) -> ToolSpec {
    write_tool(name, title, ToolGroup::Ddl, true, false)
}

pub const PG_TABLE: ToolSpec = ddl_tool("pg_table", "Create, alter, or drop a table");
pub const PG_COLUMN: ToolSpec = ddl_tool("pg_column", "Change a column");
pub const PG_CONSTRAINT: ToolSpec = ddl_tool("pg_constraint", "Manage a constraint");
pub const PG_INDEX: ToolSpec = ddl_tool("pg_index", "Create, drop, or rebuild an index");
pub const PG_VIEW: ToolSpec = ddl_tool("pg_view", "Create, drop, or refresh a view");
pub const PG_SEQUENCE: ToolSpec = ddl_tool("pg_sequence", "Create, alter, or drop a sequence");
pub const PG_ROUTINE: ToolSpec = ddl_tool(
    "pg_routine",
    "Create, alter, or drop a function or procedure",
);
pub const PG_TRIGGER: ToolSpec = ddl_tool("pg_trigger", "Create, drop, or toggle a trigger");
pub const PG_TYPE: ToolSpec = ddl_tool("pg_type", "Create, alter, or drop a type");
pub const PG_EXTENSION: ToolSpec =
    ddl_tool("pg_extension", "Install, update, or drop an extension");
pub const PG_PUBLICATION: ToolSpec = ddl_tool(
    "pg_publication",
    "Create, alter, rename, or drop a publication",
);
pub const PG_DATABASE: ToolSpec = ddl_tool(
    "pg_database",
    "List, create, copy, rename, change, or drop a database",
)
.at_level(TargetLevel::Server);
pub const PG_SCHEMA: ToolSpec = ddl_tool(
    "pg_schema",
    "List, create, rename, change, or drop a schema",
)
.at_level(TargetLevel::Database);
pub const PG_SUBSCRIPTION: ToolSpec = ddl_tool(
    "pg_subscription",
    "List, create, change, or drop a subscription",
)
.at_level(TargetLevel::Database);
pub const PG_REPLICATION_SLOT: ToolSpec = ddl_tool(
    "pg_replication_slot",
    "List, create, copy, advance, or drop a replication slot",
)
.at_level(TargetLevel::Database);
pub const PG_FOREIGN_SERVER: ToolSpec = ddl_tool(
    "pg_foreign_server",
    "List, create, change, or drop a foreign server",
)
.at_level(TargetLevel::Database);
pub const PG_USER_MAPPING: ToolSpec = ddl_tool(
    "pg_user_mapping",
    "List, create, change, or drop a login for a foreign server",
)
.at_level(TargetLevel::Database);
pub const PG_FOREIGN_TABLE: ToolSpec = ddl_tool(
    "pg_foreign_table",
    "Import, create, change, or drop foreign tables",
);
pub const PG_TABLESPACE: ToolSpec = ddl_tool(
    "pg_tablespace",
    "List, create, change, empty, or drop a tablespace",
)
.at_level(TargetLevel::Database);
pub const PG_STATISTICS: ToolSpec = ddl_tool(
    "pg_statistics",
    "List, create, change, or drop extended statistics",
);
pub const PG_CONFIGURE: ToolSpec = write_tool(
    "pg_configure",
    "Set or reset a setting for the server, a database, or a role",
    ToolGroup::Maintenance,
    false,
    true,
)
.at_level(TargetLevel::Server);
pub const PG_COMMENT: ToolSpec = write_tool(
    "pg_comment",
    "Set or remove a comment",
    ToolGroup::Ddl,
    false,
    true,
);
pub const PG_ROLE: ToolSpec = write_tool(
    "pg_role",
    "Create, alter, or drop a role",
    ToolGroup::Roles,
    true,
    false,
)
.at_level(TargetLevel::Server);
pub const PG_GRANT: ToolSpec = write_tool(
    "pg_grant",
    "Grant or revoke privileges",
    ToolGroup::Roles,
    true,
    true,
);
pub const PG_POLICY: ToolSpec = write_tool(
    "pg_policy",
    "Manage row-level security",
    ToolGroup::Roles,
    true,
    false,
);
pub const PG_PRIVILEGES: ToolSpec = write_tool(
    "pg_privileges",
    "List privileges or apply a template",
    ToolGroup::Roles,
    false,
    true,
);

const fn maintenance_tool(name: &'static str, title: &'static str) -> ToolSpec {
    write_tool(name, title, ToolGroup::Maintenance, false, true)
}

const fn monitoring_tool(name: &'static str, title: &'static str) -> ToolSpec {
    ToolSpec {
        name,
        title,
        group: Some(ToolGroup::Monitoring),
        modes: READ_MODES,
        scope: SCOPE_READ,
        is_read_only: true,
        is_destructive: false,
        is_repeat_safe: true,
        program: None,
        target_level: TargetLevel::Schema,
    }
}

pub const PG_VACUUM: ToolSpec = maintenance_tool("pg_vacuum", "Run VACUUM or CHECKPOINT");
pub const PG_ANALYZE: ToolSpec = maintenance_tool("pg_analyze", "Run ANALYZE");
pub const PG_REINDEX: ToolSpec = maintenance_tool("pg_reindex", "Rebuild indexes");
pub const PG_REFRESH: ToolSpec = maintenance_tool("pg_refresh", "Refresh a materialized view");
pub const PG_VACUUM_NEEDS: ToolSpec =
    monitoring_tool("pg_vacuum_needs", "Report tables that need a vacuum");
pub const PG_BACKEND: ToolSpec = write_tool(
    "pg_backend",
    "Cancel or terminate a backend",
    ToolGroup::Maintenance,
    true,
    false,
)
.at_level(TargetLevel::Database);
pub const PG_ACTIVITY: ToolSpec =
    monitoring_tool("pg_activity", "List running sessions").at_level(TargetLevel::Database);
pub const PG_LOCKS: ToolSpec =
    monitoring_tool("pg_locks", "List lock waits and blockers").at_level(TargetLevel::Database);
pub const PG_REPLICATION: ToolSpec = monitoring_tool("pg_replication", "Report replication state");
pub const PG_WAL: ToolSpec =
    monitoring_tool("pg_wal", "Report WAL and checkpoint activity").at_level(TargetLevel::Database);
pub const PG_INDEXES_HEALTH: ToolSpec = monitoring_tool(
    "pg_indexes_health",
    "Find invalid, duplicate, and unused indexes",
);
pub const PG_BLOAT: ToolSpec = monitoring_tool("pg_bloat", "Estimate table and index bloat");
pub const PG_SETTINGS: ToolSpec =
    monitoring_tool("pg_settings", "List server settings").at_level(TargetLevel::Database);
pub const PG_TOP_QUERIES: ToolSpec =
    monitoring_tool("pg_top_queries", "List the most expensive statements")
        .at_level(TargetLevel::Database);
pub const PG_POOL_STATUS: ToolSpec =
    monitoring_tool("pg_pool_status", "Report PgBouncer connection-pool status")
        .at_level(TargetLevel::Server);

const fn host_tool(
    name: &'static str,
    title: &'static str,
    program: &'static str,
    modes: &'static [Mode],
    is_read_only: bool,
    is_destructive: bool,
) -> ToolSpec {
    ToolSpec {
        name,
        title,
        group: Some(ToolGroup::Host),
        modes,
        scope: SCOPE_HOST,
        is_read_only,
        is_destructive,
        is_repeat_safe: !is_destructive,
        program: Some(program),
        target_level: TargetLevel::Schema,
    }
}

pub const PG_DUMP: ToolSpec = host_tool(
    "pg_dump",
    "Dump a schema, tables, or a database with pg_dump",
    "pg_dump",
    READ_MODES,
    false,
    false,
);
pub const PG_DUMPALL_GLOBALS: ToolSpec = host_tool(
    "pg_dumpall_globals",
    "Dump roles and tablespaces with pg_dumpall",
    "pg_dumpall",
    READ_MODES,
    false,
    false,
)
.at_level(TargetLevel::Database);
pub const PG_RESTORE: ToolSpec = host_tool(
    "pg_restore",
    "Restore an archive with pg_restore",
    "pg_restore",
    WRITE_MODES,
    false,
    true,
);
pub const PG_BASEBACKUP: ToolSpec = host_tool(
    "pg_basebackup",
    "Take a base backup with pg_basebackup",
    "pg_basebackup",
    READ_MODES,
    false,
    false,
)
.at_level(TargetLevel::Server);
pub const PG_UPGRADE_CHECK: ToolSpec = host_tool(
    "pg_upgrade_check",
    "Check an upgrade with pg_upgrade --check",
    "pg_upgrade",
    ALL_MODES,
    false,
    false,
)
.at_level(TargetLevel::Server);

pub const PG_COPY_OBJECTS: ToolSpec = host_tool(
    "pg_copy_objects",
    "Copy tables or a schema into another database",
    "pg_dump",
    &[Mode::ReadWrite],
    false,
    true,
);
pub const PG_RECOVERY: ToolSpec = ToolSpec {
    is_repeat_safe: false,
    ..host_tool(
        "pg_recovery",
        "Prepare a recovery to a point in time",
        "pg_ctl",
        ALL_MODES,
        false,
        false,
    )
}
.at_level(TargetLevel::Database);
pub const PG_UPGRADE: ToolSpec = host_tool(
    "pg_upgrade",
    "Plan and run the move to a new major version",
    "pg_upgrade",
    ALL_MODES,
    false,
    true,
)
.at_level(TargetLevel::Database);

pub const PG_BACKUP_LIST: ToolSpec = ToolSpec {
    name: "pg_backup_list",
    title: "List backups in output_dir",
    group: Some(ToolGroup::Host),
    modes: ALL_MODES,
    scope: SCOPE_HOST,
    is_read_only: true,
    is_destructive: false,
    is_repeat_safe: true,
    program: None,
    target_level: TargetLevel::Database,
};

pub const PG_BACKUP_CHECK: ToolSpec = ToolSpec {
    name: "pg_backup_check",
    title: "Check that a backup archive is readable",
    group: Some(ToolGroup::Host),
    modes: ALL_MODES,
    scope: SCOPE_HOST,
    is_read_only: true,
    is_destructive: false,
    is_repeat_safe: true,
    program: Some("pg_restore"),
    target_level: TargetLevel::Database,
};

pub const PG_TOPOLOGY: ToolSpec = monitoring_tool(
    "pg_topology",
    "Report the cluster topology and failover readiness",
)
.at_level(TargetLevel::Database);

pub const PG_MIGRATION_STATUS: ToolSpec = ToolSpec {
    name: "pg_migration_status",
    title: "Compare migration files with the applied history",
    group: Some(ToolGroup::Host),
    modes: READ_MODES,
    scope: SCOPE_HOST,
    is_read_only: true,
    is_destructive: false,
    is_repeat_safe: true,
    program: None,
    target_level: TargetLevel::Schema,
};

pub const PG_BACKUP_POLICY_SET: ToolSpec = ToolSpec {
    name: "pg_backup_policy_set",
    title: "Set the backup policy",
    group: Some(ToolGroup::Host),
    modes: WRITE_MODES,
    scope: SCOPE_HOST,
    is_read_only: false,
    is_destructive: false,
    is_repeat_safe: true,
    program: None,
    target_level: TargetLevel::Server,
};

pub const PG_BACKUP_STATUS: ToolSpec = ToolSpec {
    name: "pg_backup_status",
    title: "Report the backup policy, the newest backup, and WAL archiving",
    group: Some(ToolGroup::Host),
    modes: ALL_MODES,
    scope: SCOPE_HOST,
    is_read_only: true,
    is_destructive: false,
    is_repeat_safe: true,
    program: None,
    target_level: TargetLevel::Database,
};

pub const PG_BACKUP_RUN: ToolSpec = ToolSpec {
    name: "pg_backup_run",
    title: "Take a dump under the backup policy",
    group: Some(ToolGroup::Host),
    modes: READ_MODES,
    scope: SCOPE_HOST,
    is_read_only: false,
    is_destructive: true,
    is_repeat_safe: false,
    program: Some("pg_dump"),
    target_level: TargetLevel::Schema,
};

pub const PG_RESTORE_REHEARSAL: ToolSpec = ToolSpec {
    name: "pg_restore_rehearsal",
    title: "Restore a backup into a scratch database and compare it",
    group: Some(ToolGroup::Host),
    modes: WRITE_MODES,
    scope: SCOPE_HOST,
    is_read_only: false,
    is_destructive: false,
    is_repeat_safe: false,
    program: Some("pg_restore"),
    target_level: TargetLevel::Schema,
};

pub const PG_MIGRATION_PLAN: ToolSpec = ToolSpec {
    name: "pg_migration_plan",
    title: "List the migration files that are not applied",
    group: Some(ToolGroup::Host),
    modes: READ_MODES,
    scope: SCOPE_HOST,
    is_read_only: true,
    is_destructive: false,
    is_repeat_safe: true,
    program: None,
    target_level: TargetLevel::Schema,
};

pub const PG_MIGRATION_APPLY: ToolSpec = ToolSpec {
    name: "pg_migration_apply",
    title: "Apply one migration file and record it",
    group: Some(ToolGroup::Ddl),
    modes: WRITE_MODES,
    scope: SCOPE_DDL,
    is_read_only: false,
    is_destructive: true,
    is_repeat_safe: false,
    program: None,
    target_level: TargetLevel::Schema,
};

pub const PG_MIGRATION_CREATE: ToolSpec = write_tool(
    "pg_migration_create",
    "Start a new migration file",
    ToolGroup::Host,
    false,
    false,
);
pub const PG_MIGRATION_UNDO: ToolSpec = ddl_tool(
    "pg_migration_undo",
    "Undo applied migrations with their undo files",
);

pub const PG_MIGRATION_DRIFT: ToolSpec = ToolSpec {
    name: "pg_migration_drift",
    title: "Compare the live schema with the fingerprint recorded at apply",
    group: Some(ToolGroup::Host),
    modes: READ_MODES,
    scope: SCOPE_HOST,
    is_read_only: true,
    is_destructive: false,
    is_repeat_safe: true,
    program: None,
    target_level: TargetLevel::Schema,
};

pub const PG_APPROVAL: ToolSpec = write_tool(
    "pg_approval",
    "Request, decide, or list an approval",
    ToolGroup::Write,
    false,
    false,
);

pub const PG_ALERTS: ToolSpec =
    monitoring_tool("pg_alerts", "Evaluate the alert rules against the database")
        .at_level(TargetLevel::Database);

pub const PG_MASKING_RULES_SET: ToolSpec = write_tool(
    "pg_masking_rules_set",
    "Replace the column masking rules",
    ToolGroup::Write,
    true,
    true,
)
.at_level(TargetLevel::Server);

pub const PG_SAMPLE: ToolSpec =
    monitoring_tool("pg_sample", "Sample rows from a table with masking applied");

pub const PG_COMPLIANCE_REPORT: ToolSpec = monitoring_tool(
    "pg_compliance_report",
    "Report the security-relevant settings and their state",
);

pub const PG_CAPACITY: ToolSpec = monitoring_tool(
    "pg_capacity",
    "Report sizes, connections, and the oldest transaction",
);

pub const PG_CLUSTER_ACTION: ToolSpec = write_tool(
    "pg_cluster_action",
    "Switch over or fail over the cluster through Patroni",
    ToolGroup::Maintenance,
    true,
    false,
)
.at_level(TargetLevel::Server);

pub const TOOLS: &[ToolSpec] = &[
    PG_LIST_OBJECTS,
    PG_DESCRIBE,
    PG_RUN_QUERY,
    PG_COUNT,
    PG_EXPLAIN,
    PG_HEALTH,
    PG_DOCTOR,
    PG_GUIDE,
    PG_MASKING_RULES,
    PG_TRIAGE,
    PG_INSERT,
    PG_UPDATE,
    PG_DELETE,
    PG_MERGE,
    PG_RUN_WRITE,
    PG_COPY,
    PG_TRANSACTION,
    PG_TABLE,
    PG_COLUMN,
    PG_CONSTRAINT,
    PG_INDEX,
    PG_VIEW,
    PG_SEQUENCE,
    PG_ROUTINE,
    PG_TRIGGER,
    PG_TYPE,
    PG_EXTENSION,
    PG_PUBLICATION,
    PG_COMMENT,
    PG_ROLE,
    PG_GRANT,
    PG_POLICY,
    PG_PRIVILEGES,
    PG_VACUUM,
    PG_ANALYZE,
    PG_REINDEX,
    PG_REFRESH,
    PG_VACUUM_NEEDS,
    PG_BACKEND,
    PG_ACTIVITY,
    PG_LOCKS,
    PG_REPLICATION,
    PG_WAL,
    PG_INDEXES_HEALTH,
    PG_BLOAT,
    PG_SETTINGS,
    PG_TOP_QUERIES,
    PG_POOL_STATUS,
    PG_DUMP,
    PG_DUMPALL_GLOBALS,
    PG_RESTORE,
    PG_BASEBACKUP,
    PG_UPGRADE_CHECK,
    PG_BACKUP_LIST,
    PG_BACKUP_CHECK,
    PG_TOPOLOGY,
    PG_MIGRATION_STATUS,
    PG_BACKUP_POLICY_SET,
    PG_BACKUP_STATUS,
    PG_BACKUP_RUN,
    PG_RESTORE_REHEARSAL,
    PG_MIGRATION_PLAN,
    PG_MIGRATION_APPLY,
    PG_MIGRATION_DRIFT,
    PG_APPROVAL,
    PG_ALERTS,
    PG_MASKING_RULES_SET,
    PG_SAMPLE,
    PG_COMPLIANCE_REPORT,
    PG_CAPACITY,
    PG_CLUSTER_ACTION,
    PG_DATABASE,
    PG_SCHEMA,
    PG_CONFIGURE,
    PG_MIGRATION_CREATE,
    PG_MIGRATION_UNDO,
    PG_SUBSCRIPTION,
    PG_REPLICATION_SLOT,
    PG_FOREIGN_SERVER,
    PG_USER_MAPPING,
    PG_FOREIGN_TABLE,
    PG_TABLESPACE,
    PG_STATISTICS,
    PG_COPY_OBJECTS,
    PG_RECOVERY,
    PG_UPGRADE,
];

#[must_use]
pub fn spec(name: &str) -> Option<&'static ToolSpec> {
    TOOLS.iter().find(|tool| tool.name == name)
}

#[must_use]
pub fn why_absent(name: &str, settings: &Settings) -> Obstacle {
    let known = spec(name).and_then(|spec| {
        spec.obstacle(
            Standing::NotLoaded(spec.absence(settings)?),
            settings.mode.value,
        )
    });
    known.unwrap_or_else(|| {
        let shown = crate::shape::cut_graphemes(name, SHOWN_NAME_CHARS);
        Obstacle {
            standing: Standing::Open,
            code: TOOL_NOT_FOUND,
            reason: format!("tool not found: no tool is named `{shown}`"),
            remedy: "The tool list of this server names every tool it answers.".to_owned(),
        }
    })
}

const SHOWN_NAME_CHARS: usize = 64;

#[must_use]
pub fn loaded(settings: &Settings) -> Vec<&'static ToolSpec> {
    TOOLS
        .iter()
        .filter(|tool| tool.loads_for(settings))
        .collect()
}

#[must_use]
pub const fn scope_for(group: Option<ToolGroup>) -> &'static str {
    match group {
        None | Some(ToolGroup::Monitoring) => SCOPE_READ,
        Some(ToolGroup::Write | ToolGroup::Transactions) => SCOPE_WRITE,
        Some(ToolGroup::Ddl) => SCOPE_DDL,
        Some(ToolGroup::Roles) => SCOPE_ROLES,
        Some(ToolGroup::Maintenance) => SCOPE_MAINTENANCE,
        Some(ToolGroup::Host) => SCOPE_HOST,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn a_version_reads_as_three_numbers_or_not_at_all() {
        assert_eq!(version_triple("1.2.3-rc.1"), Some((1, 2, 3)));
        assert!(version_triple("1.2").is_none());
    }

    #[test]
    fn the_mcpb_manifest_lists_every_tool_and_prompt_by_name() {
        let manifest: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../mcpb/manifest.json"
        )))
        .expect("the MCPB manifest parses");
        let listed_pairs: Vec<(String, String)> = manifest["tools"]
            .as_array()
            .expect("tools is an array")
            .iter()
            .map(|tool| {
                (
                    tool["name"].as_str().unwrap_or_default().to_owned(),
                    tool["description"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect();
        let expected_pairs: Vec<(String, String)> = TOOLS
            .iter()
            .map(|tool| (tool.name.to_owned(), tool.title.to_owned()))
            .collect();
        assert_eq!(listed_pairs, expected_pairs);
        let prompts: Vec<&str> = manifest["prompts"]
            .as_array()
            .expect("prompts is an array")
            .iter()
            .filter_map(|prompt| prompt["name"].as_str())
            .collect();
        assert_eq!(
            prompts,
            [
                crate::server::prompts::DIAGNOSE_SLOW_QUERY,
                crate::server::prompts::REVIEW_INDEXES,
                crate::server::prompts::PLAN_COLUMN_CHANGE,
                crate::server::jobs::START_PROJECT_DATABASE,
                crate::server::jobs::CHANGE_SCHEMA_SAFELY,
                crate::server::jobs::RESTORE_AFTER_LOSS,
                crate::server::jobs::TUNE_SLOW_DATABASE,
                crate::server::jobs::MOVE_TO_NEW_VERSION,
                crate::server::jobs::RETIRE_DATABASE,
            ]
        );
        assert_eq!(manifest["version"], crate::VERSION);
    }

    #[test]
    fn every_tool_appears_once_with_the_prefix_and_a_short_name() {
        let mut seen = BTreeSet::new();
        for tool in TOOLS {
            assert!(seen.insert(tool.name), "{} is listed twice", tool.name);
            assert!(
                tool.name.starts_with("pg_"),
                "{} lacks the prefix",
                tool.name
            );
            assert!(tool.name.len() < 64, "{} is too long", tool.name);
            assert!(!tool.title.is_empty(), "{} has no title", tool.name);
            assert!(!tool.modes.is_empty(), "{} allows no mode", tool.name);
        }
    }

    #[test]
    fn every_tool_carries_the_scope_of_its_group() {
        for tool in TOOLS {
            assert_eq!(tool.scope, scope_for(tool.group), "{}", tool.name);
        }
        for group in ToolGroup::ALL {
            assert!(scope_for(Some(group)).starts_with("ownpg:"));
        }
    }

    #[test]
    fn only_a_tool_whose_second_run_changes_nothing_more_is_marked_repeat_safe() {
        let repeat_safe: Vec<&str> = TOOLS
            .iter()
            .filter(|tool| !tool.is_read_only && tool.is_repeat_safe)
            .map(|tool| tool.name)
            .collect();
        assert_eq!(
            repeat_safe,
            [
                "pg_comment",
                "pg_grant",
                "pg_privileges",
                "pg_vacuum",
                "pg_analyze",
                "pg_reindex",
                "pg_refresh",
                "pg_dump",
                "pg_dumpall_globals",
                "pg_basebackup",
                "pg_upgrade_check",
                "pg_backup_policy_set",
                "pg_masking_rules_set",
                "pg_configure",
            ]
        );
    }

    #[test]
    fn every_lifecycle_tool_has_its_mode_scope_target_level_and_warning() {
        use TargetLevel::{Database, Schema, Server};
        for (name, scope, modes, target_level, is_destructive) in [
            ("pg_database", SCOPE_DDL, WRITE_MODES, Server, true),
            ("pg_schema", SCOPE_DDL, WRITE_MODES, Database, true),
            ("pg_subscription", SCOPE_DDL, WRITE_MODES, Database, true),
            (
                "pg_replication_slot",
                SCOPE_DDL,
                WRITE_MODES,
                Database,
                true,
            ),
            ("pg_foreign_server", SCOPE_DDL, WRITE_MODES, Database, true),
            ("pg_user_mapping", SCOPE_DDL, WRITE_MODES, Database, true),
            ("pg_foreign_table", SCOPE_DDL, WRITE_MODES, Schema, true),
            ("pg_tablespace", SCOPE_DDL, WRITE_MODES, Database, true),
            ("pg_statistics", SCOPE_DDL, WRITE_MODES, Schema, true),
            (
                "pg_copy_objects",
                SCOPE_HOST,
                &[Mode::ReadWrite][..],
                Schema,
                true,
            ),
            ("pg_recovery", SCOPE_HOST, ALL_MODES, Database, false),
            ("pg_upgrade", SCOPE_HOST, ALL_MODES, Database, true),
        ] {
            let tool = spec(name).unwrap();
            assert_eq!(tool.scope, scope, "{name}");
            assert_eq!(tool.modes, modes, "{name}");
            assert_eq!(tool.target_level, target_level, "{name}");
            assert_eq!(tool.is_destructive, is_destructive, "{name}");
            assert!(!tool.is_read_only && !tool.is_repeat_safe, "{name}");
        }
    }

    #[test]
    fn every_state_of_a_tool_for_a_caller_has_one_standing_with_a_reason_and_a_mover() {
        let absences = [None, Some(Absence::Mode), Some(Absence::MaskingSwitch)]
            .into_iter()
            .chain(ToolGroup::ALL.map(|group| Some(Absence::Group(group))));
        for absence in absences {
            for is_permitted in [true, false] {
                for missing_scope in [None, Some(SCOPE_DDL)] {
                    let standing = Standing::of(absence, is_permitted, missing_scope);
                    let is_open = absence.is_none() && is_permitted && missing_scope.is_none();
                    assert_eq!(standing == Standing::Open, is_open, "{standing:?}");
                    let found = PG_TABLE.obstacle(standing, Mode::ReadOnly);
                    assert_eq!(found.is_none(), is_open, "{standing:?}");
                    let Some(found) = found else { continue };
                    assert!(found.reason.contains("`pg_table`"), "{found:?}");
                    assert!(found.remedy.contains("operator"), "{found:?}");
                    let code = match standing {
                        Standing::NotLoaded(_) => TOOL_NOT_LOADED,
                        Standing::DeniedByPolicy => "policy.refused",
                        _ => "scope.insufficient",
                    };
                    assert_eq!(found.code, code);
                    let error = found.into_error("name");
                    assert_eq!(
                        error.id() == ErrorId::ArgumentInvalid,
                        code == TOOL_NOT_LOADED,
                        "{error}"
                    );
                }
            }
        }
    }

    #[test]
    fn only_the_guide_needs_no_scope() {
        let open: Vec<&str> = TOOLS
            .iter()
            .filter(|tool| tool.needed_scope().is_none())
            .map(|tool| tool.name)
            .collect();
        assert_eq!(open, ["pg_guide"]);
    }

    #[test]
    fn default_tools_are_read_only_and_closed_world() {
        for tool in TOOLS.iter().filter(|tool| tool.group.is_none()) {
            let annotations = tool.annotations();
            assert_eq!(annotations.read_only_hint, Some(true), "{}", tool.name);
            assert_eq!(annotations.open_world_hint, Some(false), "{}", tool.name);
            assert_eq!(annotations.title.as_deref(), Some(tool.title));
        }
    }

    #[test]
    fn a_read_tool_is_absent_in_write_only_mode() {
        let run_query = spec("pg_run_query").unwrap();
        assert!(run_query.allowed_in(Mode::ReadOnly));
        assert!(!run_query.allowed_in(Mode::WriteOnly));
        let describe = spec("pg_describe").unwrap();
        assert!(describe.allowed_in(Mode::WriteOnly));
        assert!(spec("pg_missing").is_none());
    }

    #[test]
    fn a_tool_that_reads_rows_out_is_absent_in_write_only_mode() {
        for name in [
            "pg_dump",
            "pg_dumpall_globals",
            "pg_basebackup",
            "pg_backup_run",
        ] {
            let tool = spec(name).unwrap();
            assert!(!tool.allowed_in(Mode::WriteOnly), "{name}");
            assert!(tool.allowed_in(Mode::ReadOnly), "{name}");
            assert!(tool.allowed_in(Mode::ReadWrite), "{name}");
            assert_eq!(
                tool.annotations().read_only_hint,
                Some(false),
                "{name} writes a file"
            );
        }
        let restore = spec("pg_restore").unwrap();
        assert!(restore.allowed_in(Mode::WriteOnly));
        assert!(!restore.allowed_in(Mode::ReadOnly));
    }

    #[test]
    fn a_tool_that_writes_a_file_is_not_marked_read_only_and_masking_set_is_destructive() {
        for name in [
            "pg_dump",
            "pg_dumpall_globals",
            "pg_basebackup",
            "pg_upgrade_check",
            "pg_restore",
            "pg_backup_policy_set",
            "pg_backup_run",
            "pg_restore_rehearsal",
            "pg_masking_rules_set",
            "pg_migration_apply",
            "pg_copy_objects",
            "pg_recovery",
            "pg_upgrade",
        ] {
            let tool = spec(name).unwrap();
            assert_eq!(tool.annotations().read_only_hint, Some(false), "{name}");
        }
        let masking = spec("pg_masking_rules_set").unwrap();
        assert_eq!(masking.annotations().destructive_hint, Some(true));
    }
}

#[cfg(test)]
mod snapshots {
    use std::collections::BTreeMap;

    use super::*;
    use crate::config::{AppPaths, Environment, FlagLayer, Sources, resolve};
    use crate::tools::all_routes;

    const READ_ONLY_LIST_BYTES: usize = 19_000;
    const FULL_LIST_BYTES: usize = 69_000;

    fn settings_for(mode: Mode, tools: &str) -> Settings {
        let directory = tempfile::tempdir().unwrap();
        let mut vars = BTreeMap::from([("OWNPG_DATABASE".to_owned(), "app".to_owned())]);
        if !tools.is_empty() {
            vars.insert("OWNPG_TOOLS".to_owned(), tools.to_owned());
        }
        let env = Environment::new(vars, Some(directory.path().to_path_buf()), None);
        let paths = AppPaths::from_base(directory.path().join("c"), directory.path().join("d"));
        resolve(
            FlagLayer {
                mode: Some(mode),
                ..FlagLayer::default()
            },
            Sources {
                env: &env,
                paths,
                keychain: None,
            },
        )
        .unwrap()
        .0
    }

    fn listed(settings: &Settings) -> Vec<rmcp::model::Tool> {
        let routes = all_routes().unwrap();
        loaded(settings)
            .iter()
            .filter_map(|spec| routes.iter().find(|route| route.spec.name == spec.name))
            .map(|route| route.brief.clone())
            .collect()
    }

    #[test]
    fn a_caller_sets_the_masking_rules_in_a_write_mode_until_the_operator_locks_them() {
        let names = |settings: &Settings| -> Vec<&str> {
            loaded(settings).iter().map(|tool| tool.name).collect()
        };
        for mode in [Mode::ReadOnly, Mode::WriteOnly, Mode::ReadWrite] {
            let settings = settings_for(mode, "");
            assert!(names(&settings).contains(&"pg_masking_rules"));
            assert_eq!(
                names(&settings).contains(&"pg_masking_rules_set"),
                mode.allows_writes(),
                "{mode}"
            );
        }
        let mut locked = settings_for(Mode::ReadWrite, "");
        locked.allow_masking_changes.value = false;
        assert!(names(&locked).contains(&"pg_masking_rules"));
        assert!(!names(&locked).contains(&"pg_masking_rules_set"));
        assert_eq!(spec("pg_masking_rules_set").unwrap().scope, SCOPE_WRITE);
    }

    #[test]
    fn a_tool_that_is_not_loaded_is_told_with_its_cause_and_never_as_unknown() {
        let mut locked = settings_for(Mode::ReadWrite, "write");
        locked.allow_masking_changes.value = false;
        for settings in [
            settings_for(Mode::ReadOnly, ""),
            settings_for(Mode::WriteOnly, ""),
            settings_for(Mode::ReadWrite, "write"),
            locked,
        ] {
            for tool in TOOLS.iter().filter(|tool| !tool.loads_for(&settings)) {
                let absent = why_absent(tool.name, &settings);
                assert_eq!(absent.code, TOOL_NOT_LOADED, "{}", tool.name);
                assert!(absent.reason.contains("exists"), "{absent:?}");
            }
        }
        let grouped = settings_for(Mode::ReadWrite, "write");
        let locks = why_absent("pg_locks", &grouped);
        assert!(locks.reason.contains("`monitoring`"), "{locks:?}");
        assert!(locks.remedy.contains("OWNPG_TOOLS"), "{locks:?}");
        let reading = settings_for(Mode::ReadOnly, "");
        let restore = why_absent("pg_restore", &reading);
        assert!(restore.reason.contains("read-only mode"), "{restore:?}");
        assert!(restore.remedy.contains("OWNPG_MODE"), "{restore:?}");
        let unknown = why_absent("pg_nope", &reading);
        assert_eq!(unknown.code, TOOL_NOT_FOUND);
        assert!(!unknown.reason.contains("exists"), "{unknown:?}");
    }

    #[test]
    fn the_tool_list_is_stable_per_mode() {
        for (mode, label) in [
            (Mode::ReadOnly, "read-only"),
            (Mode::WriteOnly, "write-only"),
            (Mode::ReadWrite, "read-write"),
        ] {
            let tools = listed(&settings_for(mode, ""));
            insta::assert_json_snapshot!(format!("tools-list-{label}"), tools);
        }
    }

    #[test]
    fn every_route_publishes_a_pinned_input_and_output_schema() {
        let routes = all_routes().unwrap();
        let schemas: Vec<serde_json::Value> = routes
            .iter()
            .map(|route| {
                serde_json::json!({
                    "name": route.spec.name,
                    "input": route.tool.input_schema,
                    "output": route.tool.output_schema,
                })
            })
            .collect();
        assert_eq!(schemas.len(), routes.len());
        insta::assert_json_snapshot!("tools-schemas-all-routes", schemas);
    }

    #[test]
    fn a_route_that_accepts_dry_run_declares_the_dry_run_shape() {
        for route in all_routes().unwrap() {
            let accepts_dry_run = route
                .tool
                .input_schema
                .get("properties")
                .and_then(serde_json::Value::as_object)
                .is_some_and(|properties| properties.contains_key("dry_run"));
            if !accepts_dry_run {
                continue;
            }
            let schema_json = serde_json::to_string(&route.tool.output_schema).unwrap();
            assert!(
                schema_json.contains("\"dry_run\""),
                "{} accepts dry_run but its output schema has no dry-run shape",
                route.spec.name
            );
        }
    }

    #[test]
    fn the_tool_lists_fit_their_budgets() {
        for (mode, budget) in [
            (Mode::ReadOnly, READ_ONLY_LIST_BYTES),
            (Mode::ReadWrite, FULL_LIST_BYTES),
        ] {
            let bytes = serde_json::to_string(&listed(&settings_for(mode, "")))
                .unwrap()
                .len();
            assert!(
                bytes <= budget,
                "the {mode} tools/list is {bytes} bytes; the budget is {budget} bytes, about 4.1 bytes per token"
            );
        }
    }
}
