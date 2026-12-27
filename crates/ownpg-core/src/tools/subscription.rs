use std::time::Duration;

use futures_util::future::BoxFuture;
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::change::{
    self, Probe, Report, RequiredPrivilege, RunOptions, Statement, Undo, next_call, no_undo,
    undo_with,
};
use super::ddl::{Missing, Toggle, if_exists_clause, parse_integer};
use super::listing::{
    ListOrChange, field, is_on, list_answer, missing_object, needs_version, read_objects, text_list,
};
use super::{Call, Outcome, Route, ToolFailure, route};
use crate::error::{Error, Result};
use crate::render::{identifier_list, quote_identifier, quote_literal, validate_identifier};
use crate::secrets::quoted_connection_value;
use crate::tool_specs;

const DESCRIPTION: &str = "Manage the subscriptions of a database, the receiving side of logical replication. list shows each one with its tables, their sync state, its worker, and its errors. create connects to the publisher with host, port, dbname, user, password, and sslmode, with connection, or with server, a foreign server of PostgreSQL 19 and later, makes the slot there, copies the rows, and follows the changes; the tables must exist here first (pg_copy_objects with schema_only makes them). A publisher in this same server gets its slot first, because PostgreSQL hangs otherwise. enable, disable, refresh (after the publication got new tables, and after a create with connect off or a restored dump), refresh_sequences (PostgreSQL 19 and later: take the sequence values of the publisher again), set_publications, add_publications, drop_publications, set_connection, alter (options), skip (one failed transaction by lsn), rename, and set_owner change one. drop also removes the slot on the publisher; keep_slot: true drops it when the publisher is gone. A password is used and never shown. pg_publication is the sending side.";

const SYNC_CHECKS: usize = 25;
const SYNC_WAIT: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionOperation {
    List,
    Create,
    Enable,
    Disable,
    Refresh,
    RefreshSequences,
    SetPublications,
    AddPublications,
    DropPublications,
    SetConnection,
    Alter,
    Skip,
    Rename,
    SetOwner,
    Drop,
}

impl SubscriptionOperation {
    const fn name(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Create => "create",
            Self::Enable => "enable",
            Self::Disable => "disable",
            Self::Refresh => "refresh",
            Self::RefreshSequences => "refresh_sequences",
            Self::SetPublications => "set_publications",
            Self::AddPublications => "add_publications",
            Self::DropPublications => "drop_publications",
            Self::SetConnection => "set_connection",
            Self::Alter => "alter",
            Self::Skip => "skip",
            Self::Rename => "rename",
            Self::SetOwner => "set_owner",
            Self::Drop => "drop",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionArgs {
    pub operation: SubscriptionOperation,
    #[serde(default)]
    #[schemars(description = "The subscription. Empty for list.")]
    pub name: String,
    #[serde(default)]
    #[schemars(description = "The publications on the publisher.")]
    pub publications: Vec<String>,
    #[serde(default)]
    #[schemars(
        description = "create and set_connection: a libpq connection string, in place of or beside the fields below."
    )]
    pub connection: String,
    #[serde(default)]
    #[schemars(description = "19 and later: a foreign server that holds the connection.")]
    pub server: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: String,
    #[serde(default)]
    pub dbname: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    #[schemars(description = "Used for the connection; it appears in no answer and no log.")]
    pub password: String,
    #[serde(default)]
    pub sslmode: String,
    #[serde(default)]
    #[schemars(
        description = "create, refresh, and the publication operations: copy the rows that are there (default on)."
    )]
    pub copy_data: Toggle,
    #[serde(default)]
    #[schemars(description = "create: start at once (default on).")]
    pub enabled: Toggle,
    #[serde(default)]
    #[schemars(description = "create: off does not contact the publisher.")]
    pub connect: Toggle,
    #[serde(default)]
    #[schemars(description = "create: make the slot on the publisher (default on).")]
    pub create_slot: Toggle,
    #[serde(default)]
    #[schemars(description = "create and alter: the slot on the publisher, or NONE.")]
    pub slot_name: String,
    #[serde(default)]
    pub binary: Toggle,
    #[serde(default)]
    #[schemars(description = "off, on, or parallel (16 and later).")]
    pub streaming: String,
    #[serde(default)]
    pub synchronous_commit: String,
    #[serde(default)]
    #[schemars(description = "PostgreSQL 15 and later.")]
    pub two_phase: Toggle,
    #[serde(default)]
    #[schemars(description = "PostgreSQL 15 and later.")]
    pub disable_on_error: Toggle,
    #[serde(default)]
    #[schemars(description = "PostgreSQL 16 and later; off needs a superuser.")]
    pub password_required: Toggle,
    #[serde(default)]
    #[schemars(description = "PostgreSQL 16 and later.")]
    pub run_as_owner: Toggle,
    #[serde(default)]
    #[schemars(description = "PostgreSQL 16 and later: any or none.")]
    pub origin: String,
    #[serde(default)]
    #[schemars(description = "PostgreSQL 17 and later: keep the slot on the standbys.")]
    pub failover: Toggle,
    #[serde(default)]
    #[schemars(description = "19 and later: find conflicts with deleted rows.")]
    pub retain_dead_tuples: Toggle,
    #[serde(default)]
    #[schemars(description = "Milliseconds for retain_dead_tuples; 0 sets no end.")]
    pub max_retention_duration: String,
    #[serde(default)]
    #[schemars(description = "19 and later: such as 30s; -1 follows the server.")]
    pub wal_receiver_timeout: String,
    #[serde(default)]
    #[schemars(description = "skip: the finish LSN from the server log (15 and later), or NONE.")]
    pub lsn: String,
    #[serde(default)]
    pub new_name: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub if_exists: bool,
    #[serde(default)]
    #[schemars(description = "drop: leave the slot on the publisher behind.")]
    pub keep_slot: bool,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub confirm: bool,
}

impl std::fmt::Debug for SubscriptionArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubscriptionArgs")
            .field("operation", &self.operation)
            .field("name", &self.name)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("dbname", &self.dbname)
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

fn list_sql(major: i32) -> String {
    let mut columns = vec![
        "s.subname::text AS name",
        "pg_catalog.pg_get_userbyid(s.subowner)::text AS owner",
        "s.subenabled AS enabled",
        "pg_catalog.to_jsonb(s.subpublications) AS publications",
        "s.subslotname::text AS slot_name",
        "s.subsynccommit AS synchronous_commit",
        "s.subbinary AS binary",
        "s.substream::text AS streaming",
    ];
    if major >= 15 {
        columns.extend([
            "s.subtwophasestate <> 'd' AS two_phase",
            "s.subdisableonerr AS disable_on_error",
            "NULLIF(s.subskiplsn, '0/0')::text AS skip_lsn",
            "(SELECT e.apply_error_count FROM pg_catalog.pg_stat_subscription_stats e WHERE e.subid = s.oid) AS apply_error_count",
            if major >= 19 {
                "(SELECT e.sync_table_error_count FROM pg_catalog.pg_stat_subscription_stats e WHERE e.subid = s.oid) AS sync_error_count"
            } else {
                "(SELECT e.sync_error_count FROM pg_catalog.pg_stat_subscription_stats e WHERE e.subid = s.oid) AS sync_error_count"
            },
        ]);
    }
    if major >= 16 {
        columns.extend([
            "s.subpasswordrequired AS password_required",
            "s.subrunasowner AS run_as_owner",
            "s.suborigin AS origin",
        ]);
    }
    if major >= 17 {
        columns.push("s.subfailover AS failover");
    }
    if major >= 19 {
        columns.extend([
            "s.subretaindeadtuples AS retain_dead_tuples",
            "s.submaxretention::text AS max_retention_duration",
            "s.subwalrcvtimeout AS wal_receiver_timeout",
            "(SELECT f.srvname::text FROM pg_catalog.pg_foreign_server f WHERE f.oid = s.subserver) AS server",
            "(SELECT e.sync_seq_error_count FROM pg_catalog.pg_stat_subscription_stats e WHERE e.subid = s.oid) AS sync_sequence_error_count",
        ]);
    }
    let states = |filter: &str| {
        format!(
            "(SELECT coalesce(pg_catalog.jsonb_object_agg(r.srrelid::pg_catalog.regclass::text, \
                CASE r.srsubstate WHEN 'i' THEN 'waiting' WHEN 'd' THEN 'copying' WHEN 'f' THEN 'copied' WHEN 's' THEN 'catching up' WHEN 'r' THEN 'ready' ELSE r.srsubstate::text END), '{{}}') \
              FROM pg_catalog.pg_subscription_rel r WHERE r.srsubid = s.oid{filter})"
        )
    };
    let (tables, sequences) = if major >= 19 {
        let of_kind = |comparison: &str| {
            states(&format!(
                " AND (SELECT c.relkind FROM pg_catalog.pg_class c WHERE c.oid = r.srrelid) {comparison} 'S'"
            ))
        };
        (of_kind("<>"), format!(", {} AS sequences", of_kind("=")))
    } else {
        (states(""), String::new())
    };
    columns.extend([
        "EXISTS (SELECT 1 FROM pg_catalog.pg_stat_subscription w WHERE w.subid = s.oid AND w.pid IS NOT NULL) AS is_worker_running",
        "(SELECT max(w.latest_end_lsn)::text FROM pg_catalog.pg_stat_subscription w WHERE w.subid = s.oid) AS latest_end_lsn",
    ]);
    format!(
        "SELECT {}, {tables} AS tables{sequences} FROM pg_catalog.pg_subscription s WHERE s.subdbid = (SELECT oid FROM pg_catalog.pg_database WHERE datname = pg_catalog.current_database()) AND ($1 = '' OR s.subname = $1) ORDER BY s.subname",
        columns.join(", ")
    )
}

