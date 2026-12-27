use super::*;

const NOW: u64 = 1_798_000_000;
const BEFORE_2_0_0: u64 = 1_790_000_000;

const OLD_PROFILE: &str = "# my servers\nformat = 1\n\n[profiles.local]  # at home\nmode = \"read-only\"\ndatabase = \"app\"\naudit_keep_files = 9 # kept\naudit_keep_days = 366\n\n[profiles.local.http]\n# a limit\nrate_limit_per_minute = 300\nolder_client_sessions = false\nmax_connections = 4294967295\nbind = \"127.0.0.1:9000\"\n";
const NEW_PROFILE: &str = "# my servers\nformat = 1\n\n[profiles.local]  # at home\nmode = \"read-only\"\ndatabase = \"app\"\naudit_keep_file_count = 9 # kept\naudit_keep_days = 366\n\n[profiles.local.http]\n# a limit\nallow_older_client_sessions = false\nbind = \"127.0.0.1:9000\"\n";

struct Place {
    folder: tempfile::TempDir,
}

impl Place {
    fn new(profile: &str) -> Self {
        let place = Self {
            folder: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(place.state_dir()).unwrap();
        write_private(&place.profile(), profile.as_bytes()).unwrap();
        place.set_time(BEFORE_2_0_0);
        place
    }

    fn state_dir(&self) -> std::path::PathBuf {
        self.folder.path().join("data")
    }

    fn profile(&self) -> std::path::PathBuf {
        self.folder.path().join("profiles.toml")
    }

    fn set_time(&self, seconds: u64) {
        File::options()
            .append(true)
            .open(self.profile())
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
            .unwrap();
    }

    fn start(&self, version: &str, now: u64) -> Vec<String> {
        let state_dir = self.state_dir();
        Upkeep {
            version,
            state_dir: &state_dir,
            now,
        }
        .bring_up_to_date(Kind::Profiles, &self.profile());
        take_untold(&state_dir)
            .into_iter()
            .map(|update| update.message)
            .collect()
    }

    fn text(&self) -> String {
        std::fs::read_to_string(self.profile()).unwrap()
    }

    fn old_files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.folder.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("profiles.2"))
            .collect();
        names.sort();
        names
    }
}

#[test]
fn an_old_profile_gets_the_form_of_today_once_and_everything_else_stays() {
    let place = Place::new(OLD_PROFILE);
    let told = place.start("7.0.0", NOW);
    assert_eq!(place.text(), NEW_PROFILE);
    assert_eq!(told.len(), 1, "{told:?}");
    for part in [
        "removed profiles.local.http.rate_limit_per_minute (line 12)",
        "renamed profiles.local.audit_keep_files (line 7) to audit_keep_file_count",
        "OwnPG does not limit requests",
        "which was 4294967295",
    ] {
        assert!(told[0].contains(part), "{part}: {told:?}");
    }
    let old = place.old_files();
    assert_eq!(old.len(), 1);
    assert_eq!(
        std::fs::read_to_string(place.folder.path().join(&old[0])).unwrap(),
        OLD_PROFILE
    );
    assert_eq!(changes(&place.state_dir()), told);
    assert!(place.start("7.0.0", NOW).is_empty(), "once per version");
    assert!(place.start("8.0.0", NOW).is_empty(), "nothing is left");
    crate::config::profile::ProfileFile::load(&place.profile())
        .unwrap()
        .unwrap();
}

