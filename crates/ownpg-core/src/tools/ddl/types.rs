use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    Missing, cascade_suffix, if_exists_clause, if_not_exists_clause, run_ddl, scoped_name,
};
use crate::error::{Error, Result};
use crate::render::{
    QualifiedName, expression, optional_identifier, quote_identifier, quote_literal, type_name,
    validate_identifier,
};
use crate::shape::ResultSet;
use crate::tool_specs;
use crate::tools::added_reports;
use crate::tools::catalog;
use crate::tools::change;
use crate::tools::{AuditFacts, Call, Outcome, Route, ToolOutput, route, text_rows};

const TYPE_DESCRIPTION: &str = "Create, alter, rename, or drop a type in the schema of the call: enum (create_enum, add_value, rename_value), composite (create_composite, add_attribute, drop_attribute, alter_attribute), domain (create_domain, set_default, drop_default, set_not_null, drop_not_null, add_check, drop_constraint, validate_constraint), and range (create_range). An enum value added inside a transaction cannot be used until that transaction commits (SQLSTATE 55P04), so add the value in one call and use it in the next. drop is destructive and needs confirm: true or the confirmation prompt.";

const EXTENSION_DESCRIPTION: &str = "Create, update, or drop an extension, or list the extensions available on the server. create installs the extension into the schema of the call unless the extension is not relocatable. dblink and the foreign-data wrappers install like any other; pg_foreign_server, pg_user_mapping, and pg_foreign_table use them. PostgreSQL's own rights decide which extension the role may install; the answer says what one that reaches outside the database can do. drop is destructive and needs confirm: true or the confirmation prompt.";

pub(crate) fn extension_warning(extension: &str) -> Option<&'static str> {
    match extension.to_ascii_lowercase().as_str() {
        "plpythonu" | "plpython2u" | "plpython3u" | "plperlu" | "pltclu" | "plsh" => Some(
            "a function in this language runs any program and reads any file with the rights of the operating system user of the server, so PostgreSQL lets only a superuser write one",
        ),
        "adminpack" => Some(
            "its functions write, rename, and delete files in the folders of the server, for a superuser only",
        ),
        "file_fdw" => Some(
            "its foreign tables read files and the output of programs on the server, for a superuser and the roles that may do that",
        ),
        "http" | "pg_net" => Some(
            "its functions send web requests from the server to any address it reaches, so a query can carry rows out of the database",
        ),
        "aws_s3" | "aws_lambda" => Some(
            "its functions send rows from the server to AWS and bring data back, with the access that the server or the caller has there",
        ),
        "dblink" => Some(
            "its functions connect from the server to any other PostgreSQL server and run statements there",
        ),
        "pg_cron" => Some(
            "it runs statements on a schedule inside the server, also when nobody is connected",
        ),
        _ => None,
    }
}