async fn connection_of(call: &Call, name: &str) -> Option<String> {
    let may_read = "SELECT pg_catalog.has_column_privilege('pg_catalog.pg_subscription', 'subconninfo', 'SELECT')::text";
    if change::fetch_text(call, may_read, "")
        .await
        .ok()?
        .as_deref()
        != Some("true")
    {
        return None;
    }
    let sql = format!(
        "SELECT subconninfo FROM pg_catalog.pg_subscription WHERE subname = {} AND subdbid = (SELECT oid FROM pg_catalog.pg_database WHERE datname = pg_catalog.current_database())",
        quote_literal(name)
    );
    change::fetch_text(call, &sql, "").await.ok().flatten()
}

async fn read_subscriptions(call: &Call, name: &str) -> Result<Vec<JsonObject>> {
    let named = name.to_owned();
    let mut rows =
        read_objects(call, &list_sql(call.engine().features().major()), &[&named]).await?;
    for row in &mut rows {
        let shown = connection_of(call, field(row, "name"))
            .await
            .map(|text| crate::secrets::text_without_secrets(&text));
        if let Some(connection) = shown {
            row.insert("connection".to_owned(), json!(connection));
        }
    }
    Ok(rows)
}

async fn require_subscription(call: &Call, name: &str) -> Result<JsonObject> {
    read_subscriptions(call, name)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| missing_object("name", "subscription", name))
}

struct Publisher {
    connection: String,
    shown: String,
    server: Option<String>,
}

impl Publisher {
    fn clause(&self) -> String {
        self.server.as_ref().map_or_else(
            || format!("CONNECTION {}", quote_literal(&self.connection)),
            |server| format!("SERVER {}", quote_identifier(server)),
        )
    }
}

async fn publisher_of(call: &Call, args: &SubscriptionArgs) -> Result<Publisher> {
    let server = args.server.trim();
    if server.is_empty() {
        return connection_string(args);
    }
    needs_version(call, "server", "server", 19)?;
    validate_identifier("server", server)?;
    let has_a_connection = [
        &args.connection,
        &args.host,
        &args.port,
        &args.dbname,
        &args.user,
        &args.password,
        &args.sslmode,
    ]
    .into_iter()
    .any(|given| !given.trim().is_empty());
    if has_a_connection {
        return Err(Error::ArgumentInvalid {
            argument: "server".to_owned(),
            detail: "the foreign server holds the connection, and pg_user_mapping the login; send server alone".to_owned(),
        });
    }
    let address_sql = format!(
        "SELECT pg_catalog.jsonb_object_agg(o.option_name, o.option_value)::text \
         FROM pg_catalog.pg_foreign_server f, pg_catalog.pg_options_to_table(f.srvoptions) o \
         WHERE f.srvname = {} AND o.option_name IN ('host', 'port', 'dbname')",
        quote_literal(server)
    );
    let address: JsonObject = change::fetch_text(call, &address_sql, "")
        .await?
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    Ok(Publisher {
        connection: address
            .iter()
            .filter_map(|(name, value)| {
                Some(format!(
                    "{name}={}",
                    quoted_connection_value(value.as_str()?)
                ))
            })
            .collect::<Vec<_>>()
            .join(" "),
        shown: format!("the foreign server `{server}`"),
        server: Some(server.to_owned()),
    })
}

fn connection_string(args: &SubscriptionArgs) -> Result<Publisher> {
    parse_integer("port", &args.port)?;
    let fields = [
        ("host", args.host.trim()),
        ("port", args.port.trim()),
        ("dbname", args.dbname.trim()),
        ("user", args.user.trim()),
        ("password", args.password.as_str()),
        ("sslmode", args.sslmode.trim()),
    ];
    let given = args.connection.trim();
    let is_address = given.contains("://");
    let added_fields: Vec<String> = fields
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| format!("{name}={}", quoted_connection_value(value)))
        .collect();
    if is_address && !added_fields.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "connection".to_owned(),
            detail: "an address in the form postgresql:// holds everything itself; send it alone, or use host, port, dbname, user, password, and sslmode".to_owned(),
        });
    }
    if given.is_empty() && added_fields.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "host".to_owned(),
            detail:
                "name the publisher with host, port, dbname, user, and password, or with connection"
                    .to_owned(),
        });
    }
    let connection = std::iter::once(given.to_owned())
        .filter(|text| !text.is_empty())
        .chain(added_fields)
        .collect::<Vec<_>>()
        .join(" ");
    let shown = crate::secrets::text_without_secrets(&connection);
    Ok(Publisher {
        connection,
        shown,
        server: None,
    })
}

fn publication_list(args: &SubscriptionArgs) -> Result<String> {
    let mut missing = Missing::new();
    missing.need("publications", !args.publications.is_empty());
    missing.finish(args.operation.name())?;
    identifier_list("publications", &args.publications)
}

fn word_option(argument: &str, text: &str, allowed_words: &[&str]) -> Result<Option<String>> {
    let text = text.trim().to_ascii_lowercase();
    if text.is_empty() {
        return Ok(None);
    }
    if allowed_words.contains(&text.as_str()) {
        return Ok(Some(text));
    }
    Err(Error::ArgumentInvalid {
        argument: argument.to_owned(),
        detail: format!("`{text}` is not one of {}", allowed_words.join(", ")),
    })
}

fn slot_option(text: &str) -> Result<Option<String>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if text.eq_ignore_ascii_case("none") {
        return Ok(Some("NONE".to_owned()));
    }
    validate_identifier("slot_name", text)?;
    Ok(Some(quote_literal(text)))
}

fn lasting_options(call: &Call, args: &SubscriptionArgs) -> Result<Vec<(&'static str, String)>> {
    let major = call.engine().features().major();
    let mut options = Vec::new();
    if let Some(slot) = slot_option(&args.slot_name)? {
        options.push(("slot_name", slot));
    }
    for (name, toggle, first_major) in [
        ("binary", args.binary, 14),
        ("two_phase", args.two_phase, 15),
        ("disable_on_error", args.disable_on_error, 15),
        ("password_required", args.password_required, 16),
        ("run_as_owner", args.run_as_owner, 16),
        ("failover", args.failover, 17),
        ("retain_dead_tuples", args.retain_dead_tuples, 19),
    ] {
        if let Some(is_on) = toggle.as_bool() {
            needs_version(call, name, name, first_major)?;
            options.push((name, is_on.to_string()));
        }
    }
    let streams: &[&str] = if major >= 16 {
        &["off", "on", "parallel"]
    } else {
        &["off", "on"]
    };
    if args.streaming.trim().eq_ignore_ascii_case("parallel") {
        needs_version(call, "streaming", "streaming parallel", 16)?;
    }
    if let Some(mode) = word_option("streaming", &args.streaming, streams)? {
        options.push(("streaming", mode));
    }
    if let Some(mode) = word_option(
        "synchronous_commit",
        &args.synchronous_commit,
        &["off", "on", "local", "remote_write", "remote_apply"],
    )? {
        options.push(("synchronous_commit", quote_literal(&mode)));
    }
    if let Some(origin) = word_option("origin", &args.origin, &["any", "none"])? {
        needs_version(call, "origin", "origin", 16)?;
        options.push(("origin", quote_literal(&origin)));
    }
    if let Some(milliseconds) =
        parse_integer("max_retention_duration", &args.max_retention_duration)?
    {
        needs_version(call, "max_retention_duration", "max_retention_duration", 19)?;
        options.push(("max_retention_duration", milliseconds.to_string()));
    }
    let timeout = args.wal_receiver_timeout.trim();
    if !timeout.is_empty() {
        needs_version(call, "wal_receiver_timeout", "wal_receiver_timeout", 19)?;
        options.push(("wal_receiver_timeout", quote_literal(timeout)));
    }
    Ok(options)
}

