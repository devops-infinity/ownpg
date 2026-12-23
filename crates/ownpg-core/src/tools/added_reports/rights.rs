use std::collections::BTreeSet;

use serde_json::json;

use super::super::change::{Undo, no_undo, undo_with};
use super::super::roles::{GrantArgs, GrantOperation, GrantTarget};
use super::{call_with, quoted_name};
use crate::render::{QualifiedName, split_name};
use crate::tool_specs;
use crate::tools::Call;
use crate::tools::catalog::read_column;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Right {
    object: String,
    role: String,
    privilege: String,
    column: Option<String>,
    is_grantable: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Held {
    rights: Vec<Right>,
    is_known: bool,
}

const RELATION_RIGHTS_SQL: &str = "SELECT n.nspname::text, c.relname::text, CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END, \
     a.privilege_type::text, a.attname, a.is_grantable \
     FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace CROSS JOIN LATERAL (\
     SELECT w.grantee, w.privilege_type, NULL::text AS attname, 0 AS attnum, w.is_grantable \
     FROM pg_catalog.aclexplode(coalesce(c.relacl, pg_catalog.acldefault(CASE WHEN c.relkind = 'S' THEN 's' ELSE 'r' END::\"char\", c.relowner))) w \
     UNION ALL SELECT g.grantee, g.privilege_type, t.attname::text, t.attnum, g.is_grantable \
     FROM pg_catalog.pg_attribute t, pg_catalog.aclexplode(t.attacl) g WHERE t.attrelid = c.oid AND t.attnum > 0 AND NOT t.attisdropped) a \
     WHERE n.nspname = ANY($1) AND (c.relkind = 'S') = $2 AND c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S') ORDER BY 1, 2, 3, 4, a.attnum";

fn is_all(args: &GrantArgs) -> bool {
    args.privileges
        .iter()
        .any(|privilege| privilege.trim().to_ascii_uppercase().starts_with("ALL"))
}

fn is_asked_for(args: &GrantArgs, right: &Right) -> bool {
    let has_role = args.roles.iter().any(|role| {
        let role = role.trim();
        role == right.role || (right.role == "PUBLIC" && role.eq_ignore_ascii_case("public"))
    });
    let has_privilege = is_all(args)
        || args.privileges.iter().any(|privilege| {
            match privilege.trim().to_ascii_uppercase().as_str() {
                "TEMP" => right.privilege == "TEMPORARY",
                other => right.privilege == other,
            }
        });
    let has_column = args.columns.is_empty()
        || right
            .column
            .as_ref()
            .is_some_and(|column| args.columns.iter().any(|asked| asked.trim() == column));
    has_role && has_privilege && has_column
}

async fn relation_rights(call: &Call, args: &GrantArgs) -> Option<Vec<Right>> {
    let own_schema = call.settings().schema.value.clone();
    let named: Vec<((String, String), &String)> = args
        .names
        .iter()
        .map(|name| (split_name(name, &own_schema), name))
        .collect();
    let is_every = matches!(
        args.target,
        GrantTarget::AllTables | GrantTarget::AllSequences
    );
    let schemas: BTreeSet<String> = if is_every {
        BTreeSet::from([own_schema])
    } else {
        named
            .iter()
            .map(|((schema, _), _)| schema.clone())
            .collect()
    };
    let schemas: Vec<String> = schemas.into_iter().collect();
    let is_sequence = matches!(
        args.target,
        GrantTarget::Sequence | GrantTarget::AllSequences
    );
    let rows = match call
        .engine()
        .catalog_rows(RELATION_RIGHTS_SQL, &[&schemas, &is_sequence])
        .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::debug!(%error, "the rights could not be read before the change");
            return None;
        }
    };
    let mut rights = Vec::new();
    for row in &rows {
        let schema: String = read_column(row, 0).ok()?;
        let name: String = read_column(row, 1).ok()?;
        let object = if is_every {
            quoted_name(&QualifiedName { schema, name })
        } else {
            let there = (schema, name);
            match named.iter().find(|(asked, _)| *asked == there) {
                Some((_, given)) => (*given).clone(),
                None => continue,
            }
        };
        rights.push(Right {
            object,
            role: read_column(row, 2).ok()?,
            privilege: read_column(row, 3).ok()?,
            column: read_column(row, 4).ok()?,
            is_grantable: read_column(row, 5).ok()?,
        });
    }
    Some(rights)
}

