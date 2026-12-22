use rmcp::model::ToolAnnotations;

use crate::config::{Mode, Settings, ToolGroup};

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
    pub deprecated: Option<Deprecation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deprecation {
    pub replacement: &'static str,
    pub removed_in: &'static str,
}

pub const DEPRECATION_WINDOW_MINORS: u64 = 1;

#[must_use]
pub fn version_triple(text: &str) -> Option<(u64, u64, u64)> {
    let core = text.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|part| part.parse::<u64>().ok());
    let major = parts.next()??;
    let minor = parts.next()??;
    let patch = parts.next()??;
    parts.next().is_none().then_some((major, minor, patch))
}

impl Deprecation {
    #[must_use]
    pub fn within_window(&self, current: &str) -> bool {
        let (Some((major, minor, _)), Some((removed_major, removed_minor, _))) =
            (version_triple(current), version_triple(self.removed_in))
        else {
            return false;
        };
        removed_major > major
            || (removed_major == major && removed_minor >= minor + DEPRECATION_WINDOW_MINORS)
    }
}

impl ToolSpec {
    #[must_use]
    pub fn description(&self, description: &'static str) -> std::borrow::Cow<'static, str> {
        match self.deprecated {
            Some(deprecation) => std::borrow::Cow::Owned(format!(
                "Deprecated: use {} instead; this tool is removed in {}. {description}",
                deprecation.replacement, deprecation.removed_in
            )),
            None => std::borrow::Cow::Borrowed(description),
        }
    }
}

impl ToolSpec {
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
        let mode = settings.mode.value;
        if !self.allowed_in(mode) {
            return false;
        }
        if self.name == PG_MASKING_RULES_SET.name && !settings.allow_masking_changes.value {
            return false;
        }
        let group_loaded = match self.group {
            None => true,
            Some(group) => settings.loaded_groups().contains(&group),
        };
        group_loaded
            && self.program.is_none_or(|program| {
                crate::config::programs::find_program(settings, program).is_some()
            })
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
        deprecated: None,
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
        deprecated: None,
    }
}

pub const PG_LIST_OBJECTS: ToolSpec = read_tool(
    "pg_list_objects",
    "List objects in the scoped schema",
    ALL_MODES,
);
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
pub const PG_MASKING_RULES: ToolSpec = read_tool(
    "pg_masking_rules",
    "Read the column masking rules",
    ALL_MODES,
);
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
pub const PG_EXPLAIN_WRITE: ToolSpec = write_tool(
    "pg_explain_write",
    "Measure a data-changing statement and roll it back",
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
);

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
);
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
    true,
    true,
);

const fn maintenance_tool(
    name: &'static str,
    title: &'static str,
    is_destructive: bool,
) -> ToolSpec {
    write_tool(name, title, ToolGroup::Maintenance, is_destructive, true)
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
        deprecated: None,
    }
}

pub const PG_VACUUM: ToolSpec = maintenance_tool("pg_vacuum", "Run VACUUM or CHECKPOINT", true);
pub const PG_ANALYZE: ToolSpec = maintenance_tool("pg_analyze", "Run ANALYZE", false);
pub const PG_REINDEX: ToolSpec = maintenance_tool("pg_reindex", "Rebuild indexes", false);
pub const PG_REFRESH: ToolSpec =
    maintenance_tool("pg_refresh", "Refresh a materialized view", false);
pub const PG_VACUUM_NEEDS: ToolSpec =
    monitoring_tool("pg_vacuum_needs", "Report tables that need a vacuum");
pub const PG_BACKEND: ToolSpec = write_tool(
    "pg_backend",
    "Cancel or terminate a backend",
    ToolGroup::Maintenance,
    true,
    false,
);
pub const PG_ACTIVITY: ToolSpec = monitoring_tool("pg_activity", "List running sessions");
pub const PG_LOCKS: ToolSpec = monitoring_tool("pg_locks", "List lock waits and blockers");
pub const PG_REPLICATION: ToolSpec = monitoring_tool("pg_replication", "Report replication state");
pub const PG_WAL: ToolSpec = monitoring_tool("pg_wal", "Report WAL and checkpoint activity");
pub const PG_INDEXES_HEALTH: ToolSpec = monitoring_tool(
    "pg_indexes_health",
    "Find invalid, duplicate, and unused indexes",
);
pub const PG_BLOAT: ToolSpec = monitoring_tool("pg_bloat", "Estimate table and index bloat");
pub const PG_SETTINGS: ToolSpec = monitoring_tool("pg_settings", "List server settings");
pub const PG_TOP_QUERIES: ToolSpec =
    monitoring_tool("pg_top_queries", "List the most expensive statements");
pub const PG_POOL_STATUS: ToolSpec =
    monitoring_tool("pg_pool_status", "Report PgBouncer connection-pool status");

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
        deprecated: None,
    }
}

pub const PG_DUMP: ToolSpec = host_tool(
    "pg_dump",
    "Dump the scoped schema with pg_dump",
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
);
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
);
pub const PG_UPGRADE_CHECK: ToolSpec = host_tool(
    "pg_upgrade_check",
    "Check an upgrade with pg_upgrade --check",
    "pg_upgrade",
    ALL_MODES,
    false,
    false,
);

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
    deprecated: None,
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
    deprecated: None,
};

pub const PG_TOPOLOGY: ToolSpec = monitoring_tool(
    "pg_topology",
    "Report the cluster topology and failover readiness",
);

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
    deprecated: None,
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
    deprecated: None,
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
    deprecated: None,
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
    deprecated: None,
};