fn with_clause(options: &[(&str, String)]) -> String {
    if options.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = options
        .iter()
        .map(|(name, value)| format!("{name} = {value}"))
        .collect();
    format!(" WITH ({})", parts.join(", "))
}

async fn is_true(call: &Call, condition: &str) -> bool {
    change::fetch_text(call, &format!("SELECT ({condition})::text"), "")
        .await
        .ok()
        .flatten()
        .as_deref()
        == Some("true")
}

async fn create_privilege(call: &Call) -> RequiredPrivilege {
    let role = change::connected_role(call).await;
    let quoted = quote_identifier(&role);
    if call.engine().features().major() < 16 {
        return RequiredPrivilege {
            needed: "the SUPERUSER attribute, which a subscription needs before PostgreSQL 16"
                .to_owned(),
            statement: format!("ALTER ROLE {quoted} SUPERUSER"),
        };
    }
    if !is_true(
        call,
        "pg_catalog.pg_has_role('pg_create_subscription', 'USAGE')",
    )
    .await
    {
        return super::missing_privileges::role_membership("pg_create_subscription", &role);
    }
    let database = quote_identifier(&call.settings().database.value);
    RequiredPrivilege {
        needed: format!("CREATE on the database {database}"),
        statement: format!("GRANT CREATE ON DATABASE {database} TO {quoted}"),
    }
}

async fn change_privilege(call: &Call, row: &JsonObject) -> RequiredPrivilege {
    let role = change::connected_role(call).await;
    let owner = field(row, "owner");
    if owner == role {
        let database = quote_identifier(&call.settings().database.value);
        return RequiredPrivilege {
            needed: format!("CREATE on the database {database}"),
            statement: format!(
                "GRANT CREATE ON DATABASE {database} TO {}",
                quote_identifier(&role)
            ),
        };
    }
    RequiredPrivilege {
        needed: format!("ownership of the subscription `{}`", field(row, "name")),
        statement: format!(
            "ALTER SUBSCRIPTION {} OWNER TO {}",
            quote_identifier(field(row, "name")),
            quote_identifier(&role)
        ),
    }
}

async fn database_in_this_server(call: &Call, publisher: &Publisher) -> Option<String> {
    let config: tokio_postgres::Config = publisher.connection.parse().ok()?;
    let port = config.get_ports().first().copied().unwrap_or(5432);
    let host = match config.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(host)) => host.clone(),
        #[cfg(unix)]
        Some(tokio_postgres::config::Host::Unix(path)) => path.display().to_string(),
        None => String::new(),
    };
    let sql = format!(
        "pg_catalog.current_setting('port') = '{port}' AND ({} OR {host} = coalesce(pg_catalog.host(pg_catalog.inet_server_addr()), '') OR {host} = ANY (pg_catalog.string_to_array(pg_catalog.replace(pg_catalog.current_setting('unix_socket_directories'), ' ', ''), ',')))",
        crate::local_network::is_local_name(&host)
            && matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1")
            || host.is_empty(),
        host = quote_literal(&host)
    );
    if !is_true(call, &sql).await {
        return None;
    }
    config
        .get_dbname()
        .or_else(|| config.get_user())
        .map(str::to_owned)
}

fn make_run<'a>(args: &SubscriptionArgs) -> RunOptions<'a> {
    RunOptions {
        tool: tool_specs::PG_SUBSCRIPTION.name,
        dry_run: args.dry_run,
        confirm: args.confirm,
        transaction: "",
        timeout: None,
    }
}

fn exists_probe(name: &str, is_there: bool) -> Probe {
    Probe {
        sql: format!(
            "SELECT count(*)::text FROM pg_catalog.pg_subscription WHERE subname = {} AND subdbid = (SELECT oid FROM pg_catalog.pg_database WHERE datname = pg_catalog.current_database())",
            quote_literal(name)
        ),
        expected: Some(if is_there { "1" } else { "0" }.to_owned()),
        detail: if is_there {
            format!("pg_subscription lists `{name}`")
        } else {
            format!("pg_subscription no longer lists `{name}`")
        },
    }
}

fn sync_states(row: &JsonObject) -> Vec<&Value> {
    ["tables", "sequences"]
        .iter()
        .filter_map(|name| row.get(*name).and_then(Value::as_object))
        .flat_map(serde_json::Map::values)
        .collect()
}

async fn wait_for_sync(call: &Call, name: &str) -> Option<JsonObject> {
    let mut last = None;
    for _ in 0..SYNC_CHECKS {
        last = require_subscription(call, name).await.ok();
        let is_ready = last.as_ref().is_some_and(|row| {
            let states = sync_states(row);
            !states.is_empty() && states.into_iter().all(|state| state == "ready")
        });
        if is_ready {
            break;
        }
        tokio::time::sleep(SYNC_WAIT).await;
    }
    last
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TableList {
    JustRead,
    AsItWas,
}

impl TableList {
    const fn after(operation: SubscriptionOperation) -> Self {
        match operation {
            SubscriptionOperation::Enable | SubscriptionOperation::RefreshSequences => {
                Self::AsItWas
            }
            _ => Self::JustRead,
        }
    }

    const fn empty_note(self) -> &'static str {
        match self {
            Self::JustRead => {
                "the publication holds no table yet; add tables there with pg_publication, then send refresh here"
            }
            Self::AsItWas => {
                "the subscription has no table list yet, as after a create with `connect: off` and after a dump that was restored; refresh reads the list. Send it with `copy_data: off` when the rows are here already, because a copy would bring each one a second time"
            }
        }
    }
}

fn error_count(row: &JsonObject, name: &str) -> i64 {
    row.get(name).and_then(Value::as_i64).unwrap_or(0)
}

fn trouble_notes(row: &JsonObject, is_settled: bool) -> Vec<String> {
    let name = field(row, "name");
    let is_enabled = is_on(row, "enabled");
    let has_slot = !field(row, "slot_name").is_empty();
    let is_copied = sync_states(row).into_iter().all(|state| state == "ready");
    let copy_errors = error_count(row, "sync_error_count")
        .saturating_add(error_count(row, "sync_sequence_error_count"));
    let apply_errors = error_count(row, "apply_error_count");
    let mut notes = Vec::new();
    if copy_errors > 0 && !is_copied && !is_enabled {
        notes.push(format!(
            "the first copy of `{name}` failed {copy_errors} time(s), and an enable starts it again, so remove the cause first. The PostgreSQL log of this server names it. When a table here held rows before, empty it with pg_table truncate; or take the table out of the publication, and send refresh after the enable"
        ));
    }
    if copy_errors > 0 && !is_copied && is_enabled {
        notes.push(format!(
            "the first copy of `{name}` failed {copy_errors} time(s), and PostgreSQL starts it again without end while the slot keeps WAL on the publisher. The PostgreSQL log of this server names the cause. When a table here held rows before, empty it with pg_table truncate, and the next try fills it; or take the table out of the publication and send refresh; or send disable to stop the tries"
        ));
    }
    if apply_errors > 0 && !is_enabled {
        notes.push(format!(
            "a change from the publisher failed {apply_errors} time(s) in `{name}` since its counters started, and an enable sends it again. When it still fails, the PostgreSQL log of this server names the row and the finish LSN: take away what is in its way here, or send skip with that LSN, before the enable"
        ));
    }
    if apply_errors > 0 && is_enabled {
        notes.push(format!(
            "a change from the publisher failed {apply_errors} time(s) in `{name}` since its counters started. When the number still grows, nothing new arrives: the PostgreSQL log of this server names the row and the finish LSN. Take away what is in its way here, or send skip with that LSN, or send disable"
        ));
    }
    if !is_enabled && has_slot {
        notes.push(format!(
            "`{name}` is disabled, so no change arrives, and its slot keeps WAL on the publisher until its disk is full; send enable to go on, or drop to end it"
        ));
    }
    if !has_slot {
        notes.push(format!(
            "`{name}` names no slot on the publisher, so it cannot be enabled; send alter with `slot_name` to give it one, or drop to end it"
        ));
    }
    let has_no_worker = row.get("is_worker_running") == Some(&Value::Bool(false));
    if is_settled && is_enabled && has_slot && has_no_worker {
        notes.push(format!(
            "`{name}` is enabled, and no worker runs for it now. When a second list shows the same, the PostgreSQL log of this server says why: often a wrong password, a publisher that does not answer, or no free worker under max_logical_replication_workers"
        ));
    }
    notes
}

