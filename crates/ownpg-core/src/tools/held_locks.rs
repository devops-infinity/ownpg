use serde_json::json;

use super::{Call, Remark};
use crate::engine::{LockOwner, SessionLock, name_locks, release_statement};
use crate::notices::NoticeCall;
use crate::tool_specs;

#[must_use]
pub(crate) fn remark(
    database: &str,
    served_database: &str,
    locks: &[SessionLock],
) -> (Remark, NoticeCall) {
    let named = name_locks(locks);
    let release = release_statement(locks);
    let (it, place) = (
        if locks.len() == 1 {
            "it is"
        } else {
            "they are"
        },
        if database == served_database {
            String::new()
        } else {
            format!(" in the database {database}")
        },
    );
    let mut arguments = json!({ "sql": release });
    if database != served_database
        && let Some(fields) = arguments.as_object_mut()
    {
        fields.insert(super::DATABASE_ARGUMENT.to_owned(), json!(database));
    }
    let tool = tool_specs::PG_RUN_WRITE.name;
    let call = NoticeCall::new(tool, &arguments, "releases what is held");
    let remark = Remark::new(format!(
            "this caller holds {named}{place} until {it} released, the session ends, or the server stops; {tool} with `{release}` gives the lock back"
    ))
    .with_next_call(call.clone());
    (remark, call)
}

pub(super) fn remarks_for(call: &Call) -> Vec<Remark> {
    let owner = LockOwner::of_the_call(&call.principal);
    let databases = &call.context.databases;
    let served_database = &databases.served().settings().database.value;
    databases
        .session_locks_of(&owner)
        .iter()
        .map(|(database, locks)| {
            let (remark, _) = remark(database, served_database, locks);
            remark.offering_only(&|spec| call.may_call(spec))
        })
        .collect()
}
