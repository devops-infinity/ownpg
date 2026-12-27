use std::ffi::OsString;
use std::io::IsTerminal as _;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::error::ErrorKind;
use clap::{
    ArgAction, Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum, ValueHint,
};
use ownpg_core::error::ErrorId;
use ownpg_core::secrets::text_without_secrets;

use crate::guide::{HELP_PAGES, VARIABLES};
use crate::output::{report_error, stdout_error, tell};
use crate::ui::{self, ColorWhen, GLOBAL_OPTIONS, Stream};

#[derive(Debug, Parser)]
#[command(
    name = "ownpg",
    version,
    about = "PostgreSQL DBA tools for AI clients over the Model Context Protocol",
    long_about = "OwnPG serves a PostgreSQL server to an AI client over the Model Context \
                  Protocol, in read-write (the default), read-only, or write-only mode.\n\n\
                  With no command, ownpg serves over stdio with the default settings.",
    disable_help_subcommand = true,
    disable_help_flag = true,
    disable_version_flag = true,
    infer_subcommands = false,
    propagate_version = true
)]
pub(crate) struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Clone, Default, Args)]
#[command(next_help_heading = GLOBAL_OPTIONS)]
pub(crate) struct GlobalArgs {
    #[arg(
        short = 'v',
        long,
        global = true,
        action = ArgAction::Count,
        help = "More log detail; repeat for trace",
        long_help = "Write more log detail to stderr. Repeat it for trace. RUST_LOG adds to it."
    )]
    pub verbose: u8,

    #[arg(
        short = 'q',
        long,
        global = true,
        conflicts_with = "verbose",
        help = "Log errors only"
    )]
    pub quiet: bool,

    #[arg(
        long,
        global = true,
        help = "Never prompt; fail instead",
        long_help = "Never prompt; fail instead. CI=true has the same effect."
    )]
    pub no_input: bool,

    #[arg(
        long,
        global = true,
        value_enum,
        value_name = "WHEN",
        default_value_t = ColorWhen::Auto,
        help = "auto, always, or never (default: auto)",
        long_help = "When to color the output, also this help. auto follows NO_COLOR, then CLICOLOR_FORCE, then CLICOLOR, then the terminal."
    )]
    pub color: ColorWhen,

    #[arg(
        long,
        global = true,
        value_enum,
        value_name = "FORMAT",
        default_value_t = LogFormatOption::Text,
        help = "text or json (default: text)",
        long_help = "Shape of the log lines on stderr."
    )]
    pub log_format: LogFormatOption,

    #[arg(
        long,
        global = true,
        value_name = "PATH",
        value_hint = ValueHint::FilePath,
        help = "Also write logs to this file",
        long_help = "Also write logs to this file. It is rotated each day, and the newest eight files are kept. A bare name lands in the log directory that ownpg config path prints."
    )]
    pub log_file: Option<PathBuf>,

    #[arg(
        long,
        global = true,
        value_name = "FILE",
        value_hint = ValueHint::FilePath,
        help = "Profile file to read",
        long_help = "Profile file to read instead of the one in the config directory."
    )]
    pub config: Option<PathBuf>,

    #[arg(
        short = 'h',
        long,
        global = true,
        action = ArgAction::Help,
        help = "Print this summary, or the full text with --help",
        long_help = "Print the full text, or a summary with -h."
    )]
    pub help: Option<bool>,

    #[arg(
        short = 'V',
        long,
        global = true,
        action = ArgAction::Version,
        help = "Print the version line"
    )]
    pub version: Option<bool>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    #[command(
        about = "Serve the database to an MCP client over stdio or HTTP",
        long_about = "Serve the database to an MCP client over stdio or Streamable HTTP. This is what ownpg does with no command."
    )]
    Serve(ServeArgs),

    #[command(about = "Check the settings, the connection, and the agent skill")]
    Doctor(DoctorArgs),

    #[command(
        about = "Ask a running HTTP server whether it is ready",
        long_about = "Ask a running HTTP server whether it is ready. The exit code is 0 when it is and 1 when it is not."
    )]
    Health(HealthArgs),

    #[command(subcommand, about = "Manage the profile file and stored passwords")]
    Config(ConfigCommand),

    #[command(subcommand, about = "Check or export the audit log")]
    Audit(AuditCommand),

    #[command(about = "Write the manual page to stdout")]
    Man {
        #[arg(
            value_name = "COMMAND",
            help = "Command to write the page for, such as config show",
            long_help = "Write the page for one command instead of the whole tool. A nested command is named in full, as in config show."
        )]
        command_words: Vec<String>,
    },

    #[command(about = "Print the agent skill, or install it for your AI tools")]
    Skill(SkillArgs),

    #[command(about = "Print a CycloneDX bill of materials as JSON")]
    Sbom,

    #[command(
        about = "Check for a newer release",
        long_about = "Check for a newer release. It never upgrades itself."
    )]
    Update(UpdateArgs),

    #[command(about = "Write a shell completion script to stdout")]
    Completions {
        #[arg(
            value_enum,
            help = "bash, elvish, fish, powershell, or zsh",
            long_help = "Shell to write the script for."
        )]
        shell: ShellOption,
    },

    #[command(about = "Print the version, the commit, and the build date")]
    Version(VersionArgs),
}