#[test]
fn a_value_that_is_written_again_stays_and_so_does_one_that_was_never_a_default() {
    let place = Place::new(OLD_PROFILE);
    place.start("7.0.0", NOW);
    let again = place
        .text()
        .replace("bind =", "max_connections = 4294967295\nbind =");
    write_private(&place.profile(), again.as_bytes()).unwrap();
    assert!(place.start("7.0.0", NOW).is_empty());
    assert!(place.start("8.0.0", NOW).is_empty());
    assert_eq!(place.text(), again);
    let chosen = "[profiles.a.http]\nmax_connections = 9000\n";
    let place = Place::new(chosen);
    assert!(place.start("7.0.0", NOW).is_empty());
    assert_eq!(place.text(), chosen);
    let fresh = Place::new("[profiles.a.http]\nmax_connections = 4294967295\n");
    fresh.set_time(NOW - 60);
    assert!(
        fresh.start("7.0.0", NOW).is_empty(),
        "written after the change: a choice"
    );
}

#[test]
fn a_key_leaves_every_form_of_a_table() {
    for (before, after) in [
        (
            "[profiles.a]\nhttp = { rate_limit_per_minute = 5, bind = \"x\" }\n",
            "[profiles.a]\nhttp = { bind = \"x\" }\n",
        ),
        (
            "[profiles.a]\nhttp = { bind = \"x\", rate_limit_per_minute = 5 } # c\n",
            "[profiles.a]\nhttp = { bind = \"x\" } # c\n",
        ),
        (
            "[profiles.a]\nhttp.rate_limit_per_minute = 5\nhttp.bind = \"x\"\n",
            "[profiles.a]\nhttp.bind = \"x\"\n",
        ),
        (
            "[profiles.a.http]\r\nrate_limit_per_minute = 5\r\nbind = \"x\"\r\n",
            "[profiles.a.http]\r\nbind = \"x\"\r\n",
        ),
        (
            "[profiles.a.http]\nrate_limit_per_minute = 5",
            "[profiles.a.http]\n",
        ),
        (
            "[profiles.\"a.b\"]\naudit_keep_files = 1\naudit_keep_file_count = 2\n",
            "[profiles.\"a.b\"]\naudit_keep_file_count = 2\n",
        ),
    ] {
        let place = Place::new(before);
        place.start("7.0.0", NOW);
        assert_eq!(place.text(), after);
    }
}

#[test]
fn a_new_key_finds_its_place_in_every_form_of_a_table() {
    let on = [("password_keychain", Some(true)), ("password", None)];
    for (before, after) in [
        (
            "[profiles.a]\ndatabase = \"x\" # c\n\n[profiles.b]\nport = 1\n",
            "[profiles.a]\ndatabase = \"x\" # c\npassword_keychain = true\n\n[profiles.b]\nport = 1\n",
        ),
        (
            "[profiles.a]\npassword_keychain = false # c\npassword = \"p\"\n",
            "[profiles.a]\npassword_keychain = true # c\n",
        ),
        (
            "[profiles]\na = { database = \"x\", password = \"p,{\" }\n",
            "[profiles]\na = { database = \"x\", password_keychain = true }\n",
        ),
        (
            "[profiles]\na.database = \"x\"\nb.port = 1\n",
            "[profiles]\na.database = \"x\"\na.password_keychain = true\nb.port = 1\n",
        ),
        (
            "[profiles.a] # empty\r\n[profiles.b]\r\nport = 1\r\n",
            "[profiles.a] # empty\r\npassword_keychain = true\r\n[profiles.b]\r\nport = 1\r\n",
        ),
        (
            "[profiles.a.ssh]\nhost = \"b\"",
            "[profiles.a.ssh]\nhost = \"b\"\n\n[profiles.a]\npassword_keychain = true\n",
        ),
    ] {
        assert_eq!(
            set_keys(before, &["profiles", "a"], &on).as_deref(),
            Some(after),
            "{before}"
        );
    }
    let quoted = "[profiles.\"a.b\".ssh]\nhost = \"b\"\n";
    assert_eq!(
        set_keys(quoted, &["profiles", "a.b"], &on).as_deref(),
        Some(
            "[profiles.\"a.b\".ssh]\nhost = \"b\"\n\n[profiles.\"a.b\"]\npassword_keychain = true\n"
        )
    );
    let off = [("password_keychain", None)];
    let untouched = "[profiles.a]\nport = 1\n";
    assert_eq!(
        set_keys(untouched, &["profiles", "a"], &off).as_deref(),
        Some(untouched)
    );
    assert_eq!(set_keys("[profiles.a", &["profiles", "a"], &on), None);
}

