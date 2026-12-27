use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ownpg_core::config::describe::{SettingLine, describe};
use ownpg_core::config::keychain::{password_account_for, ssh_secret_account_for};
use ownpg_core::config::profile::{
    PROFILE_TEMPLATE, ProfileText, StoredSecret, copies_with_a_password, is_absent, lock_profiles,
    write_starter,
};
use ownpg_core::config::{
    FlagLayer, Origin, Secret, Settings, Sources, no_input_from_env, resolve,
};
use ownpg_core::{Error, ExitClass, Result};

use crate::cli::{ConfigCommand, ConnectionArgs, GlobalArgs, OutputFormatOption, SecretArgs};
use crate::context::{self, KEYCHAIN_SERVICE, ProcessContext};
use crate::output::{FORMAT_VERSION, page, show, show_json, show_raw, tell, waiting_for};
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
        ConfigCommand::Init { force, dry_run } => init(global, process, *force, *dry_run),
        ConfigCommand::SetPassword(args) => store(global, process, args, StoredSecret::Password),
        ConfigCommand::UnsetPassword(args) => remove(global, process, args, StoredSecret::Password),
        ConfigCommand::SetSshPassphrase(args) => {
            store(global, process, args, StoredSecret::SshPassphrase)
        }
        ConfigCommand::UnsetSshPassphrase(args) => {
            remove(global, process, args, StoredSecret::SshPassphrase)
        }
    }
}

const fn name_of(secret: StoredSecret) -> &'static str {
    match secret {
        StoredSecret::Password => "password",
        StoredSecret::SshPassphrase => "SSH key passphrase",
    }
}

fn details(process: &ProcessContext, setting: &str) -> Vec<Row> {
    vec![
        Row::path("File", &process.paths.config_file),
        Row::exact("Setting", setting),
    ]
}

fn show_settings(
    global: &GlobalArgs,
    connection: &ConnectionArgs,
    format: OutputFormatOption,
    process: &ProcessContext,
) -> Result<ExitClass> {
    let flag_layer = context::flag_layer(connection, global, None)?;
    let limit = context::keychain_limit(global, process);
    let lookup = |account: &str| context::keychain_lookup_within(account, limit);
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

fn init(
    global: &GlobalArgs,
    process: &ProcessContext,
    force: bool,
    dry_run: bool,
) -> Result<ExitClass> {
    let path = &process.paths.config_file;
    if dry_run {
        show_raw(PROFILE_TEMPLATE.as_bytes())?;
        if !global.quiet {
            let words = planned_starter(is_absent(path)?, force);
            tell(|page| page.change(words, vec![Row::path("File", path)]));
        }
        return Ok(ExitClass::Success);
    }
    let _lock = lock_profiles(path)?;
    let starter = write_starter(path, force)?;
    let mut page = page();
    let mut details = vec![Row::path("File", path)];
    if let Some(backup) = &starter.backup {
        details.push(Row::path("Backup", backup));
    }
    details.push(Row::exact(
        "Next",
        &format!(
            "edit the file, then run {}",
            process.paths.command("doctor -p local")
        ),
    ));
    let words = if starter.has_replaced {
        "Replaced the profile file with the starter one."
    } else {
        "Wrote the starter profile file."
    };
    page.change(words, details);
    show(page)?;
    Ok(ExitClass::Success)
}

const fn planned_starter(is_absent: bool, force: bool) -> &'static str {
    match (is_absent, force) {
        (true, _) => "Would write this starter profile file.",
        (false, true) => {
            "Would replace the profile file that is there, and keep the old one beside it with the date in its name."
        }
        (false, false) => {
            "A profile file is there already, so nothing would be written. --force replaces it and keeps the old one beside it."
        }
    }
}

fn load_profiles(process: &ProcessContext, profile: &str) -> Result<ProfileText> {
    let path = &process.paths.config_file;
    let profiles = ProfileText::load(path)?.ok_or_else(|| Error::ProfileUnknown {
        name: profile.to_owned(),
        path: path.clone(),
        known_names: Vec::new(),
    })?;
    profiles.file().profile(profile, path)?;
    Ok(profiles)
}