async fn other_rights(call: &Call, args: &GrantArgs) -> Option<Vec<Right>> {
    let names = if args.names.is_empty() {
        vec![String::new()]
    } else {
        args.names.clone()
    };
    let mut rights = Vec::new();
    for name in names {
        let source = super::roles::acl_of(call, args, &name)?;
        let sql = format!(
            "SELECT CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END, a.privilege_type::text, a.is_grantable \
             FROM ({source}) o, pg_catalog.aclexplode(coalesce(o.acl, o.fallback)) a ORDER BY 1, 2"
        );
        for row in &call.engine().catalog_rows(&sql, &[]).await.ok()? {
            rights.push(Right {
                object: name.clone(),
                role: read_column(row, 0).ok()?,
                privilege: read_column(row, 1).ok()?,
                column: None,
                is_grantable: read_column(row, 2).ok()?,
            });
        }
    }
    Some(rights)
}

pub(crate) async fn held_before(call: &Call, args: &GrantArgs) -> Held {
    if !args.transaction.trim().is_empty() {
        return Held::default();
    }
    let rights = match args.operation {
        GrantOperation::DefaultGrant | GrantOperation::DefaultRevoke => None,
        GrantOperation::Grant | GrantOperation::Revoke => match args.target {
            GrantTarget::Table
            | GrantTarget::AllTables
            | GrantTarget::Sequence
            | GrantTarget::AllSequences => relation_rights(call, args).await,
            _ => other_rights(call, args).await,
        },
    };
    let is_known = rights.is_some();
    Held {
        rights: rights
            .unwrap_or_default()
            .into_iter()
            .filter(|right| is_asked_for(args, right))
            .collect(),
        is_known,
    }
}

const LISTED_OBJECTS: usize = 20;

type Privileges<'a> = Vec<(String, Vec<&'a str>)>;
type Place<'a> = ((&'a str, &'a str), Privileges<'a>);

fn listed<'a>(rights: impl Iterator<Item = &'a Right>) -> String {
    let mut places: Vec<Place<'_>> = Vec::new();
    for right in rights {
        let place = (right.object.as_str(), right.role.as_str());
        let privilege = if right.is_grantable {
            format!("{} with grant option", right.privilege)
        } else {
            right.privilege.clone()
        };
        let there = match places.iter().position(|(known, _)| *known == place) {
            Some(position) => position,
            None => {
                places.push((place, Vec::new()));
                places.len().saturating_sub(1)
            }
        };
        let Some((_, privileges)) = places.get_mut(there) else {
            continue;
        };
        let is_on_columns = right.column.is_some();
        match privileges
            .iter_mut()
            .find(|(known, columns)| *known == privilege && columns.is_empty() != is_on_columns)
        {
            Some((_, columns)) => columns.extend(right.column.as_deref()),
            None => privileges.push((privilege, right.column.as_deref().into_iter().collect())),
        }
    }
    let more = places.len().saturating_sub(LISTED_OBJECTS);
    let mut texts: Vec<String> = places
        .into_iter()
        .take(LISTED_OBJECTS)
        .map(|((object, role), privileges)| {
            let privileges: Vec<String> = privileges
                .into_iter()
                .map(|(privilege, columns)| {
                    if columns.is_empty() {
                        privilege
                    } else {
                        format!("{privilege} ({})", columns.join(", "))
                    }
                })
                .collect();
            let place = if object.is_empty() {
                String::new()
            } else {
                format!(" on `{object}`")
            };
            format!("{}{place} for `{role}`", privileges.join(", "))
        })
        .collect();
    if more > 0 {
        texts.push(format!("and {more} more"));
    }
    texts.join("; ")
}

pub(crate) fn lost_columns_note(args: &GrantArgs, held: &Held) -> Option<String> {
    let is_whole = args.operation == GrantOperation::Revoke
        && args.columns.is_empty()
        && !args.with_grant_option;
    let on_columns = || held.rights.iter().filter(|right| right.column.is_some());
    (is_whole && on_columns().next().is_some()).then(|| {
        format!(
            "PostgreSQL also took the rights on single columns: {}; pg_grant with `columns` gives them back",
            listed(on_columns())
        )
    })
}

#[derive(Debug, PartialEq, Eq)]
struct OneGrant {
    objects: Vec<String>,
    roles: Vec<String>,
    privileges: Vec<String>,
    columns: Vec<String>,
    is_grantable: bool,
}

