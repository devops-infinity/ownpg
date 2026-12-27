#![allow(clippy::expect_used)]

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::json;

fn program() -> std::process::Command {
    let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin("ownpg"));
    command.env("NO_COLOR", "1").env("TERM", "xterm");
    for variable in [
        "RUST_LOG",
        "RUST_BACKTRACE",
        "CI",
        "GITHUB_ACTIONS",
        "COLUMNS",
        "LINES",
        "FORCE_COLOR",
        "CLICOLOR",
        "CLICOLOR_FORCE",
    ] {
        command.env_remove(variable);
    }
    for (name, _) in std::env::vars() {
        if name.starts_with("OWNPG_") || name.starts_with("PG") {
            command.env_remove(&name);
        }
    }
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("home-of-the-tests");
    for (name, folder) in home_variables(&home) {
        command.env(name, folder);
    }
    command
}

fn home_variables(root: &std::path::Path) -> Vec<(&'static str, std::path::PathBuf)> {
    vec![
        ("HOME", root.to_path_buf()),
        ("USERPROFILE", root.to_path_buf()),
        ("XDG_CONFIG_HOME", root.join("config")),
        ("XDG_DATA_HOME", root.join("data")),
        ("XDG_CACHE_HOME", root.join("cache")),
        ("XDG_STATE_HOME", root.join("state")),
        ("APPDATA", root.join("AppData").join("Roaming")),
        ("LOCALAPPDATA", root.join("AppData").join("Local")),
    ]
}

#[test]
fn no_test_runs_the_program_on_the_real_data_folder() {
    let answer = ownpg()
        .args(["config", "path"])
        .output()
        .expect("the command runs");
    let text = String::from_utf8_lossy(&answer.stdout).into_owned();
    let own_folders: Vec<&str> = text.lines().filter(|line| line.contains('/')).collect();
    assert!(!own_folders.is_empty(), "{text}");
    for line in own_folders {
        assert!(line.contains(env!("CARGO_TARGET_TMPDIR")), "{line}");
    }
}

fn clean_program() -> std::process::Command {
    let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin("ownpg"));
    command.env_clear();
    for name in ["PATH", "LLVM_PROFILE_FILE"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

#[test]
fn a_program_with_a_clean_environment_keeps_the_place_of_its_coverage_file() {
    let kept_variables: Vec<_> = clean_program()
        .get_envs()
        .map(|(name, _)| name.to_owned())
        .collect();
    assert_eq!(
        kept_variables
            .iter()
            .any(|name| name == "LLVM_PROFILE_FILE"),
        std::env::var_os("LLVM_PROFILE_FILE").is_some()
    );
}

fn ownpg() -> Command {
    Command::from_std(program())
}

struct Home {
    directory: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        Self {
            directory: tempfile::tempdir().expect("a temporary home"),
        }
    }

    fn env_vars(&self) -> Vec<(&'static str, std::path::PathBuf)> {
        home_variables(self.directory.path())
    }

    fn apply(&self, command: &mut Command) {
        for (name, env_value) in self.env_vars() {
            command.env(name, env_value);
        }
    }

    fn apply_std(&self, command: &mut std::process::Command) {
        for (name, env_value) in self.env_vars() {
            command.env(name, env_value);
        }
    }
}

struct Live {
    host: String,
    port: String,
    user: String,
    database: String,
    password: Option<String>,
}

fn live() -> Option<Live> {
    let dsn = std::env::var("OWNPG_TEST_DSN")
        .ok()
        .filter(|dsn| !dsn.trim().is_empty())?;
    let layer = ownpg_core::config::libpq::parse_dsn(&dsn)
        .expect("OWNPG_TEST_DSN is a libpq connection string or URI");
    Some(Live {
        host: layer.host.unwrap_or_else(|| "localhost".to_owned()),
        port: layer.port.unwrap_or(5432).to_string(),
        user: layer.user.expect("OWNPG_TEST_DSN names a user"),
        database: layer.dbname.expect("OWNPG_TEST_DSN names a database"),
        password: layer.password.map(|secret| secret.expose().to_owned()),
    })
}

impl Live {
    fn vars(&self) -> Vec<(&'static str, String)> {
        let mut vars = vec![
            ("OWNPG_HOST", self.host.clone()),
            ("OWNPG_PORT", self.port.clone()),
            ("OWNPG_USER", self.user.clone()),
            ("OWNPG_DATABASE", self.database.clone()),
        ];
        if let Some(password) = &self.password {
            vars.push(("OWNPG_PASSWORD", password.clone()));
        }
        vars
    }
}

fn connected(live: &Live, home: &Home) -> Command {
    let mut command = ownpg();
    home.apply(&mut command);
    command.envs(live.vars());
    command
}

#[test]
fn help_goes_to_stdout_and_exits_zero() {
    ownpg()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("Model Context Protocol"))
        .stdout(predicate::str::contains("Exit codes:"))
        .stderr(predicate::str::is_empty());
}

#[test]
fn version_goes_to_stdout_and_exits_zero() {
    ownpg()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::starts_with(format!(
            "ownpg {} (commit ",
            env!("CARGO_PKG_VERSION")
        )))
        .stdout(predicate::str::contains(", built "))
        .stderr(predicate::str::is_empty());
}

#[test]
fn every_subcommand_answers_its_own_help() {
    for command in ["serve", "doctor", "config", "man", "completions"] {
        ownpg()
            .args([command, "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains(command));
    }
}

#[test]
fn an_unknown_flag_is_a_usage_error() {
    ownpg()
        .arg("--not-a-real-flag")
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("--not-a-real-flag"));
}

#[test]
fn no_command_means_serve_and_a_missing_database_is_a_usage_error() {
    let home = Home::new();
    let mut command = ownpg();
    home.apply(&mut command);
    command
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("no database was named"))
        .stderr(predicate::str::contains("--database"));
}

#[test]
fn a_public_http_bind_without_authentication_is_refused_before_connecting() {
    let home = Home::new();
    let mut command = ownpg();
    home.apply(&mut command);
    command
        .args([
            "serve",
            "--http",
            "--bind",
            "0.0.0.0:0",
            "--auth",
            "none",
            "-d",
            "app",
        ])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("--auth"))
        .stderr(predicate::str::contains("code: config.invalid"));
    let mut bearer = ownpg();
    home.apply(&mut bearer);
    bearer
        .args([
            "serve",
            "--http",
            "--bind",
            "0.0.0.0:0",
            "--auth",
            "bearer",
            "-d",
            "app",
        ])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("OWNPG_BEARER_TOKENS"))
        .stderr(predicate::str::contains("code: config.invalid"));
}