fn sync_details(
    row: Option<JsonObject>,
    table_list: TableList,
    details: &mut JsonObject,
    notes: &mut Vec<String>,
) {
    let Some(row) = row else {
        return;
    };
    for name in [
        "tables",
        "sequences",
        "is_worker_running",
        "apply_error_count",
        "sync_error_count",
        "sync_sequence_error_count",
    ] {
        if let Some(value) = row.get(name) {
            details.insert(name.to_owned(), value.clone());
        }
    }
    let states = sync_states(&row);
    let has_copy_errors = error_count(&row, "sync_error_count") > 0;
    let is_waiting = states.iter().any(|state| *state != "ready");
    if states.is_empty() {
        notes.push(table_list.empty_note().to_owned());
    } else if is_waiting && !has_copy_errors {
        notes.push("some tables are still being copied; list shows their state".to_owned());
    }
    notes.extend(trouble_notes(&row, is_waiting));
}

fn has_no_table_list(details: &JsonObject) -> bool {
    details.contains_key("tables") && sync_states(details).is_empty()
}

fn state_call(call: &Call, name: &str) -> Option<change::TypedCall> {
    next_call(
        call,
        tool_specs::PG_SUBSCRIPTION.name,
        json!({"operation": "list", "name": name}),
        "see the sync state of each table, the worker, and the errors",
    )
}

async fn create_publisher_slot(
    call: &Call,
    args: &SubscriptionArgs,
    database: &str,
    slot: &str,
) -> std::result::Result<(), ToolFailure> {
    let mut target_call = call.clone();
    target_call.context.engine = call.context.databases.open(database).await?;
    super::replication_slot::create_logical_slot(&target_call, slot, args.two_phase, args.failover)
        .await
}

fn names_no_slot(slot: &str) -> bool {
    slot.eq_ignore_ascii_case("none")
}

fn steps_without_a_connection(slot: &str, is_publisher_here: bool) -> String {
    if names_no_slot(slot) {
        return "connect was off and no slot is named, so the subscription cannot start yet: make a logical slot on the publisher with pg_replication_slot, name it here with alter and `slot_name`, then send enable, then refresh".to_owned();
    }
    let place = if is_publisher_here {
        "in the publishing database"
    } else {
        "on the publisher, with an OwnPG server that is connected there or with SQL,"
    };
    format!(
        "connect was off, so three steps are left, in this order: make the logical slot `{slot}` {place} with the plugin pgoutput, unless it stands already; send enable here; send refresh here, with `copy_data: off` when the rows are here already"
    )
}

fn calls_without_a_connection(
    call: &Call,
    args: &SubscriptionArgs,
    slot: &str,
    publisher_database: Option<&str>,
) -> Vec<Option<change::TypedCall>> {
    if names_no_slot(slot) {
        return Vec::new();
    }
    let name = args.name.trim();
    let word = |toggle: Toggle| {
        if toggle == Toggle::On { "on" } else { "" }
    };
    vec![
        publisher_database.and_then(|database| {
            super::added_reports::call_with(
                call,
                tool_specs::PG_REPLICATION_SLOT.name,
                json!({"operation": "create", "name": slot, "two_phase": word(args.two_phase), "failover": word(args.failover), "database": database}),
                "makes the slot in the publishing database, unless it stands already",
            )
        }),
        enable_call(call, name, "starts it, once the slot stands on the publisher"),
        refresh_call(call, name, args.copy_data),
    ]
}

async fn create(call: &Call, args: &SubscriptionArgs) -> Outcome {
    let name = args.name.trim();
    let publications = publication_list(args)?;
    let publisher = publisher_of(call, args).await?;
    let mut options = Vec::new();
    for (option, toggle) in [
        ("connect", args.connect),
        ("enabled", args.enabled),
        ("create_slot", args.create_slot),
        ("copy_data", args.copy_data),
    ] {
        if let Some(is_on) = toggle.as_bool() {
            options.push((option, is_on.to_string()));
        }
    }
    let lasting = lasting_options(call, args)?;
    options.extend(lasting);
    let does_connect = args.connect.as_bool().unwrap_or(true);
    let makes_slot = does_connect && args.create_slot.as_bool().unwrap_or(true);
    let publisher_database = if makes_slot {
        database_in_this_server(call, &publisher).await
    } else {
        None
    };
    let slot = Some(args.slot_name.trim())
        .filter(|slot| !slot.is_empty())
        .unwrap_or(name)
        .to_owned();
    let mut notes = Vec::new();
    if let Some(database) = &publisher_database {
        options.retain(|(option, _)| !matches!(*option, "create_slot" | "slot_name"));
        options.push(("create_slot", "false".to_owned()));
        options.push(("slot_name", quote_literal(&slot)));
        notes.push(format!(
            "the publisher is the database `{database}` of this same server, so OwnPG makes the slot `{slot}` there first; PostgreSQL would hang otherwise"
        ));
    }
    let required_privilege = create_privilege(call).await;
    let sql = format!(
        "CREATE SUBSCRIPTION {} {} PUBLICATION {publications}{}",
        quote_identifier(name),
        publisher.clause(),
        with_clause(&options)
    );
    let made_slot = match &publisher_database {
        Some(database) if !args.dry_run => {
            create_publisher_slot(call, args, database, &slot).await?;
            Some(database.clone())
        }
        _ => None,
    };
    let statements = vec![Statement::new(sql, &["CreateSubscriptionStmt"])];
    let applied = change::apply(call, make_run(args), statements, &required_privilege).await;
    let (reply, shown) = match applied {
        Ok(done) => done,
        Err(failure) => {
            let Some(database) = made_slot else {
                return Err(failure);
            };
            return Err(drop_slot_after_failure(call, name, &slot, &database, failure).await);
        }
    };
    let mut details = JsonObject::new();
    details.insert("connection".to_owned(), json!(publisher.shown));
    let is_started = does_connect && args.enabled.as_bool().unwrap_or(true);
    if is_started && change::did_run(&reply) {
        sync_details(
            wait_for_sync(call, name).await,
            TableList::JustRead,
            &mut details,
            &mut notes,
        );
    }
    let first_steps = if does_connect {
        Vec::new()
    } else {
        let database = database_in_this_server(call, &publisher).await;
        notes.push(steps_without_a_connection(&slot, database.is_some()));
        calls_without_a_connection(call, args, &slot, database.as_deref())
    };
    let report = Report {
        operation: "create",
        changed: format!("created the subscription `{name}`"),
        check: exists_probe(name, true),
        undo: undo_with(
            next_call(
                call,
                tool_specs::PG_SUBSCRIPTION.name,
                json!({"operation": "drop", "name": name}),
                "ends the replication and drops the slot; the copied rows stay",
            ),
            "drop the subscription; the copied rows stay",
        ),
        next_calls: first_steps
            .into_iter()
            .chain([
                state_call(call, name),
                enable_call(call, name, "start it").filter(|_| does_connect && !is_started),
            ])
            .collect(),
        notes,
        details,
    };
    change::report_change(call, Ok(reply), "", shown, report).await
}

async fn drop_slot_after_failure(
    call: &Call,
    name: &str,
    slot: &str,
    database: &str,
    failure: ToolFailure,
) -> ToolFailure {
    let is_unknown = failure.error().leaves_outcome_unknown();
    let is_there = crate::engine::outside_the_call(read_subscriptions(call, name))
        .await
        .map(|rows| !rows.is_empty());
    match is_there {
        Ok(true) => failure.with_note(format!(
            "The subscription `{name}` stands, so its slot `{slot}` in `{database}` was kept."
        )),
        Err(_) if is_unknown => failure.with_note(format!(
            "Whether the subscription `{name}` stands could not be read, so its slot `{slot}` in `{database}` was kept. Look with pg_subscription list; when it is not there, pg_replication_slot drop removes the slot, which holds WAL back until then."
        )),
        Ok(false) | Err(_) => {
            let dropped = match call.context.databases.open(database).await {
                Ok(engine) => {
                    let mut target_call = call.clone();
                    target_call.context.engine = engine;
                    crate::engine::outside_the_call(super::replication_slot::try_drop_slot(
                        &target_call,
                        slot,
                    ))
                    .await
                }
                Err(error) => Err(error),
            };
            match dropped {
                Ok(()) => failure,
                Err(error) => failure.with_changes_left().with_note(format!(
                    "The slot `{slot}` that this call made in `{database}` could not be dropped ({error}), and it holds WAL back. Look with pg_replication_slot list, and remove it with drop."
                )),
            }
        }
    }
}