fn as_one_grant(rights: &[Right]) -> Option<OneGrant> {
    let is_grantable = rights.first()?.is_grantable;
    let has_columns = rights.first()?.column.is_some();
    if rights
        .iter()
        .any(|right| right.is_grantable != is_grantable || right.column.is_some() != has_columns)
    {
        return None;
    }
    let distinct = |part: &dyn Fn(&Right) -> Option<String>| {
        rights
            .iter()
            .filter_map(part)
            .fold(Vec::new(), |mut parts: Vec<String>, part| {
                if !parts.contains(&part) {
                    parts.push(part);
                }
                parts
            })
    };
    let one = OneGrant {
        objects: distinct(&|right| Some(right.object.clone())),
        roles: distinct(&|right| Some(right.role.clone())),
        privileges: distinct(&|right| Some(right.privilege.clone())),
        columns: distinct(&|right| right.column.clone()),
        is_grantable,
    };
    let wanted = one
        .objects
        .len()
        .saturating_mul(one.roles.len())
        .saturating_mul(one.privileges.len())
        .saturating_mul(one.columns.len().max(1));
    let there: BTreeSet<&Right> = rights.iter().collect();
    (there.len() == wanted).then_some(one)
}

fn opposite(
    call: &Call,
    args: &GrantArgs,
    operation: &str,
    with_grant_option: bool,
    note: &str,
) -> Undo {
    let undo = call_with(
        call,
        tool_specs::PG_GRANT.name,
        json!({
            "operation": operation, "target": args.target, "names": args.names, "privileges": args.privileges,
            "columns": args.columns, "roles": args.roles, "argument_types": args.argument_types,
            "for_role": args.for_role, "with_grant_option": with_grant_option,
        }),
        "the opposite statement",
    );
    undo_with(undo, note)
}

fn undo_of_a_grant(call: &Call, args: &GrantArgs, held: &Held) -> Undo {
    let was_there = &held.rights;
    if was_there.is_empty() {
        return opposite(
            call,
            args,
            "revoke",
            false,
            "takes back what this call gave",
        );
    }
    let is_whole = args.columns.is_empty();
    let asked = args
        .names
        .len()
        .max(1)
        .saturating_mul(args.roles.len())
        .saturating_mul(args.privileges.len())
        .saturating_mul(args.columns.len().max(1));
    let covers = |is_enough: &dyn Fn(&Right) -> bool| {
        !is_all(args)
            && !matches!(
                args.target,
                GrantTarget::AllTables | GrantTarget::AllSequences
            )
            && was_there
                .iter()
                .filter(|right| right.column.is_none() == is_whole && is_enough(right))
                .map(|right| (&right.object, &right.role, &right.privilege, &right.column))
                .collect::<BTreeSet<_>>()
                .len()
                == asked
    };
    if covers(&|right| right.is_grantable || !args.with_grant_option) {
        return no_undo(
            "the roles held all of this before the call, so there is nothing to take back",
        );
    }
    if args.with_grant_option && covers(&|_| true) {
        return opposite(
            call,
            args,
            "revoke",
            true,
            "takes back only the right to pass it on; the roles held the rest before",
        );
    }
    opposite(
        call,
        args,
        "revoke",
        false,
        &format!(
            "the opposite statement also takes what was there before this call, so grant that again after it: {}",
            listed(was_there.iter())
        ),
    )
}

fn undo_of_a_revoke(call: &Call, args: &GrantArgs, held: &Held) -> Undo {
    let mut lost: Vec<Right> = held
        .rights
        .iter()
        .filter(|right| right.is_grantable || !args.with_grant_option)
        .cloned()
        .collect();
    if lost.is_empty() {
        return no_undo("the roles held none of this, so there is nothing to give back");
    }
    let passed_on = if args.cascade {
        "; what these roles had passed on to others went with it and has to be granted again too"
    } else {
        ""
    };
    let Some(one) = as_one_grant(&lost) else {
        lost.sort();
        return no_undo(format!(
            "no single call gives back exactly what was there; send pg_grant for each: {}{passed_on}",
            listed(lost.iter())
        ));
    };
    let target = match args.target {
        GrantTarget::AllTables => GrantTarget::Table,
        GrantTarget::AllSequences => GrantTarget::Sequence,
        other => other,
    };
    let names: Vec<String> = one
        .objects
        .into_iter()
        .filter(|name| !name.is_empty())
        .collect();
    undo_with(
        call_with(
            call,
            tool_specs::PG_GRANT.name,
            json!({
                "operation": "grant", "target": target, "names": names, "privileges": one.privileges,
                "columns": one.columns, "roles": one.roles, "argument_types": args.argument_types,
                "with_grant_option": one.is_grantable,
            }),
            "gives back what was taken",
        ),
        format!("gives back exactly what the roles held before{passed_on}"),
    )
}