#[test]
fn config_path_and_init_write_under_the_config_directory() {
    let home = Home::new();
    let mut path = ownpg();
    home.apply(&mut path);
    let printed = path.args(["config", "path"]).assert().success();
    let text = String::from_utf8_lossy(&printed.get_output().stdout).into_owned();
    assert!(text.contains("profiles.toml"), "{text}");
    assert!(text.contains("Data:"), "{text}");
    assert!(text.contains("Logs:"), "{text}");
    let profiles_line = text
        .lines()
        .find(|line| line.starts_with("Profile file: "))
        .expect("a profiles line");
    assert!(
        profiles_line.contains(&home.directory.path().display().to_string()),
        "the config path must sit under the isolated home on every platform: {profiles_line}"
    );

    let mut json_path = ownpg();
    home.apply(&mut json_path);
    json_path
        .args(["config", "path", "--format", "json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"format_version\": 1"))
        .stdout(predicate::str::contains("\"logs\":"));

    let mut dry = ownpg();
    home.apply(&mut dry);
    dry.args(["config", "init", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("format = 1"))
        .stdout(predicate::str::contains("[profiles.local]"));

    let mut init = ownpg();
    home.apply(&mut init);
    init.args(["config", "init"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with(
            "Wrote the starter profile file.\n  File: ",
        ))
        .stdout(predicate::str::contains("profiles.toml"))
        .stderr(predicate::str::is_empty());

    let mut again = ownpg();
    home.apply(&mut again);
    again
        .args(["config", "init"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("--force"));

    let mut show = ownpg();
    home.apply(&mut show);
    show.args(["config", "show", "--profile", "local", "--format", "json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"format_version\": 1"))
        .stdout(predicate::str::contains("\"name\": \"database\""))
        .stdout(predicate::str::contains("your-database"));

    let mut unknown = ownpg();
    home.apply(&mut unknown);
    unknown
        .args(["config", "show", "--profile", "nope"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("code: profile.unknown"));
}

fn setting(name: &str, value: &str, source: &str) -> predicates::str::RegexPredicate {
    let name = name.replace('.', "\\.");
    predicate::str::is_match(format!("(?m)^  {name}: +{value} +{source}$")).expect("a pattern")
}

#[test]
fn config_show_masks_a_password_from_the_environment() {
    let home = Home::new();
    let mut show = ownpg();
    home.apply(&mut show);
    show.env("PGPASSWORD", "hunter2")
        .args(["config", "show", "-d", "app"])
        .assert()
        .success()
        .stdout(setting("password", "set", "libpq"))
        .stdout(predicate::str::contains("hunter2").not());
}

#[test]
fn doctor_reports_the_live_connection_in_json_and_text() {
    let Some(live) = live() else {
        return;
    };
    let home = Home::new();
    let mut json = connected(&live, &home);
    let command_output = json
        .args(["doctor", "--format", "json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let verdict: serde_json::Value = serde_json::from_slice(&command_output).expect("json report");
    assert_eq!(verdict["format_version"], 1);
    assert!(
        verdict["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["name"] == "public_schema"),
        "{verdict}"
    );
    assert!(
        verdict["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["name"] == "connection" && check["status"] == "ok"),
        "{verdict}"
    );
    assert_eq!(verdict["report"]["database"], live.database);
    assert_eq!(
        verdict["report"]["tools"].as_array().unwrap().len(),
        ownpg_core::tool_specs::TOOLS.len()
    );

    let mut text = connected(&live, &home);
    text.arg("doctor")
        .assert()
        .success()
        .stdout(predicate::str::is_match("(?m)^  ok +connection ").expect("a pattern"))
        .stdout(predicate::str::is_match("(?m)^Result: (ok|warning)\\. ").expect("a pattern"));

    let mut unreachable = connected(&live, &home);
    unreachable
        .args(["doctor", "--port", "1", "--format", "json"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("\"status\": \"failed\""))
        .stdout(predicate::str::contains("caused by:"));
}

#[test]
fn a_database_that_refuses_the_connection_exits_with_the_external_class() {
    let home = Home::new();
    let mut serve = ownpg();
    home.apply(&mut serve);
    serve
        .args([
            "serve",
            "-d",
            "app",
            "--host",
            "127.0.0.1",
            "--port",
            "1",
            "--no-input",
        ])
        .assert()
        .code(5)
        .stderr(predicate::str::contains("code: connect.failed"));
}

#[test]
fn a_port_of_zero_is_a_usage_error() {
    ownpg()
        .args(["serve", "-d", "app", "--port", "0"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("--port"));
}

#[cfg(unix)]
#[test]
fn a_closed_stdout_pipe_ends_the_manual_without_an_error() {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = program()
        .arg("man")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the manual command starts");
    drop(child.stdout.take());
    let status = child.wait().expect("the child exits");
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        pipe.read_to_string(&mut stderr)
            .expect("stderr is readable");
    }
    assert!(status.success(), "status {status}, stderr: {stderr}");
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn serve_answers_a_client_over_stdio_and_stops_on_eof() {
    let Some(live) = live() else {
        return;
    };
    let home = Home::new();
    let mut command = clean_program();
    home.apply_std(&mut command);
    command.envs(live.vars());
    command.args(["serve", "--mode", "read-only"]);
    command.stdin(std::process::Stdio::piped());
    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::piped());
    let mut child = command.spawn().expect("the server starts");
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        use std::io::BufRead;
        let mut lines = Vec::new();
        for line in std::io::BufReader::new(stdout).lines() {
            match line {
                Ok(line) => lines.push(line),
                Err(_) => break,
            }
        }
        lines
    });
    use std::io::Write;
    writeln!(
        stdin,
        "{}",
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "cli-test", "version": "0"}}})
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "pg_run_query", "arguments": {"sql": "SELECT 1 AS one"}}})
    )
    .unwrap();
    stdin.flush().unwrap();
    drop(stdin);
    let started = std::time::Instant::now();
    let status = child.wait().expect("the server exits");
    assert!(status.success(), "{status:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    let lines = reader.join().unwrap();
    let responses: Vec<serde_json::Value> = lines
        .iter()
        .map(|line| serde_json::from_str(line).expect("json-rpc lines only"))
        .collect();
    let by_id = |id: u64| {
        responses
            .iter()
            .find(|answer| answer["id"] == id)
            .cloned()
            .unwrap()
    };
    assert_eq!(by_id(1)["result"]["protocolVersion"], "2025-11-25");
    let tools = by_id(2)["result"]["tools"].as_array().unwrap().clone();
    assert!(tools.iter().any(|tool| tool["name"] == "pg_run_query"));
    assert!(!tools.iter().any(|tool| tool["name"] == "pg_run_write"));
    assert_eq!(by_id(3)["result"]["structuredContent"]["rows"][0][0], 1);
    let audit_directory_entries =
        std::fs::read_dir(home.directory.path().join("data").join("ownpg")).unwrap();
    let audit = audit_directory_entries
        .flatten()
        .map(|directory_entry| directory_entry.path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .expect("an audit file");
    let log_text = std::fs::read_to_string(audit).unwrap();
    assert!(log_text.contains("\"tool\":\"pg_run_query\""));
}

#[cfg(unix)]
#[test]
fn serve_stops_on_sigint_while_stdin_stays_open() {
    use std::io::{BufRead, BufReader, Write};
    let Some(live) = live() else {
        return;
    };
    let home = Home::new();
    let mut command = clean_program();
    home.apply_std(&mut command);
    command.envs(live.vars());
    command.args(["serve", "--mode", "read-only"]);
    command.stdin(std::process::Stdio::piped());
    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::piped());
    let mut child = command.spawn().expect("the server starts");
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    writeln!(
        stdin,
        "{}",
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "cli-test", "version": "0"}}})
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut reply = String::new();
    BufReader::new(stdout)
        .read_line(&mut reply)
        .expect("the handshake reply is readable");
    assert!(reply.contains("\"result\""), "{reply}");
    let signalled = std::process::Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .expect("kill runs");
    assert!(signalled.success());
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("the child state is readable") {
            break status;
        }
        if started.elapsed() > std::time::Duration::from_secs(5) {
            child.kill().ok();
            panic!("the server did not stop within 5s of SIGINT while stdin stayed open");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        use std::io::Read;
        pipe.read_to_string(&mut stderr).ok();
    }
    assert!(status.success(), "{status:?} stderr: {stderr}");
    drop(stdin);
}

#[test]
fn a_missing_shell_name_is_a_usage_error() {
    ownpg()
        .arg("completions")
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("<SHELL>"));
}

#[test]
fn the_completion_script_is_written_for_every_shell_offered() {
    for shell in ["bash", "elvish", "fish", "powershell", "zsh"] {
        ownpg()
            .args(["completions", shell])
            .assert()
            .success()
            .stdout(predicate::str::contains("ownpg"))
            .stderr(predicate::str::is_empty());
    }
}

