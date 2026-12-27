use std::time::Duration;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    GeneratedKind, Identity, Missing, ReferentialAction, Toggle, cascade_suffix, if_exists_clause,
    if_not_exists_clause, run_ddl, scoped_name,
};
use crate::engine::Features;
use crate::error::{Error, Result};
use crate::render::{
    QualifiedName, expression, identifier_list, operator, optional_identifier, partition_bound,
    quote_identifier, type_name, validate_identifier, verify,
};
use crate::tool_specs;
use crate::tools::added_reports;
use crate::tools::change;
use crate::tools::ddl::index::index_expression;
use crate::tools::write::execute_within;
use crate::tools::{Call, Outcome, Route, route};

const TABLE_DESCRIPTION: &str = "Create, alter, rename, truncate, or drop a table in the schema of the call, and attach or detach partitions. detach_partition with concurrently works in two halves and waits between them for every transaction that uses the table; when it stops there, the answer says so, and finish_detach ends it. create takes columns with types, defaults, identity, generated expressions, and inline constraints, plus a composite primary key, partitioning, LIKE, and inheritance. drop and truncate are destructive and need confirm: true or the confirmation prompt. dry_run returns the rendered SQL.";

const COLUMN_DESCRIPTION: &str = "Change one column of a table in the schema of the call: add, drop, rename, alter_type (with an optional USING expression), set_default, drop_default, set_not_null, drop_not_null, add_identity, drop_identity, set_statistics, set_storage, or set_compression. drop and a type change with USING are destructive and need confirm: true or the confirmation prompt.";

const CONSTRAINT_DESCRIPTION: &str = "Manage constraints on a table in the schema of the call: add a primary key, unique, check, foreign key, exclusion, or named not-null constraint (with NOT VALID, DEFERRABLE, NULLS NOT DISTINCT on 15 and later, WITHOUT OVERLAPS and NOT ENFORCED on 18 and later), then validate, rename, alter, or drop it. drop is destructive and needs confirm: true or the confirmation prompt.";

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ColumnSpec {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub data_type: String,
    #[serde(default)]
    pub not_null: bool,
    #[serde(default)]
    pub default: String,
    #[serde(default)]
    pub primary_key: bool,
    #[serde(default)]
    pub unique: bool,
    #[serde(default)]
    pub check: String,
    #[serde(default)]
    pub identity: Identity,
    #[serde(default)]
    pub generated: String,
    #[serde(default)]
    pub generated_kind: GeneratedKind,
    #[serde(default)]
    pub references: String,
    #[serde(default)]
    pub references_column: String,
    #[serde(default)]
    pub on_delete: ReferentialAction,
    #[serde(default)]
    pub on_update: ReferentialAction,
    #[serde(default)]
    pub collation: String,
}