pub(crate) fn undo(call: &Call, args: &GrantArgs, held: &Held) -> Undo {
    const NOT_READ: &str = "the opposite statement; what was so before this call is not known, so look at pg_privileges first";
    match args.operation {
        GrantOperation::Grant if held.is_known => undo_of_a_grant(call, args, held),
        GrantOperation::Revoke if held.is_known => undo_of_a_revoke(call, args, held),
        GrantOperation::Grant => opposite(call, args, "revoke", args.with_grant_option, NOT_READ),
        GrantOperation::DefaultGrant => opposite(
            call,
            args,
            "default_revoke",
            args.with_grant_option,
            NOT_READ,
        ),
        GrantOperation::Revoke | GrantOperation::DefaultRevoke if is_all(args) => no_undo(
            "what was there before is not known, and the opposite statement could give more than that; grant again what the roles need",
        ),
        GrantOperation::Revoke => opposite(call, args, "grant", args.with_grant_option, NOT_READ),
        GrantOperation::DefaultRevoke => opposite(
            call,
            args,
            "default_grant",
            args.with_grant_option,
            NOT_READ,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn right(object: &str, privilege: &str, column: Option<&str>) -> Right {
        Right {
            object: object.to_owned(),
            role: "rep".to_owned(),
            privilege: privilege.to_owned(),
            column: column.map(str::to_owned),
            is_grantable: false,
        }
    }

    fn ask(privileges: &[&str], columns: &[&str]) -> GrantArgs {
        serde_json::from_value(json!({
            "operation": "revoke", "target": "table", "names": ["people"],
            "privileges": privileges, "columns": columns, "roles": ["rep"]
        }))
        .unwrap()
    }

    #[test]
    fn only_what_one_statement_can_say_is_given_back_in_one_call() {
        let one = as_one_grant(&[
            right("people", "SELECT", Some("id")),
            right("people", "SELECT", Some("name")),
        ])
        .unwrap();
        assert_eq!(
            (one.privileges, one.columns),
            (
                vec!["SELECT".to_owned()],
                vec!["id".to_owned(), "name".to_owned()]
            )
        );
        for mixed in [
            [
                right("people", "SELECT", Some("id")),
                right("people", "UPDATE", Some("email")),
            ],
            [
                right("people", "SELECT", Some("id")),
                right("people", "SELECT", None),
            ],
            [
                right("people", "SELECT", None),
                Right {
                    is_grantable: true,
                    ..right("people", "UPDATE", None)
                },
            ],
            [
                right("people", "SELECT", None),
                right("orders", "UPDATE", None),
            ],
        ] {
            assert_eq!(as_one_grant(&mixed), None, "{mixed:?}");
        }
        assert_eq!(as_one_grant(&[]), None);
    }

    #[test]
    fn a_right_counts_when_the_call_names_it() {
        let on_the_column = right("people", "SELECT", Some("id"));
        assert!(is_asked_for(&ask(&["ALL"], &[]), &on_the_column));
        assert!(is_asked_for(&ask(&["select"], &["id"]), &on_the_column));
        assert!(!is_asked_for(&ask(&["SELECT"], &["name"]), &on_the_column));
        assert!(!is_asked_for(&ask(&["UPDATE"], &[]), &on_the_column));
        assert!(!is_asked_for(
            &ask(&["SELECT"], &["id"]),
            &right("people", "SELECT", None)
        ));
        let mut foreign = on_the_column;
        foreign.role = "other".to_owned();
        assert!(!is_asked_for(&ask(&["ALL"], &[]), &foreign));
    }

    #[test]
    fn the_rights_are_listed_by_place() {
        let rights = [
            right("people", "SELECT", None),
            right("people", "SELECT", Some("id")),
            right("people", "SELECT", Some("name")),
            right("orders", "UPDATE", None),
        ];
        assert_eq!(
            listed(rights.iter()),
            "SELECT, SELECT (id, name) on `people` for `rep`; UPDATE on `orders` for `rep`"
        );
    }
}
