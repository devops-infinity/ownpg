use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

use ownpg_core::config::describe::{SettingLine, describe};
use ownpg_core::config::keychain::{password_account_for, ssh_secret_account_for};
use ownpg_core::config::profile::{ProfileFile, create_private, lock_profiles, write_private};
use ownpg_core::config::{FlagLayer, Origin, Secret, Settings, Sources, resolve};
use ownpg_core::{Error, ExitClass, Result};

use crate::cli::{ConfigCommand, ConnectionArgs, GlobalArgs, OutputFormatOption, SecretArgs};
use crate::context::{self, ProcessContext, keychain_entry};
use crate::output::{FORMAT_VERSION, page, show, show_json, show_raw, tell};
use crate::ui::{Page, Row};

const GENERAL: &str = "General";
const CONNECTION: &str = "Connection";
const LIMITS: &str = "Limits";
const SSH_TUNNEL: &str = "SSH tunnel";
const AUDIT_AND_FILES: &str = "Audit and files";
const HTTP_SERVER: &str = "HTTP server";
const SECTIONS: [&str; 6] = [
    GENERAL,
    CONNECTION,
    LIMITS,
    SSH_TUNNEL,
    AUDIT_AND_FILES,
    HTTP_SERVER,
];

const LISTS: [&str; 5] = [
    "tools",
    "ssh.jump",
    "http.allowed_hosts",
    "http.allowed_origins",
    "http.trusted_proxies",
];

pub(crate) fn run(
    global: &GlobalArgs,
    command: &ConfigCommand,
    process: &ProcessContext,
) -> Result<ExitClass> {
    match command {
        ConfigCommand::Show { connection, output } => {
            show_settings(global, connection, output.format, process)
        }
        ConfigCommand::Path { output } => show_paths(output.format, process),
        ConfigCommand::Init { force, dry_run } => init(process, *force, *dry_run),
        ConfigCommand::SetPassword(args) if args.dry_run => preview(process, args, &STORE_PASSWORD),
        ConfigCommand::SetPassword(args) => {
            set_password(global, process, &args.profile)?;
            report_secret(global, process, args, &STORE_PASSWORD)
        }
        ConfigCommand::UnsetPassword(args) if args.dry_run => {
            preview(process, args, &REMOVE_PASSWORD)
        }
        ConfigCommand::UnsetPassword(args) => {
            unset_password(process, &args.profile)?;
            report_secret(global, process, args, &REMOVE_PASSWORD)
        }
        ConfigCommand::SetSshPassphrase(args) if args.dry_run => {
            preview(process, args, &STORE_PASSPHRASE)
        }
        ConfigCommand::SetSshPassphrase(args) => {
            set_ssh_passphrase(global, process, &args.profile)?;
            report_secret(global, process, args, &STORE_PASSPHRASE)
        }
        ConfigCommand::UnsetSshPassphrase(args) if args.dry_run => {
            preview(process, args, &REMOVE_PASSPHRASE)
        }
        ConfigCommand::UnsetSshPassphrase(args) => {
            unset_ssh_passphrase(process, &args.profile)?;
            report_secret(global, process, args, &REMOVE_PASSPHRASE)
        }
    }
}

struct SecretChange {
    done: &'static str,
    planned: &'static str,
    secret: &'static str,
    place: &'static str,
    setting: &'static str,
}

const STORE_PASSWORD: SecretChange = SecretChange {
    done: "Stored",
    planned: "Would store",
    secret: "password",
    place: "in the keychain",
    setting: "password_keychain = true",
};
const REMOVE_PASSWORD: SecretChange = SecretChange {
    done: "Removed",
    planned: "Would remove",
    secret: "password",
    place: "from the keychain",
    setting: "password_keychain, cleared",
};
const STORE_PASSPHRASE: SecretChange = SecretChange {
    done: "Stored",
    planned: "Would store",
    secret: "SSH key passphrase",
    place: "in the keychain",
    setting: "ssh.passphrase_keychain = true",
};
const REMOVE_PASSPHRASE: SecretChange = SecretChange {
    done: "Removed",
    planned: "Would remove",
    secret: "SSH key passphrase",
    place: "from the keychain",
    setting: "ssh.passphrase_keychain, cleared",
};

impl SecretChange {
    fn describe(&self, page: &mut Page, verb: &str, process: &ProcessContext, args: &SecretArgs) {
        page.change(
            &format!(
                "{verb} the {} of profile `{}` {}.",
                self.secret, args.profile, self.place
            ),
            vec![
                Row::path("File", &process.paths.config_file),
                Row::exact("Setting", self.setting),
            ],
        );
    }
}