pub fn column_definition(call: &Call, column: &ColumnSpec, kind: &str) -> Result<String> {
    validate_identifier(kind, &column.name)?;
    let mut parts = vec![
        quote_identifier(&column.name),
        type_name(kind, &column.data_type)?,
    ];
    if let Some(quoted) = optional_identifier("collation", &column.collation)? {
        parts.push(format!("COLLATE {quoted}"));
    }
    if !column.default.trim().is_empty() {
        parts.push(format!(
            "DEFAULT {}",
            expression("default", &column.default)?
        ));
    }
    if !column.generated.trim().is_empty() {
        let mode = match column.generated_kind {
            GeneratedKind::Virtual => {
                if !call
                    .engine()
                    .features()
                    .supports_virtual_generated_columns()
                {
                    return Err(Error::ArgumentInvalid {
                        argument: "generated_kind".to_owned(),
                        detail: "virtual generated columns need PostgreSQL 18 or later".to_owned(),
                    });
                }
                " VIRTUAL"
            }
            GeneratedKind::Stored => " STORED",
        };
        parts.push(format!(
            "GENERATED ALWAYS AS ({}){mode}",
            expression("generated", &column.generated)?
        ));
    }
    if column.identity != Identity::None {
        parts.push(column.identity.sql().to_owned());
    }
    if column.not_null {
        parts.push("NOT NULL".to_owned());
    }
    if column.primary_key {
        parts.push("PRIMARY KEY".to_owned());
    }
    if column.unique {
        parts.push("UNIQUE".to_owned());
    }
    if !column.check.trim().is_empty() {
        parts.push(format!("CHECK ({})", expression("check", &column.check)?));
    }
    if !column.references.trim().is_empty() {
        let target = scoped_name(call, "references", &column.references)?;
        let mut clause = format!("REFERENCES {}", target.sql());
        if !column.references_column.trim().is_empty() {
            validate_identifier("references_column", column.references_column.trim())?;
            clause.push_str(&format!(
                " ({})",
                quote_identifier(column.references_column.trim())
            ));
        }
        if column.on_delete != ReferentialAction::Unset {
            clause.push_str(&format!(" ON DELETE {}", column.on_delete.sql()));
        }
        if column.on_update != ReferentialAction::Unset {
            clause.push_str(&format!(" ON UPDATE {}", column.on_update.sql()));
        }
        parts.push(clause);
    }
    Ok(parts.join(" "))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TableOperation {
    Create,
    Drop,
    Rename,
    Truncate,
    SetLogged,
    SetUnlogged,
    SetOwner,
    AttachPartition,
    DetachPartition,
    FinishDetach,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PartitionMethod {
    #[default]
    None,
    Range,
    List,
    Hash,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TableArgs {
    pub operation: TableOperation,
    #[schemars(description = "Table name, optionally schema-qualified.")]
    pub name: String,
    #[serde(default)]
    #[schemars(description = "create: the columns.")]
    pub columns: Vec<ColumnSpec>,
    #[serde(default)]
    #[schemars(description = "create: columns of a composite primary key.")]
    pub primary_key: Vec<String>,
    #[serde(default)]
    pub if_not_exists: bool,
    #[serde(default)]
    pub if_exists: bool,
    #[serde(default)]
    pub cascade: bool,
    #[serde(default)]
    pub temporary: bool,
    #[serde(default)]
    pub unlogged: bool,
    #[serde(default)]
    #[schemars(description = "create: partition the table by range, list, or hash.")]
    pub partition_by: PartitionMethod,
    #[serde(default)]
    #[schemars(description = "create: partition key columns or expressions.")]
    pub partition_key: Vec<String>,
    #[serde(default)]
    #[schemars(
        description = "create: copy the column layout of this table (LIKE ... INCLUDING ALL)."
    )]
    pub like: String,
    #[serde(default)]
    #[schemars(description = "create: parent tables to inherit from.")]
    pub inherits: Vec<String>,
    #[serde(default)]
    #[schemars(description = "rename: the new table name.")]
    pub new_name: String,
    #[serde(default)]
    #[schemars(description = "set_owner: the new owner role.")]
    pub owner: String,
    #[serde(default)]
    #[schemars(description = "truncate: reset identity and sequence values.")]
    pub restart_identity: bool,
    #[serde(default)]
    #[schemars(
        description = "attach_partition, detach_partition, and finish_detach: the partition table."
    )]
    pub partition: String,
    #[serde(default)]
    #[schemars(
        description = "attach_partition: the bound, such as FOR VALUES FROM (1) TO (10), FOR VALUES IN ('a'), or DEFAULT."
    )]
    pub bound: String,
    #[serde(default)]
    #[schemars(description = "detach_partition: detach concurrently (PostgreSQL 14 and later).")]
    pub concurrently: bool,
    #[serde(default)]
    #[schemars(
        description = "Seconds before the statement is cancelled. 0 keeps the statement limit of the server, and 600 for finish_detach and a concurrent detach, which wait for every transaction that uses the table."
    )]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub transaction: String,
}

fn table_create(
    call: &Call,
    name: &QualifiedName,
    args: &TableArgs,
) -> Result<(String, &'static [&'static str])> {
    let mut missing = Missing::new();
    missing.need(
        "columns",
        !args.columns.is_empty() || !args.like.trim().is_empty(),
    );
    missing.finish("create")?;
    let mut terms = Vec::new();
    if !args.like.trim().is_empty() {
        let source = scoped_name(call, "like", &args.like)?;
        terms.push(format!("LIKE {} INCLUDING ALL", source.sql()));
    }
    for column in &args.columns {
        terms.push(column_definition(call, column, "columns")?);
    }
    if !args.primary_key.is_empty() {
        terms.push(format!(
            "PRIMARY KEY ({})",
            identifier_list("primary_key", &args.primary_key)?
        ));
    }
    let target = if args.temporary {
        crate::render::quote_identifier(&name.name)
    } else {
        name.sql()
    };
    let mut sql = format!(
        "CREATE{}{} TABLE{} {target} ({})",
        if args.temporary { " TEMPORARY" } else { "" },
        if args.unlogged { " UNLOGGED" } else { "" },
        if_not_exists_clause(args.if_not_exists),
        terms.join(", ")
    );
    if !args.inherits.is_empty() {
        let parents: Result<Vec<String>> = args
            .inherits
            .iter()
            .map(|parent| scoped_name(call, "inherits", parent).map(|name| name.sql()))
            .collect();
        sql.push_str(&format!(" INHERITS ({})", parents?.join(", ")));
    }
    if args.partition_by != PartitionMethod::None {
        let keys: Result<Vec<String>> = args
            .partition_key
            .iter()
            .map(|key| expression("partition_key", key))
            .collect();
        let keys = keys?;
        if keys.is_empty() {
            return Err(Error::ArgumentInvalid {
                argument: "partition_key".to_owned(),
                detail: "partition_by needs at least one key".to_owned(),
            });
        }
        let method = match args.partition_by {
            PartitionMethod::None | PartitionMethod::Range => "RANGE",
            PartitionMethod::List => "LIST",
            PartitionMethod::Hash => "HASH",
        };
        sql.push_str(&format!(" PARTITION BY {method} ({})", keys.join(", ")));
    }
    Ok((sql, &["CreateStmt"]))
}

fn table_drop(name: &QualifiedName, args: &TableArgs) -> Result<(String, &'static [&'static str])> {
    Ok((
        format!(
            "DROP TABLE{} {}{}",
            if_exists_clause(args.if_exists),
            name.sql(),
            cascade_suffix(args.cascade)
        ),
        &["DropStmt"],
    ))
}