const CONNECTION: &str = "Connection";
const ACCESS: &str = "Access";
const SSH_TUNNEL: &str = "SSH tunnel";
const HTTP_SERVER: &str = "HTTP server";
const AUDIT_AND_FILES: &str = "Audit and files";

#[derive(Debug, Clone, Default, Args)]
pub(crate) struct ConnectionArgs {
    #[arg(
        short = 'd',
        long,
        value_name = "NAME",
        help_heading = CONNECTION,
        help = "Database to use"
    )]
    pub database: Option<String>,

    #[arg(
        short = 's',
        long,
        value_name = "NAME",
        help_heading = CONNECTION,
        help = "Default schema, and the only one if set",
        long_help = "Default schema of a call. When you set it, every call is held to it. Without it, public is the default and every schema the role can reach is open."
    )]
    pub schema: Option<String>,

    #[arg(
        short = 'p',
        long,
        value_name = "NAME",
        help_heading = CONNECTION,
        help = "Profile to read from the profile file"
    )]
    pub profile: Option<String>,

    #[arg(
        long,
        value_name = "HOST",
        value_hint = ValueHint::Hostname,
        help_heading = CONNECTION,
        help = "Host name, address, or socket directory"
    )]
    pub host: Option<String>,

    #[arg(
        long,
        value_name = "PORT",
        value_parser = clap::value_parser!(u16).range(1..),
        help_heading = CONNECTION,
        help = "TCP port, or the socket file suffix"
    )]
    pub port: Option<u16>,

    #[arg(
        short = 'U',
        long,
        value_name = "ROLE",
        help_heading = CONNECTION,
        help = "Role to connect as"
    )]
    pub user: Option<String>,

    #[arg(
        long,
        value_enum,
        value_name = "MODE",
        help_heading = CONNECTION,
        help = "TLS requirement, as in libpq",
        long_help = "TLS requirement. Each value means what it means in libpq."
    )]
    pub sslmode: Option<SslModeOption>,

    #[arg(
        long,
        value_name = "FILE",
        value_hint = ValueHint::FilePath,
        help_heading = CONNECTION,
        help = "Root certificate file, or system",
        long_help = "Root certificate file, or system for the trust store of the platform."
    )]
    pub sslrootcert: Option<PathBuf>,

    #[arg(
        short = 'm',
        long,
        value_enum,
        value_name = "MODE",
        help_heading = ACCESS,
        help = "read-write (default), read-only, or write-only",
        long_help = "Access mode for this run. The default is read-write; read-only holds every statement to reading."
    )]
    pub mode: Option<ModeOption>,

    #[arg(
        long,
        value_name = "GROUPS",
        value_delimiter = ',',
        help_heading = ACCESS,
        help = "Load only these tool groups (default: all)",
        long_help = "Load fewer tool groups than the mode allows, separated by commas: write, transactions, ddl, roles, maintenance, monitoring, host."
    )]
    pub tools: Vec<String>,

    #[arg(
        long,
        help_heading = ACCESS,
        help = "Refuse to start on a superuser role",
        long_help = "Refuse to start on a superuser, rds_superuser, or BYPASSRLS role. It is on by default with --http and off otherwise."
    )]
    pub strict_role: bool,

    #[arg(
        long,
        value_name = "[USER@]HOST[:PORT]",
        value_hint = ValueHint::Hostname,
        help_heading = SSH_TUNNEL,
        help = "Connect through this bastion"
    )]
    pub ssh: Option<String>,

    #[arg(
        long,
        value_enum,
        value_name = "TRANSPORT",
        help_heading = SSH_TUNNEL,
        help = "in-process or system",
        long_help = "SSH client to use: the built-in one, or the ssh command of the system."
    )]
    pub ssh_transport: Option<SshTransportOption>,

    #[arg(
        long,
        help_heading = SSH_TUNNEL,
        help = "Record an unknown host key",
        long_help = "Record the host key of an unknown bastion on first use."
    )]
    pub ssh_trust_new_host: bool,
}

