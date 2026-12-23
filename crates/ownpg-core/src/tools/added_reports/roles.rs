use super::super::change::known_check;
use super::super::roles::{
    GrantArgs, GrantOperation, GrantTarget, PolicyArgs, PolicyOperation, PrivilegesArgs, RoleArgs,
    RoleOperation,
};
use super::*;
use crate::tools::catalog::read_column;

const ROLE: &str = tool_specs::PG_ROLE.name;
const GRANT: &str = tool_specs::PG_GRANT.name;
const POLICY: &str = tool_specs::PG_POLICY.name;
const PRIVILEGES: &str = tool_specs::PG_PRIVILEGES.name;

const ROLE_STATE_SQL: &str = "SELECT pg_catalog.jsonb_build_object('can_login', r.rolcanlogin, 'superuser', r.rolsuper, 'create_db', r.rolcreatedb, 'create_role', r.rolcreaterole, \
     'inherit', r.rolinherit, 'replication', r.rolreplication, 'bypass_rls', r.rolbypassrls, 'connection_limit', r.rolconnlimit::text, 'valid_until', coalesce(r.rolvaliduntil::text, 'infinity'), \
     'member_of', (SELECT pg_catalog.jsonb_agg(g.rolname ORDER BY g.rolname) FROM pg_catalog.pg_auth_members m JOIN pg_catalog.pg_roles g ON g.oid = m.roleid WHERE m.member = r.oid), \
     'membership', (SELECT pg_catalog.jsonb_object_agg(g.rolname, pg_catalog.jsonb_build_object('admin_option', m.admin_option, 'inherit_option', pg_catalog.to_jsonb(m)->'inherit_option', 'set_option', pg_catalog.to_jsonb(m)->'set_option')) FROM pg_catalog.pg_auth_members m JOIN pg_catalog.pg_roles g ON g.oid = m.roleid WHERE m.member = r.oid), \
     'settings', (SELECT pg_catalog.to_jsonb(s.setconfig) FROM pg_catalog.pg_db_role_setting s WHERE s.setrole = r.oid AND s.setdatabase = 0))::text \
     FROM pg_catalog.pg_roles r WHERE r.rolname = ";

const TOGGLES: [&str; 7] = [
    "can_login",
    "superuser",
    "create_db",
    "create_role",
    "inherit",
    "replication",
    "bypass_rls",
];

pub(crate) async fn role_before(call: &Call, args: &RoleArgs) -> JsonObject {
    read_state(
        call,
        &format!("{ROLE_STATE_SQL}{}", quote_literal(&args.name)),
        &args.transaction,
        args.dry_run,
    )
    .await
}

fn membership_undo_fields(
    args: &RoleArgs,
    before: &JsonObject,
    group: &str,
) -> (&'static str, serde_json::Value) {
    let old_membership = before
        .get("membership")
        .and_then(|fields_map| fields_map.get(group));
    let was_set = |option: &str| {
        old_membership
            .and_then(|fields_map| fields_map.get(option))
            .and_then(serde_json::Value::as_bool)
    };
    let had_admin_option = was_set("admin_option") == Some(true);
    if args.operation == RoleOperation::GrantMembership {
        let is_option_only = old_membership.is_some() && args.admin_option && !had_admin_option;
        return (
            if is_option_only {
                "takes the admin option back"
            } else {
                "takes the membership back"
            },
            json!({"operation": "revoke_membership", "group_role": group, "admin_option": is_option_only}),
        );
    }
    let mut undo_fields = json!({"operation": "grant_membership", "group_role": group, "admin_option": had_admin_option || args.admin_option});
    for (option, default) in [("inherit_option", None), ("set_option", Some(true))] {
        if let (Some(value), Some(fields)) = (was_set(option), undo_fields.as_object_mut())
            && Some(value) != default
        {
            fields.insert(option.to_owned(), json!(on_or_off(value)));
        }
    }
    ("gives the membership back", undo_fields)
}

fn on_or_off(is_set: bool) -> &'static str {
    if is_set { "on" } else { "off" }
}