fn preview(
    process: &ProcessContext,
    args: &SecretArgs,
    change: &SecretChange,
) -> Result<ExitClass> {
    load_profiles(process, &args.profile)?;
    let mut page = page();
    change.describe(&mut page, change.planned, process, args);
    show(page)?;
    Ok(ExitClass::Success)
}

fn report_secret(
    global: &GlobalArgs,
    process: &ProcessContext,
    args: &SecretArgs,
    change: &SecretChange,
) -> Result<ExitClass> {
    if !global.quiet {
        tell(|page| change.describe(page, change.done, process, args));
    }
    Ok(ExitClass::Success)
}

fn show_settings(
    global: &GlobalArgs,
    connection: &ConnectionArgs,
    format: OutputFormatOption,
    process: &ProcessContext,
) -> Result<ExitClass> {
    let flag_layer = context::flag_layer(connection, global, None)?;
    let lookup = context::keychain_lookup;
    let (settings, warnings) = resolve(
        flag_layer,
        Sources {
            env: &process.env,
            paths: process.paths.clone(),
            keychain: Some(&lookup),
        },
    )?;
    for warning in &warnings {
        tracing::warn!(code = warning.code, "{}", warning.message);
    }
    let lines = describe(&settings);
    match format {
        OutputFormatOption::Json => show_json(&serde_json::json!({
            "format_version": FORMAT_VERSION,
            "settings": lines,
        }))?,
        OutputFormatOption::Text => {
            let mut page = page();
            settings_page(&mut page, &lines);
            show(page)?;
        }
    }
    Ok(ExitClass::Success)
}

fn section_of(name: &str) -> &'static str {
    match name {
        "database" | "schema" | "schema_reach" | "dsn" | "service" | "host" | "hostaddr"
        | "port" | "user" | "password" | "channel_binding" | "connect_timeout"
        | "application_name" | "options" | "pooled" => CONNECTION,
        "row_cap"
        | "byte_cap"
        | "handle_expiry"
        | "cursor_expiry"
        | "statement_timeout"
        | "lock_timeout"
        | "transaction_timeout" => LIMITS,
        "audit" | "pg_bindir" | "output_dir" => AUDIT_AND_FILES,
        _ if name.starts_with("ssl") => CONNECTION,
        _ if name.starts_with("audit_") => AUDIT_AND_FILES,
        _ if name == "ssh" || name.starts_with("ssh.") => SSH_TUNNEL,
        _ if name.starts_with("http.") => HTTP_SERVER,
        _ => GENERAL,
    }
}

fn shown_value(line: &SettingLine) -> &str {
    let is_preset = line.origin == Origin::Preset.label();
    match (line.name.as_str(), line.text.as_str()) {
        (name, "") if LISTS.contains(&name) => "none",
        (_, "") => "not set",
        ("profile", "none") | (_, "unset") if is_preset => "not set",
        (_, text) => text,
    }
}

fn settings_page(page: &mut Page, lines: &[SettingLine]) {
    let rows_of = |section: &str| -> Vec<Row> {
        lines
            .iter()
            .filter(|line| section_of(&line.name) == section)
            .map(|line| {
                let value = shown_value(line);
                if Path::new(value).is_absolute() {
                    Row::exact(&line.name, value).with_source(&line.origin)
                } else {
                    Row::new(&line.name, &value.replace(',', ", ")).with_source(&line.origin)
                }
            })
            .collect()
    };
    let sections: Vec<(&str, Vec<Row>)> = SECTIONS
        .into_iter()
        .map(|section| (section, rows_of(section)))
        .collect();
    page.record(&sections);
}

fn show_paths(format: OutputFormatOption, process: &ProcessContext) -> Result<ExitClass> {
    let paths = &process.paths;
    match format {
        OutputFormatOption::Json => show_json(&serde_json::json!({
            "format_version": FORMAT_VERSION,
            "profiles": paths.config_file,
            "data": paths.data_dir,
            "logs": paths.log_dir,
        }))?,
        OutputFormatOption::Text => {
            let mut page = page();
            page.record(&[(
                "",
                vec![
                    Row::path("Profile file", &paths.config_file),
                    Row::path("Data", &paths.data_dir),
                    Row::path("Logs", &paths.log_dir),
                ],
            )]);
            show(page)?;
        }
    }
    Ok(ExitClass::Success)
}