const COMMENT_DESCRIPTION: &str = "Set or remove the comment on an object in the schema of the call: a table, column, index, view, materialized view, sequence, function, procedure, type, domain, constraint, trigger, policy, or the schema itself, and on a role, an extension, or the database.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TypeOperation {
    CreateEnum,
    AddValue,
    RenameValue,
    CreateComposite,
    AddAttribute,
    DropAttribute,
    AlterAttribute,
    CreateDomain,
    SetDefault,
    DropDefault,
    SetNotNull,
    DropNotNull,
    AddCheck,
    DropConstraint,
    ValidateConstraint,
    CreateRange,
    Rename,
    SetOwner,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Attribute {
    pub name: String,
    pub data_type: String,
    #[serde(default)]
    pub collation: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TypeArgs {
    pub operation: TypeOperation,
    #[schemars(description = "Type name, optionally schema-qualified.")]
    pub name: String,
    #[serde(default)]
    #[schemars(description = "create_enum: the labels in order.")]
    pub labels: Vec<String>,
    #[serde(default)]
    #[schemars(description = "add_value and rename_value: the label.")]
    pub label: String,
    #[serde(default)]
    #[schemars(description = "rename_value: the new label.")]
    pub new_label: String,
    #[serde(default)]
    #[schemars(description = "add_value: place the label before this one.")]
    pub before: String,
    #[serde(default)]
    #[schemars(description = "add_value: place the label after this one.")]
    pub after: String,
    #[serde(default)]
    #[schemars(description = "create_composite: the attributes.")]
    pub attributes: Vec<Attribute>,
    #[serde(default)]
    #[schemars(description = "add_attribute, drop_attribute, alter_attribute: the attribute.")]
    pub attribute: Attribute,
    #[serde(default)]
    #[schemars(description = "create_domain and create_range: the base or subtype.")]
    pub base_type: String,
    #[serde(default)]
    #[schemars(description = "create_domain and set_default: the default expression.")]
    pub default: String,
    #[serde(default)]
    #[schemars(description = "create_domain: NOT NULL.")]
    pub not_null: bool,
    #[serde(default)]
    #[schemars(description = "create_domain and add_check: the check expression over VALUE.")]
    pub check: String,
    #[serde(default)]
    #[schemars(
        description = "add_check, drop_constraint, validate_constraint: the constraint name."
    )]
    pub constraint_name: String,
    #[serde(default)]
    pub collation: String,
    #[serde(default)]
    #[schemars(description = "create_range: the subtype operator class.")]
    pub subtype_opclass: String,
    #[serde(default)]
    #[schemars(description = "create_range: the canonical function.")]
    pub canonical: String,
    #[serde(default)]
    #[schemars(description = "create_range: the subtype difference function.")]
    pub subtype_diff: String,
    #[serde(default)]
    #[schemars(description = "create_range: the multirange type name (PostgreSQL 14 and later).")]
    pub multirange_type_name: String,
    #[serde(default)]
    #[schemars(description = "rename: the new name.")]
    pub new_name: String,
    #[serde(default)]
    #[schemars(description = "set_owner: the new owner.")]
    pub owner: String,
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

fn attribute_sql(attribute: &Attribute) -> Result<String> {
    validate_identifier("attributes", &attribute.name)?;
    let mut out = format!(
        "{} {}",
        quote_identifier(&attribute.name),
        type_name("attributes", &attribute.data_type)?
    );
    if !attribute.collation.trim().is_empty() {
        validate_identifier("collation", attribute.collation.trim())?;
        out.push_str(&format!(
            " COLLATE {}",
            quote_identifier(attribute.collation.trim())
        ));
    }
    Ok(out)
}

fn required_attribute(args: &TypeArgs, field: &str) -> Result<Attribute> {
    if args.attribute.name.trim().is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "attribute".to_owned(),
            detail: format!("{field} needs attribute with a name"),
        });
    }
    Ok(args.attribute.clone())
}

fn required_constraint(args: &TypeArgs, field: &str) -> Result<String> {
    let mut missing = Missing::new();
    missing.need("constraint_name", !args.constraint_name.trim().is_empty());
    missing.finish(field)?;
    validate_identifier("constraint_name", args.constraint_name.trim())?;
    Ok(quote_identifier(args.constraint_name.trim()))
}

fn create_enum(name: &QualifiedName, args: &TypeArgs) -> Result<(String, &'static [&'static str])> {
    let labels: Vec<String> = args
        .labels
        .iter()
        .map(|label| quote_literal(label))
        .collect();
    Ok((
        format!("CREATE TYPE {} AS ENUM ({})", name.sql(), labels.join(", ")),
        &["CreateEnumStmt"],
    ))
}

fn add_value(head: &str, args: &TypeArgs) -> Result<(String, &'static [&'static str])> {
    let mut missing = Missing::new();
    missing.need("value", !args.label.is_empty());
    missing.finish("add_value")?;
    let mut sql = format!(
        "{head}ADD VALUE{} {}",
        if_not_exists_clause(args.if_not_exists),
        quote_literal(&args.label)
    );
    if !args.before.is_empty() {
        sql.push_str(&format!(" BEFORE {}", quote_literal(&args.before)));
    } else if !args.after.is_empty() {
        sql.push_str(&format!(" AFTER {}", quote_literal(&args.after)));
    }
    Ok((sql, &["AlterEnumStmt"]))
}

fn rename_value(head: &str, args: &TypeArgs) -> Result<(String, &'static [&'static str])> {
    let mut missing = Missing::new();
    missing
        .need("value", !args.label.is_empty())
        .need("new_value", !args.new_label.is_empty());
    missing.finish("rename_value")?;
    Ok((
        format!(
            "{head}RENAME VALUE {} TO {}",
            quote_literal(&args.label),
            quote_literal(&args.new_label)
        ),
        &["AlterEnumStmt"],
    ))
}