fn change_call(call: &Call, arguments: Value, reason: &str) -> Undo {
    undo_with(
        next_call(call, tool_specs::PG_SUBSCRIPTION.name, arguments, reason),
        reason,
    )
}

fn refresh_options(copy_data: Toggle, is_enabled: bool) -> String {
    if !is_enabled {
        return " WITH (refresh = false)".to_owned();
    }
    copy_data
        .as_bool()
        .map_or_else(String::new, |is_on| format!(" WITH (copy_data = {is_on})"))
}

fn refresh_call(call: &Call, name: &str, copy_data: Toggle) -> Option<change::TypedCall> {
    let copies = copy_data == Toggle::On;
    next_call(
        call,
        tool_specs::PG_SUBSCRIPTION.name,
        json!({"operation": "refresh", "name": name, "copy_data": if copies { "on" } else { "off" }}),
        if copies {
            "reads the table list of the publisher and copies the rows of each table that is new here"
        } else {
            "reads the table list of the publisher and copies no rows; leave copy_data out only when the tables here are still empty"
        },
    )
}

fn enable_call(call: &Call, name: &str, reason: &str) -> Option<change::TypedCall> {
    next_call(
        call,
        tool_specs::PG_SUBSCRIPTION.name,
        json!({"operation": "enable", "name": name}),
        reason,
    )
}

struct PlannedChange {
    sql: String,
    kinds: &'static [&'static str],
    changed: String,
    check: Probe,
    undo: Undo,
    notes: Vec<String>,
}

fn column_probe(name: &str, column: &str, expected: &str, detail: String) -> Probe {
    Probe {
        sql: format!(
            "SELECT ({column})::text FROM pg_catalog.pg_subscription s WHERE s.subname = {}",
            quote_literal(name)
        ),
        expected: Some(expected.to_owned()),
        detail,
    }
}

fn publications_probe(name: &str, publications: &[String]) -> Probe {
    let mut sorted = publications.to_vec();
    sorted.sort();
    column_probe(
        name,
        "(SELECT pg_catalog.string_agg(p, ',' ORDER BY p COLLATE \"C\") FROM pg_catalog.unnest(s.subpublications) AS p)",
        &sorted.join(","),
        format!(
            "pg_subscription shows the publications {}",
            sorted.join(", ")
        ),
    )
}

fn option_argument(row: &JsonObject, option: &str) -> Option<String> {
    let word = |is_on: bool| if is_on { "on" } else { "off" };
    match row.get(option)? {
        Value::Bool(is_on) => Some(word(*is_on).to_owned()),
        Value::String(text) if option == "streaming" => Some(
            match text.as_str() {
                "t" | "true" => "on",
                "p" => "parallel",
                _ => "off",
            }
            .to_owned(),
        ),
        Value::String(text) => Some(text.clone()),
        _ => None,
    }
}

const DEFAULT_OPTIONS: [(&str, &str); 10] = [
    ("binary", "off"),
    ("two_phase", "off"),
    ("disable_on_error", "off"),
    ("password_required", "on"),
    ("run_as_owner", "off"),
    ("failover", "off"),
    ("retain_dead_tuples", "off"),
    ("synchronous_commit", "off"),
    ("origin", "any"),
    ("max_retention_duration", "0"),
];

fn options_to_repeat(row: &JsonObject) -> JsonObject {
    let mut options: JsonObject = DEFAULT_OPTIONS
        .iter()
        .filter_map(|(option, default)| {
            let given = option_argument(row, option).filter(|given| given != default)?;
            Some(((*option).to_owned(), json!(given)))
        })
        .collect();
    for option in ["streaming", "wal_receiver_timeout"] {
        if let Some(given) = option_argument(row, option) {
            options.insert(option.to_owned(), json!(given));
        }
    }
    if !is_on(row, "enabled") {
        options.insert("enabled".to_owned(), json!("off"));
    }
    options
}

fn altered_options(
    call: &Call,
    args: &SubscriptionArgs,
    row: &JsonObject,
    name: &str,
) -> Result<PlannedChange> {
    let options = lasting_options(call, args)?;
    if options.is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "operation".to_owned(),
            detail: "alter needs one of slot_name, binary, streaming, synchronous_commit, two_phase, disable_on_error, password_required, run_as_owner, origin, failover, retain_dead_tuples, max_retention_duration, or wal_receiver_timeout".to_owned(),
        });
    }
    let mut undo_fields = JsonObject::new();
    undo_fields.insert("operation".to_owned(), json!("alter"));
    undo_fields.insert("name".to_owned(), json!(name));
    for (option, _) in &options {
        let old_value = option_argument(row, option).unwrap_or_else(|| "NONE".to_owned());
        undo_fields.insert((*option).to_owned(), json!(old_value));
    }
    let first = options.first().map_or("", |(option, _)| *option);
    let column = match first {
        "slot_name" => "coalesce(s.subslotname::text, 'NONE')",
        "binary" => "s.subbinary",
        "two_phase" => "s.subtwophasestate <> 'd'",
        "disable_on_error" => "s.subdisableonerr",
        "password_required" => "s.subpasswordrequired",
        "run_as_owner" => "s.subrunasowner",
        "failover" => "s.subfailover",
        "retain_dead_tuples" => "s.subretaindeadtuples",
        "max_retention_duration" => "s.submaxretention",
        "wal_receiver_timeout" => "s.subwalrcvtimeout",
        "synchronous_commit" => "s.subsynccommit",
        "origin" => "s.suborigin",
        _ => {
            "CASE s.substream::text WHEN 't' THEN 'on' WHEN 'true' THEN 'on' WHEN 'p' THEN 'parallel' ELSE 'off' END"
        }
    };
    let expected = options
        .first()
        .map(|(_, value)| value.trim_matches('\'').to_owned())
        .unwrap_or_default();
    let shown_options: Vec<String> = options
        .iter()
        .map(|(option, value)| format!("{option} = {value}"))
        .collect();
    Ok(PlannedChange {
        sql: format!(
            "ALTER SUBSCRIPTION {} SET ({})",
            quote_identifier(name),
            shown_options.join(", ")
        ),
        kinds: &["AlterSubscriptionStmt"],
        changed: format!(
            "set {} on the subscription `{name}`",
            shown_options.join(", ")
        ),
        check: column_probe(
            name,
            column,
            &expected,
            format!("pg_subscription shows the new value of {first}"),
        ),
        undo: change_call(
            call,
            Value::Object(undo_fields),
            "sets the old values again",
        ),
        notes: Vec::new(),
    })
}