#[test]
fn the_skill_is_printed_for_an_agent() {
    ownpg()
        .arg("skill")
        .assert()
        .success()
        .stdout(predicate::str::contains("# OwnPG"))
        .stderr(predicate::str::is_empty());
}

fn at_home(home: &Home, words: &[&str]) -> Command {
    let mut command = ownpg();
    home.apply(&mut command);
    command.args(words);
    command
}

fn skill_file(home: &Home, folder: &str) -> std::path::PathBuf {
    home.directory
        .path()
        .join(folder)
        .join("skills")
        .join("ownpg")
        .join("SKILL.md")
}

fn make_tool_folder(home: &Home, folder: &str) {
    std::fs::create_dir(home.directory.path().join(folder)).expect("a tool folder");
}

fn switch_status(home: &Home, variable: Option<&str>) -> serde_json::Value {
    let mut command = at_home(
        home,
        &["skill", "auto-install", "status", "--format", "json"],
    );
    if let Some(setting) = variable {
        command.env("OWNPG_SKILL_AUTO_INSTALL", setting);
    }
    let answer = command.assert().success().get_output().stdout.clone();
    serde_json::from_slice(&answer).expect("the status is JSON")
}

fn start_serve(home: &Home) -> Command {
    at_home(
        home,
        &[
            "serve",
            "-d",
            "app",
            "--host",
            "127.0.0.1",
            "--port",
            "1",
            "--no-input",
        ],
    )
}

#[test]
fn skill_install_auto_writes_nothing_without_a_tool_folder() {
    let home = Home::new();
    at_home(&home, &["skill", "install"])
        .assert()
        .success()
        .stdout(predicate::str::contains("nothing was written.\nName the tool to install it anyway:\n  ownpg skill install --to claude\n"));
    assert!(!home.directory.path().join(".claude").exists());
}

#[test]
fn skill_install_replaces_an_edited_copy_and_writes_no_other_file() {
    let home = Home::new();
    let install = ["skill", "install", "--to", "commandcode"];
    at_home(&home, &install)
        .assert()
        .success()
        .stdout(predicate::str::starts_with(
            "Created the commandcode copy of the ownpg skill.\n  File: ",
        ));
    at_home(&home, &install)
        .assert()
        .success()
        .stdout(predicate::str::starts_with(
            "Left the commandcode copy of the ownpg skill as it is",
        ));
    let file = skill_file(&home, ".commandcode");
    std::fs::write(&file, "my own words\n").expect("the edit");
    at_home(
        &home,
        &["skill", "install", "--to", "commandcode", "--dry-run"],
    )
    .assert()
    .success()
    .stdout(predicate::str::contains(
        "Would replace the commandcode copy",
    ));
    assert_eq!(
        std::fs::read_to_string(&file).expect("the copy"),
        "my own words\n"
    );
    at_home(&home, &install)
        .assert()
        .success()
        .stdout(predicate::str::starts_with(
            "Replaced the commandcode copy of the ownpg skill.\n  File: ",
        ));
    let folder = file.parent().expect("the skill folder");
    let names: Vec<_> = std::fs::read_dir(folder)
        .expect("the skill folder")
        .map(|directory_entry| directory_entry.expect("an entry").file_name())
        .collect();
    assert_eq!(names, ["SKILL.md"]);
    assert_ne!(
        std::fs::read_to_string(&file).expect("the new copy"),
        "my own words\n"
    );
    at_home(&home, &["skill", "install", "--force"])
        .assert()
        .failure()
        .code(2);
}

#[test]
fn skill_install_reports_one_bad_folder_and_still_writes_the_others() {
    let home = Home::new();
    for folder in [".claude", ".agents", ".commandcode"] {
        make_tool_folder(&home, folder);
    }
    std::fs::write(
        home.directory.path().join(".agents").join("skills"),
        "a file",
    )
    .expect("a file in the way");
    at_home(&home, &["skill", "install"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("error: "));
    assert!(skill_file(&home, ".claude").is_file());
    assert!(skill_file(&home, ".commandcode").is_file());
    let told = at_home(&home, &["skill", "install", "--format", "json"])
        .assert()
        .code(2)
        .stderr(predicate::str::is_empty());
    let told: serde_json::Value = serde_json::from_slice(&told.get_output().stdout).unwrap();
    assert_eq!(told["is_dry_run"], false, "{told}");
    assert_eq!(told["errors"].as_array().unwrap().len(), 1, "{told}");
    let installs = told["installs"].as_array().unwrap();
    assert_eq!(installs.len(), 2, "{told}");
    for install in installs {
        assert_eq!(install["change"], "unchanged", "{told}");
        assert!(
            install["file"].as_str().unwrap().ends_with("SKILL.md"),
            "{told}"
        );
    }
}

#[test]
fn the_skill_switch_is_written_and_the_environment_variable_wins() {
    let home = Home::new();
    let unset = switch_status(&home, None);
    assert_eq!(unset["auto_install"], "on");
    assert_eq!(unset["decided_by"], "default");
    assert!(unset["switch_file_setting"].is_null());
    at_home(&home, &["skill", "auto-install", "off"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Switched the skill install at startup off.",
        ));
    let off = switch_status(&home, None);
    assert_eq!(off["auto_install"], "off");
    assert_eq!(off["decided_by"], "file");
    let both = switch_status(&home, Some("on"));
    assert_eq!(both["auto_install"], "on");
    assert_eq!(both["decided_by"], "environment");
    assert_eq!(both["variable_setting"], "on");
    assert_eq!(both["switch_file_setting"], "off");
}

#[test]
fn serve_installs_the_skill_until_the_switch_is_off() {
    let home = Home::new();
    make_tool_folder(&home, ".claude");
    at_home(&home, &["skill", "auto-install", "off"])
        .assert()
        .success();
    start_serve(&home).assert().code(5);
    assert!(!skill_file(&home, ".claude").exists());
    at_home(&home, &["skill", "auto-install", "on"])
        .assert()
        .success();
    start_serve(&home)
        .assert()
        .code(5)
        .stderr(predicate::str::contains("installed the ownpg skill at"));
    let file = skill_file(&home, ".claude");
    std::fs::write(&file, "older\n").expect("an older copy");
    start_serve(&home)
        .assert()
        .code(5)
        .stderr(predicate::str::contains("replaced the ownpg skill at"))
        .stderr(predicate::str::contains("ownpg skill auto-install off"));
    start_serve(&home)
        .assert()
        .code(5)
        .stderr(predicate::str::contains("ownpg skill").not());
    assert!(!home.directory.path().join(".agents").exists());
}

#[test]
fn doctor_reports_each_skill_copy_without_a_database() {
    let home = Home::new();
    at_home(&home, &["skill", "install", "--to", "claude"])
        .assert()
        .success();
    at_home(&home, &["doctor"])
        .assert()
        .code(1)
        .stdout(predicate::str::is_match("(?m)^  ok +auto install +on$").expect("a pattern"))
        .stdout(predicate::str::is_match("(?m)^  ok +claude +current$").expect("a pattern"))
        .stdout(predicate::str::contains(
            "\n  No folder here for: agents, commandcode.\n",
        ))
        .stdout(predicate::str::contains(" doctor: 3 ok, 1 failed, "))
        .stdout(predicate::str::contains(
            "\nResult: failed. 3 ok, 1 failed, ",
        ));
    let answer = at_home(&home, &["doctor", "--format", "json"])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let verdict: serde_json::Value = serde_json::from_slice(&answer).expect("json report");
    let agents = verdict["checks"]
        .as_array()
        .expect("the checks")
        .iter()
        .find(|check| check["name"] == "skill_agents")
        .expect("the agents row");
    assert_eq!(agents["status"], "ok");
    assert!(
        agents["detail"]
            .as_str()
            .is_some_and(|detail| detail.starts_with("missing: ")),
        "{agents}"
    );
}

#[test]
fn the_manual_is_written_for_the_tool_and_for_each_command() {
    ownpg()
        .arg("man")
        .assert()
        .success()
        .stdout(predicate::str::contains(".TH ownpg"))
        .stderr(predicate::str::is_empty());
    for command in ["man", "completions"] {
        ownpg()
            .args(["man", command])
            .assert()
            .success()
            .stdout(predicate::str::contains(format!(".TH ownpg-{command}")));
    }
}

#[test]
fn an_unknown_manual_command_carries_its_error_id_and_the_usage_class() {
    ownpg()
        .args(["man", "nope"])
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("error: `nope` is not a command"))
        .stderr(predicate::str::contains(
            "  fix: Use one of: serve, doctor, health, config, audit, man, skill, sbom, update, completions, version.",
        ))
        .stderr(predicate::str::contains("code: command.unknown"));
}