#[test]
fn a_broken_a_newer_and_a_read_only_file_stay_as_they_are() {
    for text in [
        "[profiles.a\nx",
        "format = 2\n[profiles.a]\naudit_keep_files = 1\n",
    ] {
        let place = Place::new(text);
        assert!(place.start("7.0.0", NOW).is_empty());
        assert_eq!(place.text(), text);
        assert!(place.old_files().is_empty());
    }
    let place = Place::new(OLD_PROFILE);
    let mut rights = std::fs::metadata(place.profile()).unwrap().permissions();
    rights.set_readonly(true);
    std::fs::set_permissions(place.profile(), rights).unwrap();
    assert!(place.start("7.0.0", NOW).is_empty());
    assert_eq!(place.text(), OLD_PROFILE);
    let place = Place::new(OLD_PROFILE);
    place.start("8.0.0", NOW);
    write_private(&place.profile(), OLD_PROFILE.as_bytes()).unwrap();
    assert!(
        place.start("7.0.0", NOW).is_empty(),
        "a newer version looked at it"
    );
    assert_eq!(place.text(), OLD_PROFILE);
}

#[test]
fn two_starts_at_once_change_the_file_once() {
    let place = Place::new(OLD_PROFILE);
    let told: usize = std::thread::scope(|threads| {
        let starts: Vec<_> = (0..6)
            .map(|_| threads.spawn(|| place.start("7.0.0", NOW).len()))
            .collect();
        starts.into_iter().map(|start| start.join().unwrap()).sum()
    });
    assert_eq!(told, 1);
    assert_eq!(place.text(), NEW_PROFILE);
    assert_eq!(place.old_files().len(), 1);
}

#[test]
fn a_start_that_was_killed_after_the_copy_goes_on_and_an_old_copy_goes_after_its_time() {
    let place = Place::new(OLD_PROFILE);
    let copy = keep_old_file(&place.profile(), OLD_PROFILE, NOW).unwrap();
    std::fs::write(
        place.folder.path().join(format!("{NEW_FILE_PREFIX}half")),
        "[prof",
    )
    .unwrap();
    assert_eq!(place.start("7.0.0", NOW).len(), 1);
    assert_eq!(place.old_files(), [copy]);
    place.start("7.0.0", NOW + 29 * DAY_SECONDS);
    assert_eq!(place.old_files().len(), 1);
    place.start("7.0.0", NOW + 31 * DAY_SECONDS);
    assert!(place.old_files().is_empty());
}

#[cfg(unix)]
#[test]
fn a_link_stays_a_link_and_the_rights_of_its_target_stay() {
    use std::os::unix::fs::PermissionsExt as _;
    let place = Place::new(OLD_PROFILE);
    let real = place.folder.path().join("real.toml");
    std::fs::rename(place.profile(), &real).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&real, place.profile()).unwrap();
    assert_eq!(place.start("7.0.0", NOW).len(), 1);
    assert!(place.profile().is_symlink());
    assert_eq!(std::fs::read_to_string(&real).unwrap(), NEW_PROFILE);
    let mode = std::fs::metadata(&real).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

const OLD_CALLERS: &str = "{\n  \"callers\": {\n    \"ana\": { \"tools\": [\"pg_explain_write\", \"pg_count\"], \"callsPerDay\": 5 },\n    \"bob\": { \"tools\": [\"pg_explain_write\"] },\n    \"cid\": { \"tools\": [\"pg_run_query\"] }\n  }\n}\n";
const NEW_CALLERS: &str = "{\n  \"callers\": {\n    \"ana\": { \"tools\": [\"pg_count\"], \"callsPerDay\": 5 },\n    \"bob\": { \"tools\": [] },\n    \"cid\": { \"tools\": [\"pg_run_query\"] }\n  }\n}\n";
const OLD_POLICY: &str = "{\"schedule_hours\": 6, \"keep\": 2, \"format\": \"tar\"}";