async fn plan(call: &Call, args: &SubscriptionArgs, row: &JsonObject) -> Result<PlannedChange> {
    use SubscriptionOperation as Operation;
    let name = args.name.trim();
    let quoted = quote_identifier(name);
    let old_publications = text_list(row, "publications");
    let alter_kinds: &[&str] = &["AlterSubscriptionStmt"];
    Ok(match args.operation {
        Operation::Enable | Operation::Disable => {
            let is_enabling = args.operation == Operation::Enable;
            let was_enabled = is_on(row, "enabled");
            PlannedChange {
                sql: format!(
                    "ALTER SUBSCRIPTION {quoted} {}",
                    if is_enabling { "ENABLE" } else { "DISABLE" }
                ),
                kinds: alter_kinds,
                changed: if was_enabled == is_enabling {
                    format!(
                        "the subscription `{name}` was {} already, so nothing changed",
                        if is_enabling { "enabled" } else { "disabled" }
                    )
                } else if is_enabling {
                    format!("enabled the subscription `{name}`")
                } else {
                    format!(
                        "disabled the subscription `{name}`; its slot keeps the changes on the publisher until it is enabled"
                    )
                },
                check: column_probe(
                    name,
                    "s.subenabled",
                    if is_enabling { "true" } else { "false" },
                    "pg_subscription shows the new state".to_owned(),
                ),
                undo: if was_enabled == is_enabling {
                    no_undo("nothing changed, so there is nothing to undo")
                } else {
                    change_call(
                        call,
                        json!({"operation": if is_enabling { "disable" } else { "enable" }, "name": name}),
                        "sets the old state again",
                    )
                },
                notes: Vec::new(),
            }
        }
        Operation::Refresh => PlannedChange {
            sql: format!(
                "ALTER SUBSCRIPTION {quoted} REFRESH PUBLICATION{}",
                refresh_options(args.copy_data, true)
            ),
            kinds: alter_kinds,
            changed: format!("read the table list of the publisher again for `{name}`"),
            check: exists_probe(name, true),
            undo: no_undo(
                "a refresh follows the publication; to stop a table, take it out of the publication and refresh again",
            ),
            notes: Vec::new(),
        },
        Operation::RefreshSequences => {
            needs_version(call, "operation", "refresh_sequences", 19)?;
            PlannedChange {
                sql: format!("ALTER SUBSCRIPTION {quoted} REFRESH SEQUENCES"),
                kinds: alter_kinds,
                changed: format!("asked the publisher of `{name}` for its sequence values again"),
                check: exists_probe(name, true),
                undo: no_undo("the old sequence values are gone; pg_sequence sets one by hand"),
                notes: Vec::new(),
            }
        }
        Operation::SetPublications | Operation::AddPublications | Operation::DropPublications => {
            let publication_sql = publication_list(args)?;
            let (word, new) = match args.operation {
                Operation::SetPublications => ("SET", args.publications.clone()),
                Operation::AddPublications => (
                    "ADD",
                    old_publications
                        .iter()
                        .chain(&args.publications)
                        .cloned()
                        .collect(),
                ),
                _ => (
                    "DROP",
                    old_publications
                        .iter()
                        .filter(|publication| !args.publications.contains(publication))
                        .cloned()
                        .collect(),
                ),
            };
            PlannedChange {
                sql: format!(
                    "ALTER SUBSCRIPTION {quoted} {word} PUBLICATION {publication_sql}{}",
                    refresh_options(args.copy_data, is_on(row, "enabled"))
                ),
                kinds: alter_kinds,
                changed: format!("the subscription `{name}` now follows {}", new.join(", ")),
                check: publications_probe(name, &new),
                undo: change_call(
                    call,
                    json!({"operation": "set_publications", "name": name, "publications": old_publications, "copy_data": "off"}),
                    "follows the old publications again and copies no rows; what changed on the publisher in between is missing here",
                ),
                notes: if is_on(row, "enabled") {
                    Vec::new()
                } else {
                    vec![format!(
                        "the subscription `{name}` is disabled, so PostgreSQL stored the names and read no table list; send enable, then refresh"
                    )]
                },
            }
        }
        Operation::SetConnection => {
            let publisher = publisher_of(call, args).await?;
            let old_server = field(row, "server");
            let old_connection = connection_of(call, name).await;
            let is_open = old_connection
                .as_ref()
                .is_some_and(|text| crate::secrets::secrets_in(text).is_empty());
            PlannedChange {
                sql: format!("ALTER SUBSCRIPTION {quoted} {}", publisher.clause()),
                kinds: alter_kinds,
                changed: format!(
                    "the subscription `{name}` now connects with {}",
                    publisher.shown
                ),
                check: exists_probe(name, true),
                undo: if !old_server.is_empty() {
                    change_call(
                        call,
                        json!({"operation": "set_connection", "name": name, "server": old_server}),
                        "connects through the old foreign server again",
                    )
                } else if is_open {
                    change_call(
                        call,
                        json!({"operation": "set_connection", "name": name, "connection": old_connection}),
                        "sets the old connection again",
                    )
                } else {
                    no_undo(
                        "set the old connection again; it is not repeated here, because it holds a password or this role cannot read it",
                    )
                },
                notes: Vec::new(),
            }
        }
        Operation::Skip => {
            needs_version(call, "operation", "skip", 15)?;
            let lsn = args.lsn.trim();
            let is_none = lsn.eq_ignore_ascii_case("none");
            let is_position = lsn.split_once('/').is_some_and(|(high, low)| {
                [high, low].iter().all(|part| {
                    !part.is_empty() && part.chars().all(|digit| digit.is_ascii_hexdigit())
                })
            });
            if !is_none && !is_position {
                return Err(Error::ArgumentInvalid {
                    argument: "lsn".to_owned(),
                    detail: "skip needs the finish LSN of the failed transaction, such as 0/14C0378, from the log of this server, or NONE".to_owned(),
                });
            }
            PlannedChange {
                sql: format!(
                    "ALTER SUBSCRIPTION {quoted} SKIP (lsn = {})",
                    if is_none { "NONE".to_owned() } else { quote_literal(lsn) }
                ),
                kinds: alter_kinds,
                changed: if is_none {
                    format!("the subscription `{name}` skips no transaction any more")
                } else {
                    format!("the subscription `{name}` skips the transaction that ends at {lsn}")
                },
                check: exists_probe(name, true),
                undo: change_call(
                    call,
                    json!({"operation": "skip", "name": name, "lsn": "NONE"}),
                    "takes the skip back while the worker has not used it; a skipped change does not come back",
                ),
                notes: vec!["the skipped transaction is missing here from then on; compare the rows with the publisher".to_owned()],
            }
        }
        Operation::Rename => {
            validate_identifier("new_name", args.new_name.trim())?;
            let new_name = args.new_name.trim();
            PlannedChange {
                sql: format!(
                    "ALTER SUBSCRIPTION {quoted} RENAME TO {}",
                    quote_identifier(new_name)
                ),
                kinds: &["RenameStmt"],
                changed: format!("renamed the subscription `{name}` to `{new_name}`"),
                check: exists_probe(new_name, true),
                undo: change_call(
                    call,
                    json!({"operation": "rename", "name": new_name, "new_name": name}),
                    "gives the old name back",
                ),
                notes: vec![format!(
                    "the slot on the publisher keeps its name `{}`",
                    field(row, "slot_name")
                )],
            }
        }
        Operation::SetOwner => {
            validate_identifier("owner", args.owner.trim())?;
            let owner = args.owner.trim();
            PlannedChange {
                sql: format!(
                    "ALTER SUBSCRIPTION {quoted} OWNER TO {}",
                    quote_identifier(owner)
                ),
                kinds: &["AlterOwnerStmt"],
                changed: format!("gave the subscription `{name}` to `{owner}`"),
                check: column_probe(
                    name,
                    "pg_catalog.pg_get_userbyid(s.subowner)",
                    owner,
                    "pg_subscription shows the new owner".to_owned(),
                ),
                undo: change_call(
                    call,
                    json!({"operation": "set_owner", "name": name, "owner": field(row, "owner")}),
                    "gives it back to the old owner",
                ),
                notes: Vec::new(),
            }
        }
        Operation::Alter | Operation::List | Operation::Create | Operation::Drop => {
            altered_options(call, args, row, name)?
        }
    })
}

fn refuse_a_refresh_while_disabled(
    call: &Call,
    args: &SubscriptionArgs,
    is_enabled: bool,
) -> std::result::Result<(), ToolFailure> {
    let is_refresh = matches!(
        args.operation,
        SubscriptionOperation::Refresh | SubscriptionOperation::RefreshSequences
    );
    if is_enabled || !is_refresh {
        return Ok(());
    }
    let name = args.name.trim();
    let calls = change::as_values([
        enable_call(call, name, "starts the subscription"),
        next_call(
            call,
            tool_specs::PG_SUBSCRIPTION.name,
            Value::Object(call.arguments.clone()),
            "the same call, once the subscription is enabled",
        ),
    ]);
    Err(ToolFailure::from(Error::ArgumentInvalid {
        argument: "operation".to_owned(),
        detail: format!(
            "PostgreSQL refreshes only an enabled subscription, and `{name}` is disabled; send enable first, then the same call"
        ),
    })
    .with_next_calls(calls))
}