#[derive(Debug, Clone, Default, Args)]
pub(crate) struct ServeArgs {
    #[command(flatten)]
    pub connection: ConnectionArgs,

    #[arg(
        long,
        help_heading = HTTP_SERVER,
        help = "Serve Streamable HTTP instead of stdio"
    )]
    pub http: bool,

    #[arg(
        long,
        requires = "http",
        value_name = "ADDR",
        value_hint = ValueHint::Hostname,
        help_heading = HTTP_SERVER,
        help = "Address to bind (default: 127.0.0.1:8765)",
        long_help = "Address to bind: host:port, a bare address, or :port. The default is 127.0.0.1:8765."
    )]
    pub bind: Option<String>,

    #[arg(
        long,
        requires = "http",
        value_enum,
        value_name = "MODE",
        help_heading = HTTP_SERVER,
        help = "none, bearer, or oauth",
        long_help = "How HTTP clients prove who they are."
    )]
    pub auth: Option<AuthOption>,

    #[arg(
        long,
        help_heading = AUDIT_AND_FILES,
        help = "Turn the audit log off for this run"
    )]
    pub no_audit: bool,

    #[arg(
        long,
        value_name = "FILE",
        value_hint = ValueHint::FilePath,
        help_heading = AUDIT_AND_FILES,
        help = "Write the audit log to this file",
        long_help = "Write the audit log to this file instead of the data directory."
    )]
    pub audit_path: Option<PathBuf>,

    #[arg(
        long,
        value_name = "DIR",
        value_hint = ValueHint::DirPath,
        help_heading = AUDIT_AND_FILES,
        help = "Directory that holds pg_dump and the rest",
        long_help = "Directory that holds pg_dump and the other PostgreSQL programs."
    )]
    pub pg_bindir: Option<PathBuf>,

    #[arg(
        long,
        value_name = "DIR",
        value_hint = ValueHint::DirPath,
        help_heading = AUDIT_AND_FILES,
        help = "Directory the host tools write into",
        long_help = "Directory that the tools which run a PostgreSQL program write their files into. The default is a folder per database in the data directory."
    )]
    pub output_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Args)]
pub(crate) struct FormatArgs {
    #[arg(
        long,
        value_enum,
        value_name = "FORMAT",
        default_value_t = OutputFormatOption::Text,
        help = "text or json (default: text)",
        long_help = "Shape of the output: text for a person, json for a program."
    )]
    pub format: OutputFormatOption,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct VersionArgs {
    #[command(flatten)]
    pub output: FormatArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct UpdateArgs {
    #[command(flatten)]
    pub output: FormatArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct HealthArgs {
    #[arg(
        long,
        value_name = "ADDR",
        value_hint = ValueHint::Hostname,
        help = "Server address (default: 127.0.0.1:8765)",
        long_help = "Address the server binds: host:port, a bare address, or :port. The default is 127.0.0.1:8765."
    )]
    pub bind: Option<String>,

    #[arg(
        long,
        help = "Only check that the process answers",
        long_help = "Only check that the process answers, not that PostgreSQL and the audit log are ready."
    )]
    pub live: bool,

    #[arg(
        long,
        value_name = "SECONDS",
        default_value_t = 5,
        value_parser = clap::value_parser!(u64).range(1..=60),
        help = "Give up after this long, 1 to 60 (default: 5)",
        long_help = "Give up after this many seconds, from 1 to 60."
    )]
    pub timeout_seconds: u64,

    #[command(flatten)]
    pub output: FormatArgs,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct DoctorArgs {
    #[command(flatten)]
    pub connection: ConnectionArgs,

    #[command(flatten)]
    pub output: FormatArgs,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ConfigCommand {
    #[command(
        about = "Print every setting and where it came from",
        long_about = "Print every setting and where it came from. A secret is shown as the word set."
    )]
    Show {
        #[command(flatten)]
        connection: ConnectionArgs,

        #[command(flatten)]
        output: FormatArgs,
    },

    #[command(about = "Print where the profile file, the data, and the logs are")]
    Path {
        #[command(flatten)]
        output: FormatArgs,
    },

    #[command(about = "Write a starter profile file")]
    Init {
        #[arg(
            long,
            help = "Replace a profile file that exists",
            long_help = "Replace a profile file that exists. The old one is kept beside it, with the date in its name."
        )]
        force: bool,

        #[arg(
            long,
            help = "Print the file instead of writing it",
            long_help = "Print the file instead of writing it, and say on stderr what would happen to a file that exists."
        )]
        dry_run: bool,
    },

    #[command(
        name = "set-password",
        about = "Store a profile's password in the keychain",
        long_about = "Store a profile's password in the platform keychain. It is read from the terminal without echo, or from stdin."
    )]
    SetPassword(SecretArgs),

    #[command(
        name = "unset-password",
        about = "Remove a profile's password from the keychain"
    )]
    UnsetPassword(SecretArgs),

    #[command(
        name = "set-ssh-passphrase",
        about = "Store a profile's SSH key passphrase",
        long_about = "Store the passphrase of a profile's SSH key in the platform keychain. It is read from the terminal without echo, or from stdin."
    )]
    SetSshPassphrase(SecretArgs),

    #[command(
        name = "unset-ssh-passphrase",
        about = "Remove a profile's SSH key passphrase"
    )]
    UnsetSshPassphrase(SecretArgs),
}