fn role_attributes(role_state: &JsonObject, is_wanted: impl Fn(&str) -> bool) -> JsonObject {
    let mut fields = JsonObject::new();
    for name in TOGGLES {
        if is_wanted(name) {
            fields.insert(name.to_owned(), json!(on_or_off(is_on(role_state, name))));
        }
    }
    for name in ["connection_limit", "valid_until"] {
        if is_wanted(name) {
            fields.insert(name.to_owned(), json!(field(role_state, name)));
        }
    }
    fields
}

pub(super) fn role_recreate_fields(name: &str, role_state: &JsonObject) -> Value {
    let mut fields = role_attributes(role_state, |attribute| match attribute {
        "inherit" => !is_on(role_state, "inherit"),
        "connection_limit" => field(role_state, "connection_limit") != "-1",
        "valid_until" => field(role_state, "valid_until") != "infinity",
        toggle => is_on(role_state, toggle),
    });
    fields.insert("operation".to_owned(), json!("create"));
    fields.insert("name".to_owned(), json!(name));
    fields.insert(
        "in_roles".to_owned(),
        json!(text_list(role_state, "member_of")),
    );
    Value::Object(fields)
}

pub(crate) fn role(call: &Call, args: &RoleArgs, before: &JsonObject) -> AddedReport {
    let name = args.name.as_str();
    let tool_call = |fields: Value, reason: &str| {
        let mut fields = fields;
        if let Some(fields_map) = fields.as_object_mut() {
            fields_map
                .entry("name".to_owned())
                .or_insert_with(|| json!(name));
        }
        call_with(call, ROLE, fields, reason)
    };
    let holds = |condition: &str| {
        probe(
            format!(
                "SELECT (EXISTS (SELECT 1 FROM pg_catalog.pg_roles r WHERE r.rolname = {} AND {condition}))::text",
                quote_literal(name)
            ),
            Some("true"),
            "pg_roles shows the new state",
        )
    };
    let gone = |name: &str| {
        probe(
            format!(
                "SELECT (EXISTS (SELECT 1 FROM pg_catalog.pg_roles r WHERE r.rolname = {}))::text",
                quote_literal(name)
            ),
            Some("false"),
            "pg_roles no longer lists it",
        )
    };
    match args.operation {
        RoleOperation::Create => {
            let added_report = AddedReport::new(
                format!("made the role `{name}`"),
                holds("true"),
                drop_undo(
                    call,
                    ROLE,
                    json!({"operation": "drop", "name": name}),
                    "role",
                ),
            )
            .next(call_with(
                call,
                PRIVILEGES,
                json!({"operation": "apply_template", "name": name, "template": "read_only"}),
                "a new role may do nothing yet; a template gives it the rights of a usual job",
            ));
            if args.password.is_empty() && args.can_login.as_bool() == Some(true) {
                added_report
                    .note("it has no password, so only peer, trust, or a certificate lets it in")
            } else {
                added_report
            }
        }
        RoleOperation::Alter => {
            let sent = |attribute: &str| match attribute {
                "can_login" => args.can_login.as_bool().is_some(),
                "superuser" => args.superuser.as_bool().is_some(),
                "create_db" => args.create_db.as_bool().is_some(),
                "create_role" => args.create_role.as_bool().is_some(),
                "inherit" => args.inherit.as_bool().is_some(),
                "replication" => args.replication.as_bool().is_some(),
                "bypass_rls" => args.bypass_rls.as_bool().is_some(),
                "connection_limit" => !args.connection_limit.trim().is_empty(),
                _ => !args.valid_until.trim().is_empty(),
            };
            let mut fields = role_attributes(before, sent);
            let has_attributes = !fields.is_empty();
            let conditions: Vec<String> = [
                (args.can_login, "rolcanlogin"),
                (args.superuser, "rolsuper"),
                (args.create_db, "rolcreatedb"),
                (args.create_role, "rolcreaterole"),
                (args.inherit, "rolinherit"),
                (args.replication, "rolreplication"),
                (args.bypass_rls, "rolbypassrls"),
            ]
            .into_iter()
            .filter_map(|(toggle, column)| {
                toggle
                    .as_bool()
                    .map(|is_set| format!("r.{column} = {is_set}"))
            })
            .chain(std::iter::once("true".to_owned()))
            .collect();
            fields.insert("operation".to_owned(), json!("alter"));
            let has_password = !args.password.is_empty() || args.clear_password;
            AddedReport::new(
                format!("changed the role `{name}`"),
                holds(&conditions.join(" AND ")),
                undo_with(
                    tool_call(Value::Object(fields), "sets the old attributes")
                        .filter(|_| has_attributes),
                    if has_password {
                        "the old password cannot be read, so it does not come back; the attributes do"
                    } else {
                        "set the old attributes again"
                    },
                ),
            )
        }
        RoleOperation::Rename => renamed_report(
            call,
            ROLE,
            "role",
            name,
            &args.new_name,
            json!({"operation": "rename", "name": args.new_name, "new_name": name}),
            gone(name),
        ),
        RoleOperation::Drop if before.is_empty() => {
            unchanged_report(&format!("there was no role `{name}`"), gone(name))
        }
        RoleOperation::Drop => AddedReport::new(
            format!("dropped the role `{name}`"),
            gone(name),
            undo_with(
                tool_call(
                    role_recreate_fields(name, before),
                    "makes a role with the same attributes",
                ),
                "make it again; its password, its settings, and its grants do not come back",
            ),
        ),
        RoleOperation::GrantMembership | RoleOperation::RevokeMembership => {
            let group = args.group_role.trim();
            let is_grant = args.operation == RoleOperation::GrantMembership;
            let was_member = text_list(before, "member_of")
                .iter()
                .any(|fields_map| fields_map == group);
            let row = format!(
                "EXISTS (SELECT 1 FROM pg_catalog.pg_auth_members m WHERE m.member = r.oid AND m.roleid = (SELECT g.oid FROM pg_catalog.pg_roles g WHERE g.rolname = {}))",
                quote_literal(group)
            );
            let is_option_only = !is_grant && args.admin_option;
            let check = if is_grant || is_option_only {
                holds(&row)
            } else {
                holds(&format!("NOT {row}"))
            };
            if is_grant && was_member && !args.admin_option {
                return unchanged_report(
                    &format!("`{name}` was a member of `{group}` already"),
                    check,
                );
            }
            let (reason, undo_fields) = membership_undo_fields(args, before, group);
            AddedReport::new(
                format!(
                    "`{name}` {} `{group}`",
                    if is_grant {
                        "is a member of"
                    } else if is_option_only {
                        "lost the admin option on"
                    } else {
                        "is no longer a member of"
                    }
                ),
                check,
                undo_with(tool_call(undo_fields, reason), reason),
            )
            .next(call_with(
                call,
                PRIVILEGES,
                json!({"operation": "list_role", "name": name}),
                "see what the role may do now",
            ))
        }
        RoleOperation::SetConfig | RoleOperation::ResetConfig => {
            let parameter = args.parameter.trim();
            let old_setting = text_list(before, "settings")
                .into_iter()
                .find_map(|setting| {
                    let (fields_map, old_value) = setting.split_once('=')?;
                    fields_map
                        .eq_ignore_ascii_case(parameter)
                        .then(|| old_value.to_owned())
                });
            let undo_fields = match &old_setting {
                Some(old_value) => tool_call(
                    json!({"operation": "set_config", "parameter": parameter, "parameter_value": old_value}),
                    "sets the old value",
                ),
                None => tool_call(
                    json!({"operation": "reset_config", "parameter": parameter}),
                    "takes the value away again",
                ),
            };
            let is_set = args.operation == RoleOperation::SetConfig;
            AddedReport::new(
                format!(
                    "`{parameter}` of the role `{name}` {}",
                    if is_set {
                        "has the new value"
                    } else {
                        "follows the server again"
                    }
                ),
                holds(&format!(
                    "{}EXISTS (SELECT 1 FROM pg_catalog.pg_db_role_setting s, pg_catalog.unnest(s.setconfig) c WHERE s.setrole = r.oid AND s.setdatabase = 0 AND pg_catalog.lower(pg_catalog.split_part(c, '=', 1)) = {})",
                    if is_set { "" } else { "NOT " },
                    quote_literal(&parameter.to_ascii_lowercase())
                )),
                undo_with(
                    undo_fields,
                    old_setting.map_or_else(
                        || "it had no value of its own before".to_owned(),
                        |old_value| format!("the old value was `{}`", crate::secrets::text_without_secrets(&old_value)),
                    ),
                ),
            )
            .note("it counts for the next session of the role")
        }
    }
}