fn table_rename(
    name: &QualifiedName,
    args: &TableArgs,
) -> Result<(String, &'static [&'static str])> {
    validate_identifier("new_name", &args.new_name)?;
    Ok((
        format!(
            "ALTER TABLE {} RENAME TO {}",
            name.sql(),
            quote_identifier(&args.new_name)
        ),
        &["RenameStmt"],
    ))
}

fn table_truncate(
    name: &QualifiedName,
    args: &TableArgs,
) -> Result<(String, &'static [&'static str])> {
    Ok((
        format!(
            "TRUNCATE TABLE {}{}{}",
            name.sql(),
            if args.restart_identity {
                " RESTART IDENTITY"
            } else {
                ""
            },
            cascade_suffix(args.cascade)
        ),
        &["TruncateStmt"],
    ))
}

fn table_set_logged(name: &QualifiedName) -> Result<(String, &'static [&'static str])> {
    Ok((
        format!("ALTER TABLE {} SET LOGGED", name.sql()),
        &["AlterTableStmt"],
    ))
}

fn table_set_unlogged(name: &QualifiedName) -> Result<(String, &'static [&'static str])> {
    Ok((
        format!("ALTER TABLE {} SET UNLOGGED", name.sql()),
        &["AlterTableStmt"],
    ))
}

fn table_set_owner(
    name: &QualifiedName,
    args: &TableArgs,
) -> Result<(String, &'static [&'static str])> {
    validate_identifier("owner", &args.owner)?;
    Ok((
        format!(
            "ALTER TABLE {} OWNER TO {}",
            name.sql(),
            quote_identifier(&args.owner)
        ),
        &["AlterTableStmt"],
    ))
}

fn table_attach_partition(
    call: &Call,
    name: &QualifiedName,
    args: &TableArgs,
) -> Result<(String, &'static [&'static str])> {
    let mut missing = Missing::new();
    missing
        .need("partition", !args.partition.trim().is_empty())
        .need("bound", !args.bound.trim().is_empty());
    missing.finish("attach_partition")?;
    let partition = scoped_name(call, "partition", &args.partition)?;
    Ok((
        format!(
            "ALTER TABLE {} ATTACH PARTITION {} {}",
            name.sql(),
            partition.sql(),
            partition_bound("bound", &args.bound)?
        ),
        &["AlterTableStmt"],
    ))
}

fn table_detach_partition(
    call: &Call,
    name: &QualifiedName,
    args: &TableArgs,
) -> Result<(String, &'static [&'static str])> {
    let mut missing = Missing::new();
    missing.need("partition", !args.partition.trim().is_empty());
    missing.finish("detach_partition")?;
    let partition = scoped_name(call, "partition", &args.partition)?;
    Ok((
        format!(
            "ALTER TABLE {} DETACH PARTITION {}{}",
            name.sql(),
            partition.sql(),
            if args.concurrently {
                " CONCURRENTLY"
            } else {
                ""
            }
        ),
        &["AlterTableStmt"],
    ))
}

fn table_finish_detach(
    call: &Call,
    name: &QualifiedName,
    args: &TableArgs,
) -> Result<(String, &'static [&'static str])> {
    let mut missing = Missing::new();
    missing.need("partition", !args.partition.trim().is_empty());
    missing.finish("finish_detach")?;
    let partition = scoped_name(call, "partition", &args.partition)?;
    Ok((
        format!(
            "ALTER TABLE {} DETACH PARTITION {} FINALIZE",
            name.sql(),
            partition.sql()
        ),
        &["AlterTableStmt"],
    ))
}

const DETACH_SECONDS: u64 = 600;

fn time_limit(args: &TableArgs) -> Option<Duration> {
    let waits_for_others = args.operation == TableOperation::FinishDetach
        || (args.operation == TableOperation::DetachPartition && args.concurrently);
    match (args.timeout_seconds, waits_for_others) {
        (0, false) => None,
        (0, true) => Some(Duration::from_secs(DETACH_SECONDS)),
        (given, _) => Some(Duration::from_secs(given.min(86_400))),
    }
}

