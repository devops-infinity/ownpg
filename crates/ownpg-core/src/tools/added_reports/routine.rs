use super::super::change::known_check;
use super::super::ddl::routine::{
    RoutineArgs, RoutineKind, RoutineOperation, TriggerArgs, TriggerOperation,
};
use super::*;

const ROUTINE: &str = tool_specs::PG_ROUTINE.name;
const TRIGGER: &str = tool_specs::PG_TRIGGER.name;

const ROUTINE_STATE_SQL: &str = "SELECT pg_catalog.jsonb_build_object('signature', p.oid::pg_catalog.regprocedure::text, 'definition', CASE WHEN p.prokind IN ('f', 'p') THEN pg_catalog.pg_get_functiondef(p.oid) END, \
     'kind', CASE p.prokind WHEN 'p' THEN 'procedure' ELSE 'function' END, 'language', l.lanname, 'body', p.prosrc, 'returns', pg_catalog.pg_get_function_result(p.oid), \
     'volatility', CASE p.provolatile WHEN 'i' THEN 'immutable' WHEN 's' THEN 'stable' ELSE 'volatile' END, 'strict', p.proisstrict, 'definer', p.prosecdef, \
     'parallel', CASE p.proparallel WHEN 's' THEN 'safe' WHEN 'r' THEN 'restricted' ELSE 'unsafe' END, 'cost', p.procost::text, 'rows', p.prorows::text, 'owner', pg_catalog.pg_get_userbyid(p.proowner), \
     'plain', p.pronargdefaults = 0 AND p.prosqlbody IS NULL AND l.lanname NOT IN ('c', 'internal') AND p.probin IS NULL AND p.proconfig IS NULL AND p.prokind IN ('f', 'p'), \
     'arguments', (SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_object('name', coalesce(p.proargnames[k], ''), 'data_type', pg_catalog.format_type(CASE WHEN p.proallargtypes IS NULL THEN p.proargtypes[k - 1] ELSE p.proallargtypes[k] END, NULL), \
         'mode', CASE coalesce(p.proargmodes[k], 'i') WHEN 'o' THEN 'out' WHEN 'b' THEN 'inout' WHEN 'v' THEN 'variadic' WHEN 't' THEN 'table' ELSE 'in' END) ORDER BY k) \
         FROM pg_catalog.generate_series(1, coalesce(pg_catalog.array_length(p.proallargtypes, 1), p.pronargs)) k))::text \
     FROM (SELECT f.* FROM pg_catalog.pg_proc f";

fn routine_oid(signature: &str) -> String {
    format!("pg_catalog.to_regprocedure({})", quote_literal(signature))
}

fn routine_probe(signature: &str, is_there: bool) -> Proof {
    probe(
        format!("SELECT ({} IS NOT NULL)::text", routine_oid(signature)),
        Some(if is_there { "true" } else { "false" }),
        format!(
            "pg_proc {} `{signature}`",
            if is_there { "lists" } else { "no longer lists" }
        ),
    )
}

pub(crate) async fn routine_before(call: &Call, signature: &str, args: &RoutineArgs) -> JsonObject {
    read_state(
        call,
        &format!(
            "{ROUTINE_STATE_SQL} WHERE f.oid = {}) p JOIN pg_catalog.pg_language l ON l.oid = p.prolang",
            routine_oid(signature)
        ),
        &args.transaction,
        args.dry_run,
    )
    .await
}