fn column_acl(call: &Call, table: &str, column: &str) -> String {
    let (schema, name) = crate::render::split_name(table, &call.settings().schema.value);
    format!(
        "SELECT t.attacl AS acl, NULL::pg_catalog.aclitem[] AS fallback FROM pg_catalog.pg_attribute t WHERE t.attrelid = {} AND t.attname = {}",
        relation_oid_sql(&QualifiedName { schema, name }),
        quote_literal(column.trim())
    )
}

pub(super) fn acl_of(call: &Call, args: &GrantArgs, name: &str) -> Option<String> {
    let qualified = || {
        let (schema, bare) = crate::render::split_name(name, &call.settings().schema.value);
        QualifiedName { schema, name: bare }
    };
    Some(match args.target {
        GrantTarget::Table | GrantTarget::Sequence => format!(
            "SELECT c.relacl AS acl, pg_catalog.acldefault(CASE WHEN c.relkind = 'S' THEN 's' ELSE 'r' END::\"char\", c.relowner) AS fallback FROM pg_catalog.pg_class c WHERE c.oid = {}",
            relation_oid_sql(&qualified())
        ),
        GrantTarget::Schema => format!(
            "SELECT n.nspacl AS acl, pg_catalog.acldefault('n', n.nspowner) AS fallback FROM pg_catalog.pg_namespace n WHERE n.nspname = {}",
            quote_literal(&call.settings().schema.value)
        ),
        GrantTarget::Database => "SELECT d.datacl AS acl, pg_catalog.acldefault('d', d.datdba) AS fallback FROM pg_catalog.pg_database d WHERE d.datname = pg_catalog.current_database()".to_owned(),
        GrantTarget::Type => format!(
            "SELECT t.typacl AS acl, pg_catalog.acldefault('T', t.typowner) AS fallback FROM pg_catalog.pg_type t WHERE t.oid = pg_catalog.to_regtype({})",
            quote_literal(&qualified().sql())
        ),
        GrantTarget::Function | GrantTarget::Procedure => format!(
            "SELECT p.proacl AS acl, pg_catalog.acldefault('f', p.proowner) AS fallback FROM pg_catalog.pg_proc p WHERE p.oid = pg_catalog.to_regprocedure({})",
            quote_literal(&format!(
                "{}({})",
                qualified().sql(),
                args.argument_types.join(", ")
            ))
        ),
        GrantTarget::AllTables
        | GrantTarget::AllSequences
        | GrantTarget::AllRoutines
        | GrantTarget::Parameter => return None,
    })
}