#[test]
fn the_version_command_is_a_record_and_its_json_agrees_with_the_version_flag() {
    let flag = ownpg()
        .arg("--version")
        .output()
        .expect("the version flag runs");
    let line = String::from_utf8_lossy(&flag.stdout).into_owned();
    ownpg()
        .arg("version")
        .assert()
        .success()
        .stdout(
            predicate::str::is_match("^Version:  [^\n]+\nCommit:   [^\n]+\nBuilt:    [^\n]+\n$")
                .expect("a pattern"),
        )
        .stderr(predicate::str::is_empty());
    let answer = ownpg()
        .args(["version", "--format", "json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let document: serde_json::Value = serde_json::from_slice(&answer).expect("the version is JSON");
    assert_eq!(document["format_version"], 1);
    let word = |name: &str| document[name].as_str().expect("a word").to_owned();
    assert_eq!(
        line,
        format!(
            "ownpg {} (commit {}, built {})\n",
            word("version"),
            word("commit"),
            word("built")
        )
    );
}

const ESCAPE: &str = "\u{1b}[";

#[test]
fn the_color_flag_rules_the_output_the_help_and_the_errors() {
    let shows_color = |words: &[&str], variables: &[(&str, &str)]| {
        let answer = ownpg()
            .env_remove("NO_COLOR")
            .envs(variables.iter().copied())
            .args(words)
            .output()
            .expect("the command runs");
        let text = [answer.stdout, answer.stderr].concat();
        String::from_utf8_lossy(&text).contains(ESCAPE)
    };
    let commands: [&[&str]; 6] = [
        &["--help"],
        &["serve", "-h"],
        &["config"],
        &["serve", "--databse", "app"],
        &["man", "nope"],
        &["doctor"],
    ];
    for command in commands {
        let with = |flag: &'static str| [&[flag], command].concat();
        assert!(!shows_color(command, &[]), "{command:?} in a pipe");
        for setting in ["", "0"] {
            let unforced = [("CLICOLOR_FORCE", setting)];
            assert!(!shows_color(command, &unforced), "{command:?} {setting:?}");
        }
        assert!(shows_color(&with("--color=always"), &[]), "{command:?}");
        let forced = [("CLICOLOR_FORCE", "1")];
        assert!(shows_color(command, &forced), "{command:?} with the force");
        assert!(!shows_color(&with("--color=never"), &forced), "{command:?}");
        let refused = [("CLICOLOR_FORCE", "1"), ("NO_COLOR", "1")];
        assert!(!shows_color(command, &refused), "{command:?} with NO_COLOR");
        assert!(
            shows_color(&with("--color=always"), &refused),
            "{command:?} with the flag over NO_COLOR"
        );
    }
}

#[test]
fn a_pipe_is_never_wrapped_also_when_the_shell_exports_a_width() {
    let home = Home::new();
    let run = |words: &[&str], columns: Option<&str>| {
        let mut command = at_home(&home, words);
        if let Some(columns) = columns {
            command.env("COLUMNS", columns);
        }
        let answer = command.output().expect("the command runs");
        String::from_utf8_lossy(&[answer.stdout, answer.stderr].concat()).into_owned()
    };
    let fix = "     fix: Pass `--database <name>`, or set OWNPG_DATABASE or PGDATABASE. A database that stands in a profile counts only when `--profile <name>` or OWNPG_PROFILE chooses that profile.\n";
    assert!(run(&["doctor"], Some("50")).contains(fix));
    for words in [
        &["doctor"][..],
        &["--help"],
        &["--quiet", "serve"],
        &["serve", "--databse", "app"],
    ] {
        assert_eq!(run(words, Some("50")), run(words, None), "{words:?}");
    }
}

#[test]
fn raw_output_carries_no_escape_code_even_when_color_is_forced() {
    let home = Home::new();
    let log_path = home.directory.path().join("audit.jsonl");
    std::fs::write(
        &log_path,
        "{\"v\":1,\"timestamp\":\"2026-02-01T00:00:00Z\"}\n",
    )
    .expect("the log is writable");
    let log_file = log_path.display().to_string();
    let commands: [&[&str]; 18] = [
        &["--version"],
        &["version", "--format", "json"],
        &["config", "show", "-d", "app", "--format", "json"],
        &["config", "path", "--format", "json"],
        &["config", "init", "--dry-run"],
        &["doctor", "--format", "json"],
        &["skill"],
        &["skill", "auto-install", "status", "--format", "json"],
        &["sbom"],
        &["man"],
        &["man", "serve"],
        &["man", "config", "show"],
        &["completions", "bash"],
        &["completions", "elvish"],
        &["completions", "fish"],
        &["completions", "powershell"],
        &["completions", "zsh"],
        &["audit", "export", "--file", &log_file],
    ];
    for words in commands {
        let run = |flags: &[&str], force: Option<&str>| {
            let mut command = at_home(&home, &[flags, words].concat());
            command.env_remove("NO_COLOR");
            if let Some(force) = force {
                command.env("CLICOLOR_FORCE", force);
            }
            command.output().expect("the command runs").stdout
        };
        let plain = run(&[], None);
        assert!(!plain.is_empty(), "{words:?}");
        for forced in [run(&[], Some("1")), run(&["--color", "always"], None)] {
            assert!(!forced.contains(&0x1b), "{words:?}");
            assert_eq!(forced, plain, "{words:?}");
        }
    }
}

#[test]
fn the_text_settings_say_not_set_and_none_and_the_json_keeps_its_words() {
    let home = Home::new();
    at_home(&home, &["config", "show", "-d", "app"])
        .assert()
        .success()
        .stdout(setting("profile", "not set", "built-in default"))
        .stdout(setting("password", "not set", "built-in default"))
        .stdout(setting("mode", "read-write", "built-in default"))
        .stdout(setting("schema_reach", "every schema", "built-in default"))
        .stdout(predicate::str::contains("output/local_5432_IDENTIFIER/app"))
        .stdout(predicate::str::contains(
            "write, transactions, ddl, roles, maintenance, monitoring, host",
        ))
        .stdout(setting("http.trusted_proxies", "none", "built-in default"))
        .stdout(predicate::str::contains("unset").not());
    at_home(&home, &["config", "show", "-d", "unset"])
        .assert()
        .success()
        .stdout(setting("database", "unset", "flag"));
    let answer = at_home(&home, &["config", "show", "-d", "app", "--format", "json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let document: serde_json::Value = serde_json::from_slice(&answer).expect("json settings");
    let text_of = |name: &str| {
        document["settings"]
            .as_array()
            .expect("the settings")
            .iter()
            .find(|line| line["name"] == name)
            .map(|line| line["text"].clone())
            .expect("the setting")
    };
    assert_eq!(text_of("profile"), "none");
    assert_eq!(text_of("password"), "unset");
    assert_eq!(text_of("http.trusted_proxies"), "");
}

#[test]
fn a_failed_connection_names_the_doctor_command_for_the_same_target() {
    let home = Home::new();
    let profiles = home.directory.path().join("my profiles.toml");
    std::fs::write(
        &profiles,
        "format = 1\n\n[profiles.near]\ndatabase = \"app\"\n",
    )
    .expect("the profile file is writable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&profiles, std::fs::Permissions::from_mode(0o600))
            .expect("the mode is set");
    }
    let config_flag = format!("--config={}", profiles.display());
    let refused = |words: &[&str]| {
        let mut command = at_home(&home, words);
        command
            .env("OWNPG_CONFIG", &profiles)
            .env("OWNPG_SSLMODE", "disable")
            .env("OWNPG_PASSWORD", "hunter2")
            .env("OWNPG_SKILL_AUTO_INSTALL", "off");
        let answer = command.output().expect("the command runs");
        String::from_utf8_lossy(&[answer.stdout, answer.stderr].concat()).into_owned()
    };
    let typed = refused(&[
        "serve",
        "--no-input",
        "-p",
        "near",
        "-d",
        "my app",
        "-U",
        "o'neil",
        "--host",
        "127.0.0.1",
        "--port",
        "1",
        "--sslmode",
        "prefer",
        &config_flag,
    ]);
    let config_words = format!("--config '{}'", profiles.display());
    let command = format!(
        "\n    ownpg doctor -d 'my app' -p near --host 127.0.0.1 --port 1 --user 'o'\\''neil' --sslmode prefer {config_words}\n"
    );
    assert!(typed.contains(&command), "{typed}");
    let from_environment = refused(&["serve", "--no-input", "-p", "near", "--port", "1"]);
    assert!(
        from_environment.contains("\n    ownpg doctor -p near --port 1\n"),
        "{from_environment}"
    );
    let checked = refused(&[
        "doctor",
        "-p",
        "near",
        "--user",
        "app reader",
        "--host",
        "127.0.0.1",
        "--port",
        "1",
    ]);
    assert!(
        checked.contains(
            "\n       ownpg doctor -p near --host 127.0.0.1 --port 5432 --user 'app reader'\n"
        ),
        "{checked}"
    );
    for text in [typed, from_environment, checked] {
        assert!(!text.contains("hunter2"), "{text}");
    }
}

#[test]
fn a_command_line_mistake_has_the_error_shape_of_every_other_failure() {
    ownpg()
        .args(["serve", "--databse", "app"])
        .assert()
        .code(2)
        .stdout(predicate::str::is_empty())
        .stderr("error: unexpected argument '--databse' found\n  fix: A similar argument exists: '--database'. See what the command accepts:\n    ownpg serve --help\n  code: argument.invalid\n");
}

#[test]
fn a_secret_dry_run_names_the_change_and_the_file() {
    let home = Home::new();
    at_home(&home, &["config", "init"]).assert().success();
    at_home(&home, &["config", "set-password", "local", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with(
            "Would store the password of profile `local` in the keychain.\n  File: ",
        ))
        .stderr(predicate::str::is_empty());
}

fn write_profiles(home: &Home, text: &str) -> std::path::PathBuf {
    let path = home.directory.path().join("own profiles.toml");
    std::fs::write(&path, text).expect("the profile file is writable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("the mode is set");
    }
    path
}

#[test]
fn a_replaced_profile_file_names_its_backup_and_a_second_run_destroys_none() {
    const REAL: &str = "[profiles.real]\ndatabase = \"app\"\n";
    let home = Home::new();
    let profiles = write_profiles(&home, REAL);
    let config = format!("--config={}", profiles.display());
    let init = |words: &[&str]| at_home(&home, &[&[config.as_str()], words].concat());
    init(&["config", "init", "--force", "--dry-run"])
        .assert()
        .success()
        .stderr(predicate::str::contains("Would replace the profile file"));
    let answer = init(&["config", "init", "--force"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Replaced the profile file with the starter one.",
        ))
        .stdout(predicate::str::contains(
            "run ownpg doctor -p local --config '",
        ))
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8_lossy(&answer).into_owned();
    let backup = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("Backup: "))
        .expect("a backup")
        .to_owned();
    init(&["config", "init", "--force"]).assert().success();
    assert_eq!(std::fs::read_to_string(backup).expect("the backup"), REAL);
}

#[cfg(target_os = "linux")]
#[test]
fn a_profile_that_wants_a_keychain_works_and_can_be_changed_without_one() {
    let home = Home::new();
    let profiles = write_profiles(
        &home,
        "# mine\n[profiles.prod]\ndatabase = \"app\"\npassword_keychain = true\n",
    );
    let config = format!("--config={}", profiles.display());
    let without_a_keychain = |words: &[&str]| {
        let mut command = at_home(&home, &[&[config.as_str(), "--no-input"], words].concat());
        command.env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent/bus");
        command
    };
    without_a_keychain(&["config", "show", "-p", "prod"])
        .assert()
        .success()
        .stdout(setting("password", "not set", "built-in default"));
    without_a_keychain(&["config", "unset-password", "prod"])
        .assert()
        .success()
        .stderr(predicate::str::contains("Removed").not())
        .stderr(predicate::str::contains("the service `ownpg`"));
    assert_eq!(
        std::fs::read_to_string(&profiles).expect("the profile file"),
        "# mine\n[profiles.prod]\ndatabase = \"app\"\n"
    );
}

#[test]
fn an_empty_config_variable_counts_as_not_set() {
    let home = Home::new();
    for words in [&["version"][..], &["config", "path"]] {
        at_home(&home, words)
            .env("OWNPG_CONFIG", "")
            .assert()
            .success();
    }
    let profiles = write_profiles(&home, "[profiles.a]\ndatabase = \"from-the-file\"\n");
    at_home(&home, &["config", "show", "-p", "a"])
        .env("OWNPG_CONFIG", &profiles)
        .assert()
        .success()
        .stdout(predicate::str::contains("from-the-file"));
}

#[test]
fn a_connection_string_as_a_database_name_is_refused_and_its_password_is_never_shown() {
    let home = Home::new();
    let string = "postgresql://sam:hunter2@db/app";
    for (words, code) in [
        (vec!["config", "show", "-d", string], 2),
        (vec!["doctor", "-d", string, "--format", "json"], 1),
        (vec!["serve", "-d", string], 2),
        (vec!["serve", string], 2),
    ] {
        let answer = at_home(&home, &words)
            .assert()
            .code(code)
            .get_output()
            .clone();
        let text = [answer.stdout, answer.stderr].concat();
        let text = String::from_utf8_lossy(&text);
        assert!(!text.contains("hunter2"), "{words:?}: {text}");
    }
}

#[test]
fn a_mistake_in_another_command_ends_at_once_also_with_an_open_stdin() {
    let home = Home::new();
    let mut command = program();
    home.apply_std(&mut command);
    let mut child = command
        .args(["--no-input", "doctor", "--formt", "json"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("the command starts");
    let held_open = child.stdin.take();
    let mut ended = None;
    for _ in 0..400 {
        ended = child.try_wait().expect("the state of the command");
        if ended.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    if ended.is_none() {
        child.kill().expect("a hard end");
    }
    drop(held_open);
    assert_eq!(ended.and_then(|status| status.code()), Some(2));
}

#[cfg(target_os = "linux")]
#[test]
fn help_that_cannot_be_written_is_a_failure() {
    for word in ["--help", "--version"] {
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .expect("the full device");
        let answer = program()
            .arg(word)
            .stdout(full)
            .output()
            .expect("the command runs");
        assert_eq!(answer.status.code(), Some(1), "{word}");
        let text = String::from_utf8_lossy(&answer.stderr);
        assert!(text.contains("output.unwritable"), "{word}: {text}");
    }
}

#[test]
fn audit_export_says_what_it_wrote_and_keeps_stdout_for_the_records() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let log_path = directory.path().join("audit.jsonl");
    let kept_path = directory.path().join("kept.jsonl");
    let record = "{\"v\":1,\"timestamp\":\"2026-02-01T00:00:00Z\"}\n";
    std::fs::write(&log_path, record).expect("the log is writable");
    let export = |extra: &[&str]| {
        let mut command = ownpg();
        command.args(["audit", "export", "--file"]).arg(&log_path);
        command.args(extra);
        command
    };
    export(&[])
        .assert()
        .success()
        .stdout(record)
        .stderr(predicate::str::is_empty());
    export(&["--since", "2026-03-01T00:00:00Z"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains(
            "No audit record lies in that time range",
        ));
    export(&["--out"])
        .arg(&kept_path)
        .assert()
        .success()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::starts_with(
            "Wrote 1 audit record.\n  File: ",
        ));
    assert_eq!(
        std::fs::read_to_string(&kept_path).expect("the kept file"),
        record
    );
}

#[test]
fn health_exits_one_when_no_server_answers() {
    let home = Home::new();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut command = ownpg();
    home.apply(&mut command);
    command
        .args([
            "health",
            "--bind",
            &format!("127.0.0.1:{port}"),
            "--timeout-seconds",
            "2",
        ])
        .assert()
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("code: server.not_ready"));
    let mut command = ownpg();
    home.apply(&mut command);
    let told = command
        .args([
            "health",
            "--bind",
            &format!("127.0.0.1:{port}"),
            "--format",
            "json",
        ])
        .assert()
        .code(1)
        .stderr(predicate::str::is_empty());
    let told: serde_json::Value = serde_json::from_slice(&told.get_output().stdout).unwrap();
    assert_eq!(told["has_passed"], false, "{told}");
    assert_eq!(told["checked"], "ready", "{told}");
    assert_eq!(told["error"]["code"], "server.not_ready", "{told}");
}

#[test]
fn health_reports_a_running_http_server_as_ready() {
    let Some(live) = live() else {
        return;
    };
    let home = Home::new();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let bind = format!("127.0.0.1:{port}");
    let mut command = clean_program();
    home.apply_std(&mut command);
    command.envs(live.vars());
    command.args(["serve", "--http", "--auth", "none", "--bind", &bind]);
    command.stdin(std::process::Stdio::null());
    command.stdout(std::process::Stdio::null());
    command.stderr(std::process::Stdio::null());
    let mut child = command.spawn().expect("the server starts");
    let probe = |extra: &[&str]| {
        let mut health = ownpg();
        home.apply(&mut health);
        health
            .args(["health", "--bind", &bind, "--timeout-seconds", "2"])
            .args(extra)
            .output()
            .unwrap()
    };
    let mut answer = None;
    for _ in 0..100 {
        let probe_output = probe(&[]);
        if probe_output.status.success() {
            answer = Some(
                String::from_utf8_lossy(&probe_output.stdout)
                    .trim()
                    .to_owned(),
            );
            break;
        }
        assert_eq!(probe_output.status.code(), Some(1));
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let live_only = probe(&["--live"]);
    let as_json = probe(&["--live", "--format", "json"]);
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(
        answer,
        Some(format!("Result: ok. The server at {bind} is ready."))
    );
    assert!(live_only.status.success());
    let as_json: serde_json::Value = serde_json::from_slice(&as_json.stdout).unwrap();
    assert_eq!(as_json["server"], bind.as_str(), "{as_json}");
    assert_eq!(as_json["checked"], "live", "{as_json}");
    assert_eq!(as_json["has_passed"], true, "{as_json}");
    assert!(as_json["error"].is_null(), "{as_json}");
    assert_eq!(
        String::from_utf8_lossy(&live_only.stdout).trim(),
        format!("Result: ok. The server at {bind} is live.")
    );
}

#[test]
fn the_first_discover_answer_arrives_quickly() {
    let Some(live) = live() else {
        return;
    };
    let home = Home::new();
    let mut command = clean_program();
    home.apply_std(&mut command);
    command.envs(live.vars());
    command.arg("serve");
    command.stdin(std::process::Stdio::piped());
    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::null());
    let started = std::time::Instant::now();
    let mut child = command.spawn().expect("the server starts");
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    use std::io::{BufRead, Write};
    writeln!(
        stdin,
        "{}",
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {"_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}
        }}})
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut reader = std::io::BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let elapsed = started.elapsed();
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
    let body_json: serde_json::Value = serde_json::from_str(&line).expect("a discover answer");
    assert_eq!(body_json["id"], 1, "{line}");
    assert!(
        body_json["result"]["supportedVersions"].is_array(),
        "{line}"
    );
    eprintln!(
        "startup to the first discover answer: {} ms",
        elapsed.as_millis()
    );
    assert!(
        elapsed < std::time::Duration::from_secs(3),
        "startup took {elapsed:?}"
    );
}

#[test]
#[ignore = "writes into the keychain of this machine; set OWNPG_TEST_KEYCHAIN=1"]
fn the_platform_keychain_holds_the_password_and_the_ssh_passphrase() {
    assert!(
        std::env::var("OWNPG_TEST_KEYCHAIN").is_ok(),
        "OWNPG_TEST_KEYCHAIN is not set"
    );
    let directory = tempfile::tempdir().unwrap();
    let profiles = directory.path().join("profiles.toml");
    let profile = format!("kc-test-{}", std::process::id());
    std::fs::write(
        &profiles,
        format!(
            "format = 1\n\n[profiles.{profile}]\ndatabase = \"app\"\n\n[profiles.{profile}.ssh]\nhost = \"bastion.test\"\n"
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&profiles, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let isolated = || {
        let mut command = ownpg();
        command.env("OWNPG_CONFIG", &profiles);
        command
    };

    isolated()
        .args(["config", "set-password", &profile])
        .write_stdin("keychain-secret-1\n")
        .assert()
        .success();
    isolated()
        .args(["config", "show", "--profile", &profile])
        .assert()
        .success()
        .stdout(setting("password", "set", "profile"))
        .stdout(predicate::str::contains("keychain-secret-1").not());
    let stored = std::fs::read_to_string(&profiles).unwrap();
    assert!(stored.contains("password_keychain = true"), "{stored}");
    assert!(!stored.contains("keychain-secret-1"), "{stored}");

    isolated()
        .args(["config", "set-ssh-passphrase", &profile])
        .write_stdin("phrase-secret-2\n")
        .assert()
        .success();
    isolated()
        .args(["config", "show", "--profile", &profile])
        .assert()
        .success()
        .stdout(setting("ssh.password", "set", "profile"))
        .stdout(predicate::str::contains("phrase-secret-2").not());
    let stored = std::fs::read_to_string(&profiles).unwrap();
    assert!(stored.contains("passphrase_keychain = true"), "{stored}");

    isolated()
        .args(["config", "unset-password", &profile])
        .assert()
        .success();
    isolated()
        .args(["config", "unset-ssh-passphrase", &profile])
        .assert()
        .success();
    isolated()
        .args(["config", "show", "--profile", &profile])
        .assert()
        .success()
        .stdout(setting("password", "set", "profile").not());
}

#[test]
fn a_bad_command_line_value_points_at_the_help_and_not_at_a_tool_schema() {
    let directory = tempfile::tempdir().unwrap();
    let profiles = directory.path().join("profiles.toml");
    std::fs::write(
        &profiles,
        "format = 1\n\n[profiles.plain]\ndatabase = \"app\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&profiles, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    ownpg()
        .env("OWNPG_CONFIG", &profiles)
        .args(["config", "set-ssh-passphrase", "plain"])
        .write_stdin("phrase\n")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("code: argument.invalid"))
        .stderr(predicate::str::contains("--help"))
        .stderr(predicate::str::contains("schema").not());
}

#[test]
fn doctor_speaks_of_flags_and_addresses_and_not_of_internal_names() {
    let home = Home::new();
    let mut doctor = ownpg();
    home.apply(&mut doctor);
    let run = doctor
        .args([
            "doctor",
            "--database",
            "app",
            "--host",
            "127.0.0.1",
            "--port",
            "1",
        ])
        .assert()
        .failure();
    let text = String::from_utf8_lossy(&run.get_output().stdout).into_owned();
    assert!(
        text.contains("flags, environment variables, and libpq settings apply"),
        "{text}"
    );
    assert!(text.contains("     tried: 127.0.0.1:1 as "), "{text}");
    for internal in ["flag_layer", "tried_addresses"] {
        assert!(!text.contains(internal), "{internal}: {text}");
    }
}

#[test]
fn audit_verify_tells_a_program_whether_the_log_is_intact_broken_or_unread() {
    let directory = tempfile::tempdir().unwrap();
    let start = "{\"v\":1,\"marker\":\"chain-start\",\"prev\":\"\"}\n";
    let intact = directory.path().join("intact.jsonl");
    std::fs::write(&intact, start).unwrap();
    let broken = directory.path().join("broken.jsonl");
    std::fs::write(
        &broken,
        format!("{start}{{\"tool\":\"x\",\"prev\":\"nope\"}}\n"),
    )
    .unwrap();
    let missing = directory.path().join("missing.jsonl");
    for (file, exit_code, is_intact, code) in [
        (&intact, 0, json!(true), json!(null)),
        (&broken, 1, json!(false), json!("audit.tampered")),
        (&missing, 2, json!(null), json!("config.unreadable")),
    ] {
        let told = ownpg()
            .args(["audit", "verify", "--format", "json"])
            .arg(file)
            .assert()
            .code(exit_code)
            .stderr(predicate::str::is_empty());
        let told: serde_json::Value = serde_json::from_slice(&told.get_output().stdout).unwrap();
        assert_eq!(told["is_intact"], is_intact, "{told}");
        assert_eq!(told["error"]["code"], code, "{told}");
        assert_eq!(told["entry_count"].is_null(), is_intact != true, "{told}");
    }
}

#[test]
fn audit_verify_checks_a_written_log_and_names_the_bad_line() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let log_path = directory.path().join("audit.jsonl");
    std::fs::write(
        &log_path,
        "{\"v\":1,\"marker\":\"chain-start\",\"prev\":\"\"}\n",
    )
    .expect("the log_path is writable");
    ownpg()
        .arg("audit")
        .arg("verify")
        .arg(&log_path)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "0 chained lines verified\n\nResult: ok. 2 ok.",
        ));
    std::fs::write(
        &log_path,
        "{\"v\":1,\"marker\":\"chain-start\",\"prev\":\"\"}\n{\"tool\":\"x\",\"prev\":\"nope\"}\n",
    )
    .expect("the log_path is writable");
    ownpg()
        .arg("audit")
        .arg("verify")
        .arg(&log_path)
        .assert()
        .code(1)
        .stderr(predicate::str::contains("line 2"));
    ownpg()
        .args(["audit", "verify"])
        .arg(directory.path().join("missing.jsonl"))
        .assert()
        .code(2)
        .stderr(predicate::str::contains("code: config.unreadable"));
}

#[test]
#[ignore = "needs a superuser on a throwaway server"]
fn a_role_the_policy_refuses_exits_with_the_refused_class() {
    let Some(live) = live() else {
        return;
    };
    let home = Home::new();
    let mut probe = connected(&live, &home);
    let report = probe.args(["doctor", "--format", "json"]).assert();
    let text = String::from_utf8_lossy(&report.get_output().stdout).into_owned();
    assert!(!text.contains("carries no elevated attribute"), "{text}");
    let mut serve = connected(&live, &home);
    serve
        .args(["serve", "--strict-role", "--no-input"])
        .assert()
        .code(4)
        .stderr(predicate::str::contains("code: role.refused"));
}

fn talk(
    command: &mut std::process::Command,
    requests: &[serde_json::Value],
) -> Vec<serde_json::Value> {
    use std::io::{BufRead, Write};
    command.stdin(std::process::Stdio::piped());
    command.stdout(std::process::Stdio::piped());
    command.stderr(std::process::Stdio::null());
    let mut child = command.spawn().expect("the server starts");
    let mut stdin = child.stdin.take().expect("a stdin");
    let mut lines = std::io::BufReader::new(child.stdout.take().expect("a stdout")).lines();
    let mut answers = Vec::new();
    for request in requests {
        writeln!(stdin, "{request}").expect("the request is sent");
        stdin.flush().expect("the request is sent");
        while request.get("id").is_some() {
            let line = lines.next().expect("an answer").expect("a line");
            let answer: serde_json::Value = serde_json::from_str(&line).expect("JSON");
            if answer.get("id") == request.get("id") {
                answers.push(answer);
                break;
            }
        }
    }
    drop(stdin);
    child.wait().expect("the server exits");
    answers
}

fn opening_and_one_call() -> [serde_json::Value; 3] {
    [
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "cli-test", "version": "0"}}}),
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "pg_run_query", "arguments": {"sql": "SELECT 1"}}}),
    ]
}