fn init(process: &ProcessContext, force: bool, dry_run: bool) -> Result<ExitClass> {
    let path = &process.paths.config_file;
    let text = ownpg_core::config::profile::PROFILE_TEMPLATE;
    if dry_run {
        show_raw(text.as_bytes())?;
        return Ok(ExitClass::Success);
    }
    let _lock = lock_profiles(path)?;
    let mut saved = None;
    if force {
        if let Ok(previous) = std::fs::read(path) {
            let mut backup = path.as_os_str().to_owned();
            backup.push(".bak");
            let backup = PathBuf::from(backup);
            write_private(&backup, &previous)?;
            saved = Some(backup);
        }
        write_private(path, text.as_bytes())?;
    } else {
        create_private(path, text.as_bytes())?;
    }
    let mut page = page();
    let mut details = vec![Row::path("File", path)];
    if let Some(backup) = &saved {
        details.push(Row::path("Backup", backup));
    }
    details.push(Row::new(
        "Next",
        "edit the file, then run ownpg doctor -p local.",
    ));
    let words = if saved.is_some() {
        "Replaced the profile file with the starter one."
    } else {
        "Wrote the starter profile file."
    };
    page.change(words, details);
    show(page)?;
    Ok(ExitClass::Success)
}

fn load_profiles(process: &ProcessContext, profile: &str) -> Result<ProfileFile> {
    let path = &process.paths.config_file;
    let file = ProfileFile::load(path)?.ok_or_else(|| Error::ProfileUnknown {
        name: profile.to_owned(),
        path: path.clone(),
        known_names: Vec::new(),
    })?;
    file.profile(profile, path)?;
    Ok(file)
}

fn read_secret(global: &GlobalArgs, process: &ProcessContext) -> Result<Secret> {
    let no_input =
        global.no_input || ownpg_core::config::no_input_from_env(&process.env)?.unwrap_or(false);
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        if no_input {
            return Err(Error::ArgumentInvalid {
                argument: "--no-input".to_owned(),
                detail: "a password prompt is needed; pipe the password on stdin instead"
                    .to_owned(),
            });
        }
        return rpassword::prompt_password("Password (not echoed): ")
            .map(Secret::new)
            .map_err(|source| Error::InputUnreadable {
                stream: "the terminal".to_owned(),
                source,
            });
    }
    let mut text = String::new();
    stdin
        .lock()
        .read_to_string(&mut text)
        .map_err(|source| Error::InputUnreadable {
            stream: "stdin".to_owned(),
            source,
        })?;
    let trimmed_length = text.trim_end_matches(['\r', '\n']).len();
    text.truncate(trimmed_length);
    Ok(Secret::new(text))
}

fn resolved_profile(process: &ProcessContext, profile: &str) -> Result<Settings> {
    let (settings, warnings) = resolve(
        FlagLayer {
            profile: Some(profile.to_owned()),
            database: Some(ACCOUNT_PROBE_DATABASE.to_owned()),
            ..FlagLayer::default()
        },
        Sources {
            env: &process.env,
            paths: process.paths.clone(),
            keychain: None,
        },
    )?;
    for warning in warnings
        .iter()
        .filter(|warning| warning.code != "keychain_entry_missing")
    {
        tracing::warn!(code = warning.code, "{}", warning.message);
    }
    Ok(settings)
}

const ACCOUNT_PROBE_DATABASE: &str = "postgres";

fn set_password(global: &GlobalArgs, process: &ProcessContext, profile: &str) -> Result<()> {
    let _lock = lock_profiles(&process.paths.config_file)?;
    let mut file = load_profiles(process, profile)?;
    let password = read_secret(global, process)?;
    if password.expose().is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "password".to_owned(),
            detail: "an empty password was given".to_owned(),
        });
    }
    let account = password_account_for(&resolved_profile(process, profile)?);
    if let Some(profile_entry) = file.profiles.get_mut(profile) {
        profile_entry.password = None;
        profile_entry.password_keychain = Some(true);
    }
    store_then_save(
        process,
        &file,
        &account,
        "password_keychain",
        password.expose(),
    )?;
    tracing::debug!(profile, %account, "password stored in the platform keychain");
    Ok(())
}

fn store_then_save(
    process: &ProcessContext,
    file: &ProfileFile,
    account: &str,
    setting: &str,
    secret: &str,
) -> Result<()> {
    let previous = context::keychain_lookup(account)?;
    store_secret(account, setting, secret)?;
    if let Err(error) = file.save(&process.paths.config_file) {
        let restored = match &previous {
            Some(old) => store_secret(account, setting, old),
            None => forget_secret(account, setting),
        };
        if let Err(restore_error) = restored {
            return Err(Error::ConfigInvalid {
                setting: setting.to_owned(),
                value: account.to_owned(),
                detail: format!(
                    "the profile file could not be saved ({error}), and the keychain entry could not be put back ({restore_error}); run the command again"
                ),
            });
        }
        return Err(error);
    }
    Ok(())
}