async fn still_reachable_note(call: &Call, args: &GrantArgs) -> Option<String> {
    if args.operation != GrantOperation::Revoke
        || args.columns.is_empty()
        || !args.transaction.is_empty()
    {
        return None;
    }
    let mut left = Vec::new();
    for role in args
        .roles
        .iter()
        .map(|role| role.trim())
        .filter(|role| !role.eq_ignore_ascii_case("public"))
    {
        for name in &args.names {
            let (schema, name) = crate::render::split_name(name, &call.settings().schema.value);
            let relation = QualifiedName { schema, name }.sql();
            for privilege in args
                .privileges
                .iter()
                .map(|text| text.trim().to_ascii_uppercase())
            {
                let privilege = if privilege.starts_with("ALL") {
                    "SELECT, INSERT, UPDATE, REFERENCES".to_owned()
                } else {
                    privilege
                };
                let rows = call
                    .engine()
                    .catalog_rows(
                        "SELECT pg_catalog.has_table_privilege($1::text, $2::text, $3::text)",
                        &[&role, &relation, &privilege],
                    )
                    .await
                    .ok()?;
                if rows
                    .first()
                    .is_some_and(|row| read_column::<bool>(row, 0).unwrap_or_default())
                {
                    left.push(format!("`{role}` on {relation}"));
                    break;
                }
            }
        }
    }
    (!left.is_empty()).then(|| {
        format!(
            "a right on the whole table, or one through another role, still opens these columns: {}; revoke that one without `columns`, then grant the columns that stay",
            left.join(", ")
        )
    })
}