async fn alter(call: &Call, args: &SubscriptionArgs) -> Outcome {
    let name = args.name.trim();
    let row = require_subscription(call, name).await?;
    let is_enabled = is_on(&row, "enabled");
    refuse_a_refresh_while_disabled(call, args, is_enabled)?;
    let required_privilege = change_privilege(call, &row).await;
    let planned = plan(call, args, &row).await?;
    let statements = vec![Statement::new(planned.sql, planned.kinds)];
    let (reply, shown) =
        change::apply(call, make_run(args), statements, &required_privilege).await?;
    let mut notes = planned.notes;
    let mut details = JsonObject::new();
    let follows_tables = matches!(
        args.operation,
        SubscriptionOperation::Refresh
            | SubscriptionOperation::RefreshSequences
            | SubscriptionOperation::Enable
            | SubscriptionOperation::SetPublications
            | SubscriptionOperation::AddPublications
    );
    let changes_publications = matches!(
        args.operation,
        SubscriptionOperation::SetPublications
            | SubscriptionOperation::AddPublications
            | SubscriptionOperation::DropPublications
    );
    let waits_for_enable = changes_publications && !is_enabled;
    if follows_tables && !waits_for_enable && !args.dry_run {
        sync_details(
            wait_for_sync(call, name).await,
            TableList::after(args.operation),
            &mut details,
            &mut notes,
        );
    }
    let mut next_calls = Vec::new();
    if waits_for_enable {
        next_calls.push(enable_call(
            call,
            name,
            "starts it again; PostgreSQL reads a table list only for an enabled subscription",
        ));
        next_calls.push(refresh_call(call, name, args.copy_data));
    } else if TableList::after(args.operation) == TableList::AsItWas && has_no_table_list(&details)
    {
        next_calls.push(refresh_call(call, name, Toggle::Off));
    }
    let name = if args.operation == SubscriptionOperation::Rename {
        args.new_name.trim()
    } else {
        name
    };
    next_calls.push(state_call(call, name));
    let report = Report {
        operation: args.operation.name(),
        changed: planned.changed,
        check: planned.check,
        undo: planned.undo,
        next_calls,
        notes,
        details,
    };
    change::report_change(call, Ok(reply), "", shown, report).await
}

fn recreate_fields(name: &str, row: &JsonObject, does_slot_stay: bool) -> JsonObject {
    let mut fields = options_to_repeat(row);
    let slot = field(row, "slot_name");
    fields.insert("operation".to_owned(), json!("create"));
    fields.insert("name".to_owned(), json!(name));
    fields.insert(
        "publications".to_owned(),
        json!(text_list(row, "publications")),
    );
    fields.insert("copy_data".to_owned(), json!("off"));
    let server = field(row, "server");
    if server.is_empty() {
        fields.insert("connection".to_owned(), json!(field(row, "connection")));
    } else {
        fields.insert("server".to_owned(), json!(server));
    }
    if slot.is_empty() {
        fields.insert("slot_name".to_owned(), json!("NONE"));
        fields.insert("enabled".to_owned(), json!("off"));
    } else if does_slot_stay || slot != name {
        fields.insert("slot_name".to_owned(), json!(slot));
    }
    if slot.is_empty() || does_slot_stay {
        fields.insert("create_slot".to_owned(), json!("off"));
    }
    fields
}

fn undo_for_drop(call: &Call, name: &str, row: &JsonObject, does_slot_stay: bool) -> Undo {
    let mut again = recreate_fields(name, row, does_slot_stay);
    let connection = field(row, "connection").to_owned();
    if connection.is_empty() && field(row, "server").is_empty() {
        again.remove("connection");
        return no_undo(format!(
            "this role cannot read the connection of a subscription, so no call can be offered; pg_subscription create with the connection and these arguments makes it again: {}",
            Value::Object(again)
        ));
    }
    undo_with(
        next_call(
            call,
            tool_specs::PG_SUBSCRIPTION.name,
            Value::Object(again),
            if connection.contains(crate::secrets::HIDDEN) {
                "makes it again with the same options; put the password in, because it is left out here"
            } else {
                "makes it again with the same options"
            },
        ),
        if does_slot_stay {
            "create it again on the slot that still stands on the publisher; it goes on where it stopped, as long as nobody drops that slot"
        } else {
            "create it again with its connection; rows that changed on the publisher in between are missing, so copy the tables again when they did"
        },
    )
}

fn is_publisher_out_of_reach(state: &str, message: &str) -> bool {
    match state {
        "XX000" => true,
        "57014" => !message.contains("user request"),
        other => other.starts_with("08"),
    }
}

async fn drop_subscription(call: &Call, args: &SubscriptionArgs) -> Outcome {
    let name = args.name.trim();
    let quoted = quote_identifier(name);
    let row = match require_subscription(call, name).await {
        Ok(row) => Some(row),
        Err(_) if args.if_exists => None,
        Err(error) => return Err(error.into()),
    };
    let slot = row
        .as_ref()
        .map(|row| field(row, "slot_name").to_owned())
        .unwrap_or_default();
    let required_privilege = match &row {
        Some(row) => change_privilege(call, row).await,
        None => create_privilege(call).await,
    };
    let drop_sql = format!(
        "DROP SUBSCRIPTION{} {quoted}",
        if_exists_clause(args.if_exists)
    );
    let undo = match &row {
        Some(row) => undo_for_drop(call, name, row, args.keep_slot && !slot.is_empty()),
        None => no_undo("nothing changed, so there is nothing to undo"),
    };
    let mut notes = Vec::new();
    let mut statements = Vec::new();
    let has_slot = row.is_some() && !slot.is_empty();
    if args.keep_slot && has_slot {
        notes.push(format!(
            "the slot `{slot}` may still stand on the publisher and hold its WAL; drop it there with pg_replication_slot"
        ));
        statements.extend([
            Statement::new(
                format!("ALTER SUBSCRIPTION {quoted} DISABLE"),
                &["AlterSubscriptionStmt"],
            )
            .with_destructive_reason(
                "keep_slot leaves the slot on the publisher behind and drops the subscription",
            ),
            Statement::new(
                format!("ALTER SUBSCRIPTION {quoted} SET (slot_name = NONE)"),
                &["AlterSubscriptionStmt"],
            ),
            Statement::new(drop_sql.clone(), &["DropSubscriptionStmt"]).within_a_transaction(),
        ]);
    } else {
        statements.push(Statement::new(drop_sql, &["DropSubscriptionStmt"]));
    }
    let report = Report {
        operation: "drop",
        changed: if row.is_some() {
            format!("dropped the subscription `{name}`; its tables and rows stay")
        } else {
            format!("the database had no subscription `{name}`, so nothing changed")
        },
        check: exists_probe(name, false),
        undo,
        next_calls: vec![state_call(call, "")],
        notes,
        details: JsonObject::new(),
    };
    match change::run(
        call,
        make_run(args),
        statements,
        &required_privilege,
        report,
    )
    .await
    {
        Err(failure)
            if !args.keep_slot
                && has_slot
                && failure.sqlstate().is_some_and(|state| {
                    is_publisher_out_of_reach(&state, &failure.error().to_string())
                }) =>
        {
            let forced = next_call(
                call,
                tool_specs::PG_SUBSCRIPTION.name,
                json!({"operation": "drop", "name": name, "keep_slot": true}),
                "drops it without the publisher; the slot there stays and has to be dropped on that server",
            );
            Err(failure.with_next_calls(
                forced
                    .and_then(|typed| serde_json::to_value(typed).ok())
                    .into_iter()
                    .collect(),
            ))
        }
        done => done,
    }
}

pub fn subscription(call: Call, args: SubscriptionArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        if args.operation == SubscriptionOperation::List {
            let rows = read_subscriptions(&call, args.name.trim()).await?;
            let notes = rows
                .iter()
                .flat_map(|row| trouble_notes(row, true))
                .collect();
            return list_answer("subscriptions", rows, notes);
        }
        let mut missing = Missing::new();
        missing.need("name", !args.name.trim().is_empty());
        missing.finish(args.operation.name())?;
        validate_identifier("name", args.name.trim())?;
        match args.operation {
            SubscriptionOperation::Create => create(&call, &args).await,
            SubscriptionOperation::Drop => drop_subscription(&call, &args).await,
            _ => alter(&call, &args).await,
        }
    })
}