fn create_composite(
    name: &QualifiedName,
    args: &TypeArgs,
) -> Result<(String, &'static [&'static str])> {
    let mut missing = Missing::new();
    missing.need("attributes", !args.attributes.is_empty());
    missing.finish("create_composite")?;
    let attributes: Result<Vec<String>> = args.attributes.iter().map(attribute_sql).collect();
    Ok((
        format!("CREATE TYPE {} AS ({})", name.sql(), attributes?.join(", ")),
        &["CompositeTypeStmt"],
    ))
}

fn add_attribute(head: &str, args: &TypeArgs) -> Result<(String, &'static [&'static str])> {
    Ok((
        format!(
            "{head}ADD ATTRIBUTE {}",
            attribute_sql(&required_attribute(args, "add_attribute")?)?
        ),
        &["AlterTableStmt"],
    ))
}

fn drop_attribute(head: &str, args: &TypeArgs) -> Result<(String, &'static [&'static str])> {
    let attribute = required_attribute(args, "drop_attribute")?;
    validate_identifier("attribute", &attribute.name)?;
    Ok((
        format!(
            "{head}DROP ATTRIBUTE{} {}{}",
            if_exists_clause(args.if_exists),
            quote_identifier(&attribute.name),
            cascade_suffix(args.cascade)
        ),
        &["AlterTableStmt"],
    ))
}

fn alter_attribute(head: &str, args: &TypeArgs) -> Result<(String, &'static [&'static str])> {
    let attribute = required_attribute(args, "alter_attribute")?;
    validate_identifier("attribute", &attribute.name)?;
    Ok((
        format!(
            "{head}ALTER ATTRIBUTE {} SET DATA TYPE {}{}",
            quote_identifier(&attribute.name),
            type_name("attribute", &attribute.data_type)?,
            cascade_suffix(args.cascade)
        ),
        &["AlterTableStmt"],
    ))
}

fn create_domain(
    name: &QualifiedName,
    args: &TypeArgs,
) -> Result<(String, &'static [&'static str])> {
    let mut missing = Missing::new();
    missing.need("base_type", !args.base_type.trim().is_empty());
    missing.finish("create_domain")?;
    let mut sql = format!(
        "CREATE DOMAIN {} AS {}",
        name.sql(),
        type_name("base_type", &args.base_type)?
    );
    if !args.collation.trim().is_empty() {
        validate_identifier("collation", args.collation.trim())?;
        sql.push_str(&format!(
            " COLLATE {}",
            quote_identifier(args.collation.trim())
        ));
    }
    if !args.default.trim().is_empty() {
        sql.push_str(&format!(
            " DEFAULT {}",
            expression("default", &args.default)?
        ));
    }
    if args.not_null {
        sql.push_str(" NOT NULL");
    }
    if !args.check.trim().is_empty() {
        if !args.constraint_name.trim().is_empty() {
            validate_identifier("constraint_name", args.constraint_name.trim())?;
            sql.push_str(&format!(
                " CONSTRAINT {}",
                quote_identifier(args.constraint_name.trim())
            ));
        }
        sql.push_str(&format!(" CHECK ({})", expression("check", &args.check)?));
    }
    Ok((sql, &["CreateDomainStmt"]))
}

fn set_default(domain: &str, args: &TypeArgs) -> Result<(String, &'static [&'static str])> {
    let mut missing = Missing::new();
    missing.need("default", !args.default.trim().is_empty());
    missing.finish("set_default")?;
    Ok((
        format!(
            "{domain}SET DEFAULT {}",
            expression("default", &args.default)?
        ),
        &["AlterDomainStmt"],
    ))
}

fn drop_default(domain: &str) -> Result<(String, &'static [&'static str])> {
    Ok((format!("{domain}DROP DEFAULT"), &["AlterDomainStmt"]))
}

fn set_not_null(domain: &str) -> Result<(String, &'static [&'static str])> {
    Ok((format!("{domain}SET NOT NULL"), &["AlterDomainStmt"]))
}

fn drop_not_null(domain: &str) -> Result<(String, &'static [&'static str])> {
    Ok((format!("{domain}DROP NOT NULL"), &["AlterDomainStmt"]))
}

