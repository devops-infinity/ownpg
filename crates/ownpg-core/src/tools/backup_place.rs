use std::path::{Path, PathBuf};

use super::{Call, leftover_files};
use crate::config::Settings;
use crate::error::{Error, Result};

fn stays_behind(name: &str) -> bool {
    name.ends_with(super::host::PARTIAL_SUFFIX) || leftover_files::is_temporary(name)
}

fn move_one(from: &Path, to: &Path) {
    let is_free = std::fs::symlink_metadata(to)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
    if !is_free {
        return;
    }
    match std::fs::rename(from, to) {
        Ok(()) => tracing::info!(from = %from.display(), to = %to.display(), "moved a backup"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(%error, from = %from.display(), "a backup stays in the folder of an earlier version");
        }
    }
}

fn move_what_is_there(earlier: &Path, own: &Path) {
    let Ok(metadata) = std::fs::symlink_metadata(earlier) else {
        return;
    };
    if metadata.file_type().is_symlink() {
        if let Some(server) = own.parent()
            && crate::config::profile::create_private_directory(server).is_ok()
        {
            move_one(earlier, own);
        }
        return;
    }
    let mut names: Vec<String> = std::fs::read_dir(earlier)
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| !kind.is_symlink()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !stays_behind(name))
        .collect();
    names.sort_by_key(|name| name.starts_with('.'));
    if !names.is_empty() {
        if let Err(error) = crate::config::profile::create_private_directory(own) {
            tracing::warn!(%error, folder = %own.display(), "the backups stay in the folder of an earlier version");
            return;
        }
        for name in names {
            move_one(&earlier.join(&name), &own.join(&name));
        }
    }
    let _ = std::fs::remove_dir(earlier);
    if let Some(server) = earlier.parent() {
        let _ = std::fs::remove_dir(server);
    }
}

pub(crate) fn own_folder(settings: &Settings, identity: Option<&str>) -> Option<PathBuf> {
    let set = &settings.output_dir.as_ref()?.value;
    let Some(identity) = identity.filter(|_| settings.has_own_output_dir()) else {
        return Some(set.clone());
    };
    let own = settings.output_dir_of_server(identity);
    move_what_is_there(set, &own);
    Some(own)
}

fn folders_of_others(settings: &Settings, own: &Path) -> Vec<PathBuf> {
    if !settings.has_own_output_dir() {
        return Vec::new();
    }
    let mut folders = settings.output_dirs_at_this_address();
    folders.retain(|folder| folder != own);
    folders
}

