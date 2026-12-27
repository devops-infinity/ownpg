use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use rmcp::ErrorData as McpError;
use rmcp::model::{DetailedTask, InputResponses, Task};
use rmcp::task_manager::{TaskContext, TaskFuture, TaskManager, TaskOptions};
use tokio::time::Instant;

const KEPT_AFTER_THE_END: Duration = Duration::from_secs(3_600);
const POLL_MS: u64 = 2_000;
const MAX_KEPT_TASKS: usize = 1024;
const TASK_GONE: &str = "this caller has no task with that id: the id is unknown, the task belongs to another caller, it ended more than an hour ago, or the server restarted since. pg_doctor lists the work that was cut off; look at what is there before you send the call again.";
const TASK_TOOLS: [&str; 11] = [
    "pg_dump",
    "pg_dumpall_globals",
    "pg_restore",
    "pg_basebackup",
    "pg_upgrade_check",
    "pg_upgrade",
    "pg_copy_objects",
    "pg_vacuum",
    "pg_backup_run",
    "pg_restore_rehearsal",
    "pg_migration_apply",
];

#[must_use]
pub fn is_task_tool(name: &str) -> bool {
    TASK_TOOLS.contains(&name)
}

struct HeldTask {
    owner: String,
    manager: TaskManager,
    started: Instant,
    ended: Arc<OnceLock<Instant>>,
}

struct MarkedAtItsEnd(Arc<OnceLock<Instant>>);

impl Drop for MarkedAtItsEnd {
    fn drop(&mut self) {
        let _ = self.0.set(Instant::now());
    }
}

impl HeldTask {
    fn ended_at(&self) -> Option<Instant> {
        self.ended.get().copied()
    }

    fn is_still_kept(&self) -> bool {
        self.ended_at()
            .is_none_or(|ended| ended.elapsed() < KEPT_AFTER_THE_END)
    }

    fn ttl_ms(&self) -> Option<u64> {
        let ended = self.ended_at()?;
        let whole = ended.duration_since(self.started) + KEPT_AFTER_THE_END;
        Some(u64::try_from(whole.as_millis()).unwrap_or(u64::MAX))
    }
}

pub struct TaskHub {
    tasks: Mutex<HashMap<String, HeldTask>>,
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
            tasks: Mutex::new(HashMap::new()),
        }
    }

    fn kept(&self) -> MutexGuard<'_, HashMap<String, HeldTask>> {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        tasks.retain(|_, task| task.is_still_kept());
        tasks
    }

    #[must_use]
    pub fn running_count(&self) -> usize {
        self.kept()
            .values()
            .filter(|task| task.ended_at().is_none())
            .count()
    }

    pub fn start<F>(&self, caller: &str, work: F) -> Task
    where
        F: FnOnce(TaskContext) -> TaskFuture,
    {
        let options = TaskOptions::new()
            .with_ttl_ms(None)
            .with_poll_interval_ms(POLL_MS)
            .with_status_message("running");
        let manager = TaskManager::new();
        let ended = Arc::new(OnceLock::new());
        let mark = MarkedAtItsEnd(Arc::clone(&ended));
        let started = Instant::now();
        let task = manager.spawn(options, move |context| {
            let running = work(context);
            Box::pin(async move {
                let _mark = mark;
                running.await
            })
        });
        let mut tasks = self.kept();
        if tasks.len() >= MAX_KEPT_TASKS {
            let oldest = tasks
                .iter()
                .filter_map(|(id, task)| Some((task.ended_at()?, id.clone())))
                .min_by_key(|(ended, _)| *ended);
            if let Some((_, id)) = oldest {
                tasks.remove(&id);
            }
        }
        tasks.insert(
            task.task_id.clone(),
            HeldTask {
                owner: caller.to_owned(),
                manager,
                started,
                ended,
            },
        );
        task
    }

    pub fn get(&self, caller: &str, task_id: &str) -> Result<DetailedTask, McpError> {
        let (manager, ttl_ms) = self.held(caller, task_id)?;
        let mut found = manager.get_task(task_id).map_err(|_| task_gone())?;
        found.task.ttl_ms = ttl_ms;
        Ok(found)
    }

    pub fn cancel(&self, caller: &str, task_id: &str) -> Result<(), McpError> {
        let (manager, _) = self.held(caller, task_id)?;
        manager.cancel_task(task_id).map_err(|_| task_gone())
    }

    pub fn update(
        &self,
        caller: &str,
        task_id: &str,
        responses: InputResponses,
    ) -> Result<(), McpError> {
        let (manager, _) = self.held(caller, task_id)?;
        manager
            .update_task(task_id, responses)
            .map_err(|_| task_gone())
    }

    fn held(&self, caller: &str, task_id: &str) -> Result<(TaskManager, Option<u64>), McpError> {
        self.kept()
            .get(task_id)
            .filter(|task| task.owner == caller)
            .map(|task| (task.manager.clone(), task.ttl_ms()))
            .ok_or_else(task_gone)
    }
}

fn task_gone() -> McpError {
    McpError::invalid_params(TASK_GONE, None)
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

    #[tokio::test(start_paused = true)]
    async fn a_task_lives_as_long_as_its_work_and_is_kept_one_hour_after_its_end() {
        use rmcp::model::TaskStatus;
        let hours = |count: u64| Duration::from_secs(3_600 * count);
        let hub = TaskHub::new();
        let task = hub.start("owner", move |_context| {
            Box::pin(async move {
                tokio::time::sleep(hours(5)).await;
                Ok(CallToolResult::structured(serde_json::json!({"ok": true})))
            })
        });
        let id = task.task_id;
        tokio::time::sleep(hours(4)).await;
        let running = hub.get("owner", &id).unwrap();
        assert_eq!(running.status(), TaskStatus::Working);
        assert_eq!(running.task.ttl_ms, None, "nothing ends work that runs");
        assert_eq!(hub.running_count(), 1);
        tokio::time::sleep(hours(1) + Duration::from_secs(1_800)).await;
        let done = hub.get("owner", &id).unwrap();
        assert_eq!(done.status(), TaskStatus::Completed);
        let ttl_ms = done.task.ttl_ms.unwrap();
        assert!((21_600_000..21_600_100).contains(&ttl_ms), "{ttl_ms}");
        assert_eq!(hub.running_count(), 0);
        tokio::time::sleep(hours(1)).await;
        let gone = hub.get("owner", &id).unwrap_err();
        let unknown = hub.get("owner", "nope").unwrap_err();
        assert_eq!(gone, unknown, "one answer for every id that is gone");
        for part in [
            "another caller",
            "restarted",
            "pg_doctor",
            "before you send",
        ] {
            assert!(gone.message.contains(part), "{gone:?}");
        }
    }

    #[test]
    fn only_the_long_tools_run_as_tasks() {
        assert!(is_task_tool("pg_vacuum"));
        assert!(is_task_tool("pg_dump"));
        assert!(is_task_tool("pg_upgrade"));
        assert!(is_task_tool("pg_copy_objects"));
        assert!(is_task_tool("pg_backup_run"));
        assert!(is_task_tool("pg_restore_rehearsal"));
        assert!(is_task_tool("pg_migration_apply"));
        assert!(!is_task_tool("pg_run_query"));
    }
}