pub fn table(call: Call, args: TableArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let name = scoped_name(&call, "name", &args.name)?;
        let (sql, kinds) = match args.operation {
            TableOperation::Create => table_create(&call, &name, &args),
            TableOperation::Drop => table_drop(&name, &args),
            TableOperation::Rename => table_rename(&name, &args),
            TableOperation::Truncate => table_truncate(&name, &args),
            TableOperation::SetLogged => table_set_logged(&name),
            TableOperation::SetUnlogged => table_set_unlogged(&name),
            TableOperation::SetOwner => table_set_owner(&name, &args),
            TableOperation::AttachPartition => table_attach_partition(&call, &name, &args),
            TableOperation::DetachPartition => table_detach_partition(&call, &name, &args),
            TableOperation::FinishDetach => table_finish_detach(&call, &name, &args),
        }?;
        let before = added_reports::table::table_before(&call, &name, &args).await;
        let classification = verify(&sql, kinds)?;
        let outcome = execute_within(
            &call,
            "pg_table",
            &sql,
            &classification,
            args.dry_run,
            args.confirm,
            &args.transaction,
            time_limit(&args),
        )
        .await;
        if let Err(failure) = outcome {
            return Err(added_reports::table::with_a_pending_detach(
                &call, failure, &name, &args, &before,
            )
            .await);
        }
        if !change::is_done(&outcome) {
            return outcome;
        }
        let added_report = added_reports::unless_unread(
            added_reports::table::table(&call, &name, &args, &before),
            &before,
        )
        .ran(&sql);
        change::add_report(&call, outcome, &args.transaction, added_report).await
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ColumnOperation {
    Add,
    Drop,
    Rename,
    AlterType,
    SetDefault,
    DropDefault,
    SetNotNull,
    DropNotNull,
    AddIdentity,
    DropIdentity,
    SetStatistics,
    SetStorage,
    SetCompression,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Storage {
    #[default]
    Unset,
    Plain,
    External,
    Extended,
    Main,
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ColumnArgs {
    pub operation: ColumnOperation,
    #[schemars(description = "Table name, optionally schema-qualified.")]
    pub table: String,
    #[schemars(description = "Column name.")]
    pub column: String,
    #[serde(default)]
    #[schemars(
        description = "add: the full column definition, for what the other arguments cannot say; the name is `column`."
    )]
    pub definition: ColumnSpec,
    #[serde(default)]
    #[schemars(description = "add and alter_type: the data type.")]
    pub data_type: String,
    #[serde(default)]
    #[schemars(description = "alter_type: expression that converts the old value.")]
    pub using: String,
    #[serde(default)]
    #[schemars(
        description = "add and set_default: the default as an SQL expression, such as 'new' with its quotes, or now()."
    )]
    pub default: String,
    #[serde(default)]
    #[schemars(description = "rename: the new column name.")]
    pub new_name: String,
    #[serde(default)]
    #[schemars(description = "add and add_identity: always or by_default.")]
    pub identity: Identity,
    #[serde(default)]
    #[schemars(description = "set_statistics: the target, -1 for the default.")]
    pub statistics: i32,
    #[serde(default)]
    pub storage: Storage,
    #[serde(default)]
    #[schemars(description = "set_compression: pglz, lz4, or default.")]
    pub compression: String,
    #[serde(default)]
    pub if_not_exists: bool,
    #[serde(default)]
    pub if_exists: bool,
    #[serde(default)]
    pub cascade: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub transaction: String,
}

fn column_add(
    call: &Call,
    head: &str,
    args: &ColumnArgs,
) -> Result<(String, &'static [&'static str])> {
    let mut spec = args.definition.clone();
    spec.name.clone_from(&args.column);
    if spec.data_type.trim().is_empty() {
        spec.data_type.clone_from(&args.data_type);
    }
    if spec.default.trim().is_empty() {
        spec.default.clone_from(&args.default);
    }
    if spec.identity == Identity::None {
        spec.identity = args.identity;
    }
    let mut missing = Missing::new();
    missing.need("data_type", !spec.data_type.trim().is_empty());
    missing.finish("add")?;
    Ok((
        format!(
            "{head}ADD COLUMN{} {}",
            if_not_exists_clause(args.if_not_exists),
            column_definition(call, &spec, "definition")?
        ),
        &["AlterTableStmt"],
    ))
}

fn column_drop(
    head: &str,
    column: &str,
    args: &ColumnArgs,
) -> Result<(String, &'static [&'static str])> {
    Ok((
        format!(
            "{head}DROP COLUMN{} {column}{}",
            if_exists_clause(args.if_exists),
            cascade_suffix(args.cascade)
        ),
        &["AlterTableStmt"],
    ))
}

fn column_rename(
    head: &str,
    column: &str,
    args: &ColumnArgs,
) -> Result<(String, &'static [&'static str])> {
    validate_identifier("new_name", &args.new_name)?;
    Ok((
        format!(
            "{head}RENAME COLUMN {column} TO {}",
            quote_identifier(&args.new_name)
        ),
        &["RenameStmt"],
    ))
}

fn column_alter_type(
    head: &str,
    column: &str,
    args: &ColumnArgs,
) -> Result<(String, &'static [&'static str])> {
    let mut missing = Missing::new();
    missing.need("data_type", !args.data_type.trim().is_empty());
    missing.finish("alter_type")?;
    let mut sql = format!(
        "{head}ALTER COLUMN {column} TYPE {}",
        type_name("data_type", &args.data_type)?
    );
    if !args.using.trim().is_empty() {
        sql.push_str(&format!(" USING {}", expression("using", &args.using)?));
    }
    Ok((sql, &["AlterTableStmt"]))
}

fn column_set_default(
    head: &str,
    column: &str,
    args: &ColumnArgs,
) -> Result<(String, &'static [&'static str])> {
    let mut missing = Missing::new();
    missing.need("default", !args.default.trim().is_empty());
    missing.finish("set_default")?;
    Ok((
        format!(
            "{head}ALTER COLUMN {column} SET DEFAULT {}",
            expression("default", &args.default)?
        ),
        &["AlterTableStmt"],
    ))
}

fn column_drop_default(head: &str, column: &str) -> Result<(String, &'static [&'static str])> {
    Ok((
        format!("{head}ALTER COLUMN {column} DROP DEFAULT"),
        &["AlterTableStmt"],
    ))
}

fn column_set_not_null(head: &str, column: &str) -> Result<(String, &'static [&'static str])> {
    Ok((
        format!("{head}ALTER COLUMN {column} SET NOT NULL"),
        &["AlterTableStmt"],
    ))
}