fn grant_check(call: &Call, args: &GrantArgs) -> Proof {
    let is_grant = args.operation == GrantOperation::Grant;
    let ended = || known_check(true, "PostgreSQL ended the statement without an error");
    if !matches!(
        args.operation,
        GrantOperation::Grant | GrantOperation::Revoke
    ) || args.with_grant_option
    {
        return ended();
    }
    let names = if args.names.is_empty() {
        vec![String::new()]
    } else {
        args.names.clone()
    };
    let Some(sources) = names
        .iter()
        .flat_map(|name| {
            if args.columns.is_empty() {
                vec![acl_of(call, args, name)]
            } else {
                args.columns
                    .iter()
                    .map(|column| Some(column_acl(call, name, column)))
                    .collect()
            }
        })
        .collect::<Option<Vec<String>>>()
    else {
        return ended();
    };
    let is_all = args
        .privileges
        .iter()
        .any(|privilege| privilege.trim().to_ascii_uppercase().starts_with("ALL"));
    let expected_privileges: Vec<String> = args
        .privileges
        .iter()
        .map(
            |privilege| match privilege.trim().to_ascii_uppercase().as_str() {
                "TEMP" => quote_literal("TEMPORARY"),
                other => quote_literal(other),
            },
        )
        .collect();
    let filter = if is_all {
        String::new()
    } else {
        format!(
            " AND a.privilege_type IN ({})",
            expected_privileges.join(", ")
        )
    };
    let per_role = if is_all { 1 } else { expected_privileges.len() };
    let conditions: Vec<String> = sources
        .iter()
        .flat_map(|source| {
            args.roles.iter().map(move |role| {
                let role = role.trim();
                let grantee = if role.eq_ignore_ascii_case("public") {
                    "0::oid".to_owned()
                } else {
                    format!(
                        "(SELECT r.oid FROM pg_catalog.pg_roles r WHERE r.rolname = {})",
                        quote_literal(role)
                    )
                };
                (source.clone(), grantee)
            })
        })
        .map(|(source, grantee)| {
            let granted_count_sql = format!(
                "(SELECT count(DISTINCT a.privilege_type) FROM ({source}) o, pg_catalog.aclexplode(coalesce(o.acl, o.fallback)) a WHERE a.grantee = {grantee}{filter})"
            );
            if is_grant {
                format!("{granted_count_sql} >= {per_role}")
            } else {
                format!("{granted_count_sql} = 0")
            }
        })
        .collect();
    probe(
        format!("SELECT ({})::text", conditions.join(" AND ")),
        Some("true"),
        if is_grant {
            "the access list of every named object shows the privileges"
        } else {
            "the access list of every named object no longer shows the privileges"
        },
    )
}

pub(crate) async fn grant(
    call: &Call,
    args: &GrantArgs,
    held: &super::rights::Held,
) -> AddedReport {
    let (verb, way) = match args.operation {
        GrantOperation::Grant => ("granted", "to"),
        GrantOperation::Revoke => ("revoked", "from"),
        GrantOperation::DefaultGrant => ("will grant", "to"),
        GrantOperation::DefaultRevoke => ("will no longer grant", "to"),
    };
    let is_default = matches!(
        args.operation,
        GrantOperation::DefaultGrant | GrantOperation::DefaultRevoke
    );
    let added_report = AddedReport::new(
        format!(
            "{verb} {}{} {way} {}",
            args.privileges.join(", "),
            if args.columns.is_empty() {
                String::new()
            } else {
                format!(" on the column(s) {}", args.columns.join(", "))
            },
            args.roles.join(", ")
        ),
        grant_check(call, args),
        super::rights::undo(call, args, held),
    );
    let added_report = [
        super::rights::lost_columns_note(args, held),
        still_reachable_note(call, args).await,
    ]
    .into_iter()
    .flatten()
    .fold(added_report, AddedReport::note);
    let added_report = if is_default {
        added_report.note("default privileges count for objects made from now on, by the role that sets them or the one in for_role")
            .next(call_with(call, PRIVILEGES, json!({"operation": "list_defaults"}), "see every default"))
    } else {
        added_report
    };
    match args
        .roles
        .iter()
        .find(|role| !role.trim().eq_ignore_ascii_case("public"))
    {
        Some(role) => added_report.next(call_with(
            call,
            PRIVILEGES,
            json!({"operation": "list_role", "name": role}),
            "see what the role may do now",
        )),
        None => added_report,
    }
}

