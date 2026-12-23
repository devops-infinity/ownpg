use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use tokio::process::{Child, Command};

pub const STARTER_WORD: &str = "start-tied-program";
const TIED_PROGRAMS: [&str; 5] = [
    "pg_dump",
    "pg_dumpall",
    "pg_restore",
    "pg_basebackup",
    "psql",
];

static CAN_START_TIED: AtomicBool = AtomicBool::new(false);

pub fn this_program_is_a_starter() {
    CAN_START_TIED.store(cfg!(target_os = "linux"), Ordering::Relaxed);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartedProgram {
    pub name: String,
    pub pid: u32,
    pub(crate) started_at: Option<String>,
    pub(crate) is_tied: bool,
}

impl StartedProgram {
    pub(crate) fn of(name: &str, child: &Child) -> Option<Self> {
        let pid = child.id()?;
        Some(Self {
            name: name.to_owned(),
            pid,
            started_at: start_mark(pid),
            is_tied: is_tied(name),
        })
    }

    pub(crate) fn is_running(&self) -> bool {
        self.started_at.is_some() && start_mark(self.pid) == self.started_at
    }
}

fn is_tied(name: &str) -> bool {
    CAN_START_TIED.load(Ordering::Relaxed) && TIED_PROGRAMS.contains(&name)
}

#[cfg(target_os = "linux")]
fn start_mark(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, after_the_name) = stat.rsplit_once(')')?;
    let mut fields = after_the_name.split_whitespace();
    if matches!(fields.next(), Some("Z" | "X")) {
        return None;
    }
    fields.nth(18).map(str::to_owned)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn start_mark(pid: u32) -> Option<String> {
    let listed = std::process::Command::new("/bin/ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&listed.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

#[cfg(not(unix))]
fn start_mark(_pid: u32) -> Option<String> {
    None
}

pub(crate) async fn start(name: &str, command: Command) -> std::io::Result<Child> {
    let mut command = command;
    #[cfg(target_os = "linux")]
    if is_tied(name) {
        match linux::spawn_tied(command).await {
            Ok(child) => return child,
            Err(untouched) => command = *untouched,
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = name;
    command.spawn()
}

#[cfg(target_os = "linux")]
pub use linux::become_the_program;

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::OsString;
    use std::sync::OnceLock;
    use std::sync::mpsc::{Sender, channel};

    use tokio::process::{Child, Command};
    use tokio::sync::oneshot;

    use super::STARTER_WORD;

    const OWN_PROGRAM: &str = "/proc/self/exe";

    type Start = Box<dyn FnOnce() + Send>;

    fn lasting_thread() -> Option<&'static Sender<Start>> {
        static THREAD: OnceLock<Option<Sender<Start>>> = OnceLock::new();
        THREAD
            .get_or_init(|| {
                let (sender, starts) = channel::<Start>();
                std::thread::Builder::new()
                    .name("ownpg-programs".to_owned())
                    .spawn(move || {
                        for start in starts {
                            start();
                        }
                    })
                    .ok()
                    .map(|_| sender)
            })
            .as_ref()
    }

    fn through_the_starter(command: &Command) -> Command {
        let wanted = command.as_std();
        let mut tied = Command::new(OWN_PROGRAM);
        tied.arg(STARTER_WORD)
            .arg(std::process::id().to_string())
            .arg(wanted.get_program())
            .args(wanted.get_args());
        tied.env_clear();
        for (name, setting) in wanted.get_envs() {
            if let Some(setting) = setting {
                tied.env(name, setting);
            }
        }
        if let Some(folder) = wanted.get_current_dir() {
            tied.current_dir(folder);
        }
        tied.stdin(std::process::Stdio::null());
        tied.stdout(std::process::Stdio::piped());
        tied.stderr(std::process::Stdio::piped());
        tied.kill_on_drop(true);
        tied
    }

    pub(super) async fn spawn_tied(
        command: Command,
    ) -> Result<std::io::Result<Child>, Box<Command>> {
        let Some(thread) = lasting_thread().filter(|_| std::path::Path::new(OWN_PROGRAM).exists())
        else {
            return Err(Box::new(command));
        };
        let mut tied = through_the_starter(&command);
        let runtime = tokio::runtime::Handle::current();
        let (answer, started) = oneshot::channel();
        let start: Start = Box::new(move || {
            let _inside = runtime.enter();
            let _ = answer.send(tied.spawn());
        });
        if thread.send(start).is_err() {
            return Err(Box::new(command));
        }
        started.await.map_err(|_| Box::new(command))
    }

    pub fn become_the_program(arguments: impl IntoIterator<Item = OsString>) -> Option<String> {
        use std::os::unix::process::CommandExt as _;

        let mut arguments = arguments.into_iter().skip(1);
        if arguments.next()?.to_str() != Some(STARTER_WORD) {
            return None;
        }
        let parent = arguments.next()?.to_str()?.parse::<i32>().ok()?;
        let program = arguments.next()?;
        if let Err(error) =
            rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::TERM))
        {
            tracing::debug!(%error, "the program does not end with OwnPG");
        }
        let has_parent =
            rustix::process::getppid().is_some_and(|now| now.as_raw_nonzero().get() == parent);
        if !has_parent {
            return Some("the server that wanted this program has ended".to_owned());
        }
        let error = std::process::Command::new(&program).args(arguments).exec();
        Some(format!("{} could not start: {error}", program.display()))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_process_is_known_by_its_start_and_gone_after_its_end() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let started = StartedProgram {
            name: "sleep".to_owned(),
            pid: child.id(),
            started_at: start_mark(child.id()),
            is_tied: false,
        };
        assert!(started.is_running());
        let reused = StartedProgram {
            started_at: Some("1".to_owned()),
            ..started.clone()
        };
        assert!(!reused.is_running(), "another process with the same number");
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!started.is_running());
    }

    #[test]
    fn only_the_starter_word_starts_a_program() {
        let words = |words: &[&str]| -> Vec<std::ffi::OsString> {
            words.iter().map(std::ffi::OsString::from).collect()
        };
        assert_eq!(become_the_program(words(&["ownpg", "serve"])), None);
        assert_eq!(become_the_program(words(&["ownpg"])), None);
        assert!(
            become_the_program(words(&["ownpg", STARTER_WORD, "1", "/bin/true"]))
                .unwrap()
                .contains("has ended")
        );
    }
}