fn store_secret(account: &str, setting: &str, secret: &str) -> Result<()> {
    keychain_entry(account)?
        .set_password(secret)
        .map_err(|error| Error::ConfigInvalid {
            setting: setting.to_owned(),
            value: account.to_owned(),
            detail: error.to_string(),
        })
}

fn forget_secret(account: &str, setting: &str) -> Result<()> {
    match keychain_entry(account)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(Error::ConfigInvalid {
            setting: setting.to_owned(),
            value: account.to_owned(),
            detail: error.to_string(),
        }),
    }
}

fn ssh_account(process: &ProcessContext, profile: &str) -> Result<String> {
    ssh_secret_account_for(&resolved_profile(process, profile)?).ok_or_else(|| {
        Error::ArgumentInvalid {
            argument: "profile".to_owned(),
            detail: format!("profile `{profile}` has no SSH route"),
        }
    })
}

fn set_ssh_passphrase(global: &GlobalArgs, process: &ProcessContext, profile: &str) -> Result<()> {
    let _lock = lock_profiles(&process.paths.config_file)?;
    let mut file = load_profiles(process, profile)?;
    if file
        .profiles
        .get(profile)
        .is_none_or(|profile_entry| profile_entry.ssh.is_none())
    {
        return Err(Error::ArgumentInvalid {
            argument: "profile".to_owned(),
            detail: format!("profile `{profile}` has no [profiles.{profile}.ssh] section"),
        });
    }
    let passphrase = read_secret(global, process)?;
    if passphrase.expose().is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: "passphrase".to_owned(),
            detail: "an empty passphrase was given".to_owned(),
        });
    }
    let account = ssh_account(process, profile)?;
    if let Some(ssh) = file
        .profiles
        .get_mut(profile)
        .and_then(|profile_entry| profile_entry.ssh.as_mut())
    {
        ssh.passphrase_keychain = Some(true);
    }
    store_then_save(
        process,
        &file,
        &account,
        "passphrase_keychain",
        passphrase.expose(),
    )?;
    tracing::debug!(profile, %account, "ssh passphrase stored in the platform keychain");
    Ok(())
}

fn unset_ssh_passphrase(process: &ProcessContext, profile: &str) -> Result<()> {
    let _lock = lock_profiles(&process.paths.config_file)?;
    let mut file = load_profiles(process, profile)?;
    let account = ssh_account(process, profile)?;
    forget_secret(&account, "passphrase_keychain")?;
    if let Some(ssh) = file
        .profiles
        .get_mut(profile)
        .and_then(|profile_entry| profile_entry.ssh.as_mut())
    {
        ssh.passphrase_keychain = None;
    }
    file.save(&process.paths.config_file)?;
    tracing::debug!(profile, %account, "ssh passphrase removed from the platform keychain");
    Ok(())
}

fn unset_password(process: &ProcessContext, profile: &str) -> Result<()> {
    let _lock = lock_profiles(&process.paths.config_file)?;
    let mut file = load_profiles(process, profile)?;
    let account = password_account_for(&resolved_profile(process, profile)?);
    forget_secret(&account, "password_keychain")?;
    if let Some(profile_entry) = file.profiles.get_mut(profile) {
        profile_entry.password_keychain = None;
    }
    file.save(&process.paths.config_file)?;
    tracing::debug!(profile, %account, "password removed from the platform keychain");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(name: &str, text: &str, origin: &str) -> SettingLine {
        SettingLine {
            name: name.to_owned(),
            text: text.to_owned(),
            origin: origin.to_owned(),
        }
    }

    #[test]
    fn the_settings_stand_in_sections_with_their_source_in_its_own_column() {
        let lines = [
            line("mode", "read-write", "built-in default"),
            line("allow_masking_changes", "true", "built-in default"),
            line("sslmode", "prefer", "built-in default"),
            line("database", "app", "flag"),
            line("password", "set", "environment"),
            line("lock_timeout", "5000 ms", "built-in default"),
            line("ssh.connect_timeout", "10000 ms", "profile"),
            line(
                "http.allowed_hosts",
                "localhost,127.0.0.1,db.example.com:8765,db.example.com,[::1]:8765",
                "environment",
            ),
            line("http.trusted_proxies", "", "built-in default"),
            line(
                "audit_path",
                "/var/lib/ownpg/data/audit/of/a/long/folder/name/that/never/wraps/audit.jsonl",
                "profile",
            ),
        ];
        for width in [80, 40] {
            let mut page = Page::new(Some(width));
            settings_page(&mut page, &lines);
            let shown = anstream::adapter::strip_str(&page.finish()).to_string();
            insta::assert_snapshot!(format!("settings-{width}"), shown);
        }
    }
}