fn read_secret(
    no_input: bool,
    is_terminal: bool,
    prompt: impl FnOnce() -> std::io::Result<String>,
    mut input: impl Read,
) -> Result<Secret> {
    if is_terminal {
        if no_input {
            return Err(Error::ArgumentInvalid {
                argument: "--no-input".to_owned(),
                detail: "a prompt is needed; pipe the secret on stdin instead".to_owned(),
            });
        }
        return prompt()
            .map(Secret::new)
            .map_err(|source| Error::InputUnreadable {
                stream: "the terminal".to_owned(),
                source,
            });
    }
    let mut text = String::new();
    input
        .read_to_string(&mut text)
        .map_err(|source| Error::InputUnreadable {
            stream: "stdin".to_owned(),
            source,
        })?;
    let trimmed_length = text.trim_end_matches(['\r', '\n']).len();
    text.truncate(trimmed_length);
    Ok(Secret::new(text))
}

fn is_without_input(
    global: &GlobalArgs,
    process: &ProcessContext,
    in_profile: Option<bool>,
) -> Result<bool> {
    Ok(global.no_input
        || no_input_from_env(&process.env)?
            .or(in_profile)
            .unwrap_or(false))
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
        .filter(|warning| !ABOUT_PASSWORDS.contains(&warning.code))
    {
        tracing::warn!(code = warning.code, "{}", warning.message);
    }
    Ok(settings)
}

const ACCOUNT_PROBE_DATABASE: &str = "postgres";
const ABOUT_PASSWORDS: [&str; 3] = [
    "password_env_unset",
    "password_file_ignored",
    "profile_password_plaintext",
];

fn account_of(process: &ProcessContext, profile: &str, secret: StoredSecret) -> Result<String> {
    let profiles = load_profiles(process, profile)?;
    let entry = profiles
        .file()
        .profile(profile, &process.paths.config_file)?;
    if secret == StoredSecret::SshPassphrase && entry.ssh.is_none() {
        return Err(Error::ArgumentInvalid {
            argument: "profile".to_owned(),
            detail: format!("profile `{profile}` has no [profiles.{profile}.ssh] section"),
        });
    }
    let settings = resolved_profile(process, profile)?;
    match secret {
        StoredSecret::Password => Ok(password_account_for(&settings)),
        StoredSecret::SshPassphrase => {
            ssh_secret_account_for(&settings).ok_or_else(|| Error::ArgumentInvalid {
                argument: "profile".to_owned(),
                detail: format!("profile `{profile}` has no SSH route"),
            })
        }
    }
}

fn store(
    global: &GlobalArgs,
    process: &ProcessContext,
    args: &SecretArgs,
    secret: StoredSecret,
) -> Result<ExitClass> {
    let profile = args.profile.as_str();
    let name = name_of(secret);
    let account = account_of(process, profile, secret)?;
    let setting = format!("{} = true", secret.setting());
    if args.dry_run {
        let mut page = page();
        page.change(
            &format!("Would store the {name} of profile `{profile}` in the keychain."),
            details(process, &setting),
        );
        show(page)?;
        return Ok(ExitClass::Success);
    }
    let limit = context::keychain_limit(global, process);
    look_at_the_keychain(global, &account, limit)?;
    let in_profile = load_profiles(process, profile)?
        .file()
        .profile(profile, &process.paths.config_file)?
        .no_input;
    let stdin = std::io::stdin();
    let given = read_secret(
        is_without_input(global, process, in_profile)?,
        stdin.is_terminal(),
        || rpassword::prompt_password("Password (not echoed): "),
        stdin.lock(),
    )?;
    if given.expose().is_empty() {
        return Err(Error::ArgumentInvalid {
            argument: name.to_owned(),
            detail: format!("an empty {name} was given"),
        });
    }
    let _lock = lock_profiles(&process.paths.config_file)?;
    let profiles = load_profiles(process, profile)?;
    let account = account_of(process, profile, secret)?;
    let changed = profiles.with_secret(profile, secret, true)?;
    let previous = context::keychain_lookup_within(&account, limit)?;
    context::keychain_store(&account, given.expose(), limit)?;
    if let Err(error) = profiles.save(&changed) {
        put_back(&account, previous.as_deref(), secret, limit, &error)?;
        return Err(error);
    }
    tracing::debug!(profile, %account, "{name} stored in the platform keychain");
    if !global.quiet {
        tell(|page| {
            page.change(
                &format!("Stored the {name} of profile `{profile}` in the keychain."),
                details(process, &setting),
            );
        });
    }
    if secret == StoredSecret::Password {
        name_the_copies(&copies_with_a_password(&process.paths.config_file));
    }
    Ok(ExitClass::Success)
}