#[test]
fn a_client_always_gets_an_answer_that_names_the_fault_of_the_start() {
    let home = Home::new();
    let broken = home.directory.path().join("broken.toml");
    std::fs::write(&broken, "[profiles.app\n").expect("the file is written");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let broken = format!("--config={}", broken.display());
    let unwritable = home.directory.path().join("in-the-way");
    std::fs::write(&unwritable, "a file").expect("the file is written");
    let log_file = format!("--log-file={}", unwritable.join("ownpg.log").display());
    let unreachable = ["serve", "-d", "app", "--host", "127.0.0.1", "--port", "1"];
    for (words, code, fix) in [
        (vec!["serve"], "database.missing", "OWNPG_DATABASE"),
        (
            vec!["serve", "--a-flag-of-an-older-version"],
            "argument.invalid",
            "ownpg serve --help",
        ),
        (
            vec!["serve", "-d", "app", "--tools", "nonsense"],
            "config.invalid",
            "--tools",
        ),
        (
            vec![broken.as_str(), "serve"],
            "config.malformed",
            "config init",
        ),
        (unreachable.to_vec(), "connect.failed", "127.0.0.1:1"),
        (
            [&[log_file.as_str()], unreachable.as_slice()].concat(),
            "connect.failed",
            "127.0.0.1:1",
        ),
    ] {
        let mut command = program();
        home.apply_std(&mut command);
        command.args(&words);
        let answers = talk(&mut command, &opening_and_one_call());
        let opened = answers[0]["result"]["instructions"].as_str().unwrap();
        assert!(
            opened.starts_with("OwnPG cannot work yet: "),
            "{words:?}: {opened}"
        );
        assert_eq!(
            opened.matches("OwnPG cannot work yet").count(),
            1,
            "{words:?}: {opened}"
        );
        assert!(
            opened.contains(code) && opened.contains(fix),
            "{words:?}: {opened}"
        );
        let called = &answers[1]["result"];
        assert_eq!(called["isError"], true, "{words:?}: {called}");
        let failure = &called["structuredContent"];
        assert_eq!(failure["code"], code, "{words:?}: {failure}");
        assert!(
            failure["remedy"].as_str().unwrap().contains(fix),
            "{failure}"
        );
        assert_eq!(
            failure["problems"]
                .to_string()
                .contains("log_file.unwritten"),
            words.contains(&log_file.as_str()),
            "{failure}"
        );
    }
}

