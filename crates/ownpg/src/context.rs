use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use etcetera::{AppStrategy, AppStrategyArgs, choose_app_strategy};
use ownpg_core::config::{
    AppPaths, Environment, FlagLayer, Mode, SshTransport, SslMode, no_input_from_env,
    parse_tool_groups,
};
use ownpg_core::connect::ssh::Hints;
use ownpg_core::{Error, Result};

use crate::cli::{
    ConnectionArgs, GlobalArgs, ModeOption, ServeArgs, SshTransportOption, SslModeOption,
};

pub(crate) const KEYCHAIN_SERVICE: &str = "ownpg";

#[derive(Debug, Clone)]
pub(crate) struct ProcessContext {
    pub env: Environment,
    pub paths: AppPaths,
}

fn own_folders() -> Result<impl AppStrategy> {
    choose_app_strategy(AppStrategyArgs {
        top_level_domain: "bd".to_owned(),
        author: "devops".to_owned(),
        app_name: "ownpg".to_owned(),
    })
    .map_err(|error| Error::ConfigInvalid {
        setting: "home directory".to_owned(),
        value: String::new(),
        detail: error.to_string(),
    })
}

pub(crate) fn command_for(config_file: &Path, words: &str) -> String {
    match own_folders() {
        Ok(folders) => AppPaths::from_base(folders.config_dir(), folders.data_dir())
            .with_config_file(config_file.to_path_buf())
            .command(words),
        Err(_) => format!("ownpg {words}"),
    }
}

pub(crate) fn detect(global: &GlobalArgs) -> Result<ProcessContext> {
    let mut unreadable_names = Vec::new();
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in std::env::vars_os() {
        let Ok(name) = name.into_string() else {
            continue;
        };
        match value.into_string() {
            Ok(value) => {
                vars.insert(name, value);
            }
            Err(_) if name.starts_with("OWNPG_") || name.starts_with("PG") => {
                unreadable_names.push(name);
            }
            Err(_) => {}
        }
    }
    let home = etcetera::home_dir().ok();
    let os_user = ["USER", "LOGNAME", "USERNAME"]
        .iter()
        .find_map(|name| vars.get(*name).cloned())
        .filter(|user| !user.trim().is_empty());
    let env =
        Environment::new(vars, home.clone(), os_user).with_unreadable_variables(unreadable_names);
    let strategy = own_folders()?;
    let log_directory = if cfg!(target_os = "macos") {
        home.as_ref()
            .map(|home| home.join("Library").join("Logs").join("ownpg"))
    } else {
        strategy.state_dir().map(|state| state.join("logs"))
    };
    let mut paths = AppPaths::from_base(strategy.config_dir(), strategy.data_dir());
    if let Some(log_directory) = log_directory {
        paths = paths.with_log_dir(log_directory);
    }
    let config_file = global
        .config
        .clone()
        .or_else(|| env.var("OWNPG_CONFIG").map(PathBuf::from));
    if let Some(config_file) = config_file {
        paths = paths.with_config_file(config_file);
    }
    Ok(ProcessContext { env, paths })
}

const KEYCHAIN_LIMIT: Duration = Duration::from_secs(30);
const KEYCHAIN_LIMIT_WITHOUT_A_PERSON: Duration = Duration::from_secs(5);

pub(crate) fn keychain_limit(global: &GlobalArgs, process: &ProcessContext) -> Duration {
    let has_no_person =
        global.no_input || matches!(no_input_from_env(&process.env), Ok(Some(true)));
    if has_no_person {
        KEYCHAIN_LIMIT_WITHOUT_A_PERSON
    } else {
        KEYCHAIN_LIMIT
    }
}

fn within<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> std::result::Result<T, String> + Send + 'static,
) -> std::result::Result<T, String> {
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("keychain".to_owned())
        .spawn(move || {
            let _ = sender.send(work());
        })
        .map_err(|error| error.to_string())?;
    receiver.recv_timeout(limit).unwrap_or_else(|_| {
        Err(format!(
            "it gave no answer within {} seconds; it may wait to be unlocked on the screen of this machine",
            limit.as_secs()
        ))
    })
}