pub(crate) fn note_of_others(settings: &Settings, own: &Path) -> Option<String> {
    let folders: Vec<String> = folders_of_others(settings, own)
        .iter()
        .filter(|folder| {
            std::fs::read_dir(folder).is_ok_and(|entries| {
                entries
                    .filter_map(std::result::Result::ok)
                    .any(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
            })
        })
        .map(|folder| format!("`{}`", folder.display()))
        .collect();
    (!folders.is_empty()).then(|| {
        format!(
            "backups of another server that was reached at this address lie in {}; pg_restore, pg_backup_check, and pg_restore_rehearsal find a file of them by its name",
            folders.join(", ")
        )
    })
}

pub(crate) fn find_input(
    settings: &Settings,
    own: &Path,
    argument: &str,
    name: &str,
) -> Result<PathBuf> {
    let missing = match super::host::existing_input(own, argument, name) {
        Ok(path) => return Ok(path),
        Err(error) if std::fs::symlink_metadata(own.join(name)).is_ok() => return Err(error),
        Err(error) => error,
    };
    let mut found: Vec<PathBuf> = folders_of_others(settings, own)
        .iter()
        .filter_map(|folder| super::host::existing_input(folder, argument, name).ok())
        .collect();
    match (found.pop(), found.as_slice()) {
        (None, _) => Err(missing),
        (Some(path), []) => Ok(path),
        (Some(path), more) => Err(Error::ArgumentInvalid {
            argument: argument.to_owned(),
            detail: format!(
                "several servers that were reached at this address have a backup of this name: {}, {}; copy the right one into {}",
                path.display(),
                more.iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                own.display()
            ),
        }),
    }
}

pub(crate) async fn input_of_the_call(call: &Call, argument: &str, name: &str) -> Result<PathBuf> {
    let own = super::host::output_dir(call).await?;
    find_input(call.settings(), &own, argument, name)
}

pub(crate) fn note_of_another_server(
    settings: &Settings,
    own: &Path,
    path: &Path,
) -> Option<String> {
    let folder = path.parent()?;
    folders_of_others(settings, own)
        .iter()
        .any(|other| other == folder)
        .then(|| {
            format!(
                "this backup is of another server that was reached at this address: {}",
                path.display()
            )
        })
}

fn leading_number(path: &Path) -> Option<u64> {
    use std::io::Read as _;
    let mut bytes = [0_u8; 8];
    std::fs::File::open(path)
        .ok()?
        .read_exact(&mut bytes)
        .ok()?;
    Some(u64::from_ne_bytes(bytes))
}

pub(crate) fn identity_of_a_base_backup(path: &Path) -> Option<String> {
    if let Some(number) = leading_number(&path.join("global").join("pg_control")) {
        return Some(number.to_string());
    }
    use std::io::Read as _;
    const KEY: &str = "\"System-Identifier\":";
    let mut start = Vec::new();
    std::fs::File::open(path.join("backup_manifest"))
        .ok()?
        .take(1_024)
        .read_to_end(&mut start)
        .ok()?;
    let start = String::from_utf8_lossy(&start);
    let (_, rest) = start.split_once(KEY)?;
    let digits: String = rest
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    (!digits.is_empty()).then_some(digits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppPaths, Environment, FlagLayer, Sources, resolve};

    const FIRST: &str = "7581234567890123456";
    const SECOND: &str = "7589999999999999999";

    fn settings_in(folder: &Path, port: &str) -> Settings {
        let env = Environment::default()
            .with_var("OWNPG_DATABASE", "shop")
            .with_var("OWNPG_HOST", "127.0.0.1")
            .with_var("OWNPG_PORT", port);
        let sources = Sources {
            env: &env,
            paths: AppPaths::from_base(folder.join("config"), folder.join("data")),
            keychain: None,
        };
        resolve(FlagLayer::default(), sources).unwrap().0
    }

    fn names_in(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn fill(folder: &Path, names: &[&str]) {
        std::fs::create_dir_all(folder).unwrap();
        for name in names {
            std::fs::write(folder.join(name), name).unwrap();
        }
    }

    #[test]
    fn a_folder_of_an_earlier_version_moves_and_its_running_work_stays() {
        let home = tempfile::tempdir().unwrap();
        let settings = settings_in(home.path(), "5432");
        let earlier = settings.own_output_dir();
        fill(
            &earlier,
            &[
                "a.dump",
                ".a.dump.contents.json",
                "b.dump.ownpg-partial",
                "c.dump",
            ],
        );
        std::fs::create_dir(earlier.join("base1")).unwrap();
        let own = own_folder(&settings, Some(FIRST)).unwrap();
        assert!(own.ends_with(format!("127%2e0%2e0%2e1_5432_{FIRST}/shop")));
        assert_eq!(
            names_in(&own),
            [".a.dump.contents.json", "a.dump", "base1", "c.dump"]
        );
        assert_eq!(names_in(&earlier), ["b.dump.ownpg-partial"]);
        std::fs::remove_file(earlier.join("b.dump.ownpg-partial")).unwrap();
        fill(&earlier, &["c.dump", "d.dump"]);
        std::fs::write(earlier.join("c.dump"), "another one").unwrap();
        own_folder(&settings, Some(FIRST)).unwrap();
        assert_eq!(
            std::fs::read_to_string(own.join("c.dump")).unwrap(),
            "c.dump"
        );
        assert!(own.join("d.dump").is_file());
        assert_eq!(names_in(&earlier), ["c.dump"], "nothing is overwritten");
        std::fs::remove_file(earlier.join("c.dump")).unwrap();
        own_folder(&settings, Some(FIRST)).unwrap();
        assert!(!earlier.parent().unwrap().exists(), "the empty folder goes");
    }

    #[test]
    fn many_starts_at_once_lose_no_backup() {
        let home = tempfile::tempdir().unwrap();
        let settings = settings_in(home.path(), "5432");
        let names: Vec<String> = (0..60).map(|number| format!("{number}.dump")).collect();
        let given: Vec<&str> = names.iter().map(String::as_str).collect();
        fill(&settings.own_output_dir(), &given);
        std::thread::scope(|threads| {
            for identity in [FIRST, FIRST, SECOND, SECOND] {
                let settings = &settings;
                threads.spawn(move || own_folder(settings, Some(identity)));
            }
        });
        let there: usize = [FIRST, SECOND]
            .iter()
            .map(|identity| names_in(&settings.output_dir_of_server(identity)).len())
            .sum();
        assert_eq!(there, 60);
        assert!(!settings.own_output_dir().exists());
    }

    #[test]
    fn a_chosen_folder_and_a_server_without_a_name_stay_as_they_are() {
        let home = tempfile::tempdir().unwrap();
        let mut settings = settings_in(home.path(), "5432");
        assert_eq!(
            own_folder(&settings, None).unwrap(),
            settings.own_output_dir()
        );
        let chosen = home.path().join("chosen");
        fill(&chosen, &["a.dump"]);
        settings.output_dir = Some(crate::config::Resolved {
            value: chosen.clone(),
            origin: crate::config::Origin::Flag,
        });
        assert_eq!(own_folder(&settings, Some(FIRST)).unwrap(), chosen);
        assert_eq!(names_in(&chosen), ["a.dump"]);
        assert_eq!(note_of_others(&settings, &chosen), None);
    }

    #[test]
    fn a_backup_of_another_server_at_the_address_is_found_by_its_name() {
        let home = tempfile::tempdir().unwrap();
        let settings = settings_in(home.path(), "5432");
        let own = settings.output_dir_of_server(FIRST);
        let other = settings.output_dir_of_server(SECOND);
        let elsewhere = settings_in(home.path(), "54321").output_dir_of_server(SECOND);
        fill(&own, &["both.dump"]);
        fill(&other, &["both.dump", "lost.dump"]);
        fill(&elsewhere, &["far.dump"]);
        let find = |name: &str| find_input(&settings, &own, "file", name);
        assert_eq!(find("both.dump").unwrap(), own.join("both.dump"));
        let lost = find("lost.dump").unwrap();
        assert_eq!(lost, other.join("lost.dump"));
        assert!(
            note_of_another_server(&settings, &own, &lost)
                .unwrap()
                .contains(SECOND)
        );
        assert_eq!(
            note_of_another_server(&settings, &own, &own.join("both.dump")),
            None
        );
        assert!(find("far.dump").is_err());
        let note = note_of_others(&settings, &own).unwrap();
        assert!(note.contains(SECOND) && !note.contains("54321"), "{note}");
        fill(
            &settings.output_dir_of_server("7000000000000000000"),
            &["lost.dump"],
        );
        assert!(
            find("lost.dump")
                .unwrap_err()
                .to_string()
                .contains("several servers")
        );
    }

    #[test]
    fn a_base_backup_says_which_server_it_is_of() {
        let home = tempfile::tempdir().unwrap();
        let plain = home.path().join("plain");
        std::fs::create_dir_all(plain.join("global")).unwrap();
        assert_eq!(identity_of_a_base_backup(&plain), None);
        let number: u64 = FIRST.parse().unwrap();
        let mut control = number.to_ne_bytes().to_vec();
        control.extend([0; 32]);
        std::fs::write(plain.join("global/pg_control"), control).unwrap();
        assert_eq!(identity_of_a_base_backup(&plain).as_deref(), Some(FIRST));
        let tar = home.path().join("tar");
        fill(&tar, &["base.tar"]);
        assert_eq!(identity_of_a_base_backup(&tar), None);
        std::fs::write(
            tar.join("backup_manifest"),
            format!("{{ \"PostgreSQL-Backup-Manifest-Version\": 2,\n\"System-Identifier\": {SECOND},\n\"Files\": ["),
        )
        .unwrap();
        assert_eq!(identity_of_a_base_backup(&tar).as_deref(), Some(SECOND));
    }
}