fn look_at_the_keychain(global: &GlobalArgs, account: &str, limit: Duration) -> Result<()> {
    let _waiting = waiting_for(
        global,
        format!(
            "Waiting for the keychain, which may ask you to unlock it, for up to {} seconds.",
            limit.as_secs()
        ),
    );
    context::keychain_lookup_within(account, limit).map(|_| ())
}

fn put_back(
    account: &str,
    previous: Option<&str>,
    secret: StoredSecret,
    limit: Duration,
    failure: &Error,
) -> Result<()> {
    let restored = match previous {
        Some(old) => context::keychain_store(account, old, limit),
        None => context::keychain_forget(account, limit).map(|_| ()),
    };
    restored.map_err(|error| Error::ConfigInvalid {
        setting: secret.setting().to_owned(),
        value: account.to_owned(),
        detail: format!(
            "the profile file could not be saved ({failure}), and the keychain entry could not be put back ({error}); run the command again"
        ),
    })
}

fn name_the_copies(copies: &[PathBuf]) {
    if copies.is_empty() {
        return;
    }
    tell(|page| {
        page.sentence(
            "These older copies of the profile file still hold a password in plain text. Delete each one that you no longer need:",
        );
        for copy in copies {
            page.command(2, &copy.display().to_string());
        }
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Removal {
    Removed,
    NoEntry,
    Unseen(String),
}

fn remove(
    global: &GlobalArgs,
    process: &ProcessContext,
    args: &SecretArgs,
    secret: StoredSecret,
) -> Result<ExitClass> {
    let profile = args.profile.as_str();
    let name = name_of(secret);
    let account = account_of(process, profile, secret)?;
    let setting = format!("{}, cleared", secret.setting());
    if args.dry_run {
        let mut page = page();
        page.change(
            &format!("Would remove the {name} of profile `{profile}` from the keychain."),
            details(process, &setting),
        );
        show(page)?;
        return Ok(ExitClass::Success);
    }
    {
        let _lock = lock_profiles(&process.paths.config_file)?;
        let profiles = load_profiles(process, profile)?;
        profiles.save(&profiles.with_secret(profile, secret, false)?)?;
    }
    let limit = context::keychain_limit(global, process);
    let removal = match look_at_the_keychain(global, &account, limit)
        .and_then(|()| context::keychain_forget(&account, limit))
    {
        Ok(true) => Removal::Removed,
        Ok(false) => Removal::NoEntry,
        Err(Error::ConfigInvalid { detail, .. }) => Removal::Unseen(detail),
        Err(error) => Removal::Unseen(error.to_string()),
    };
    tracing::debug!(profile, %account, ?removal, "{name} taken out of the profile");
    if !global.quiet || removal != Removal::Removed {
        let mut rows = details(process, &setting);
        if removal != Removal::Removed {
            rows.push(Row::new(
                "Note",
                &format!(
                    "an entry for an earlier target can still be there; search the keychain for the service `{KEYCHAIN_SERVICE}`"
                ),
            ));
        }
        tell(|page| page.change(&removal_words(&removal, profile, name, &account), rows));
    }
    Ok(ExitClass::Success)
}

fn removal_words(removal: &Removal, profile: &str, name: &str, account: &str) -> String {
    match removal {
        Removal::Removed => {
            format!("Removed the {name} of profile `{profile}` from the keychain.")
        }
        Removal::NoEntry => {
            let target = account
                .split_once(" #")
                .map_or(account, |(target, _)| target)
                .trim_start_matches("pg:")
                .trim_start_matches("ssh:");
            format!(
                "Profile `{profile}` takes no {name} from the keychain now. The keychain held no entry for its target {target}."
            )
        }
        Removal::Unseen(reason) => format!(
            "Profile `{profile}` takes no {name} from the keychain now. The keychain could not be looked at, so its entry can still be there: {reason}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process_with(text: &str, folder: &Path) -> ProcessContext {
        let paths =
            ownpg_core::config::AppPaths::from_base(folder.join("config"), folder.join("data"));
        ownpg_core::config::profile::write_private(&paths.config_file, text.as_bytes()).unwrap();
        ProcessContext {
            env: ownpg_core::Environment::default(),
            paths,
        }
    }

    #[test]
    fn a_prompt_appears_only_for_a_person_and_a_pipe_is_read_without_one() {
        let unasked = || -> std::io::Result<String> { panic!("nobody is asked") };
        let piped = read_secret(true, false, unasked, &b"from a pipe\r\n"[..]).unwrap();
        assert_eq!(piped.expose(), "from a pipe");
        let typed = read_secret(false, true, || Ok("typed".to_owned()), std::io::empty()).unwrap();
        assert_eq!(typed.expose(), "typed");
        let refused = read_secret(true, true, unasked, std::io::empty()).unwrap_err();
        assert_eq!(refused.exit_class(), ExitClass::Usage);
        assert!(refused.to_string().contains("stdin"), "{refused}");
        let ended = read_secret(
            false,
            true,
            || Err(std::io::ErrorKind::Interrupted.into()),
            std::io::empty(),
        );
        assert_eq!(ended.unwrap_err().id().as_str(), "input.unreadable");
    }

    #[test]
    fn the_flag_then_the_environment_then_the_profile_switch_the_prompt_off() {
        let folder = tempfile::tempdir().unwrap();
        let mut process = process_with("[profiles.a]\n", folder.path());
        let flagged = GlobalArgs {
            no_input: true,
            ..GlobalArgs::default()
        };
        let plain = GlobalArgs::default();
        assert!(is_without_input(&flagged, &process, Some(false)).unwrap());
        assert!(is_without_input(&plain, &process, Some(true)).unwrap());
        assert!(!is_without_input(&plain, &process, None).unwrap());
        process.env = process.env.with_var("OWNPG_NO_INPUT", "false");
        assert!(!is_without_input(&plain, &process, Some(true)).unwrap());
    }

    #[test]
    fn a_dry_run_refuses_what_the_command_itself_refuses() {
        let folder = tempfile::tempdir().unwrap();
        let process = process_with("[profiles.plain]\ndatabase = \"app\"\n", folder.path());
        for change in [store, remove] {
            let run = |profile: &str, secret| {
                let args = SecretArgs {
                    profile: profile.to_owned(),
                    dry_run: true,
                };
                change(&GlobalArgs::default(), &process, &args, secret)
            };
            let error = run("plain", StoredSecret::SshPassphrase).unwrap_err();
            assert_eq!(error.id().as_str(), "argument.invalid");
            let error = run("nope", StoredSecret::Password).unwrap_err();
            assert_eq!(error.id().as_str(), "profile.unknown");
        }
    }

    #[test]
    fn a_removal_says_removed_only_when_an_entry_was_there() {
        let words = |removal: Removal| {
            removal_words(&removal, "prod", "password", "pg:app@db2:5432 #0123abcd")
        };
        assert!(words(Removal::Removed).starts_with("Removed the password"));
        let absent = words(Removal::NoEntry);
        assert!(!absent.contains("Removed"), "{absent}");
        assert!(absent.ends_with("target app@db2:5432."), "{absent}");
        let unseen = words(Removal::Unseen("no secret service".to_owned()));
        assert!(unseen.contains("no secret service"), "{unseen}");
        assert!(!unseen.contains("Removed"), "{unseen}");
    }

    #[test]
    fn a_dry_run_of_the_starter_says_what_a_file_that_exists_would_see() {
        assert!(planned_starter(true, false).starts_with("Would write"));
        assert!(planned_starter(false, true).contains("keep the old one"));
        assert!(planned_starter(false, false).contains("--force"));
    }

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
