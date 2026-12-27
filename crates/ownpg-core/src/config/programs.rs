use std::path::{Path, PathBuf};

use super::Settings;

#[cfg(unix)]
fn may_run(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
const fn may_run(_metadata: &std::fs::Metadata) -> bool {
    true
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && may_run(&metadata))
}

#[must_use]
pub fn find_program(settings: &Settings, name: &str) -> Option<PathBuf> {
    let file_name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    if let Some(bindir) = &settings.pg_bindir {
        let candidate = bindir.value.join(&file_name);
        return is_executable(&candidate).then_some(candidate);
    }
    find_on_path(name)
}

#[must_use]
pub fn find_on_path(name: &str) -> Option<PathBuf> {
    let file_name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|path_entry| path_entry.is_absolute())
        .map(|search_directory| search_directory.join(&file_name))
        .find(|candidate| is_executable(candidate))
}