fn arguments(routine_state: &JsonObject) -> Vec<Value> {
    routine_state
        .get("arguments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn is_expressible(routine_state: &JsonObject) -> bool {
    is_on(routine_state, "plain")
        && !field(routine_state, "returns").starts_with("TABLE(")
        && arguments(routine_state)
            .iter()
            .all(|argument| argument["mode"] != "table")
}

pub(super) fn routine_recreate_fields(
    name: &str,
    routine_state: &JsonObject,
    should_replace: bool,
) -> Option<Value> {
    if !is_expressible(routine_state) {
        return None;
    }
    let is_procedure = field(routine_state, "kind") == "procedure";
    let has_out = arguments(routine_state)
        .iter()
        .any(|argument| matches!(argument["mode"].as_str(), Some("out" | "inout")));
    let mut fields = json!({
        "operation": "create", "name": name, "kind": field(routine_state, "kind"), "arguments": arguments(routine_state),
        "language": field(routine_state, "language"), "body": field(routine_state, "body"), "or_replace": should_replace,
        "security_definer": if is_on(routine_state, "definer") { "on" } else { "" },
    });
    if let Some(fields_map) = fields.as_object_mut()
        && !is_procedure
    {
        if !has_out || field(routine_state, "returns").starts_with("SETOF") {
            fields_map.insert("returns".to_owned(), json!(field(routine_state, "returns")));
        }
        fields_map.insert(
            "volatility".to_owned(),
            json!(field(routine_state, "volatility")),
        );
        fields_map.insert(
            "parallel".to_owned(),
            json!(field(routine_state, "parallel")),
        );
        if is_on(routine_state, "strict") {
            fields_map.insert("strict".to_owned(), json!("on"));
        }
    }
    Some(fields)
}

fn input_arguments(args: &RoutineArgs) -> Value {
    json!(args.arguments)
}

pub(crate) fn routine(
    call: &Call,
    name: &QualifiedName,
    signature: &str,
    args: &RoutineArgs,
    before: &JsonObject,
) -> AddedReport {
    let word = match args.kind {
        RoutineKind::Function => "function",
        RoutineKind::Procedure => "procedure",
    };
    let tool_call = |fields: Value, reason: &str| {
        let mut fields = fields;
        if let Some(fields_map) = fields.as_object_mut() {
            fields_map
                .entry("name".to_owned())
                .or_insert_with(|| json!(quoted_name(name)));
            fields_map
                .entry("kind".to_owned())
                .or_insert_with(|| json!(word));
            fields_map
                .entry("arguments".to_owned())
                .or_insert_with(|| input_arguments(args));
        }
        call_with(call, ROUTINE, fields, reason)
    };
    let definition = field(before, "definition");
    match args.operation {
        RoutineOperation::Create if !before.is_empty() => AddedReport::new(
            format!("replaced the {word} `{signature}`"),
            routine_probe(signature, true),
            undo_with(
                routine_recreate_fields(&quoted_name(name), before, true)
                    .and_then(|fields| tool_call(fields, "puts the old body back")),
                "put the old body back, which stands in details.before",
            ),
        )
        .detail("before", json!(definition)),
        RoutineOperation::Create => AddedReport::new(
            format!("made the {word} `{signature}`"),
            routine_probe(signature, true),
            drop_undo(
                call,
                ROUTINE,
                json!({"operation": "drop", "name": quoted_name(name), "kind": word, "arguments": input_arguments(args)}),
                word,
            ),
        )
        .next(call_with(
            call,
            tool_specs::PG_DESCRIBE.name,
            json!({"name": quoted_name(name), "target": "routine"}),
            "see it as it is now",
        )),
        RoutineOperation::Alter => {
            let mut undo_fields = json!({"operation": "alter"});
            if let Some(fields_map) = undo_fields.as_object_mut() {
                for (argument, is_sent) in [
                    ("volatility", args.volatility != Default::default()),
                    ("parallel", args.parallel != Default::default()),
                    ("cost", !args.cost.trim().is_empty()),
                    ("owner", !args.owner.trim().is_empty()),
                ] {
                    if is_sent {
                        fields_map.insert(argument.to_owned(), json!(field(before, argument)));
                    }
                }
                if !args.row_estimate.trim().is_empty() {
                    fields_map.insert("row_estimate".to_owned(), json!(field(before, "rows")));
                }
                for (argument, fact, is_sent) in [
                    ("strict", "strict", args.strict.as_bool().is_some()),
                    ("security_definer", "definer", args.security_definer.as_bool().is_some()),
                ] {
                    if is_sent {
                        let old_toggle = if is_on(before, fact) { "on" } else { "off" };
                        fields_map.insert(argument.to_owned(), json!(old_toggle));
                    }
                }
            }
            let is_whole = args.set_config.is_empty();
            AddedReport::new(
                format!("changed the {word} `{signature}`"),
                routine_probe(signature, true),
                undo_with(
                    tool_call(undo_fields, "sets the old options").filter(|_| is_whole),
                    "set the old options again; the old definition stands in details.before",
                ),
            )
            .detail("before", json!(definition))
        }
        RoutineOperation::Rename => {
            let new = with_name(name, &args.new_name);
            renamed_report(
                call,
                ROUTINE,
                word,
                signature,
                &args.new_name,
                json!({"operation": "rename", "name": quoted_name(&new), "kind": word, "arguments": input_arguments(args), "new_name": name.name}),
                routine_probe(&signature.replacen(&name.sql(), &new.sql(), 1), true),
            )
        }
        RoutineOperation::Drop if before.is_empty() => unchanged_report(
            &format!("there was no {word} `{signature}`"),
            routine_probe(signature, false),
        ),
        RoutineOperation::Drop => AddedReport::new(
            format!("dropped the {word} `{signature}`"),
            routine_probe(signature, false),
            undo_with(
                routine_recreate_fields(&quoted_name(name), before, false)
                    .and_then(|fields| tool_call(fields, "makes the same routine again")),
                format!(
                    "make it again from details.dropped; its grants do not come back{}",
                    if args.cascade { GONE_WITH_CASCADE } else { "" }
                ),
            ),
        )
        .detail("dropped", json!(definition)),
    }
}

const TRIGGER_STATE_SQL: &str = "pg_catalog.jsonb_build_object('definition', pg_catalog.pg_get_triggerdef(t.oid, true), 'enabled', t.tgenabled, 'type', t.tgtype::integer, \
     'function', (SELECT pg_catalog.format('%I.%I', n.nspname, p.proname) FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE p.oid = t.tgfoid), \
     'plain', t.tgnargs = 0 AND t.tgqual IS NULL AND t.tgoldtable IS NULL AND t.tgnewtable IS NULL AND t.tgconstraint = 0 AND pg_catalog.cardinality(t.tgattr::smallint[]) = 0)::text";

fn trigger_row(table: &QualifiedName, name: &str) -> String {
    format!(
        "FROM pg_catalog.pg_trigger t WHERE NOT t.tgisinternal AND t.tgname = {} AND t.tgrelid = {}",
        quote_literal(name),
        relation_oid_sql(table)
    )
}

pub(crate) async fn trigger_before(
    call: &Call,
    table: Option<&QualifiedName>,
    args: &TriggerArgs,
) -> JsonObject {
    let sql = match table {
        Some(table) => format!(
            "SELECT {TRIGGER_STATE_SQL} {}",
            trigger_row(table, &args.name)
        ),
        None => format!(
            "SELECT pg_catalog.jsonb_build_object('event', e.evtevent, 'enabled', e.evtenabled, 'tags', pg_catalog.to_jsonb(e.evttags), \
             'function', (SELECT pg_catalog.format('%I.%I', n.nspname, p.proname) FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE p.oid = e.evtfoid))::text \
             FROM pg_catalog.pg_event_trigger e WHERE e.evtname = {}",
            quote_literal(&args.name)
        ),
    };
    read_state(call, &sql, &args.transaction, args.dry_run).await
}

const ROW_BIT: i64 = 1;
const BEFORE_BIT: i64 = 2;
const INSTEAD_OF_BIT: i64 = 64;
const EVENT_BITS: [(i64, &str); 4] = [
    (4, "insert"),
    (16, "update"),
    (8, "delete"),
    (32, "truncate"),
];

pub(super) fn trigger_recreate_fields(
    table: &QualifiedName,
    name: &str,
    trigger_state: &JsonObject,
) -> Option<Value> {
    let bits = trigger_state.get("type").and_then(Value::as_i64)?;
    let events: Vec<&str> = EVENT_BITS
        .iter()
        .filter(|(bit, _)| bits & bit != 0)
        .map(|(_, word)| *word)
        .collect();
    let timing = if bits & INSTEAD_OF_BIT != 0 {
        "instead_of"
    } else if bits & BEFORE_BIT != 0 {
        "before"
    } else {
        "after"
    };
    is_on(trigger_state, "plain").then(|| {
        json!({
            "operation": "create", "name": name, "table": quoted_name(table), "timing": timing,
            "events": events, "for_each_row": bits & ROW_BIT != 0, "function": field(trigger_state, "function"),
        })
    })
}

fn state_call(
    call: &Call,
    table: Option<&QualifiedName>,
    name: &str,
    letter: &str,
) -> Option<TypedCall> {
    let fields = match letter {
        "D" => json!({"operation": "disable"}),
        "R" => json!({"operation": "enable", "enable_mode": "replica"}),
        "A" => json!({"operation": "enable", "enable_mode": "always"}),
        _ => json!({"operation": "enable", "enable_mode": "origin"}),
    };
    let mut fields = fields;
    if let Some(fields_map) = fields.as_object_mut() {
        fields_map.insert("name".to_owned(), json!(name));
        if let Some(table) = table {
            fields_map.insert("table".to_owned(), json!(quoted_name(table)));
        }
    }
    call_with(call, TRIGGER, fields, "sets it back")
}

pub(crate) fn trigger(
    call: &Call,
    table: Option<&QualifiedName>,
    args: &TriggerArgs,
    before: &JsonObject,
) -> AddedReport {
    let name = args.name.as_str();
    let event_probe = |is_there: bool| {
        probe(
            format!(
                "SELECT (EXISTS (SELECT 1 FROM pg_catalog.pg_event_trigger e WHERE e.evtname = {}))::text",
                quote_literal(name)
            ),
            Some(if is_there { "true" } else { "false" }),
            "pg_event_trigger shows the new state",
        )
    };
    let Some(table) = table else {
        return match args.operation {
            TriggerOperation::CreateEvent => AddedReport::new(
                format!("made the event trigger `{name}`"),
                event_probe(true),
                drop_undo(
                    call,
                    TRIGGER,
                    json!({"operation": "drop_event", "name": name}),
                    "event trigger",
                ),
            ),
            _ if before.is_empty() => unchanged_report(
                &format!("there was no event trigger `{name}`"),
                event_probe(false),
            ),
            TriggerOperation::Enable | TriggerOperation::Disable => {
                let is_enabled = args.operation == TriggerOperation::Enable;
                AddedReport::new(
                    format!(
                        "{} the event trigger `{name}`",
                        if is_enabled { "enabled" } else { "disabled" }
                    ),
                    probe(
                        format!(
                            "SELECT (e.evtenabled <> 'D')::text FROM pg_catalog.pg_event_trigger e WHERE e.evtname = {}",
                            quote_literal(name)
                        ),
                        Some(if is_enabled { "true" } else { "false" }),
                        "pg_event_trigger shows the new state",
                    ),
                    undo_with(
                        state_call(call, None, name, field(before, "enabled")),
                        "set it back to its old state",
                    ),
                )
            }
            _ => AddedReport::new(
                format!("dropped the event trigger `{name}`"),
                event_probe(false),
                undo_with(
                    call_with(
                        call,
                        TRIGGER,
                        json!({"operation": "create_event", "name": name, "event": field(before, "event"), "tags": text_list(before, "tags"), "function": field(before, "function")}),
                        "makes it again",
                    ),
                    "make it again",
                ),
            ),
        };
    };
    let shown = format!("{}.{}", table.schema, table.name);
    let there = |name: &str, is_there: bool| {
        probe(
            format!(
                "SELECT (EXISTS (SELECT 1 {}))::text",
                trigger_row(table, name)
            ),
            Some(if is_there { "true" } else { "false" }),
            format!(
                "pg_trigger {} `{name}`",
                if is_there { "lists" } else { "no longer lists" }
            ),
        )
    };
    let again = |should_replace: bool| {
        trigger_recreate_fields(table, name, before).and_then(|mut fields| {
            if let Some(fields_map) = fields.as_object_mut() {
                fields_map.insert("or_replace".to_owned(), json!(should_replace));
            }
            call_with(call, TRIGGER, fields, "makes the old trigger again")
        })
    };
    let definition = field(before, "definition");
    match args.operation {
        TriggerOperation::Create if !before.is_empty() => AddedReport::new(
            format!("replaced the trigger `{name}` on `{shown}`"),
            there(name, true),
            undo_with(again(true), format!("before, it was: {definition}")),
        ),
        TriggerOperation::Create => AddedReport::new(
            format!("made the trigger `{name}` on `{shown}`"),
            there(name, true),
            drop_undo(
                call,
                TRIGGER,
                json!({"operation": "drop", "name": name, "table": quoted_name(table)}),
                "trigger",
            ),
        ),
        TriggerOperation::Drop if before.is_empty() => unchanged_report(
            &format!("`{shown}` had no trigger `{name}`"),
            there(name, false),
        ),
        TriggerOperation::Drop => AddedReport::new(
            format!("dropped the trigger `{name}` of `{shown}`"),
            there(name, false),
            undo_with(again(false), format!("make it again: {definition}")),
        )
        .detail("dropped", json!(definition)),
        TriggerOperation::Rename => renamed_report(
            call,
            TRIGGER,
            "trigger",
            name,
            &args.new_name,
            json!({"operation": "rename", "name": args.new_name, "table": quoted_name(table), "new_name": name}),
            there(&args.new_name, true),
        ),
        TriggerOperation::Enable | TriggerOperation::Disable => {
            let is_enabled = args.operation == TriggerOperation::Enable;
            AddedReport::new(
                format!(
                    "{} the trigger `{name}` of `{shown}`",
                    if is_enabled { "enabled" } else { "disabled" }
                ),
                probe(
                    format!(
                        "SELECT (t.tgenabled <> 'D')::text {}",
                        trigger_row(table, name)
                    ),
                    Some(if is_enabled { "true" } else { "false" }),
                    "pg_trigger shows the new state",
                ),
                undo_with(
                    state_call(call, Some(table), name, field(before, "enabled")),
                    "set it back to its old state",
                ),
            )
        }
        TriggerOperation::CreateEvent | TriggerOperation::DropEvent => AddedReport::new(
            "changed the event trigger",
            known_check(true, "PostgreSQL ended the statement without an error"),
            no_undo("run the opposite operation"),
        ),
    }
}