#[derive(Debug, Clone, Args)]
pub(crate) struct SecretArgs {
    #[arg(value_name = "PROFILE", help = "Profile the secret belongs to")]
    pub profile: String,

    #[arg(
        long,
        help = "Say what would change and change nothing",
        long_help = "Say what would change, and touch neither the keychain nor the file."
    )]
    pub dry_run: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum AuditCommand {
    #[command(
        about = "Check that no line of an audit log was changed",
        long_about = "Check that no line of an audit log was changed: every line must chain to the one before it."
    )]
    Verify {
        #[arg(value_name = "FILE", value_hint = ValueHint::FilePath, help = "Audit log to check")]
        path: PathBuf,

        #[command(flatten)]
        output: FormatArgs,
    },

    #[command(about = "Write the audit records of a time range")]
    Export(ExportArgs),
}

#[derive(Debug, Clone, Args)]
pub(crate) struct ExportArgs {
    #[arg(
        long,
        value_name = "FILE",
        value_hint = ValueHint::FilePath,
        help = "Audit log to read, or - for stdin"
    )]
    pub file: PathBuf,

    #[arg(
        long,
        value_name = "TIME",
        value_parser = crate::audit_cmd::instant,
        help = "Keep records from this time on",
        long_help = "Keep records at or after this RFC 3339 time, such as 2026-12-01T00:00:00Z. Without it, there is no lower limit."
    )]
    pub since: Option<i128>,

    #[arg(
        long,
        value_name = "TIME",
        value_parser = crate::audit_cmd::instant,
        help = "Keep records up to this time",
        long_help = "Keep records at or before this RFC 3339 time, such as 2026-12-31T23:59:59Z. Without it, there is no upper limit."
    )]
    pub until: Option<i128>,

    #[arg(
        long,
        value_name = "FILE",
        value_hint = ValueHint::FilePath,
        help = "Write the records here instead of stdout, which is also -"
    )]
    pub out: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Args)]
pub(crate) struct SkillArgs {
    #[command(subcommand)]
    pub command: Option<SkillCommand>,
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum SkillCommand {
    #[command(about = "Install or update the skill for an AI tool")]
    Install(SkillInstallArgs),

    #[command(subcommand, about = "Switch the install that serve runs at startup")]
    AutoInstall(SkillAutoInstallCommand),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
pub(crate) enum SkillAutoInstallCommand {
    #[command(about = "Let serve write the skill for each AI tool it finds")]
    On,

    #[command(about = "Stop serve from writing the skill")]
    Off,

    #[command(about = "Show whether the switch is on, and what decides it")]
    Status {
        #[command(flatten)]
        output: FormatArgs,
    },
}

#[derive(Debug, Clone, Args)]
pub(crate) struct SkillInstallArgs {
    #[arg(
        long,
        value_name = "TARGET",
        value_hint = ValueHint::DirPath,
        default_value = "auto",
        help = "claude, agents, commandcode, auto, or a folder",
        long_help = "Where to install: claude (~/.claude/skills), agents (~/.agents/skills), commandcode (~/.commandcode/skills), auto (every tool whose folder exists), or the absolute path of a skills folder."
    )]
    pub to: String,

    #[arg(long, help = "Say what would change and write nothing")]
    pub dry_run: bool,