pub const PG_RESTORE_REHEARSAL: ToolSpec = ToolSpec {
    name: "pg_restore_rehearsal",
    title: "Restore a backup into a scratch database and compare it",
    group: Some(ToolGroup::Host),
    modes: WRITE_MODES,
    scope: SCOPE_HOST,
    is_read_only: false,
    is_destructive: true,
    is_repeat_safe: false,
    program: Some("pg_restore"),
    deprecated: None,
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
    deprecated: None,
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
    deprecated: None,
};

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
    deprecated: None,
};

pub const PG_APPROVAL: ToolSpec = write_tool(
    "pg_approval",
    "Request, decide, or list an approval",
    ToolGroup::Write,
    false,
    false,
);

pub const PG_ALERTS: ToolSpec =
    monitoring_tool("pg_alerts", "Evaluate the alert rules against the database");

pub const PG_MASKING_RULES_SET: ToolSpec = write_tool(
    "pg_masking_rules_set",
    "Replace the column masking rules",
    ToolGroup::Write,
    true,
    true,
);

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
);

pub const TOOLS: &[ToolSpec] = &[
    PG_LIST_OBJECTS,
    PG_DESCRIBE,
    PG_RUN_QUERY,
    PG_COUNT,
    PG_EXPLAIN,
    PG_HEALTH,
    PG_DOCTOR,
    PG_MASKING_RULES,
    PG_TRIAGE,
    PG_INSERT,
    PG_UPDATE,
    PG_DELETE,
    PG_MERGE,
    PG_RUN_WRITE,
    PG_EXPLAIN_WRITE,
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
];

#[must_use]
pub fn spec(name: &str) -> Option<&'static ToolSpec> {
    TOOLS.iter().find(|tool| tool.name == name)
}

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
    fn a_removed_tool_names_its_replacement_and_removal_version_first() {
        let retired = ToolSpec {
            deprecated: Some(Deprecation {
                replacement: "pg_run_query",
                removed_in: "2.0.0",
            }),
            ..PG_COUNT
        };
        let text = retired.description("Count rows in a table.");
        assert!(
            text.starts_with(
                "Deprecated: use pg_run_query instead; this tool is removed in 2.0.0. "
            )
        );
        assert!(text.ends_with("Count rows in a table."));
        assert_eq!(
            PG_COUNT.description("Count rows in a table."),
            "Count rows in a table."
        );
        assert!(TOOLS.iter().all(|tool| tool.deprecated.is_none()));
    }

    #[test]
    fn a_deprecation_removes_the_tool_no_sooner_than_the_window_allows() {
        let soon = Deprecation {
            replacement: "pg_run_query",
            removed_in: "0.1.5",
        };
        assert!(!soon.within_window("0.1.0"));
        let next_minor = Deprecation {
            replacement: "pg_run_query",
            removed_in: "0.2.0",
        };
        assert!(next_minor.within_window("0.1.7"));
        let next_major = Deprecation {
            replacement: "pg_run_query",
            removed_in: "2.0.0",
        };
        assert!(next_major.within_window("1.9.0"));
        assert!(!next_major.within_window("2.0.0"));
        assert!(version_triple("1.2.3-rc.1").is_some());
        assert!(version_triple("1.2").is_none());
        for tool in TOOLS.iter() {
            if let Some(deprecation) = tool.deprecated {
                assert!(
                    deprecation.within_window(crate::VERSION),
                    "{} is removed in {}, too soon after {}",
                    tool.name,
                    deprecation.removed_in,
                    crate::VERSION
                );
            }
        }
    }

    #[test]
    fn the_mcpb_manifest_lists_the_default_tools_and_prompts_by_name() {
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
            .filter(|tool| tool.group.is_none())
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
            ]
        );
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
    fn a_measured_write_never_carries_the_read_only_hint() {
        let explain = spec("pg_explain").unwrap();
        assert_eq!(explain.annotations().read_only_hint, Some(true));
        let measured = spec("pg_explain_write").unwrap();
        assert_eq!(measured.annotations().read_only_hint, Some(false));
        assert_eq!(measured.annotations().destructive_hint, Some(true));
        assert_eq!(measured.scope, SCOPE_WRITE);
        assert!(!measured.allowed_in(Mode::ReadOnly));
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
            "pg_explain_write",
            "pg_migration_apply",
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

    pub(crate) const TOKEN_BUDGET_BYTES: usize = 28_000;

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
            .map(|route| route.tool.clone())
            .collect()
    }

    #[test]
    fn a_caller_always_reads_the_masking_rules_and_sets_them_only_when_the_operator_allows_it() {
        let names = |settings: &Settings| -> Vec<&str> {
            loaded(settings).iter().map(|tool| tool.name).collect()
        };
        for mode in [Mode::ReadOnly, Mode::WriteOnly, Mode::ReadWrite] {
            assert!(names(&settings_for(mode, "")).contains(&"pg_masking_rules"));
        }
        let mut settings = settings_for(Mode::ReadWrite, "write");
        assert!(names(&settings).contains(&"pg_run_write"));
        assert!(!names(&settings).contains(&"pg_masking_rules_set"));
        settings.allow_masking_changes.value = true;
        assert!(names(&settings).contains(&"pg_masking_rules_set"));
        let mut read_only = settings_for(Mode::ReadOnly, "");
        read_only.allow_masking_changes.value = true;
        assert!(!names(&read_only).contains(&"pg_masking_rules_set"));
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
    fn the_default_set_fits_the_token_budget() {
        let tools = listed(&settings_for(Mode::ReadOnly, ""));
        let bytes = serde_json::to_string(&tools).unwrap().len();
        assert!(
            bytes <= TOKEN_BUDGET_BYTES,
            "the default tools/list is {bytes} bytes; the budget is {TOKEN_BUDGET_BYTES} bytes, four per token for 7000 tokens (measured at 4.1 bytes per token with the o200k_base tokenizer on 2026-09-13)"
        );
    }
}