fn add_check(domain: &str, args: &TypeArgs) -> Result<(String, &'static [&'static str])> {
    let mut missing = Missing::new();
    missing.need("check", !args.check.trim().is_empty());
    missing.finish("add_check")?;
    let label = if args.constraint_name.trim().is_empty() {
        String::new()
    } else {
        format!("CONSTRAINT {} ", required_constraint(args, "add_check")?)
    };
    Ok((
        format!(
            "{domain}ADD {label}CHECK ({})",
            expression("check", &args.check)?
        ),
        &["AlterDomainStmt"],
    ))
}

fn drop_constraint(domain: &str, args: &TypeArgs) -> Result<(String, &'static [&'static str])> {
    Ok((
        format!(
            "{domain}DROP CONSTRAINT{} {}{}",
            if_exists_clause(args.if_exists),
            required_constraint(args, "drop_constraint")?,
            cascade_suffix(args.cascade)
        ),
        &["AlterDomainStmt"],
    ))
}

fn validate_constraint(domain: &str, args: &TypeArgs) -> Result<(String, &'static [&'static str])> {
    Ok((
        format!(
            "{domain}VALIDATE CONSTRAINT {}",
            required_constraint(args, "validate_constraint")?
        ),
        &["AlterDomainStmt"],
    ))
}

fn create_range(
    call: &Call,
    name: &QualifiedName,
    args: &TypeArgs,
) -> Result<(String, &'static [&'static str])> {
    let mut missing = Missing::new();
    missing.need("base_type", !args.base_type.trim().is_empty());
    missing.finish("create_range")?;
    let mut options = vec![format!(
        "SUBTYPE = {}",
        type_name("base_type", &args.base_type)?
    )];
    if let Some(quoted) = optional_identifier("subtype_opclass", &args.subtype_opclass)? {
        options.push(format!("SUBTYPE_OPCLASS = {quoted}"));
    }
    if let Some(quoted) = optional_identifier("collation", &args.collation)? {
        options.push(format!("COLLATION = {quoted}"));
    }
    if !args.canonical.trim().is_empty() {
        let function = scoped_name(call, "canonical", &args.canonical)?;
        options.push(format!("CANONICAL = {}", function.sql()));
    }
    if !args.subtype_diff.trim().is_empty() {
        let function = scoped_name(call, "subtype_diff", &args.subtype_diff)?;
        options.push(format!("SUBTYPE_DIFF = {}", function.sql()));
    }
    if !args.multirange_type_name.trim().is_empty() {
        let multirange = scoped_name(call, "multirange_type_name", &args.multirange_type_name)?;
        options.push(format!("MULTIRANGE_TYPE_NAME = {}", multirange.sql()));
    }
    Ok((
        format!(
            "CREATE TYPE {} AS RANGE ({})",
            name.sql(),
            options.join(", ")
        ),
        &["CreateRangeStmt"],
    ))
}

fn rename_type(head: &str, args: &TypeArgs) -> Result<(String, &'static [&'static str])> {
    validate_identifier("new_name", &args.new_name)?;
    Ok((
        format!("{head}RENAME TO {}", quote_identifier(&args.new_name)),
        &["RenameStmt"],
    ))
}

fn set_owner(head: &str, args: &TypeArgs) -> Result<(String, &'static [&'static str])> {
    validate_identifier("owner", &args.owner)?;
    Ok((
        format!("{head}OWNER TO {}", quote_identifier(&args.owner)),
        &["AlterOwnerStmt"],
    ))
}

fn drop_type(name: &QualifiedName, args: &TypeArgs) -> Result<(String, &'static [&'static str])> {
    Ok((
        format!(
            "DROP TYPE{} {}{}",
            if_exists_clause(args.if_exists),
            name.sql(),
            cascade_suffix(args.cascade)
        ),
        &["DropStmt"],
    ))
}

