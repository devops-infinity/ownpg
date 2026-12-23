use serde::Serialize;
use tokio_postgres::Row;

use crate::config::Reach;
use crate::engine::Engine;
use crate::error::{Error, Result};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ObjectType {
    Schema,
    Table,
    View,
    MaterializedView,
    Sequence,
    Function,
    Procedure,
    Type,
    Index,
    Extension,
    Publication,
    EventTrigger,
}

impl ObjectType {
    pub const ALL: [Self; 12] = [
        Self::Schema,
        Self::Table,
        Self::View,
        Self::MaterializedView,
        Self::Sequence,
        Self::Function,
        Self::Procedure,
        Self::Type,
        Self::Index,
        Self::Extension,
        Self::Publication,
        Self::EventTrigger,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Schema => "schema",
            Self::Table => "table",
            Self::View => "view",
            Self::MaterializedView => "materialized_view",
            Self::Sequence => "sequence",
            Self::Function => "function",
            Self::Procedure => "procedure",
            Self::Type => "type",
            Self::Index => "index",
            Self::Extension => "extension",
            Self::Publication => "publication",
            Self::EventTrigger => "event_trigger",
        }
    }

    #[must_use]
    pub fn from_relkind(kind: &str) -> Option<Self> {
        match kind {
            "r" | "p" | "f" => Some(Self::Table),
            "v" => Some(Self::View),
            "m" => Some(Self::MaterializedView),
            "S" => Some(Self::Sequence),
            "i" | "I" => Some(Self::Index),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRelation {
    pub schema: String,
    pub name: String,
    pub kind: ObjectType,
    pub relkind: String,
    pub oid: u32,
}

pub fn check_scope(schema: &str, reach: Reach<'_>) -> Result<()> {
    if reach.admits(schema) {
        return Ok(());
    }
    Err(Error::StatementRefused {
        file: None,
        rule: format!(
            "object outside scoped schema: schema `{schema}` (this server serves `{}`)",
            reach.schema
        ),
        mode: "any".to_owned(),
    })
}

pub async fn resolve_relation(
    engine: &Engine,
    argument: &str,
    name: &str,
) -> Result<ResolvedRelation> {
    let (schema, relname) = crate::render::split_name(name, &engine.settings().schema.value);
    let rows = engine
        .catalog_rows(
            "SELECT n.nspname::text, c.relname::text, c.relkind::text, c.oid::int8 \
             FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = $1 AND c.relname = $2",
            &[&schema, &relname],
        )
        .await?;
    let row = rows
        .first()
        .ok_or_else(|| relation_missing(argument, name))?;
    let schema: String = read_column(row, 0)?;
    let relname: String = read_column(row, 1)?;
    let relkind: String = read_column(row, 2)?;
    let oid: i64 = read_column(row, 3)?;
    check_scope(&schema, engine.settings().reach())?;
    let kind = ObjectType::from_relkind(&relkind)
        .ok_or_else(|| relation_kind(argument, name, &relkind))?;
    Ok(ResolvedRelation {
        schema,
        name: relname,
        kind,
        relkind,
        oid: u32::try_from(oid).unwrap_or(0),
    })
}

#[track_caller]
pub fn read_column<'a, T: tokio_postgres::types::FromSql<'a>>(
    row: &'a Row,
    index: usize,
) -> Result<T> {
    match row.try_get(index) {
        Ok(value) => Ok(value),
        Err(error) => {
            crate::notices::note_internal_error_here();
            Err(Error::ProtocolFailed {
                detail: format!("catalog column {index} could not be read: {error}"),
            })
        }
    }
}

fn relation_missing(argument: &str, name: &str) -> Error {
    Error::ArgumentInvalid {
        argument: argument.to_owned(),
        detail: format!("`{name}` names no relation in the schema of the call"),
    }
}

fn relation_kind(argument: &str, name: &str, relkind: &str) -> Error {
    Error::ArgumentInvalid {
        argument: argument.to_owned(),
        detail: format!(
            "`{name}` has relation kind `{relkind}`, which this tool does not describe"
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CatalogColumn {
    pub name: String,
    pub data_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    pub not_null: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generated: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CatalogConstraint {
    pub name: String,
    pub kind: String,
    pub definition: String,
    pub validated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CatalogIndex {
    pub name: String,
    pub primary: bool,
    pub unique: bool,
    pub valid: bool,
    pub definition: String,
    pub size_bytes: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CatalogTrigger {
    pub name: String,
    pub definition: String,
    pub enable_mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CatalogPolicy {
    pub name: String,
    pub command: String,
    pub permissive: bool,
    pub roles: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub using: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub with_check: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CatalogPartition {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bound: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct TableDescription {
    pub schema: String,
    pub name: String,
    pub kind: ObjectType,
    pub persistence: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_rows: Option<i64>,
    pub total_size_bytes: i64,
    pub table_size_bytes: i64,
    pub row_security: bool,
    pub columns: Vec<CatalogColumn>,
    pub constraints: Vec<CatalogConstraint>,
    pub indexes: Vec<CatalogIndex>,
    pub triggers: Vec<CatalogTrigger>,
    pub policies: Vec<CatalogPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partition_key: Option<String>,
    pub partitions: Vec<CatalogPartition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view_definition: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub populated: Option<bool>,
}

pub async fn describe_relation(
    engine: &Engine,
    relation: &ResolvedRelation,
) -> Result<TableDescription> {
    let head = describe_relation_head(engine, relation).await?;
    Ok(TableDescription {
        schema: relation.schema.clone(),
        name: relation.name.clone(),
        kind: relation.kind,
        persistence: head.persistence,
        comment: head.comment,
        estimated_rows: head.estimated_rows,
        total_size_bytes: head.total_size_bytes,
        table_size_bytes: head.table_size_bytes,
        row_security: head.row_security,
        columns: describe_relation_columns(engine, relation.oid).await?,
        constraints: describe_relation_constraints(engine, relation.oid).await?,
        indexes: describe_relation_indexes(engine, relation.oid).await?,
        triggers: describe_relation_triggers(engine, relation.oid).await?,
        policies: describe_relation_policies(engine, relation.oid).await?,
        partition_key: head.partition_key,
        partitions: describe_relation_partitions(engine, relation).await?,
        view_definition: head.view_definition,
        populated: head.populated,
    })
}

struct RelationHead {
    persistence: String,
    comment: Option<String>,
    estimated_rows: Option<i64>,
    total_size_bytes: i64,
    table_size_bytes: i64,
    row_security: bool,
    partition_key: Option<String>,
    view_definition: Option<String>,
    populated: Option<bool>,
}

async fn describe_relation_head(
    engine: &Engine,
    relation: &ResolvedRelation,
) -> Result<RelationHead> {
    let rows = engine
        .catalog_rows(
            "SELECT c.relpersistence::text, pg_catalog.obj_description(c.oid, 'pg_class'), c.reltuples::float8, \
             pg_catalog.pg_total_relation_size(c.oid), pg_catalog.pg_relation_size(c.oid), c.relrowsecurity, \
             CASE WHEN c.relkind = 'p' THEN pg_catalog.pg_get_partkeydef(c.oid) END, \
             CASE WHEN c.relkind IN ('v', 'm') THEN pg_catalog.pg_get_viewdef(c.oid, true) END, \
             CASE WHEN c.relkind = 'm' THEN (SELECT ispopulated FROM pg_catalog.pg_matviews WHERE schemaname = $2 AND matviewname = c.relname) END \
             FROM pg_catalog.pg_class c WHERE c.oid = $1::oid",
            &[&relation.oid, &relation.schema],
        )
        .await?;
    let head = rows.first().ok_or_else(|| Error::ArgumentInvalid {
        argument: "name".to_owned(),
        detail: "the relation vanished while it was being described".to_owned(),
    })?;
    let persistence: String = read_column(head, 0)?;
    let comment: Option<String> = read_column(head, 1)?;
    let reltuples: f64 = read_column(head, 2)?;
    let total_size_bytes: i64 = read_column(head, 3)?;
    let table_size_bytes: i64 = read_column(head, 4)?;
    let row_security: bool = read_column(head, 5)?;
    let partition_key: Option<String> = read_column(head, 6)?;
    let view_definition: Option<String> = read_column(head, 7)?;
    let populated: Option<bool> = read_column(head, 8)?;
    Ok(RelationHead {
        persistence: match persistence.as_str() {
            "p" => "permanent".to_owned(),
            "u" => "unlogged".to_owned(),
            "t" => "temporary".to_owned(),
            other => other.to_owned(),
        },
        comment,
        estimated_rows: (reltuples >= 0.0).then(|| reltuples.round() as i64),
        total_size_bytes,
        table_size_bytes,
        row_security,
        partition_key,
        view_definition,
        populated,
    })
}

async fn describe_relation_columns(engine: &Engine, oid: u32) -> Result<Vec<CatalogColumn>> {
    let mut columns = Vec::new();
    for row in engine
        .catalog_rows(
            "SELECT a.attname::text, pg_catalog.format_type(a.atttypid, a.atttypmod), \
             pg_catalog.pg_get_expr(d.adbin, d.adrelid, true), a.attnotnull, a.attidentity::text, a.attgenerated::text, \
             pg_catalog.col_description(a.attrelid, a.attnum) \
             FROM pg_catalog.pg_attribute a LEFT JOIN pg_catalog.pg_attrdef d ON a.attrelid = d.adrelid AND a.attnum = d.adnum \
             WHERE a.attrelid = $1::oid AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
            &[&oid],
        )
        .await?
    {
        let identity: String = read_column(&row, 4)?;
        let generated: String = read_column(&row, 5)?;
        columns.push(CatalogColumn {
            name: read_column(&row, 0)?,
            data_type: read_column(&row, 1)?,
            default: read_column(&row, 2)?,
            not_null: read_column(&row, 3)?,
            identity: match identity.as_str() {
                "a" => Some("always".to_owned()),
                "d" => Some("by default".to_owned()),
                _ => None,
            },
            generated: match generated.as_str() {
                "s" => Some("stored".to_owned()),
                "v" => Some("virtual".to_owned()),
                _ => None,
            },
            comment: read_column(&row, 6)?,
        });
    }
    Ok(columns)
}

async fn describe_relation_constraints(
    engine: &Engine,
    oid: u32,
) -> Result<Vec<CatalogConstraint>> {
    let mut constraints = Vec::new();
    for row in engine
        .catalog_rows(
            "SELECT conname::text, contype::text, pg_catalog.pg_get_constraintdef(oid, true), convalidated \
             FROM pg_catalog.pg_constraint WHERE conrelid = $1::oid ORDER BY contype, conname",
            &[&oid],
        )
        .await?
    {
        let kind: String = read_column(&row, 1)?;
        constraints.push(CatalogConstraint {
            name: read_column(&row, 0)?,
            kind: match kind.as_str() {
                "p" => "primary key",
                "u" => "unique",
                "f" => "foreign key",
                "c" => "check",
                "x" => "exclusion",
                "n" => "not null",
                "t" => "trigger",
                _ => "other",
            }
            .to_owned(),
            definition: read_column(&row, 2)?,
            validated: read_column(&row, 3)?,
        });
    }
    Ok(constraints)
}

async fn describe_relation_indexes(engine: &Engine, oid: u32) -> Result<Vec<CatalogIndex>> {
    let mut indexes = Vec::new();
    for row in engine
        .catalog_rows(
            "SELECT c2.relname::text, i.indisprimary, i.indisunique, i.indisvalid, \
             pg_catalog.pg_get_indexdef(i.indexrelid, 0, true), pg_catalog.pg_relation_size(i.indexrelid) \
             FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c2 ON c2.oid = i.indexrelid \
             WHERE i.indrelid = $1::oid ORDER BY i.indisprimary DESC, c2.relname",
            &[&oid],
        )
        .await?
    {
        indexes.push(CatalogIndex {
            name: read_column(&row, 0)?,
            primary: read_column(&row, 1)?,
            unique: read_column(&row, 2)?,
            valid: read_column(&row, 3)?,
            definition: read_column(&row, 4)?,
            size_bytes: read_column(&row, 5)?,
        });
    }
    Ok(indexes)
}

async fn describe_relation_triggers(engine: &Engine, oid: u32) -> Result<Vec<CatalogTrigger>> {
    let mut triggers = Vec::new();
    for row in engine
        .catalog_rows(
            "SELECT tgname::text, pg_catalog.pg_get_triggerdef(oid, true), tgenabled::text \
             FROM pg_catalog.pg_trigger WHERE tgrelid = $1::oid AND NOT tgisinternal ORDER BY tgname",
            &[&oid],
        )
        .await?
    {
        let enabled: String = read_column(&row, 2)?;
        triggers.push(CatalogTrigger {
            name: read_column(&row, 0)?,
            definition: read_column(&row, 1)?,
            enable_mode: match enabled.as_str() {
                "O" => "origin".to_owned(),
                "D" => "disabled".to_owned(),
                "R" => "replica".to_owned(),
                "A" => "always".to_owned(),
                other => other.to_owned(),
            },
        });
    }
    Ok(triggers)
}

async fn describe_relation_policies(engine: &Engine, oid: u32) -> Result<Vec<CatalogPolicy>> {
    let mut policies = Vec::new();
    for row in engine
        .catalog_rows(
            "SELECT p.polname::text, p.polcmd::text, p.polpermissive, \
             COALESCE((SELECT pg_catalog.array_agg(r.rolname::text ORDER BY r.rolname) FROM pg_catalog.pg_roles r WHERE r.oid = ANY(p.polroles)), ARRAY[]::text[]), \
             pg_catalog.pg_get_expr(p.polqual, p.polrelid, true), pg_catalog.pg_get_expr(p.polwithcheck, p.polrelid, true) \
             FROM pg_catalog.pg_policy p WHERE p.polrelid = $1::oid ORDER BY p.polname",
            &[&oid],
        )
        .await?
    {
        let command: String = read_column(&row, 1)?;
        policies.push(CatalogPolicy {
            name: read_column(&row, 0)?,
            command: match command.as_str() {
                "r" => "select",
                "a" => "insert",
                "w" => "update",
                "d" => "delete",
                _ => "all",
            }
            .to_owned(),
            permissive: read_column(&row, 2)?,
            roles: read_column(&row, 3)?,
            using: read_column(&row, 4)?,
            with_check: read_column(&row, 5)?,
        });
    }
    Ok(policies)
}

async fn describe_relation_partitions(
    engine: &Engine,
    relation: &ResolvedRelation,
) -> Result<Vec<CatalogPartition>> {
    let mut partitions = Vec::new();
    if relation.relkind == "p" {
        for row in engine
            .catalog_rows(
                "SELECT c.relname::text, pg_catalog.pg_get_expr(c.relpartbound, c.oid, true) \
                 FROM pg_catalog.pg_inherits i JOIN pg_catalog.pg_class c ON c.oid = i.inhrelid \
                 WHERE i.inhparent = $1::oid ORDER BY c.relname",
                &[&relation.oid],
            )
            .await?
        {
            partitions.push(CatalogPartition {
                name: read_column(&row, 0)?,
                bound: read_column(&row, 1)?,
            });
        }
    }
    Ok(partitions)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct RoutineDescription {
    pub schema: String,
    pub name: String,
    pub signature: String,
    pub kind: String,
    pub language: String,
    pub security_definer: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returns: Option<String>,
    pub arguments: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub definition: Option<String>,
    pub config: Vec<String>,
}

pub async fn describe_routines(engine: &Engine, name: &str) -> Result<Vec<RoutineDescription>> {
    let scoped = engine.settings().schema.value.clone();
    let (schema, bare) = crate::render::split_name(name, &scoped);
    check_scope(&schema, engine.settings().reach())?;
    let mut buffer = Vec::new();
    for row in engine
        .catalog_rows(
            "SELECT n.nspname::text, p.proname::text, p.oid::regprocedure::text, p.prokind::text, l.lanname::text, p.prosecdef, \
             CASE WHEN p.prokind = 'p' THEN NULL ELSE pg_catalog.pg_get_function_result(p.oid) END, \
             pg_catalog.pg_get_function_arguments(p.oid), pg_catalog.obj_description(p.oid, 'pg_proc'), \
             CASE WHEN p.prokind IN ('f', 'p') THEN pg_catalog.pg_get_functiondef(p.oid) END, COALESCE(p.proconfig, ARRAY[]::text[]) \
             FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
             JOIN pg_catalog.pg_language l ON l.oid = p.prolang \
             WHERE n.nspname = $1 AND p.proname = $2 ORDER BY p.oid",
            &[&schema, &bare],
        )
        .await?
    {
        let kind: String = read_column(&row, 3)?;
        buffer.push(RoutineDescription {
            schema: read_column(&row, 0)?,
            name: read_column(&row, 1)?,
            signature: read_column(&row, 2)?,
            kind: match kind.as_str() {
                "f" => "function",
                "p" => "procedure",
                "a" => "aggregate",
                "w" => "window",
                _ => "routine",
            }
            .to_owned(),
            language: read_column(&row, 4)?,
            security_definer: read_column(&row, 5)?,
            returns: read_column(&row, 6)?,
            arguments: read_column(&row, 7)?,
            comment: read_column(&row, 8)?,
            definition: read_column(&row, 9)?,
            config: read_column(&row, 10)?,
        });
    }
    if buffer.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "name".to_owned(),
            detail: format!("`{name}` names no function or procedure in schema `{schema}`"),
        });
    }
    Ok(buffer)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct TypeDescription {
    pub schema: String,
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    pub enum_labels: Vec<String>,
    pub attributes: Vec<CatalogColumn>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_type: Option<String>,
    pub constraints: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range_subtype: Option<String>,
}

pub async fn describe_type(engine: &Engine, name: &str) -> Result<TypeDescription> {
    let scoped = engine.settings().schema.value.clone();
    let (schema, bare) = crate::render::split_name(name, &scoped);
    check_scope(&schema, engine.settings().reach())?;
    let rows = engine
        .catalog_rows(
            "SELECT t.oid::int8, t.typtype::text, pg_catalog.obj_description(t.oid, 'pg_type'), \
             CASE WHEN t.typtype = 'd' THEN pg_catalog.format_type(t.typbasetype, t.typtypmod) END, \
             CASE WHEN t.typtype = 'r' THEN (SELECT pg_catalog.format_type(r.rngsubtype, NULL) FROM pg_catalog.pg_range r WHERE r.rngtypid = t.oid) END, \
             t.typrelid::int8 \
             FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
             WHERE n.nspname = $1 AND t.typname = $2",
            &[&schema, &bare],
        )
        .await?;
    let row = rows.first().ok_or_else(|| Error::ArgumentInvalid {
        argument: "name".to_owned(),
        detail: format!("`{name}` names no type in schema `{schema}`"),
    })?;
    let oid: i64 = read_column(row, 0)?;
    let typtype: String = read_column(row, 1)?;
    let comment: Option<String> = read_column(row, 2)?;
    let base_type: Option<String> = read_column(row, 3)?;
    let range_subtype: Option<String> = read_column(row, 4)?;
    let typrelid: i64 = read_column(row, 5)?;
    let oid_param = u32::try_from(oid).unwrap_or(0);
    let mut enum_labels = Vec::new();
    let mut attributes = Vec::new();
    let mut constraints = Vec::new();
    match typtype.as_str() {
        "e" => {
            for label in engine
                .catalog_rows(
                    "SELECT enumlabel::text FROM pg_catalog.pg_enum WHERE enumtypid = $1::oid ORDER BY enumsortorder",
                    &[&oid_param],
                )
                .await?
            {
                enum_labels.push(read_column(&label, 0)?);
            }
        }
        "c" => {
            for attribute in engine
                .catalog_rows(
                    "SELECT a.attname::text, pg_catalog.format_type(a.atttypid, a.atttypmod), pg_catalog.col_description(a.attrelid, a.attnum) \
                     FROM pg_catalog.pg_attribute a WHERE a.attrelid = $1::oid AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
                    &[&u32::try_from(typrelid).unwrap_or(0)],
                )
                .await?
            {
                attributes.push(CatalogColumn {
                    name: read_column(&attribute, 0)?,
                    data_type: read_column(&attribute, 1)?,
                    default: None,
                    not_null: false,
                    identity: None,
                    generated: None,
                    comment: read_column(&attribute, 2)?,
                });
            }
        }
        "d" => {
            for constraint in engine
                .catalog_rows(
                    "SELECT pg_catalog.pg_get_constraintdef(oid, true) FROM pg_catalog.pg_constraint WHERE contypid = $1::oid ORDER BY conname",
                    &[&oid_param],
                )
                .await?
            {
                constraints.push(read_column(&constraint, 0)?);
            }
        }
        _ => {}
    }
    Ok(TypeDescription {
        schema,
        name: bare,
        kind: match typtype.as_str() {
            "e" => "enum",
            "c" => "composite",
            "d" => "domain",
            "r" => "range",
            "m" => "multirange",
            "b" => "base",
            _ => "other",
        }
        .to_owned(),
        comment,
        enum_labels,
        attributes,
        base_type,
        constraints,
        range_subtype,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct SequenceDescription {
    pub schema: String,
    pub name: String,
    pub data_type: String,
    pub start: i64,
    pub min_value: i64,
    pub max_value: i64,
    pub increment: i64,
    pub cycle: bool,
    pub cache: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_value: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<String>,
}

pub async fn describe_sequence(
    engine: &Engine,
    relation: &ResolvedRelation,
) -> Result<SequenceDescription> {
    let rows = engine
        .catalog_rows(
            "SELECT s.data_type::text, s.start_value, s.min_value, s.max_value, s.increment_by, s.cycle, s.cache_size, s.last_value, \
             (SELECT d.refobjid::regclass::text || '.' || a.attname FROM pg_catalog.pg_depend d JOIN pg_catalog.pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid \
              WHERE d.objid = $3::oid AND d.deptype IN ('a', 'i') LIMIT 1) \
             FROM pg_catalog.pg_sequences s WHERE s.schemaname = $1 AND s.sequencename = $2",
            &[&relation.schema, &relation.name, &relation.oid],
        )
        .await?;
    let row = rows.first().ok_or_else(|| Error::ArgumentInvalid {
        argument: "name".to_owned(),
        detail: format!("`{}` names no sequence", relation.name),
    })?;
    Ok(SequenceDescription {
        schema: relation.schema.clone(),
        name: relation.name.clone(),
        data_type: read_column(row, 0)?,
        start: read_column(row, 1)?,
        min_value: read_column(row, 2)?,
        max_value: read_column(row, 3)?,
        increment: read_column(row, 4)?,
        cycle: read_column(row, 5)?,
        cache: read_column(row, 6)?,
        last_value: read_column(row, 7)?,
        owned_by: read_column(row, 8)?,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct ExtensionDescription {
    pub name: String,
    pub version: String,
    pub schema: String,
    pub relocatable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

pub async fn describe_extension(engine: &Engine, name: &str) -> Result<ExtensionDescription> {
    let rows = engine
        .catalog_rows(
            "SELECT e.extname::text, e.extversion::text, n.nspname::text, e.extrelocatable, pg_catalog.obj_description(e.oid, 'pg_extension') \
             FROM pg_catalog.pg_extension e JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace WHERE e.extname = $1",
            &[&name],
        )
        .await?;
    let row = rows.first().ok_or_else(|| Error::ExtensionMissing {
        name: name.to_owned(),
    })?;
    Ok(ExtensionDescription {
        name: read_column(row, 0)?,
        version: read_column(row, 1)?,
        schema: read_column(row, 2)?,
        relocatable: read_column(row, 3)?,
        comment: read_column(row, 4)?,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct RoleDescription {
    pub name: String,
    pub superuser: bool,
    pub inherit: bool,
    pub create_role: bool,
    pub create_db: bool,
    pub can_login: bool,
    pub replication: bool,
    pub bypass_rls: bool,
    pub connection_limit: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<String>,
    pub member_roles: Vec<String>,
    pub config: Vec<String>,
}

pub async fn describe_role(engine: &Engine, name: &str) -> Result<RoleDescription> {
    let rows = engine
        .catalog_rows(
            "SELECT r.rolname::text, r.rolsuper, r.rolinherit, r.rolcreaterole, r.rolcreatedb, r.rolcanlogin, r.rolreplication, r.rolbypassrls, r.rolconnlimit, \
             r.rolvaliduntil::text, \
             COALESCE((SELECT pg_catalog.array_agg(b.rolname::text ORDER BY b.rolname) FROM pg_catalog.pg_auth_members m JOIN pg_catalog.pg_roles b ON b.oid = m.roleid WHERE m.member = r.oid), ARRAY[]::text[]), \
             COALESCE(r.rolconfig, ARRAY[]::text[]) \
             FROM pg_catalog.pg_roles r WHERE r.rolname = $1",
            &[&name],
        )
        .await?;
    let row = rows.first().ok_or_else(|| Error::ArgumentInvalid {
        argument: "name".to_owned(),
        detail: format!("`{name}` names no role"),
    })?;
    Ok(RoleDescription {
        name: read_column(row, 0)?,
        superuser: read_column(row, 1)?,
        inherit: read_column(row, 2)?,
        create_role: read_column(row, 3)?,
        create_db: read_column(row, 4)?,
        can_login: read_column(row, 5)?,
        replication: read_column(row, 6)?,
        bypass_rls: read_column(row, 7)?,
        connection_limit: read_column(row, 8)?,
        valid_until: read_column(row, 9)?,
        member_roles: read_column(row, 10)?,
        config: read_column(row, 11)?,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct PrivilegeRow {
    pub grantee: String,
    pub privilege: String,
    pub grantable: bool,
    pub grantor: String,
}

pub async fn describe_privileges(
    engine: &Engine,
    relation: &ResolvedRelation,
) -> Result<Vec<PrivilegeRow>> {
    let mut buffer = Vec::new();
    for row in engine
        .catalog_rows(
            "SELECT CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END, a.privilege_type::text, a.is_grantable, pg_catalog.pg_get_userbyid(a.grantor)::text \
             FROM pg_catalog.pg_class c, pg_catalog.aclexplode(COALESCE(c.relacl, pg_catalog.acldefault(CASE WHEN c.relkind = 'S' THEN 's' ELSE 'r' END::\"char\", c.relowner))) a \
             WHERE c.oid = $1::oid \
             UNION ALL \
             SELECT CASE WHEN g.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(g.grantee)::text END, \
                    g.privilege_type::text || ' (' || string_agg(pg_catalog.quote_ident(t.attname), ', ' ORDER BY t.attnum) || ')', \
                    g.is_grantable, pg_catalog.pg_get_userbyid(g.grantor)::text \
             FROM pg_catalog.pg_attribute t, pg_catalog.aclexplode(t.attacl) g \
             WHERE t.attrelid = $1::oid AND t.attnum > 0 AND NOT t.attisdropped \
             GROUP BY g.grantee, g.privilege_type, g.is_grantable, g.grantor ORDER BY 1, 2",
            &[&relation.oid],
        )
        .await?
    {
        buffer.push(PrivilegeRow {
            grantee: read_column(&row, 0)?,
            privilege: read_column(&row, 1)?,
            grantable: read_column(&row, 2)?,
            grantor: read_column(&row, 3)?,
        });
    }
    Ok(buffer)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct DefaultPrivilegeRow {
    pub for_role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub object_type: String,
    pub grantee: String,
    pub privilege: String,
    pub grantable: bool,
}

pub async fn describe_default_privileges(
    engine: &Engine,
    schema: &str,
) -> Result<Vec<DefaultPrivilegeRow>> {
    let mut buffer = Vec::new();
    for row in engine
        .catalog_rows(
            "SELECT pg_catalog.pg_get_userbyid(d.defaclrole)::text, n.nspname::text, \
             CASE d.defaclobjtype WHEN 'r' THEN 'tables' WHEN 'S' THEN 'sequences' WHEN 'f' THEN 'routines' \
             WHEN 'T' THEN 'types' WHEN 'n' THEN 'schemas' WHEN 'L' THEN 'large_objects' ELSE d.defaclobjtype::text END, \
             CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END, \
             a.privilege_type::text, a.is_grantable \
             FROM pg_catalog.pg_default_acl d LEFT JOIN pg_catalog.pg_namespace n ON n.oid = d.defaclnamespace, \
             pg_catalog.aclexplode(d.defaclacl) a \
             WHERE d.defaclnamespace = 0 OR n.nspname = $1 ORDER BY 1, 2 NULLS FIRST, 3, 4, 5",
            &[&schema],
        )
        .await?
    {
        buffer.push(DefaultPrivilegeRow {
            for_role: read_column(&row, 0)?,
            schema: read_column(&row, 1)?,
            object_type: read_column(&row, 2)?,
            grantee: read_column(&row, 3)?,
            privilege: read_column(&row, 4)?,
            grantable: read_column(&row, 5)?,
        });
    }
    Ok(buffer)
}

impl ObjectType {
    #[must_use]
    pub fn parse(kind: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|candidate| candidate.as_str() == kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scope_check_admits_the_catalogs_and_the_scoped_schema_only() {
        check_scope("app", Reach::limited_to("app")).unwrap();
        check_scope("pg_catalog", Reach::limited_to("app")).unwrap();
        check_scope("information_schema", Reach::limited_to("app")).unwrap();
        let error = check_scope("other", Reach::limited_to("app")).unwrap_err();
        assert!(error.to_string().contains("outside scoped schema"));
    }

    #[test]
    fn a_missing_relation_names_the_argument_the_tool_takes() {
        let error = relation_missing("table", "missing");
        assert_eq!(
            error.to_string(),
            "the argument `table` is not usable: `missing` names no relation in the schema of the call"
        );
        let kind = relation_kind("name", "events", "c");
        assert!(kind.to_string().contains("the argument `name`"));
    }

    #[test]
    fn relkinds_map_onto_the_public_object_types() {
        assert_eq!(ObjectType::from_relkind("r"), Some(ObjectType::Table));
        assert_eq!(ObjectType::from_relkind("p"), Some(ObjectType::Table));
        assert_eq!(
            ObjectType::from_relkind("m"),
            Some(ObjectType::MaterializedView)
        );
        assert_eq!(ObjectType::from_relkind("S"), Some(ObjectType::Sequence));
        assert_eq!(ObjectType::from_relkind("c"), None);
    }
}