const POLICY_STATE_SQL: &str = "SELECT pg_catalog.jsonb_build_object('enabled', c.relrowsecurity, 'forced', c.relforcerowsecurity, 'policy', \
     (SELECT pg_catalog.jsonb_build_object('command', CASE p.polcmd WHEN 'r' THEN 'select' WHEN 'a' THEN 'insert' WHEN 'w' THEN 'update' WHEN 'd' THEN 'delete' ELSE 'all' END, 'restrictive', NOT p.polpermissive, \
      'using', pg_catalog.pg_get_expr(p.polqual, p.polrelid), 'with_check', pg_catalog.pg_get_expr(p.polwithcheck, p.polrelid), \
      'roles', (SELECT pg_catalog.jsonb_agg(CASE WHEN u.id = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(u.id)::text END) FROM pg_catalog.unnest(p.polroles) u(id))) \
      FROM pg_catalog.pg_policy p WHERE p.polrelid = c.oid AND p.polname = ";

pub(crate) async fn policy_before(
    call: &Call,
    table: &QualifiedName,
    args: &PolicyArgs,
) -> JsonObject {
    read_state(
        call,
        &format!(
            "{POLICY_STATE_SQL}{}))::text FROM pg_catalog.pg_class c WHERE c.oid = {}",
            quote_literal(args.name.trim()),
            relation_oid_sql(table)
        ),
        &args.transaction,
        args.dry_run,
    )
    .await
}