fn column_drop_not_null(head: &str, column: &str) -> Result<(String, &'static [&'static str])> {
    Ok((
        format!("{head}ALTER COLUMN {column} DROP NOT NULL"),
        &["AlterTableStmt"],
    ))
}

fn column_add_identity(
    head: &str,
    column: &str,
    args: &ColumnArgs,
) -> Result<(String, &'static [&'static str])> {
    if args.identity == Identity::None {
        return Err(Error::ArgumentInvalid {
            argument: "identity".to_owned(),
            detail: "add_identity needs identity: always or by_default".to_owned(),
        });
    }
    Ok((
        format!("{head}ALTER COLUMN {column} ADD {}", args.identity.sql()),
        &["AlterTableStmt"],
    ))
}

fn column_drop_identity(
    head: &str,
    column: &str,
    args: &ColumnArgs,
) -> Result<(String, &'static [&'static str])> {
    Ok((
        format!(
            "{head}ALTER COLUMN {column} DROP IDENTITY{}",
            if_exists_clause(args.if_exists)
        ),
        &["AlterTableStmt"],
    ))
}

fn column_set_statistics(
    head: &str,
    column: &str,
    args: &ColumnArgs,
) -> Result<(String, &'static [&'static str])> {
    Ok((
        format!(
            "{head}ALTER COLUMN {column} SET STATISTICS {}",
            args.statistics.max(-1)
        ),
        &["AlterTableStmt"],
    ))
}

fn column_set_storage(
    head: &str,
    column: &str,
    args: &ColumnArgs,
) -> Result<(String, &'static [&'static str])> {
    let word = match args.storage {
        Storage::Unset => {
            return Err(Error::ArgumentInvalid {
                argument: "storage".to_owned(),
                detail: "set_storage needs storage: plain, external, extended, main, or default"
                    .to_owned(),
            });
        }
        Storage::Plain => "PLAIN",
        Storage::External => "EXTERNAL",
        Storage::Extended => "EXTENDED",
        Storage::Main => "MAIN",
        Storage::Default => "DEFAULT",
    };
    Ok((
        format!("{head}ALTER COLUMN {column} SET STORAGE {word}"),
        &["AlterTableStmt"],
    ))
}

fn column_set_compression(
    head: &str,
    column: &str,
    args: &ColumnArgs,
) -> Result<(String, &'static [&'static str])> {
    let method = args.compression.trim().to_ascii_lowercase();
    if !["pglz", "lz4", "default"].contains(&method.as_str()) {
        return Err(Error::ArgumentInvalid {
            argument: "compression".to_owned(),
            detail: "set_compression needs pglz, lz4, or default".to_owned(),
        });
    }
    Ok((
        format!("{head}ALTER COLUMN {column} SET COMPRESSION {method}"),
        &["AlterTableStmt"],
    ))
}

