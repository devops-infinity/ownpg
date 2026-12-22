use std::collections::HashMap;
use std::sync::Mutex;

use rmcp::ErrorData as McpError;
use rmcp::model::{DetailedTask, InputResponses, Task};
use rmcp::task_manager::{TaskContext, TaskFuture, TaskManager, TaskOptions};

const TTL_MS: u64 = 3_600_000;
const POLL_MS: u64 = 2_000;
const MAX_OWNED_TASKS: usize = 1024;
const TASK_TOOLS: [&str; 8] = [
    "pg_dump",
    "pg_dumpall_globals",
    "pg_restore",
    "pg_basebackup",
    "pg_upgrade_check",
    "pg_upgrade",
    "pg_copy_objects",
    "pg_vacuum",
];

#[must_use]
pub fn is_task_tool(name: &str) -> bool {
    TASK_TOOLS.contains(&name)
}

pub struct TaskHub {
    manager: TaskManager,
    owners: Mutex<HashMap<String, String>>,
}

impl std::fmt::Debug for TaskHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskHub").finish_non_exhaustive()
    }
}

impl Default for TaskHub {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskHub {
    pub fn new() -> Self {
        Self {
            manager: TaskManager::new(),
            owners: Mutex::new(HashMap::new()),
        }
    }

    pub fn start<F>(&self, caller: &str, work: F) -> Task
    where
        F: FnOnce(TaskContext) -> TaskFuture,
    {
        let options = TaskOptions::new()
            .with_ttl_ms(TTL_MS)
            .with_poll_interval_ms(POLL_MS)
            .with_status_message("running");
        let task = self.manager.spawn(options, work);
        if let Ok(mut owners) = self.owners.lock() {
            if owners.len() >= MAX_OWNED_TASKS {
                let finished: Vec<String> = owners
                    .keys()
                    .filter(|task_id| self.manager.get_task(task_id).is_err())
                    .cloned()
                    .collect();
                for task_id in finished {
                    owners.remove(&task_id);
                }
            }
            owners.insert(task.task_id.clone(), caller.to_owned());
        }
        task
    }

    pub fn get(&self, caller: &str, task_id: &str) -> Result<DetailedTask, McpError> {
        self.check(caller, task_id)?;
        self.manager.get_task(task_id)
    }

    pub fn cancel(&self, caller: &str, task_id: &str) -> Result<(), McpError> {
        self.check(caller, task_id)?;
        self.manager.cancel_task(task_id)
    }

    pub fn update(
        &self,
        caller: &str,
        task_id: &str,
        responses: InputResponses,
    ) -> Result<(), McpError> {
        self.check(caller, task_id)?;
        self.manager.update_task(task_id, responses)
    }

    fn check(&self, caller: &str, task_id: &str) -> Result<(), McpError> {
        let owners = self
            .owners
            .lock()
            .map_err(|_| McpError::internal_error("the task list is unavailable", None))?;
        match owners.get(task_id) {
            Some(owner) if owner == caller => Ok(()),
            _ => Err(McpError::invalid_params(
                "no task is served at that id for this caller",
                None,
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::CallToolResult;

    fn work() -> TaskFuture {
        Box::pin(async {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            Ok(CallToolResult::structured(serde_json::json!({"ok": true})))
        })
    }

    #[tokio::test]
    async fn a_task_is_readable_and_cancellable_only_by_its_caller() {
        let hub = TaskHub::new();
        let task = hub.start("owner", |_context| work());
        let id = task.task_id.clone();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(hub.get("owner", &id).is_ok());
        assert!(hub.get("other", &id).is_err());
        assert!(hub.cancel("other", &id).is_err());
    }

    #[test]
    fn only_the_long_tools_run_as_tasks() {
        assert!(is_task_tool("pg_vacuum"));
        assert!(is_task_tool("pg_dump"));
        assert!(is_task_tool("pg_upgrade"));
        assert!(is_task_tool("pg_copy_objects"));
        assert!(!is_task_tool("pg_run_query"));
    }
}