pub fn type_tool(call: Call, args: TypeArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let name = scoped_name(&call, "name", &args.name)?;
        let head = format!("ALTER TYPE {} ", name.sql());
        let domain = format!("ALTER DOMAIN {} ", name.sql());
        let (sql, kinds) = match args.operation {
            TypeOperation::CreateEnum => create_enum(&name, &args),
            TypeOperation::AddValue => add_value(&head, &args),
            TypeOperation::RenameValue => rename_value(&head, &args),
            TypeOperation::CreateComposite => create_composite(&name, &args),
            TypeOperation::AddAttribute => add_attribute(&head, &args),
            TypeOperation::DropAttribute => drop_attribute(&head, &args),
            TypeOperation::AlterAttribute => alter_attribute(&head, &args),
            TypeOperation::CreateDomain => create_domain(&name, &args),
            TypeOperation::SetDefault => set_default(&domain, &args),
            TypeOperation::DropDefault => drop_default(&domain),
            TypeOperation::SetNotNull => set_not_null(&domain),
            TypeOperation::DropNotNull => drop_not_null(&domain),
            TypeOperation::AddCheck => add_check(&domain, &args),
            TypeOperation::DropConstraint => drop_constraint(&domain, &args),
            TypeOperation::ValidateConstraint => validate_constraint(&domain, &args),
            TypeOperation::CreateRange => create_range(&call, &name, &args),
            TypeOperation::Rename => rename_type(&head, &args),
            TypeOperation::SetOwner => set_owner(&head, &args),
            TypeOperation::Drop => drop_type(&name, &args),
        }?;
        let before = added_reports::types::type_before(&call, &name, &args).await;
        let outcome = run_ddl(
            &call,
            "pg_type",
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
            added_reports::types::type_report(&call, &name, &args, &before),
            &before,
        )
        .ran(&sql);
        change::add_report(&call, outcome, &args.transaction, added_report).await
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionOperation {
    Create,
    Update,
    Drop,
    ListAvailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExtensionArgs {
    pub operation: ExtensionOperation,
    #[serde(default)]
    #[schemars(description = "Extension name (not for available).")]
    pub name: String,
    #[serde(default)]
    #[schemars(description = "create and update: the version.")]
    pub version: String,
    #[serde(default)]
    pub cascade: bool,
    #[serde(default)]
    pub if_not_exists: bool,
    #[serde(default)]
    pub if_exists: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub transaction: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct AvailableExtension {
    pub name: String,
    pub default_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ExtensionOutput {
    Available(AvailableExtensions),
    Rows(ResultSet),
    DryRun(crate::tools::write::DryRun),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct AvailableExtensions {
    pub rows: Vec<AvailableExtension>,
    pub row_count: usize,
    pub order: &'static str,
    pub notice: &'static str,
}

async fn names_its_own_schema(call: &Call, name: &str, transaction: &str) -> Result<bool> {
    let sql = format!(
        "SELECT (EXISTS (SELECT 1 FROM pg_catalog.pg_available_extension_versions v WHERE v.name = {} AND v.schema IS NOT NULL))::text",
        quote_literal(name)
    );
    Ok(change::fetch_text(call, &sql, transaction)
        .await?
        .as_deref()
        == Some("true"))
}

pub fn extension(call: Call, args: ExtensionArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        if args.operation == ExtensionOperation::ListAvailable {
            let rows = call
                .engine()
                .catalog_rows(
                    "SELECT name::text, default_version::text, installed_version::text, comment::text \
                     FROM pg_catalog.pg_available_extensions ORDER BY name",
                    &[],
                )
                .await?;
            let mut listed_names = Vec::new();
            for row in &rows {
                listed_names.push(AvailableExtension {
                    name: catalog::read_column(row, 0)?,
                    default_version: catalog::read_column(row, 1)?,
                    installed_version: catalog::read_column(row, 2)?,
                    comment: catalog::read_column(row, 3)?,
                });
            }
            let text = text_rows(
                &[
                    ("name", "text"),
                    ("default_version", "text"),
                    ("installed_version", "text"),
                    ("comment", "text"),
                ],
                listed_names
                    .iter()
                    .map(|extension| {
                        vec![
                            Some(extension.name.clone()),
                            Some(extension.default_version.clone()),
                            extension.installed_version.clone(),
                            extension.comment.clone(),
                        ]
                    })
                    .collect(),
                None,
                None,
            );
            let available = AvailableExtensions {
                row_count: listed_names.len(),
                rows: listed_names,
                order: "name",
                notice: crate::shape::UNTRUSTED_NOTICE,
            };
            return Ok(ToolOutput::structured(&available, text)?
                .with_facts(AuditFacts {
                    operation: Some("available".to_owned()),
                    row_count: Some(available.row_count as u64),
                    ..AuditFacts::default()
                })
                .into());
        }
        validate_identifier("name", &args.name)?;
        let has_its_own_schema = args.operation == ExtensionOperation::Create
            && names_its_own_schema(&call, args.name.trim(), &args.transaction).await?;
        let name = quote_identifier(&args.name);
        let version = if args.version.trim().is_empty() {
            String::new()
        } else {
            format!(" VERSION {}", quote_literal(args.version.trim()))
        };
        let (sql, kinds): (String, &[&str]) = match args.operation {
            ExtensionOperation::Create => (
                format!(
                    "CREATE EXTENSION{} {name}{}{version}{}",
                    if_not_exists_clause(args.if_not_exists),
                    if has_its_own_schema {
                        String::new()
                    } else {
                        format!(
                            " SCHEMA {}",
                            quote_identifier(&call.settings().schema.value)
                        )
                    },
                    cascade_suffix(args.cascade)
                ),
                &["CreateExtensionStmt"],
            ),
            ExtensionOperation::Update => (
                format!(
                    "ALTER EXTENSION {name} UPDATE{}",
                    if version.is_empty() {
                        String::new()
                    } else {
                        format!(" TO {}", quote_literal(args.version.trim()))
                    }
                ),
                &["AlterExtensionStmt"],
            ),
            ExtensionOperation::Drop => (
                format!(
                    "DROP EXTENSION{} {name}{}",
                    if_exists_clause(args.if_exists),
                    cascade_suffix(args.cascade)
                ),
                &["DropStmt"],
            ),
            ExtensionOperation::ListAvailable => (String::new(), &[]),
        };
        let before = added_reports::types::extension_before(&call, &args).await;
        let outcome = run_ddl(
            &call,
            "pg_extension",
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
            added_reports::types::extension(&call, &args, &before),
            &before,
        )
        .ran(&sql);
        change::add_report(&call, outcome, &args.transaction, added_report).await
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CommentTarget {
    Table,
    Column,
    Index,
    View,
    MaterializedView,
    Sequence,
    Function,
    Procedure,
    Type,
    Domain,
    Constraint,
    Trigger,
    Policy,
    Schema,
    Role,
    Extension,
    Database,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommentArgs {
    pub target: CommentTarget,
    #[serde(default)]
    #[schemars(
        description = "Object name; for column, constraint, trigger, and policy the owning table; for schema and database the scoped one is used when empty."
    )]
    pub name: String,
    #[serde(default)]
    #[schemars(
        description = "column: the column; constraint, trigger, policy: the constraint, trigger, or policy name."
    )]
    pub member: String,
    #[serde(default)]
    #[schemars(
        description = "function and procedure: the argument types that identify the overload."
    )]
    pub argument_types: Vec<String>,
    #[serde(default)]
    #[schemars(description = "The comment text. Empty removes the comment.")]
    pub comment: String,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub transaction: String,
}

pub fn comment(call: Call, args: CommentArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let scoped = call.settings().schema.value.clone();
        let member = |field: &str| -> Result<String> {
            let mut missing = Missing::new();
            missing.need("member", !args.member.trim().is_empty());
            missing.finish(field)?;
            validate_identifier("member", args.member.trim())?;
            Ok(quote_identifier(args.member.trim()))
        };
        let target_object = match args.target {
            CommentTarget::Table => {
                format!("TABLE {}", scoped_name(&call, "name", &args.name)?.sql())
            }
            CommentTarget::Column => format!(
                "COLUMN {}.{}",
                scoped_name(&call, "name", &args.name)?.sql(),
                member("column")?
            ),
            CommentTarget::Index => {
                format!("INDEX {}", scoped_name(&call, "name", &args.name)?.sql())
            }
            CommentTarget::View => {
                format!("VIEW {}", scoped_name(&call, "name", &args.name)?.sql())
            }
            CommentTarget::MaterializedView => format!(
                "MATERIALIZED VIEW {}",
                scoped_name(&call, "name", &args.name)?.sql()
            ),
            CommentTarget::Sequence => {
                format!("SEQUENCE {}", scoped_name(&call, "name", &args.name)?.sql())
            }
            CommentTarget::Function | CommentTarget::Procedure => {
                let types: Result<Vec<String>> = args
                    .argument_types
                    .iter()
                    .map(|t| type_name("argument_types", t))
                    .collect();
                format!(
                    "{} {}({})",
                    if args.target == CommentTarget::Function {
                        "FUNCTION"
                    } else {
                        "PROCEDURE"
                    },
                    scoped_name(&call, "name", &args.name)?.sql(),
                    types?.join(", ")
                )
            }
            CommentTarget::Type => {
                format!("TYPE {}", scoped_name(&call, "name", &args.name)?.sql())
            }
            CommentTarget::Domain => {
                format!("DOMAIN {}", scoped_name(&call, "name", &args.name)?.sql())
            }
            CommentTarget::Constraint => format!(
                "CONSTRAINT {} ON {}",
                member("constraint")?,
                scoped_name(&call, "name", &args.name)?.sql()
            ),
            CommentTarget::Trigger => format!(
                "TRIGGER {} ON {}",
                member("trigger")?,
                scoped_name(&call, "name", &args.name)?.sql()
            ),
            CommentTarget::Policy => format!(
                "POLICY {} ON {}",
                member("policy")?,
                scoped_name(&call, "name", &args.name)?.sql()
            ),
            CommentTarget::Schema => {
                let schema = if args.name.trim().is_empty() {
                    scoped.clone()
                } else {
                    args.name.trim().to_owned()
                };
                if schema != scoped {
                    return Err(Error::StatementRefused {
                        file: None,
                        rule: format!("schema `{schema}` is outside the scoped schema `{scoped}`"),
                        mode: call.settings().mode.value.to_string(),
                    }
                    .into());
                }
                format!("SCHEMA {}", quote_identifier(&schema))
            }
            CommentTarget::Role => {
                validate_identifier("name", args.name.trim())?;
                format!("ROLE {}", quote_identifier(args.name.trim()))
            }
            CommentTarget::Extension => {
                validate_identifier("name", args.name.trim())?;
                format!("EXTENSION {}", quote_identifier(args.name.trim()))
            }
            CommentTarget::Database => {
                let database = call.settings().database.value.clone();
                if !args.name.trim().is_empty() && args.name.trim() != database {
                    return Err(Error::StatementRefused {
                        file: None,
                        rule: format!("database `{}` is not the served database", args.name.trim()),
                        mode: call.settings().mode.value.to_string(),
                    }
                    .into());
                }
                format!("DATABASE {}", quote_identifier(&database))
            }
        };
        let comment_text = if args.comment.is_empty() {
            "NULL".to_owned()
        } else {
            quote_literal(&args.comment)
        };
        let sql = format!("COMMENT ON {target_object} IS {comment_text}");
        let qualified = match args.target {
            CommentTarget::Schema
            | CommentTarget::Role
            | CommentTarget::Extension
            | CommentTarget::Database => None,
            _ => Some(scoped_name(&call, "name", &args.name)?),
        };
        let before = added_reports::types::comment_before(&call, qualified.as_ref(), &args).await;
        let outcome = run_ddl(
            &call,
            "pg_comment",
            sql.clone(),
            &["CommentStmt"],
            args.dry_run,
            false,
            &args.transaction,
        )
        .await;
        if !change::is_done(&outcome) {
            return outcome;
        }
        let added_report =
            added_reports::types::comment(&call, qualified.as_ref(), &args, before.as_deref())
                .ran(&sql);
        change::add_report(&call, outcome, &args.transaction, added_report).await
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![
        route::<TypeArgs, crate::tools::change::WithChange<crate::tools::write::StatementOutput>, _>(
            &tool_specs::PG_TYPE,
            TYPE_DESCRIPTION,
            type_tool,
        )?,
        route::<ExtensionArgs, crate::tools::change::WithChange<ExtensionOutput>, _>(
            &tool_specs::PG_EXTENSION,
            EXTENSION_DESCRIPTION,
            extension,
        )?,
        route::<
            CommentArgs,
            crate::tools::change::WithChange<crate::tools::write::StatementOutput>,
            _,
        >(&tool_specs::PG_COMMENT, COMMENT_DESCRIPTION, comment)?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_extension_that_reaches_outside_is_explained_and_not_refused() {
        for (name, word) in [
            ("plpython3u", "any program"),
            ("PLPERLU", "any program"),
            ("http", "web requests"),
            ("pg_net", "web requests"),
            ("adminpack", "files"),
            ("aws_s3", "AWS"),
        ] {
            assert!(extension_warning(name).unwrap().contains(word), "{name}");
        }
        for name in ["pgcrypto", "citext", "pg_trgm"] {
            assert!(extension_warning(name).is_none(), "{name}");
        }
    }
}