pub fn column(call: Call, args: ColumnArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let table = scoped_name(&call, "table", &args.table)?;
        validate_identifier("column", &args.column)?;
        let column = quote_identifier(&args.column);
        let head = format!("ALTER TABLE {} ", table.sql());
        let (sql, kinds) = match args.operation {
            ColumnOperation::Add => column_add(&call, &head, &args),
            ColumnOperation::Drop => column_drop(&head, &column, &args),
            ColumnOperation::Rename => column_rename(&head, &column, &args),
            ColumnOperation::AlterType => column_alter_type(&head, &column, &args),
            ColumnOperation::SetDefault => column_set_default(&head, &column, &args),
            ColumnOperation::DropDefault => column_drop_default(&head, &column),
            ColumnOperation::SetNotNull => column_set_not_null(&head, &column),
            ColumnOperation::DropNotNull => column_drop_not_null(&head, &column),
            ColumnOperation::AddIdentity => column_add_identity(&head, &column, &args),
            ColumnOperation::DropIdentity => column_drop_identity(&head, &column, &args),
            ColumnOperation::SetStatistics => column_set_statistics(&head, &column, &args),
            ColumnOperation::SetStorage => column_set_storage(&head, &column, &args),
            ColumnOperation::SetCompression => column_set_compression(&head, &column, &args),
        }?;
        let before = added_reports::table::column_before(&call, &table, &args).await;
        let outcome = run_ddl(
            &call,
            "pg_column",
            sql.clone(),
            kinds,
            args.dry_run,
            args.confirm,
            &args.transaction,
        )
        .await;
        if !change::is_done(&outcome) {
            return outcome;
        }
        let added_report = added_reports::unless_unread(
            added_reports::table::column(&call, &table, &args, &before),
            &before,
        )
        .ran(&sql);
        change::add_report(&call, outcome, &args.transaction, added_report).await
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConstraintOperation {
    Add,
    Validate,
    Drop,
    Rename,
    Alter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConstraintKind {
    #[default]
    Unset,
    PrimaryKey,
    Unique,
    Check,
    ForeignKey,
    Exclude,
    NotNull,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConstraintArgs {
    pub operation: ConstraintOperation,
    #[schemars(description = "Table name, optionally schema-qualified.")]
    pub table: String,
    #[serde(default)]
    #[schemars(description = "Constraint name. Optional for add; PostgreSQL names it otherwise.")]
    pub name: String,
    #[serde(default)]
    #[schemars(description = "add: the constraint kind.")]
    pub kind: ConstraintKind,
    #[serde(default)]
    #[schemars(
        description = "add: constrained columns (primary_key, unique, foreign_key, not_null)."
    )]
    pub columns: Vec<String>,
    #[serde(default)]
    #[schemars(description = "add check: the boolean expression.")]
    pub expression: String,
    #[serde(default)]
    #[schemars(description = "add foreign_key: the referenced table.")]
    pub references: String,
    #[serde(default)]
    #[schemars(description = "add foreign_key: the referenced columns.")]
    pub references_columns: Vec<String>,
    #[serde(default)]
    pub on_delete: ReferentialAction,
    #[serde(default)]
    pub on_update: ReferentialAction,
    #[serde(default)]
    #[schemars(description = "add foreign_key: MATCH FULL instead of MATCH SIMPLE.")]
    pub match_full: bool,
    #[serde(default)]
    #[schemars(description = "add exclude: the access method, such as gist.")]
    pub method: String,
    #[serde(default)]
    #[schemars(
        description = "add exclude: elements such as \"room WITH =\" and \"during WITH &&\"."
    )]
    pub elements: Vec<String>,
    #[serde(default)]
    #[schemars(description = "add exclude: a WHERE predicate.")]
    pub where_clause: String,
    #[serde(default)]
    pub deferrable: bool,
    #[serde(default)]
    pub initially_deferred: bool,
    #[serde(default)]
    #[schemars(
        description = "add check or foreign_key: skip the scan of existing rows; validate later."
    )]
    pub not_valid: bool,
    #[serde(default)]
    #[schemars(description = "add unique: NULLS NOT DISTINCT (PostgreSQL 15 and later).")]
    pub nulls_not_distinct: bool,
    #[serde(default)]
    #[schemars(
        description = "add primary_key or unique: the range or period column for WITHOUT OVERLAPS (PostgreSQL 18 and later)."
    )]
    pub without_overlaps: String,
    #[serde(default)]
    #[schemars(
        description = "add foreign_key: the local and referenced PERIOD column (PostgreSQL 18 and later)."
    )]
    pub period: String,
    #[serde(default)]
    #[schemars(
        description = "add or alter check and foreign_key: false renders NOT ENFORCED (PostgreSQL 18 and later)."
    )]
    pub enforced: Toggle,
    #[serde(default)]
    #[schemars(description = "rename: the new constraint name.")]
    pub new_name: String,
    #[serde(default)]
    pub if_exists: bool,
    #[serde(default)]
    pub cascade: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub transaction: String,
}

fn exclude_element(element_text: &str) -> Result<String> {
    let trimmed = element_text.trim();
    let lowered = trimmed.to_ascii_lowercase();
    let Some(with_pos) = lowered.rfind(" with ") else {
        return Err(Error::ArgumentInvalid {
            argument: "elements".to_owned(),
            detail: format!("`{trimmed}` needs a WITH operator clause"),
        });
    };
    let body = trimmed[..with_pos].trim();
    let operator_text = trimmed[with_pos + " with ".len()..].trim();
    let rendered_body = index_expression(body)?;
    let rendered_operator = operator("elements", operator_text)?;
    Ok(format!("{rendered_body} WITH {rendered_operator}"))
}

fn exclude_method(method: &str) -> Result<String> {
    let trimmed = method.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    validate_identifier("method", trimmed)?;
    Ok(format!("USING {} ", quote_identifier(trimmed)))
}

fn constraint_key(
    features: Features,
    kind: ConstraintKind,
    args: &ConstraintArgs,
) -> Result<String> {
    let mut missing = Missing::new();
    missing.need("columns", !args.columns.is_empty());
    missing.finish("add")?;
    let mut columns = identifier_list("columns", &args.columns)?;
    if !args.without_overlaps.trim().is_empty() {
        if !features.supports_without_overlaps() {
            return Err(Error::ArgumentInvalid {
                argument: "without_overlaps".to_owned(),
                detail: "WITHOUT OVERLAPS needs PostgreSQL 18 or later".to_owned(),
            });
        }
        validate_identifier("without_overlaps", args.without_overlaps.trim())?;
        columns.push_str(&format!(
            ", {} WITHOUT OVERLAPS",
            quote_identifier(args.without_overlaps.trim())
        ));
    }
    let nulls = if kind == ConstraintKind::Unique && args.nulls_not_distinct {
        if !features.supports_nulls_not_distinct() {
            return Err(Error::ArgumentInvalid {
                argument: "nulls_not_distinct".to_owned(),
                detail: "NULLS NOT DISTINCT needs PostgreSQL 15 or later".to_owned(),
            });
        }
        " NULLS NOT DISTINCT"
    } else {
        ""
    };
    let word = if kind == ConstraintKind::PrimaryKey {
        "PRIMARY KEY"
    } else {
        "UNIQUE"
    };
    Ok(format!("{word}{nulls} ({columns})"))
}

fn constraint_check(args: &ConstraintArgs) -> Result<String> {
    let mut missing = Missing::new();
    missing.need("expression", !args.expression.trim().is_empty());
    missing.finish("add")?;
    let checked = expression("expression", &args.expression)?;
    Ok(format!("CHECK ({checked})"))
}