    #[command(flatten)]
    pub output: FormatArgs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ModeOption {
    #[value(name = "read-only", aliases = ["ro", "readonly"])]
    ReadOnly,
    #[value(name = "write-only", aliases = ["wo", "writeonly"])]
    WriteOnly,
    #[value(name = "read-write", aliases = ["rw", "readwrite"])]
    ReadWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum SslModeOption {
    Disable,
    Allow,
    Prefer,
    Require,
    #[value(name = "verify-ca")]
    VerifyCa,
    #[value(name = "verify-full")]
    VerifyFull,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum SshTransportOption {
    #[value(name = "in-process")]
    InProcess,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum AuthOption {
    None,
    Bearer,
    Oauth,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum LogFormatOption {
    #[default]
    Text,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum OutputFormatOption {
    Text,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ShellOption {
    Bash,
    Elvish,
    Fish,
    #[value(name = "powershell")]
    PowerShell,
    Zsh,
}

pub(crate) fn command(width: Option<usize>) -> clap::Command {
    ui::lay_out_help(
        Cli::command().version(crate::build_info::version_line()),
        HELP_PAGES,
        VARIABLES,
        &crate::man::exit_code_help(),
        width,
    )
}

const fn usage_code(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::InvalidSubcommand | ErrorKind::MissingSubcommand => {
            ErrorId::CommandUnknown.as_str()
        }
        _ => ErrorId::ArgumentInvalid.as_str(),
    }
}

fn shown_mistake(error: &clap::Error) -> ui::Problem {
    let mut problem = ui::usage_problem(error, usage_code(error.kind()));
    problem.what = text_without_secrets(&problem.what);
    problem.fix = text_without_secrets(&problem.fix);
    problem
}

fn stop(error: &clap::Error, arguments: &[OsString]) -> ExitCode {
    let is_help = matches!(
        error.kind(),
        ErrorKind::DisplayHelp
            | ErrorKind::DisplayVersion
            | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    );
    if is_help {
        if let Err(source) = ui::show_help(error) {
            let unwritten = stdout_error(source);
            report_error(&unwritten);
            return ExitCode::from(unwritten.exit_class().code());
        }
    } else {
        let mistake = shown_mistake(error);
        tell(|page| page.error(&mistake));
        if was_started_by_a_client(arguments) {
            crate::serve::answer_a_wrong_command_line(&mistake);
        }
    }
    u8::try_from(error.exit_code()).map_or(ExitCode::FAILURE, ExitCode::from)
}

const GLOBAL_OPTIONS_WITH_A_VALUE: [&str; 4] =
    ["--color", "--log-format", "--log-file", "--config"];

fn names_the_server(words: &[String]) -> bool {
    let tree = Cli::command();
    let mut words = words.iter();
    let mut may_be_a_value = false;
    while let Some(word) = words.next() {
        if GLOBAL_OPTIONS_WITH_A_VALUE.contains(&word.as_str()) {
            words.next();
            may_be_a_value = false;
        } else if word.starts_with('-') {
            may_be_a_value = !word.contains('=');
        } else if tree.find_subcommand(word).is_some() {
            return word == "serve";
        } else if may_be_a_value {
            may_be_a_value = false;
        } else {
            return false;
        }
    }
    true
}

fn was_started_by_a_client(arguments: &[OsString]) -> bool {
    let words: Vec<String> = arguments
        .iter()
        .skip(1)
        .map(|word| word.to_string_lossy().into_owned())
        .collect();
    names_the_server(&words)
        && !words.iter().any(|word| word == "--http")
        && !std::io::stdin().is_terminal()
        && !std::io::stdout().is_terminal()
}

impl Cli {
    pub(crate) fn parse_args() -> Result<Self, ExitCode> {
        let arguments: Vec<OsString> = std::env::args_os().collect();
        let requested = ui::requested_color(&arguments);
        ui::choose_color(requested, |name| std::env::var(name).ok()).write_global();
        command(ui::width(Stream::Stdout))
            .try_get_matches_from(&arguments)
            .and_then(|matches| Self::from_arg_matches(&matches))
            .map_err(|error| stop(&error, &arguments))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("ownpg").chain(args.iter().copied()))
    }

    #[test]
    fn the_command_tree_is_well_formed() {
        command(Some(80)).debug_assert();
    }

    #[test]
    fn the_command_of_the_registry_entry_starts_the_server() {
        let registry_entry: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../server.json"
        )))
        .unwrap();
        let packages = registry_entry["packages"].as_array().unwrap();
        assert!(!packages.is_empty());
        for package in packages {
            let mut words = Vec::new();
            for argument in package["packageArguments"].as_array().unwrap() {
                let argument_text = argument["value"]
                    .as_str()
                    .or_else(|| argument["default"].as_str())
                    .unwrap_or("app");
                if argument["type"] == "named" {
                    words.push(argument["name"].as_str().unwrap());
                }
                words.push(argument_text);
            }
            let parsed = parse(&words).unwrap_or_else(|error| panic!("{words:?}: {error}"));
            assert!(
                matches!(parsed.command, Some(Command::Serve(_))),
                "{words:?}"
            );
        }
    }

    #[test]
    fn every_example_line_parses_through_the_command_tree() {
        let mut checked = 0;
        for page in HELP_PAGES {
            for example in page.examples {
                let words: Vec<&str> = example.split_whitespace().skip(1).collect();
                assert!(parse(&words).is_ok(), "example does not parse: {example}");
                checked += 1;
            }
        }
        assert!(checked >= 40, "{checked}");
    }

    #[test]
    fn every_command_has_examples_and_every_nested_command_stands_in_a_group() {
        fn walk(command: &clap::Command, path: &str) {
            let page = HELP_PAGES
                .iter()
                .find(|page| page.path == path)
                .unwrap_or_else(|| panic!("`{path}` has no help page"));
            assert!(!page.examples.is_empty(), "`{path}` has no example");
            let mut grouped: Vec<&str> = page
                .groups
                .iter()
                .flat_map(|(_, names)| names.iter().copied())
                .collect();
            let mut nested: Vec<&str> = command
                .get_subcommands()
                .map(clap::Command::get_name)
                .collect();
            grouped.sort_unstable();
            nested.sort_unstable();
            assert_eq!(grouped, nested, "the groups of `{path}`");
            for subcommand in command.get_subcommands() {
                walk(
                    subcommand,
                    format!("{path} {}", subcommand.get_name()).trim(),
                );
            }
        }
        walk(&Cli::command(), "");
    }

    #[test]
    fn every_variable_in_the_help_belongs_to_an_option() {
        fn options(command: &clap::Command, found: &mut Vec<String>) {
            found.extend(
                command
                    .get_arguments()
                    .filter_map(|arg| arg.get_long().map(str::to_owned)),
            );
            for subcommand in command.get_subcommands() {
                options(subcommand, found);
            }
        }
        let mut found = Vec::new();
        options(&Cli::command(), &mut found);
        for (long, variable) in VARIABLES {
            assert!(found.iter().any(|name| name == long), "{variable}");
        }
    }

    #[test]
    fn every_subcommand_has_a_help_line() {
        fn check(command: &clap::Command) {
            for subcommand in command.get_subcommands() {
                assert!(
                    subcommand.get_about().is_some(),
                    "{} has no help line",
                    subcommand.get_name()
                );
                check(subcommand);
            }
        }
        check(&Cli::command());
    }

    fn pages(width: usize, is_long: bool) -> Vec<(String, String)> {
        fn collect(
            command: &mut clap::Command,
            prefix: &str,
            is_long: bool,
            pages: &mut Vec<(String, String)>,
        ) {
            let name = format!("{prefix} {}", command.get_name()).trim().to_owned();
            let help = if is_long {
                command.render_long_help()
            } else {
                command.render_help()
            };
            pages.push((name.clone(), help.to_string()));
            for subcommand in command.get_subcommands_mut() {
                collect(subcommand, &name, is_long, pages);
            }
        }
        let mut root = command(Some(width)).version("0.0.0");
        root.build();
        let mut pages = Vec::new();
        collect(&mut root, "", is_long, &mut pages);
        pages
    }

    fn page_text(pages: &[(String, String)]) -> String {
        pages
            .iter()
            .map(|(name, help)| format!("===== {name} =====\n{help}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_short_help_holds_one_line_per_option_at_80_columns() {
        for (name, help) in pages(80, false) {
            for line in help.lines() {
                assert!(line.chars().count() <= 80, "{name}: {line}");
                let is_option = line.trim_start().starts_with('-');
                assert!(
                    !is_option || line.trim_start().contains("  ") || line.contains("  -"),
                    "{name}: {line}"
                );
            }
            assert!(!help.contains("\n          "), "{name} wraps an option");
            assert!(!help.contains("Exit codes:"), "{name}");
            let global = help.find("Global options:").expect("the global options");
            assert!(
                help.rfind("options:\n") <= Some(global + 7),
                "{name} has a section after the global options"
            );
            assert!(
                help.find("Examples:") < Some(global) && help.contains("Examples:"),
                "{name}"
            );
        }
    }

    #[test]
    fn the_long_help_names_every_exit_code_on_its_own_line() {
        for (name, help) in pages(80, true) {
            for (code, _) in crate::man::EXIT_STATUS {
                assert!(
                    help.lines()
                        .any(|line| line.trim_start().starts_with(&format!("{code} "))),
                    "{name} lacks exit code {code}"
                );
            }
        }
    }

    #[test]
    fn serve_help_names_the_skill_auto_install_switch() {
        let pages = pages(80, true);
        let serve = pages.iter().find(|(name, _)| name == "ownpg serve");
        assert!(serve.is_some_and(|(_, help)| help.contains("OWNPG_SKILL_AUTO_INSTALL")));
    }

    #[test]
    fn a_command_line_mistake_becomes_the_shared_error_shape() {
        let problem = |words: &[&str]| {
            let error = command(None)
                .try_get_matches_from(std::iter::once("ownpg").chain(words.iter().copied()))
                .expect_err("the words are refused");
            ui::usage_problem(&error, usage_code(error.kind()))
        };
        let unknown = problem(&["serve", "--databse", "app"]);
        assert_eq!(unknown.what, "unexpected argument '--databse' found");
        assert!(unknown.fix.contains("--database"), "{}", unknown.fix);
        assert_eq!(unknown.commands, ["ownpg serve --help"]);
        assert_eq!(unknown.code, "argument.invalid");
        let value = problem(&["serve", "--mode", "nope"]);
        assert!(value.fix.contains("read-only, write-only, read-write"));
        let command = problem(&["srve"]);
        assert_eq!(command.code, "command.unknown");
        let missing = problem(&["completions"]);
        assert!(missing.what.contains("<SHELL>"), "{}", missing.what);
    }

    #[test]
    fn a_connection_string_in_a_mistyped_command_line_loses_its_password() {
        for words in [
            vec!["ownpg", "serve", "postgresql://app:hunter2@db/app"],
            vec!["ownpg", "postgresql://app:hunter2@db/app"],
            vec!["ownpg", "serve", "host=db password=hunter2"],
        ] {
            let error = command(None)
                .try_get_matches_from(&words)
                .expect_err("the words are refused");
            let mistake = shown_mistake(&error);
            let shown = format!("{mistake:?}");
            assert!(!shown.contains("hunter2"), "{shown}");
            assert!(mistake.what.contains("***"), "{shown}");
        }
    }

    #[test]
    fn only_a_command_line_of_the_server_is_answered_as_one() {
        for (line, is_server) in [
            ("", true),
            ("serve --databse app", true),
            ("--databse app", true),
            ("--no-input serve --bad", true),
            ("--log-file doctor serve --bad", true),
            ("--no-input doctor --formt json", false),
            ("-v doctor --bad", false),
            ("--config /srv/p.toml config shw", false),
            ("--color=never doctor --bad", false),
            ("srve", false),
        ] {
            let words: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
            assert_eq!(names_the_server(&words), is_server, "{line}");
        }
    }

    #[test]
    fn the_skill_command_prints_by_default_and_takes_an_install_target() {
        let plain = parse(&["skill"]).expect("the skill command parses");
        let Some(Command::Skill(args)) = plain.command else {
            panic!("skill was expected");
        };
        assert!(args.command.is_none());
        let install = parse(&["skill", "install", "--to", "claude"])
            .expect("the skill install command parses");
        let Some(Command::Skill(args)) = install.command else {
            panic!("skill was expected");
        };
        let Some(SkillCommand::Install(options)) = args.command else {
            panic!("install was expected");
        };
        assert_eq!(options.to, "claude");
        assert!(!options.dry_run);
        assert!(parse(&["skill", "install", "--force"]).is_err());
    }

    #[test]
    fn the_auto_install_switch_takes_on_off_and_a_status_format() {
        for (words, expected) in [
            (vec!["on"], SkillAutoInstallCommand::On),
            (vec!["off"], SkillAutoInstallCommand::Off),
            (
                vec!["status"],
                SkillAutoInstallCommand::Status {
                    output: FormatArgs {
                        format: OutputFormatOption::Text,
                    },
                },
            ),
            (
                vec!["status", "--format", "json"],
                SkillAutoInstallCommand::Status {
                    output: FormatArgs {
                        format: OutputFormatOption::Json,
                    },
                },
            ),
        ] {
            let args: Vec<&str> = ["skill", "auto-install"].into_iter().chain(words).collect();
            let parsed = parse(&args).expect("the switch command parses");
            let Some(Command::Skill(SkillArgs {
                command: Some(SkillCommand::AutoInstall(command)),
            })) = parsed.command
            else {
                panic!("auto-install was expected");
            };
            assert_eq!(command, expected);
        }
        assert!(parse(&["skill", "auto-install"]).is_err());
    }

    #[test]
    fn no_command_means_serve_and_serve_accepts_the_connection_flags() {
        let bare = parse(&[]).unwrap();
        assert!(bare.command.is_none());
        let served = parse(&[
            "serve",
            "--mode",
            "rw",
            "-d",
            "app",
            "-s",
            "sales",
            "--tools",
            "ddl,roles",
            "--no-audit",
        ])
        .unwrap();
        let Some(Command::Serve(args)) = served.command else {
            panic!("serve was expected");
        };
        assert_eq!(args.connection.mode, Some(ModeOption::ReadWrite));
        assert_eq!(args.connection.database.as_deref(), Some("app"));
        assert_eq!(args.connection.schema.as_deref(), Some("sales"));
        assert_eq!(args.connection.tools, ["ddl", "roles"]);
        assert!(args.no_audit);
    }

    #[test]
    fn http_only_flags_need_http_and_quiet_conflicts_with_verbose() {
        assert!(parse(&["serve", "--bind", "0.0.0.0:1"]).is_err());
        assert!(parse(&["serve", "--auth", "none"]).is_err());
        assert!(parse(&["serve", "--http", "--auth", "bearer"]).is_ok());
        assert!(parse(&["-q", "-v", "doctor"]).is_err());
    }

    #[test]
    fn the_config_tree_names_every_documented_command() {
        for command in [
            "show",
            "path",
            "init",
            "set-password",
            "unset-password",
            "set-ssh-passphrase",
            "unset-ssh-passphrase",
        ] {
            let found = Cli::command()
                .find_subcommand("config")
                .and_then(|config| config.find_subcommand(command))
                .is_some();
            assert!(found, "config {command} is missing");
        }
        let parsed = parse(&["config", "set-password", "prod"]).unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Config(ConfigCommand::SetPassword(args))) if args.profile == "prod" && !args.dry_run
        ));
        assert!(parse(&["config", "cache-clear"]).is_err());
        let verify = parse(&["audit", "verify", "/tmp/audit.jsonl"]).unwrap();
        assert!(matches!(
            verify.command,
            Some(Command::Audit(AuditCommand::Verify { .. }))
        ));
    }

    #[test]
    fn the_rendered_help_of_every_command_is_pinned() {
        let short = pages(80, false);
        assert!(short.len() > 20, "{}", short.len());
        insta::assert_snapshot!("help-short-80", page_text(&short));
        insta::assert_snapshot!("help-long-80", page_text(&pages(80, true)));
        let narrow: Vec<(String, String)> = pages(40, false)
            .into_iter()
            .filter(|(name, _)| ["ownpg", "ownpg health"].contains(&name.as_str()))
            .collect();
        insta::assert_snapshot!("help-short-40", page_text(&narrow));
    }

    #[test]
    fn the_version_command_parses_alone_and_refuses_arguments() {
        let version = parse(&["version"]).expect("the version command parses");
        assert!(matches!(version.command, Some(Command::Version(_))));
        assert!(parse(&["version", "extra"]).is_err());
    }

    #[test]
    fn update_takes_the_shared_output_format_flag_only() {
        let json_update = parse(&["update", "--format", "json"]).expect("update takes --format");
        let Some(Command::Update(args)) = json_update.command else {
            panic!("update was expected");
        };
        assert_eq!(args.output.format, OutputFormatOption::Json);
        let text_update = parse(&["update"]).expect("update defaults to text");
        let Some(Command::Update(args)) = text_update.command else {
            panic!("update was expected");
        };
        assert_eq!(args.output.format, OutputFormatOption::Text);
        assert!(parse(&["update", "--json"]).is_err());
    }

    #[test]
    fn the_global_flags_parse_before_and_after_the_command() {
        let before = parse(&["-vv", "--log-format", "json", "doctor"]).unwrap();
        assert_eq!(before.global.verbose, 2);
        assert_eq!(before.global.log_format, LogFormatOption::Json);
        let after = parse(&["doctor", "--format", "json", "--no-input"]).unwrap();
        assert!(after.global.no_input);
        let Some(Command::Doctor(args)) = after.command else {
            panic!("doctor was expected");
        };
        assert_eq!(args.output.format, OutputFormatOption::Json);
    }
}