#[test]
fn doctor_keeps_what_failed_with_its_count_and_its_version_also_in_json() {
    let home = Home::new();
    let words = ["-d", "app", "--host", "127.0.0.1", "--port", "1"];
    let mut command = program();
    home.apply_std(&mut command);
    command.arg("serve").args(words);
    let talked = talk(&mut command, &opening_and_one_call());
    let answer = at_home(&home, &["doctor", "--format", "json"])
        .args(words)
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let verdict: serde_json::Value = serde_json::from_slice(&answer).expect("json report");
    let problem = &verdict["problems"][0];
    let called = &talked[1]["result"]["structuredContent"];
    assert_eq!(called["problems"][0]["code"], problem["code"], "{called}");
    assert!(called.get("notes").is_none(), "said once: {called}");
    assert_eq!(problem["code"], "database.unreachable", "{verdict}");
    assert_eq!(problem["level"], "failed");
    assert_eq!(problem["version"], env!("CARGO_PKG_VERSION"));
    assert!(problem["count"].as_u64().unwrap() >= 1);
    at_home(&home, &["doctor"])
        .args(words)
        .assert()
        .code(1)
        .stdout(predicate::str::contains("database.unreachable (failed)"));
}

#[test]
fn doctor_says_that_an_old_start_fault_may_be_solved() {
    let home = Home::new();
    at_home(&home, &["serve", "--databse", "app"])
        .assert()
        .code(2);
    let answer = at_home(
        &home,
        &["doctor", "-d", "app", "--host", "127.0.0.1", "--port", "1"],
    )
    .output()
    .expect("the command runs");
    let text = [answer.stdout, answer.stderr].concat();
    let text = String::from_utf8_lossy(&text);
    assert!(text.contains("--databse"), "{text}");
    assert!(text.contains("That process has ended since"), "{text}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_tied_program_ends_with_the_process_that_wanted_it() {
    use std::io::{BufRead as _, Read as _};

    let is_there = |pid: &str| {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|stat| !stat.contains(") Z "))
    };
    let own = assert_cmd::cargo::cargo_bin("ownpg");
    let mut parent = std::process::Command::new("sh")
        .args([
            "-c",
            "\"$0\" start-tied-program $$ \"$1\" 300 & echo $!; wait",
        ])
        .arg(&own)
        .arg("/bin/sleep")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("the parent starts");
    let mut line = String::new();
    std::io::BufReader::new(parent.stdout.take().expect("a pipe"))
        .read_line(&mut line)
        .expect("the number of the process");
    let pid = line.trim().to_owned();
    let wait_for = |what: &str, is_reached: &dyn Fn() -> bool| {
        for _ in 0..200 {
            if is_reached() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("{what} did not happen");
    };
    wait_for("the start of sleep", &|| {
        std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|name| name == "sleep\n")
    });
    parent.kill().expect("a hard end");
    parent.wait().expect("the end of the parent");
    wait_for("the end of sleep", &|| !is_there(&pid));

    let late = std::process::Command::new(&own)
        .args(["start-tied-program", "1", "/bin/true"])
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("the command starts");
    let mut said = String::new();
    let mut late = late;
    late.stderr
        .take()
        .expect("a pipe")
        .read_to_string(&mut said)
        .expect("the text");
    assert_eq!(late.wait().expect("an end").code(), Some(127));
    assert!(said.contains("has ended"), "{said}");
}

