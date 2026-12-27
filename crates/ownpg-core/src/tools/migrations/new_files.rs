use std::io::Write as _;
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use crate::config::profile::sync_directory;
use crate::error::{Error, Result};

fn unwritable(path: &Path, source: std::io::Error) -> Error {
    Error::ConfigUnwritable {
        path: path.to_path_buf(),
        source,
    }
}

fn prepared(directory: &Path, text: &str) -> std::io::Result<NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".ownpg-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    let mut file = builder.tempfile_in(directory)?;
    file.write_all(text.as_bytes())?;
    file.flush()?;
    file.as_file().sync_all()?;
    Ok(file)
}

fn with_files_left(source: std::io::Error, written: &[PathBuf]) -> std::io::Error {
    let left: Vec<String> = written
        .iter()
        .filter(|path| std::fs::remove_file(path).is_err())
        .map(|path| format!("`{}`", path.display()))
        .collect();
    if left.is_empty() {
        return source;
    }
    std::io::Error::new(
        source.kind(),
        format!(
            "{source}; {} was written before that and could not be removed, so delete it before you send the call again",
            left.join(", ")
        ),
    )
}

pub(super) fn write_together(directory: &Path, files: &[(String, String)]) -> Result<()> {
    let mut waiting = Vec::new();
    for (name, text) in files {
        let path = directory.join(name);
        let file = prepared(directory, text).map_err(|source| unwritable(&path, source))?;
        waiting.push((file, path));
    }
    let mut written = Vec::new();
    for (file, path) in waiting {
        if let Err(failed) = file.persist_noclobber(&path) {
            return Err(unwritable(&path, with_files_left(failed.error, &written)));
        }
        written.push(path);
    }
    sync_directory(directory);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> [(String, String); 2] {
        [
            ("0001_a.down.sql".to_owned(), "SELECT 2;\n".to_owned()),
            ("0001_a.sql".to_owned(), "SELECT 1;\n".to_owned()),
        ]
    }

    fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|found| found.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn both_files_are_there_or_none_of_them() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("0001_a.sql"), "SELECT 0;").unwrap();
        let refused = write_together(folder.path(), &pair()).unwrap_err();
        assert!(matches!(
            refused,
            Error::ConfigUnwritable { source, .. }
                if source.kind() == std::io::ErrorKind::AlreadyExists
        ));
        assert_eq!(names(folder.path()), ["0001_a.sql"]);
        let kept = std::fs::read_to_string(folder.path().join("0001_a.sql")).unwrap();
        assert_eq!(kept, "SELECT 0;");
        std::fs::remove_file(folder.path().join("0001_a.sql")).unwrap();
        write_together(folder.path(), &pair()).unwrap();
        assert_eq!(names(folder.path()), ["0001_a.down.sql", "0001_a.sql"]);
    }
}