fn constraint_not_null(args: &ConstraintArgs) -> Result<String> {
    let mut missing = Missing::new();
    missing.need("columns", args.columns.len() == 1);
    missing.finish("add")?;
    let columns = identifier_list("columns", &args.columns)?;
    Ok(format!("NOT NULL {columns}"))
}

fn constraint_foreign_key(
    call: &Call,
    features: Features,
    args: &ConstraintArgs,
) -> Result<String> {
    let mut missing = Missing::new();
    missing
        .need("columns", !args.columns.is_empty())
        .need("references", !args.references.trim().is_empty());
    missing.finish("add")?;
    let target = scoped_name(call, "references", &args.references)?;
    let mut local = identifier_list("columns", &args.columns)?;
    let mut remote = if args.references_columns.is_empty() {
        String::new()
    } else {
        format!(
            " ({})",
            identifier_list("references_columns", &args.references_columns)?
        )
    };
    if !args.period.trim().is_empty() {
        if !features.supports_without_overlaps() {
            return Err(Error::ArgumentInvalid {
                argument: "period".to_owned(),
                detail: "PERIOD foreign keys need PostgreSQL 18 or later".to_owned(),
            });
        }
        validate_identifier("period", args.period.trim())?;
        let period = quote_identifier(args.period.trim());
        local.push_str(&format!(", PERIOD {period}"));
        if remote.is_empty() {
            return Err(Error::ArgumentInvalid {
                argument: "references_columns".to_owned(),
                detail: "a PERIOD foreign key names the referenced columns".to_owned(),
            });
        }
        remote.insert_str(remote.len() - 1, &format!(", PERIOD {period}"));
    }
    let mut body = format!("FOREIGN KEY ({local}) REFERENCES {}{remote}", target.sql());
    if args.match_full {
        body.push_str(" MATCH FULL");
    }
    if args.on_delete != ReferentialAction::Unset {
        body.push_str(&format!(" ON DELETE {}", args.on_delete.sql()));
    }
    if args.on_update != ReferentialAction::Unset {
        body.push_str(&format!(" ON UPDATE {}", args.on_update.sql()));
    }
    Ok(body)
}

fn constraint_exclude(args: &ConstraintArgs) -> Result<String> {
    let mut missing = Missing::new();
    missing.need("elements", !args.elements.is_empty());
    missing.finish("add")?;
    let method = exclude_method(&args.method)?;
    let excluded_terms: Result<Vec<String>> = args
        .elements
        .iter()
        .map(|element_text| exclude_element(element_text))
        .collect();
    let mut body = format!("EXCLUDE {method}({})", excluded_terms?.join(", "));
    if !args.where_clause.trim().is_empty() {
        body.push_str(&format!(
            " WHERE ({})",
            expression("where_clause", &args.where_clause)?
        ));
    }
    Ok(body)
}

fn constraint_suffix(features: Features, args: &ConstraintArgs, body: &mut String) -> Result<()> {
    if let Some(enforced) = args.enforced.as_bool() {
        if !features.supports_not_enforced_constraints() {
            return Err(Error::ArgumentInvalid {
                argument: "enforced".to_owned(),
                detail: "ENFORCED and NOT ENFORCED need PostgreSQL 18 or later".to_owned(),
            });
        }
        body.push_str(if enforced {
            " ENFORCED"
        } else {
            " NOT ENFORCED"
        });
    }
    if args.deferrable {
        body.push_str(" DEFERRABLE");
        if args.initially_deferred {
            body.push_str(" INITIALLY DEFERRED");
        }
    }
    if args.not_valid {
        body.push_str(" NOT VALID");
    }
    Ok(())
}

fn constraint_body(call: &Call, args: &ConstraintArgs) -> Result<String> {
    let features = call.engine().features();
    let mut body = match args.kind {
        ConstraintKind::Unset => {
            return Err(Error::ArgumentInvalid {
                argument: "kind".to_owned(),
                detail:
                    "add needs kind: primary_key, unique, check, foreign_key, exclude, or not_null"
                        .to_owned(),
            });
        }
        ConstraintKind::PrimaryKey | ConstraintKind::Unique => {
            constraint_key(features, args.kind, args)?
        }
        ConstraintKind::Check => constraint_check(args)?,
        ConstraintKind::NotNull => constraint_not_null(args)?,
        ConstraintKind::ForeignKey => constraint_foreign_key(call, features, args)?,
        ConstraintKind::Exclude => constraint_exclude(args)?,
    };
    constraint_suffix(features, args, &mut body)?;
    Ok(body)
}