pub fn routes() -> Result<Vec<Route>> {
    Ok(vec![route::<SubscriptionArgs, ListOrChange, _>(
        &tool_specs::PG_SUBSCRIPTION,
        DESCRIPTION,
        subscription,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(fields: Value) -> SubscriptionArgs {
        serde_json::from_value(fields).unwrap()
    }

    #[test]
    fn a_connection_is_built_from_its_fields_and_shown_without_the_password() {
        let given = args(json!({
            "operation": "create", "name": "s", "host": "db", "port": "5433", "dbname": "shop",
            "user": "ann", "password": "it's \\ hard"
        }));
        let publisher = connection_string(&given).unwrap();
        assert_eq!(
            publisher.connection,
            "host='db' port='5433' dbname='shop' user='ann' password='it\\'s \\\\ hard'"
        );
        let config: tokio_postgres::Config = publisher.connection.parse().unwrap();
        assert_eq!(config.get_password(), Some("it's \\ hard".as_bytes()));
        assert!(!publisher.shown.contains("hard"), "{}", publisher.shown);
        let mixed = args(json!({
            "operation": "create", "name": "s", "connection": "postgresql://a:b@c/d", "host": "x"
        }));
        assert!(connection_string(&mixed).is_err());
        assert!(connection_string(&args(json!({"operation": "create", "name": "s"}))).is_err());
    }

    fn row_of(fields: Value) -> JsonObject {
        fields.as_object().cloned().unwrap()
    }

    #[test]
    fn a_disabled_subscription_changes_its_publications_without_a_refresh() {
        assert_eq!(refresh_options(Toggle::Unset, true), "");
        assert_eq!(
            refresh_options(Toggle::Off, true),
            " WITH (copy_data = false)"
        );
        for copy_data in [Toggle::Unset, Toggle::On, Toggle::Off] {
            assert_eq!(refresh_options(copy_data, false), " WITH (refresh = false)");
        }
    }

    #[test]
    fn a_missing_table_list_is_not_taken_for_an_empty_publication() {
        use SubscriptionOperation as Operation;
        assert_eq!(TableList::after(Operation::Enable), TableList::AsItWas);
        assert_eq!(TableList::after(Operation::Refresh), TableList::JustRead);
        assert!(TableList::AsItWas.empty_note().contains("copy_data: off"));
        let row = row_of(json!({"name": "s", "enabled": true, "slot_name": "s", "tables": {}}));
        let (mut details, mut notes) = (JsonObject::new(), Vec::new());
        sync_details(Some(row), TableList::AsItWas, &mut details, &mut notes);
        assert!(has_no_table_list(&details), "{details:?}");
        assert_eq!(notes, [TableList::AsItWas.empty_note()]);
    }

    #[test]
    fn each_state_of_a_subscription_that_stands_still_names_a_way_on() {
        for is_enabled in [false, true] {
            for slot in ["", "s"] {
                for has_worker in [false, true] {
                    for errors in [0, 3] {
                        for state in ["copying", "ready"] {
                            let row = row_of(json!({
                                "name": "s", "enabled": is_enabled, "slot_name": slot,
                                "is_worker_running": has_worker, "sync_error_count": errors,
                                "apply_error_count": errors, "tables": {"t": state}
                            }));
                            let notes = trouble_notes(&row, true).join(" ");
                            let works = is_enabled && !slot.is_empty() && has_worker && errors == 0;
                            assert_eq!(notes.is_empty(), works, "{row:?}: {notes}");
                            let is_failing_copy = errors > 0 && state == "copying";
                            assert_eq!(
                                notes.contains("the first copy"),
                                is_failing_copy,
                                "{row:?}: {notes}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_dropped_subscription_is_made_again_with_every_option_it_had() {
        let row = row_of(json!({
            "name": "s", "enabled": false, "publications": ["p"], "slot_name": "kept", "binary": true,
            "streaming": "p", "two_phase": true, "disable_on_error": true, "password_required": true,
            "run_as_owner": true, "origin": "none", "failover": true, "synchronous_commit": "off",
            "connection": "host=db password=***"
        }));
        let again = recreate_fields("s", &row, false);
        assert_eq!(
            Value::Object(again.clone()),
            json!({
                "operation": "create", "name": "s", "publications": ["p"], "copy_data": "off",
                "connection": "host=db password=***", "slot_name": "kept", "enabled": "off",
                "binary": "on", "streaming": "parallel", "two_phase": "on", "disable_on_error": "on",
                "run_as_owner": "on", "origin": "none", "failover": "on"
            })
        );
        args(Value::Object(again));
        let without_a_slot = row_of(json!({"name": "s", "enabled": false, "publications": ["p"]}));
        let again = recreate_fields("s", &without_a_slot, false);
        assert_eq!(again["slot_name"], "NONE");
        assert_eq!(again["create_slot"], "off");
        let on_the_slot = recreate_fields("s", &row, true);
        assert_eq!(on_the_slot["create_slot"], "off");
    }

    #[test]
    fn a_silent_publisher_counts_as_out_of_reach_and_a_cancel_does_not() {
        for (state, message, is_out) in [
            ("08006", "could not connect to the publisher", true),
            ("XX000", "could not connect", true),
            (
                "57014",
                "canceling statement due to statement timeout",
                true,
            ),
            ("57014", "canceling statement due to user request", false),
            ("42501", "must be owner", false),
        ] {
            assert_eq!(
                is_publisher_out_of_reach(state, message),
                is_out,
                "{message}"
            );
        }
    }

    #[test]
    fn a_create_without_a_connection_names_the_slot_first() {
        let steps = steps_without_a_connection("s", false);
        assert!(steps.find("slot `s`") < steps.find("send enable"));
        assert!(steps.find("send enable") < steps.find("send refresh"));
        assert!(steps_without_a_connection("none", true).contains("`slot_name`"));
    }

    #[test]
    fn the_list_asks_only_for_the_columns_a_version_has() {
        let sql_for_14 = list_sql(14);
        for missing in ["subtwophasestate", "suborigin", "subfailover"] {
            assert!(!sql_for_14.contains(missing), "{missing}");
        }
        assert!(list_sql(16).contains("suborigin") && !list_sql(16).contains("subfailover"));
        assert!(list_sql(17).contains("subfailover"));
        assert!(!list_sql(18).contains("subconninfo"));
        assert!(!list_sql(18).contains("subserver") && list_sql(19).contains("subserver"));
        assert!(!list_sql(19).contains("e.sync_error_count"));
        for major in crate::engine::SUPPORTED_MAJORS {
            let sql = list_sql(major).replace("$1", "''");
            assert_eq!(
                crate::classify::classify(&sql).unwrap().kind,
                "SelectStmt",
                "{major}"
            );
        }
    }

    #[test]
    fn every_trouble_of_a_subscription_names_the_step_that_fits_its_state() {
        let copy_errors = [
            None,
            Some("sync_error_count"),
            Some("sync_sequence_error_count"),
        ];
        for (is_enabled, has_slot) in [(false, false), (false, true), (true, false), (true, true)] {
            for is_worker_running in [None, Some(false), Some(true)] {
                for copy_error in copy_errors {
                    for apply_errors in [0, 2] {
                        for table_state in [None, Some("copying"), Some("ready")] {
                            for is_settled in [false, true] {
                                let tables: JsonObject = table_state
                                    .map(|state| ("t".to_owned(), json!(state)))
                                    .into_iter()
                                    .collect();
                                let mut row = row_of(json!({
                                    "name": "s",
                                    "enabled": is_enabled,
                                    "slot_name": if has_slot { "s" } else { "" },
                                    "apply_error_count": apply_errors,
                                    "tables": tables,
                                }));
                                row.extend(copy_error.map(|name| (name.to_owned(), json!(3))));
                                row.extend(is_worker_running.map(|is_running| {
                                    ("is_worker_running".to_owned(), json!(is_running))
                                }));
                                let is_copy_failing =
                                    copy_error.is_some() && table_state == Some("copying");
                                let is_without_a_worker = is_settled
                                    && is_enabled
                                    && has_slot
                                    && is_worker_running == Some(false);
                                let steps: Vec<&str> = [
                                    (is_copy_failing && is_enabled)
                                        .then_some("or send disable to stop the tries"),
                                    (is_copy_failing && !is_enabled)
                                        .then_some("send refresh after the enable"),
                                    (apply_errors > 0 && is_enabled)
                                        .then_some("send skip with that LSN, or send disable"),
                                    (apply_errors > 0 && !is_enabled)
                                        .then_some("send skip with that LSN, before the enable"),
                                    (!is_enabled && has_slot)
                                        .then_some("send enable to go on, or drop to end it"),
                                    (!has_slot).then_some("send alter with `slot_name`"),
                                    is_without_a_worker
                                        .then_some("the PostgreSQL log of this server says why"),
                                ]
                                .into_iter()
                                .flatten()
                                .collect();
                                let notes = trouble_notes(&row, is_settled);
                                assert_eq!(notes.len(), steps.len(), "{row:?}: {notes:?}");
                                for (note, step) in notes.iter().zip(steps) {
                                    assert!(note.contains(step), "{row:?}: {note}");
                                    assert!(is_enabled || !note.contains("send disable"), "{note}");
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