fn open_the_keychain() -> keyring_core::Result<()> {
    #[cfg(target_os = "macos")]
    let store = apple_native_keyring_store::keychain::Store::new()?;
    #[cfg(windows)]
    let store = windows_native_keyring_store::Store::new()?;
    #[cfg(all(unix, not(target_os = "macos")))]
    let store = zbus_secret_service_keyring_store::Store::new()?;
    keyring_core::set_default_store(store);
    Ok(())
}

fn keychain_entry(account: &str) -> keyring_core::Result<keyring_core::Entry> {
    if keyring_core::get_default_store().is_none() {
        open_the_keychain()?;
    }
    keyring_core::Entry::new(KEYCHAIN_SERVICE, account)
}

fn ask_the_keychain<T: Send + 'static>(
    account: &str,
    limit: Duration,
    ask: impl FnOnce(&keyring_core::Entry) -> keyring_core::Result<T> + Send + 'static,
) -> Result<Option<T>> {
    let name = account.to_owned();
    within(limit, move || {
        match keychain_entry(&name).and_then(|entry| ask(&entry)) {
            Ok(answer) => Ok(Some(answer)),
            Err(keyring_core::Error::NoEntry) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    })
    .map_err(|detail| Error::ConfigInvalid {
        setting: "keychain".to_owned(),
        value: account.to_owned(),
        detail,
    })
}

pub(crate) fn keychain_lookup_within(account: &str, limit: Duration) -> Result<Option<String>> {
    ask_the_keychain(account, limit, keyring_core::Entry::get_password)
}

pub(crate) fn keychain_store(account: &str, secret: &str, limit: Duration) -> Result<()> {
    let secret = ownpg_core::config::Secret::new(secret.to_owned());
    ask_the_keychain(account, limit, move |entry| {
        entry.set_password(secret.expose())
    })
    .map(|_| ())
}

pub(crate) fn keychain_forget(account: &str, limit: Duration) -> Result<bool> {
    ask_the_keychain(account, limit, keyring_core::Entry::delete_credential)
        .map(|removed| removed.is_some())
}

pub(crate) fn ssh_hints(env: &Environment) -> Hints {
    Hints {
        home: env.home().map(Path::to_path_buf),
        agent_socket: ownpg_core::connect::ssh::agent_socket_from(env.var("SSH_AUTH_SOCK")),
        os_user: env.os_user().map(str::to_owned),
    }
}

pub(crate) fn flag_layer(
    connection: &ConnectionArgs,
    global: &GlobalArgs,
    serve: Option<&ServeArgs>,
) -> Result<FlagLayer> {
    let tools = if connection.tools.is_empty() {
        None
    } else {
        Some(parse_tool_groups(&connection.tools.join(","))?)
    };
    Ok(FlagLayer {
        profile: connection.profile.clone(),
        mode: connection.mode.map(mode_of),
        database: connection.database.clone(),
        schema: connection.schema.clone(),
        host: connection.host.clone(),
        port: connection.port,
        user: connection.user.clone(),
        sslmode: connection.sslmode.map(sslmode_of),
        sslrootcert: connection.sslrootcert.clone(),
        tools,
        strict_role: connection.strict_role.then_some(true),
        ssh: connection.ssh.clone(),
        ssh_transport: connection.ssh_transport.map(|mode| match mode {
            SshTransportOption::InProcess => SshTransport::InProcess,
            SshTransportOption::System => SshTransport::System,
        }),
        ssh_trust_new_host: connection.ssh_trust_new_host.then_some(true),
        no_input: global.no_input.then_some(true),
        audit: serve.and_then(|serve| serve.no_audit.then_some(false)),
        audit_path: serve.and_then(|serve| serve.audit_path.clone()),
        pg_bindir: serve.and_then(|serve| serve.pg_bindir.clone()),
        output_dir: serve.and_then(|serve| serve.output_dir.clone()),
        http: ownpg_core::config::HttpFlags {
            enabled: serve.is_some_and(|serve| serve.http),
            bind: serve.and_then(|serve| serve.bind.clone()),
            auth: serve.and_then(|serve| serve.auth.map(auth_of)),
        },
    })
}

pub(crate) const fn auth_of(auth: crate::cli::AuthOption) -> ownpg_core::config::AuthMode {
    match auth {
        crate::cli::AuthOption::None => ownpg_core::config::AuthMode::None,
        crate::cli::AuthOption::Bearer => ownpg_core::config::AuthMode::Bearer,
        crate::cli::AuthOption::Oauth => ownpg_core::config::AuthMode::Oauth,
    }
}

pub(crate) const fn mode_of(mode: ModeOption) -> Mode {
    match mode {
        ModeOption::ReadOnly => Mode::ReadOnly,
        ModeOption::WriteOnly => Mode::WriteOnly,
        ModeOption::ReadWrite => Mode::ReadWrite,
    }
}

pub(crate) const fn sslmode_of(mode: SslModeOption) -> SslMode {
    match mode {
        SslModeOption::Disable => SslMode::Disable,
        SslModeOption::Allow => SslMode::Allow,
        SslModeOption::Prefer => SslMode::Prefer,
        SslModeOption::Require => SslMode::Require,
        SslModeOption::VerifyCa => SslMode::VerifyCa,
        SslModeOption::VerifyFull => SslMode::VerifyFull,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_keychain_that_never_answers_ends_at_the_limit_and_says_so() {
        let (_kept_open, never) = mpsc::channel::<()>();
        let silent = within(Duration::from_millis(20), move || {
            let _ = never.recv();
            Ok(())
        });
        assert!(silent.unwrap_err().contains("unlocked"));
        assert_eq!(within(KEYCHAIN_LIMIT, || Ok(7)), Ok(7));
        let failed: std::result::Result<(), String> =
            within(KEYCHAIN_LIMIT, || Err("no store".to_owned()));
        assert_eq!(failed, Err("no store".to_owned()));
    }

    #[test]
    fn the_keychain_gets_less_time_when_nobody_can_answer_it() {
        let paths = AppPaths::from_base("/c".into(), "/d".into());
        let process = |env: Environment| ProcessContext {
            env,
            paths: paths.clone(),
        };
        let flagged = GlobalArgs {
            no_input: true,
            ..GlobalArgs::default()
        };
        let plain = process(Environment::default());
        let ci = process(Environment::default().with_var("CI", "true"));
        assert_eq!(
            keychain_limit(&GlobalArgs::default(), &plain),
            KEYCHAIN_LIMIT
        );
        for (global, process) in [(&flagged, &plain), (&GlobalArgs::default(), &ci)] {
            assert_eq!(
                keychain_limit(global, process),
                KEYCHAIN_LIMIT_WITHOUT_A_PERSON
            );
        }
    }

    #[test]
    fn a_command_for_another_profile_file_repeats_the_file() {
        assert!(
            command_for(Path::new("/srv/p.toml"), "config init")
                .ends_with("ownpg config init --config /srv/p.toml")
        );
    }

    #[test]
    fn the_no_input_flag_and_the_ssh_transport_flags_are_passed_through() {
        let flagged = GlobalArgs {
            no_input: true,
            ..GlobalArgs::default()
        };
        let layer = flag_layer(&ConnectionArgs::default(), &flagged, None).unwrap();
        assert_eq!(layer.no_input, Some(true));
        let plain = flag_layer(&ConnectionArgs::default(), &GlobalArgs::default(), None).unwrap();
        assert_eq!(plain.no_input, None);
        let ssh = flag_layer(
            &ConnectionArgs {
                ssh_transport: Some(SshTransportOption::System),
                ssh_trust_new_host: true,
                ..ConnectionArgs::default()
            },
            &GlobalArgs::default(),
            None,
        )
        .unwrap();
        assert_eq!(
            ssh.ssh_transport,
            Some(ownpg_core::config::SshTransport::System)
        );
        assert_eq!(ssh.ssh_trust_new_host, Some(true));
    }

    #[test]
    fn tool_groups_and_modes_map_onto_the_core_types() {
        let layer = flag_layer(
            &ConnectionArgs {
                tools: vec!["ddl".to_owned(), "roles".to_owned()],
                mode: Some(ModeOption::WriteOnly),
                ..ConnectionArgs::default()
            },
            &GlobalArgs::default(),
            None,
        )
        .unwrap();
        assert_eq!(layer.mode, Some(Mode::WriteOnly));
        assert_eq!(layer.tools.map(|groups| groups.len()), Some(2));
        assert_eq!(sslmode_of(SslModeOption::VerifyFull), SslMode::VerifyFull);
    }
}