fn start_all(place: &Place, version: &str) -> Vec<String> {
    let state_dir = place.state_dir();
    let upkeep = Upkeep {
        version,
        state_dir: &state_dir,
        now: NOW,
    };
    upkeep.bring_up_to_date(Kind::Profiles, &place.profile());
    upkeep.bring_up_to_date(Kind::Callers, &state_dir.join("callers.json"));
    upkeep.bring_up_to_date(Kind::BackupPolicy, &state_dir.join("backup-policy.json"));
    take_untold(&state_dir)
        .into_iter()
        .map(|update| update.message)
        .collect()
}

#[test]
fn the_callers_and_the_policy_follow_once_and_no_rule_opens() {
    let place = Place::new(
        "[profiles.a]\nmode = \"read-only\"\nallow_masking_changes = false\naudit_on_failure = \"refuse-writes\"\naudit_keep_days = 366\n",
    );
    let guarded = place.text();
    let callers = place.state_dir().join("callers.json");
    let policy = place.state_dir().join("backup-policy.json");
    write_private(&callers, OLD_CALLERS.as_bytes()).unwrap();
    write_private(&policy, OLD_POLICY.as_bytes()).unwrap();
    let told = start_all(&place, "7.0.0");
    assert_eq!(told.len(), 2, "{told:?}");
    assert_eq!(
        place.text(),
        guarded,
        "a guard that was a default once stays"
    );
    assert_eq!(std::fs::read_to_string(&callers).unwrap(), NEW_CALLERS);
    let policy_now = std::fs::read_to_string(&policy).unwrap();
    let document: serde_json::Value = serde_json::from_str(&policy_now).unwrap();
    assert_eq!(
        document,
        serde_json::json!({"schedule_hours": 6, "keep": 2, "format": "tar", "schema": null})
    );
    assert!(start_all(&place, "7.0.0").is_empty());
    assert!(start_all(&place, "8.0.0").is_empty());
    assert_eq!(std::fs::read_to_string(&callers).unwrap(), NEW_CALLERS);
    assert_eq!(std::fs::read_to_string(&policy).unwrap(), policy_now);
}

#[test]
fn a_broken_callers_file_and_a_broken_policy_stay_as_they_are() {
    let place = Place::new("");
    for (name, text) in [
        (
            "callers.json",
            "{\"callers\": {\"ana\": {\"tools\": [\"pg_explain_write\"",
        ),
        ("backup-policy.json", "{\"schedule_hours\": 6,"),
    ] {
        write_private(&place.state_dir().join(name), text.as_bytes()).unwrap();
        assert!(start_all(&place, "7.0.0").is_empty());
        assert_eq!(
            std::fs::read_to_string(place.state_dir().join(name)).unwrap(),
            text
        );
    }
}

#[test]
fn a_start_that_was_killed_before_it_noted_its_work_changes_nothing_twice() {
    let place = Place::new(OLD_PROFILE);
    let copy = keep_old_file(&place.profile(), OLD_PROFILE, NOW).unwrap();
    let before = std::fs::metadata(place.profile()).unwrap();
    replace(&place.profile(), NEW_PROFILE, &before, OLD_PROFILE).unwrap();
    assert!(read_state(&place.state_dir()).unwrap().files.is_empty());
    place.start("7.0.0", NOW);
    assert_eq!(place.text(), NEW_PROFILE);
    assert_eq!(place.old_files(), std::slice::from_ref(&copy));
    assert_eq!(
        std::fs::read_to_string(place.folder.path().join(copy)).unwrap(),
        OLD_PROFILE
    );
}
