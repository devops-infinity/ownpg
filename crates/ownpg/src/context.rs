use std::collections::BTreeMap;
use std::path::Path;

use etcetera::{AppStrategy, AppStrategyArgs, choose_app_strategy};
use ownpg_core::config::{
    AppPaths, Environment, FlagLayer, Mode, SshTransport, SslMode, parse_tool_groups,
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

pub(crate) fn detect(global: &GlobalArgs) -> Result<ProcessContext> {
    let vars: BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(name, value)| {
            let name = name.into_string().ok()?;
            match value.into_string() {
                Ok(value) => Some((name, value)),
                Err(_) => {
                    tracing::debug!(variable = %name, "skipping an environment variable that is not valid UTF-8");
                    None
                }
            }
        })
        .collect();
    let home = etcetera::home_dir().ok();
    let os_user = ["USER", "LOGNAME", "USERNAME"]
        .iter()
        .find_map(|name| vars.get(*name).cloned())
        .filter(|user| !user.trim().is_empty());
    let env = Environment::new(vars, home.clone(), os_user);
    let strategy = choose_app_strategy(AppStrategyArgs {
        top_level_domain: "bd".to_owned(),
        author: "devops".to_owned(),
        app_name: "ownpg".to_owned(),
    })
    .map_err(|error| Error::ConfigInvalid {
        setting: "home directory".to_owned(),
        value: String::new(),
        detail: error.to_string(),
    })?;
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
    if let Some(config) = &global.config {
        paths = paths.with_config_file(config.clone());
    }
    Ok(ProcessContext { env, paths })
}

pub(crate) fn keychain_entry(account: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(KEYCHAIN_SERVICE, account).map_err(|error| Error::ConfigInvalid {
        setting: "keychain".to_owned(),
        value: account.to_owned(),
        detail: error.to_string(),
    })
}

pub(crate) fn keychain_lookup(account: &str) -> Result<Option<String>> {
    match keychain_entry(account)?.get_password() {
        Ok(secret) => Ok(Some(secret)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(Error::ConfigInvalid {
            setting: "keychain".to_owned(),
            value: account.to_owned(),
            detail: error.to_string(),
        }),
    }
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

    fn global() -> GlobalArgs {
        GlobalArgs {
            verbose: 0,
            quiet: false,
            no_input: false,
            log_format: crate::cli::LogFormatOption::Text,
            log_file: None,
            config: None,
        }
    }

    #[test]
    fn the_no_input_flag_and_the_ssh_transport_flags_are_passed_through() {
        let mut flagged = global();
        flagged.no_input = true;
        let layer = flag_layer(&ConnectionArgs::default(), &flagged, None).unwrap();
        assert_eq!(layer.no_input, Some(true));
        let plain = flag_layer(&ConnectionArgs::default(), &global(), None).unwrap();
        assert_eq!(plain.no_input, None);
        let ssh = flag_layer(
            &ConnectionArgs {
                ssh_transport: Some(SshTransportOption::System),
                ssh_trust_new_host: true,
                ..ConnectionArgs::default()
            },
            &global(),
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
            &global(),
            None,
        )
        .unwrap();
        assert_eq!(layer.mode, Some(Mode::WriteOnly));
        assert_eq!(layer.tools.map(|groups| groups.len()), Some(2));
        assert_eq!(sslmode_of(SslModeOption::VerifyFull), SslMode::VerifyFull);
    }
}