pub(crate) fn policy(
    call: &Call,
    table: &QualifiedName,
    args: &PolicyArgs,
    before: &JsonObject,
) -> AddedReport {
    let shown = format!("{}.{}", table.schema, table.name);
    let name = args.name.trim();
    let old_policy = before
        .get("policy")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let tool_call = |fields: Value, reason: &str| {
        let mut fields = fields;
        if let Some(fields_map) = fields.as_object_mut() {
            fields_map.insert("table".to_owned(), json!(quoted_name(table)));
            fields_map
                .entry("name".to_owned())
                .or_insert_with(|| json!(name));
        }
        call_with(call, POLICY, fields, reason)
    };
    let there = |name: &str, is_there: bool| {
        probe(
            format!(
                "SELECT (EXISTS (SELECT 1 FROM pg_catalog.pg_policy p WHERE p.polrelid = {} AND p.polname = {}))::text",
                relation_oid_sql(table),
                quote_literal(name)
            ),
            Some(if is_there { "true" } else { "false" }),
            "pg_policy shows the new state",
        )
    };
    let switch = |column: &str, is_wanted: bool, undo_fields: &str, what: &str| {
        let check = probe(
            format!(
                "SELECT {column}::text FROM pg_catalog.pg_class WHERE oid = {}",
                relation_oid_sql(table)
            ),
            Some(if is_wanted { "true" } else { "false" }),
            "pg_class shows the new state",
        );
        let fields_map = if column == "relrowsecurity" {
            "enabled"
        } else {
            "forced"
        };
        if is_on(before, fields_map) == is_wanted {
            return unchanged_report(&format!("`{shown}` was so already"), check);
        }
        AddedReport::new(
            format!("{what} `{shown}`"),
            check,
            undo_with(
                call_with(
                    call,
                    POLICY,
                    json!({"operation": undo_fields, "table": quoted_name(table)}),
                    "sets it back",
                ),
                "set it back",
            ),
        )
    };
    match args.operation {
        PolicyOperation::Create => {
            let added_report = AddedReport::new(
                format!("made the policy `{name}` on `{shown}`"),
                there(name, true),
                drop_undo(
                    call,
                    POLICY,
                    json!({"operation": "drop", "table": quoted_name(table), "name": name}),
                    "policy",
                ),
            );
            if is_on(before, "enabled") {
                added_report
            } else {
                added_report.note("row security is off for this table, so no policy counts yet")
                    .next(call_with(
                        call,
                        POLICY,
                        json!({"operation": "enable_rls", "table": quoted_name(table)}),
                        "switch row security on",
                    ))
            }
        }
        PolicyOperation::Alter => AddedReport::new(
            format!("changed the policy `{name}` on `{shown}`"),
            there(name, true),
            undo_with(
                tool_call(
                    json!({
                        "operation": "alter",
                        "roles": if args.roles.is_empty() { json!([]) } else { json!(text_list(&old_policy, "roles")) },
                        "using": if args.using.trim().is_empty() { "" } else { field(&old_policy, "using") },
                        "with_check": if args.with_check.trim().is_empty() { "" } else { field(&old_policy, "with_check") },
                    }),
                    "sets the old roles and expressions",
                ),
                "set the old roles and expressions again",
            ),
        ),
        PolicyOperation::Rename => renamed_report(
            call,
            POLICY,
            "policy",
            name,
            &args.new_name,
            json!({"operation": "rename", "table": quoted_name(table), "name": args.new_name, "new_name": name}),
            there(&args.new_name, true),
        ),
        PolicyOperation::Drop if old_policy.is_empty() => unchanged_report(
            &format!("`{shown}` had no policy `{name}`"),
            there(name, false),
        ),
        PolicyOperation::Drop => AddedReport::new(
            format!("dropped the policy `{name}` of `{shown}`"),
            there(name, false),
            undo_with(
                tool_call(
                    json!({
                        "operation": "create", "command": field(&old_policy, "command"), "restrictive": is_on(&old_policy, "restrictive"),
                        "roles": text_list(&old_policy, "roles"), "using": field(&old_policy, "using"), "with_check": field(&old_policy, "with_check"),
                    }),
                    "makes the same policy again",
                ),
                "make it again",
            ),
        ),
        PolicyOperation::EnableRls => switch(
            "relrowsecurity",
            true,
            "disable_rls",
            "switched row security on for",
        )
        .note("without a policy, only the owner and superusers see rows"),
        PolicyOperation::DisableRls => switch(
            "relrowsecurity",
            false,
            "enable_rls",
            "switched row security off for",
        )
        .note("its policies stay and count for nobody now: every role with a right on the table sees every row"),
        PolicyOperation::ForceRls => switch(
            "relforcerowsecurity",
            true,
            "no_force_rls",
            "the policies bind the owner too on",
        ),
        PolicyOperation::NoForceRls => switch(
            "relforcerowsecurity",
            false,
            "force_rls",
            "the policies no longer bind the owner on",
        )
        .note("the owner of the table sees every row now"),
    }
}

pub(crate) fn template(call: &Call, args: &PrivilegesArgs) -> AddedReport {
    let role = args.name.trim();
    let schema = &call.settings().schema.value;
    AddedReport::new(
        format!("gave the role `{role}` the rights of the template on the schema `{schema}`"),
        probe(
            format!(
                "SELECT pg_catalog.has_schema_privilege({}, {}, 'USAGE')::text",
                quote_literal(role),
                quote_literal(schema)
            ),
            Some("true"),
            "the role may use the schema",
        ),
        undo_with(
            call_with(
                call,
                GRANT,
                json!({"operation": "revoke", "target": "all_tables", "privileges": ["ALL"], "roles": [role]}),
                "takes back the rights on the tables",
            ),
            "revoke what the template gave: all_tables, all_sequences, the schema, and the defaults",
        ),
    )
    .next(call_with(
        call,
        PRIVILEGES,
        json!({"operation": "list_role", "name": role}),
        "see what the role may do now",
    ))
}