pub fn constraint(call: Call, args: ConstraintArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let table = scoped_name(&call, "table", &args.table)?;
        let head = format!("ALTER TABLE {} ", table.sql());
        let named = |field: &str| -> Result<String> {
            validate_identifier(field, args.name.trim())?;
            Ok(quote_identifier(args.name.trim()))
        };
        let (sql, kinds): (String, &[&str]) = match args.operation {
            ConstraintOperation::Add => {
                let body = constraint_body(&call, &args)?;
                let label = if args.name.trim().is_empty() {
                    String::new()
                } else {
                    format!("CONSTRAINT {} ", named("name")?)
                };
                (format!("{head}ADD {label}{body}"), &["AlterTableStmt"])
            }
            ConstraintOperation::Validate => (
                format!("{head}VALIDATE CONSTRAINT {}", named("name")?),
                &["AlterTableStmt"],
            ),
            ConstraintOperation::Drop => (
                format!(
                    "{head}DROP CONSTRAINT{} {}{}",
                    if_exists_clause(args.if_exists),
                    named("name")?,
                    cascade_suffix(args.cascade)
                ),
                &["AlterTableStmt"],
            ),
            ConstraintOperation::Rename => {
                validate_identifier("new_name", &args.new_name)?;
                (
                    format!(
                        "{head}RENAME CONSTRAINT {} TO {}",
                        named("name")?,
                        quote_identifier(&args.new_name)
                    ),
                    &["RenameStmt"],
                )
            }
            ConstraintOperation::Alter => {
                let mut clauses = Vec::new();
                if let Some(enforced) = args.enforced.as_bool() {
                    if !call.engine().features().supports_not_enforced_constraints() {
                        return Err(Error::ArgumentInvalid {
                            argument: "enforced".to_owned(),
                            detail: "ENFORCED and NOT ENFORCED need PostgreSQL 18 or later"
                                .to_owned(),
                        }
                        .into());
                    }
                    clauses.push(if enforced { "ENFORCED" } else { "NOT ENFORCED" });
                }
                if args.deferrable {
                    clauses.push("DEFERRABLE");
                    clauses.push(if args.initially_deferred {
                        "INITIALLY DEFERRED"
                    } else {
                        "INITIALLY IMMEDIATE"
                    });
                }
                if clauses.is_empty() {
                    return Err(Error::ArgumentInvalid {
                        argument: "operation".to_owned(),
                        detail: "alter needs deferrable or enforced".to_owned(),
                    }
                    .into());
                }
                (
                    format!(
                        "{head}ALTER CONSTRAINT {} {}",
                        named("name")?,
                        clauses.join(" ")
                    ),
                    &["AlterTableStmt"],
                )
            }
        };
        let before = added_reports::table::constraint_before(&call, &table, &args).await;
        let outcome = run_ddl(
            &call,
            "pg_constraint",
            sql.clone(),
            kinds,
            args.dry_run,
            args.confirm,
            &args.transaction,
        )
        .await;
        if !change::is_done(&outcome) {
            return outcome;
        }
        let added_report = added_reports::unless_unread(
            added_reports::table::constraint(&call, &table, &args, &before).await,
            &before,
        )
        .ran(&sql);
        change::add_report(&call, outcome, &args.transaction, added_report).await
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![
        route::<
            TableArgs,
            crate::tools::change::WithChange<crate::tools::write::StatementOutput>,
            _,
        >(&tool_specs::PG_TABLE, TABLE_DESCRIPTION, table)?,
        route::<
            ColumnArgs,
            crate::tools::change::WithChange<crate::tools::write::StatementOutput>,
            _,
        >(&tool_specs::PG_COLUMN, COLUMN_DESCRIPTION, column)?,
        route::<
            ConstraintArgs,
            crate::tools::change::WithChange<crate::tools::write::StatementOutput>,
            _,
        >(
            &tool_specs::PG_CONSTRAINT,
            CONSTRAINT_DESCRIPTION,
            constraint,
        )?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_detach_that_waits_for_others_gets_more_time_and_can_be_finished() {
        let limit = |fields: serde_json::Value| {
            let mut all = serde_json::json!({"name": "days", "partition": "days_one"});
            for (name, field_value) in fields.as_object().unwrap() {
                all[name] = field_value.clone();
            }
            time_limit(&serde_json::from_value::<TableArgs>(all).unwrap())
                .map(|limit| limit.as_secs())
        };
        for (fields, seconds) in [
            (serde_json::json!({"operation": "detach_partition"}), None),
            (
                serde_json::json!({"operation": "detach_partition", "concurrently": true}),
                Some(600),
            ),
            (serde_json::json!({"operation": "finish_detach"}), Some(600)),
            (
                serde_json::json!({"operation": "finish_detach", "timeout_seconds": 3600}),
                Some(3_600),
            ),
            (
                serde_json::json!({"operation": "truncate", "timeout_seconds": 90}),
                Some(90),
            ),
            (serde_json::json!({"operation": "truncate"}), None),
        ] {
            assert_eq!(limit(fields.clone()), seconds, "{fields}");
        }
        let sql = "ALTER TABLE \"app\".\"days\" DETACH PARTITION \"app\".\"days_one\" FINALIZE";
        let classification = verify(sql, &["AlterTableStmt"]).unwrap();
        assert!(!classification.returns_rows);
    }

    #[test]
    fn the_exclude_access_method_is_quoted_like_every_other_identifier() {
        assert_eq!(exclude_method("  gist  ").unwrap(), "USING \"gist\" ");
        assert_eq!(exclude_method("   ").unwrap(), String::new());
        assert_eq!(
            exclude_method("gist\" WITH (x=1)) --").unwrap(),
            "USING \"gist\"\" WITH (x=1)) --\" "
        );
        assert!(exclude_method("gist\0").is_err());
    }
}