#[test]
fn starts_at_the_same_time_bring_old_settings_up_to_date_once() {
    const OLD_PROFILES: &str = "# mine\n[profiles.shop]\nmode = \"read-only\"\ndatabase = \"shop\"\naudit_keep_files = 9 # kept\n";
    const OLD_CALLERS: &str =
        "{ \"callers\": { \"ana\": { \"tools\": [\"pg_explain_write\", \"pg_count\"] } } }\n";
    let home = Home::new();
    let printed = at_home(&home, &["config", "path"]).assert().success();
    let printed = String::from_utf8_lossy(&printed.get_output().stdout).into_owned();
    let place = |start: &str| {
        let line = printed.lines().find(|line| line.starts_with(start));
        std::path::PathBuf::from(line.unwrap().split_once(':').unwrap().1.trim())
    };
    let (profiles, data) = (place("Profile file:"), place("Data:"));
    for folder in [profiles.parent().unwrap(), &data] {
        std::fs::create_dir_all(folder).unwrap();
    }
    let callers = data.join("callers.json");
    for (path, text) in [(&profiles, OLD_PROFILES), (&callers, OLD_CALLERS)] {
        std::fs::write(path, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
    let starts: Vec<std::process::Child> = (0..5)
        .map(|_| {
            let mut command = program();
            home.apply_std(&mut command);
            command
                .args(["config", "show", "--profile", "shop"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut start in starts {
        assert!(start.wait().unwrap().success());
    }
    assert_eq!(
        std::fs::read_to_string(&profiles).unwrap(),
        OLD_PROFILES.replace("audit_keep_files", "audit_keep_file_count")
    );
    assert_eq!(
        std::fs::read_to_string(&callers).unwrap(),
        OLD_CALLERS.replace("\"pg_explain_write\", ", "")
    );
    for (path, text) in [(&profiles, OLD_PROFILES), (&callers, OLD_CALLERS)] {
        let stem = format!("{}.2", path.file_stem().unwrap().to_string_lossy());
        let old_files: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&stem))
            .collect();
        assert_eq!(old_files.len(), 1, "{old_files:?}");
        assert_eq!(std::fs::read_to_string(old_files[0].path()).unwrap(), text);
    }
    at_home(&home, &["config", "show", "--profile", "shop"])
        .assert()
        .success()
        .stdout(setting("mode", "read-only", "profile"));
}

#[cfg(unix)]
#[test]
fn a_stop_signal_ends_serve_at_once_while_the_database_does_not_answer() {
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port().to_string();
    for (signal, words) in [
        ("-TERM", &["serve"][..]),
        ("-HUP", &["serve"][..]),
        ("-TERM", &["serve", "--http", "--bind", "127.0.0.1:0"][..]),
    ] {
        let home = Home::new();
        let mut command = clean_program();
        home.apply_std(&mut command);
        command.args(words).args([
            "--host",
            "127.0.0.1",
            "--port",
            &port,
            "--user",
            "app",
            "--database",
            "app",
        ]);
        command.stdin(std::process::Stdio::piped());
        command.stdout(std::process::Stdio::null());
        command.stderr(std::process::Stdio::null());
        let mut child = command.spawn().expect("the server starts");
        std::thread::sleep(std::time::Duration::from_millis(700));
        let sent = std::process::Command::new("kill")
            .args([signal, &child.id().to_string()])
            .status()
            .expect("kill runs");
        assert!(sent.success());
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().expect("the child state is readable") {
                break status;
            }
            if started.elapsed() > std::time::Duration::from_secs(4) {
                child.kill().ok();
                panic!("{words:?} did not stop within 4s of {signal}");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert!(status.success(), "{words:?} {signal}: {status:?}");
    }
}

#[test]
fn audit_export_reads_stdin_and_refuses_a_wrong_time_before_it_opens_a_file() {
    let record = "{\"v\":1,\"timestamp\":\"2026-02-01T00:00:00Z\"}\n";
    ownpg()
        .args(["audit", "export", "--file", "-", "--out", "-"])
        .write_stdin(record)
        .assert()
        .success()
        .stdout(record);
    ownpg()
        .args([
            "audit",
            "export",
            "--file",
            "missing.jsonl",
            "--since",
            "yesterday",
        ])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("RFC 3339"));
}
