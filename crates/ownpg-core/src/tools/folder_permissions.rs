use std::path::Path;

use crate::error::Result;

#[cfg(unix)]
const EVERYONE_WRITE_BIT: u32 = 0o002;
#[cfg(unix)]
const GROUP_WRITE_BIT: u32 = 0o020;

#[cfg(any(unix, test))]
fn fields(line: &str) -> Option<(&str, u32, &str)> {
    let mut parts = line.split(':');
    let name = parts.next()?;
    let id = parts.nth(1)?.parse().ok()?;
    Some((name, id, parts.next().unwrap_or_default()))
}

#[cfg(any(unix, test))]
fn is_own_group(owner: u32, group: u32, users: &str, groups: &str) -> bool {
    let mut owner_name = None;
    let mut is_primary = owner == group;
    for (name, user, primary) in users.lines().filter_map(fields) {
        let has_this_group = primary.parse() == Ok(group);
        if user == owner {
            owner_name = Some(name);
            is_primary = has_this_group;
        } else if has_this_group {
            return false;
        }
    }
    let has_other_members = groups
        .lines()
        .filter_map(fields)
        .filter(|(_, id, _)| *id == group)
        .flat_map(|(_, _, members)| members.split(','))
        .map(str::trim)
        .any(|member| !member.is_empty() && Some(member) != owner_name);
    is_primary && !has_other_members
}

#[cfg(unix)]
pub(super) fn mode_writable_by_others(path: &Path) -> Result<Option<u32>> {
    use std::os::unix::fs::MetadataExt as _;
    let Some(mode) = super::host::others_write_mode(path)? else {
        return Ok(None);
    };
    if mode & EVERYONE_WRITE_BIT != 0 || mode & GROUP_WRITE_BIT == 0 {
        return Ok(Some(mode));
    }
    let metadata =
        std::fs::metadata(path).map_err(|source| crate::error::Error::ConfigUnreadable {
            path: path.to_path_buf(),
            source,
        })?;
    let read = |file: &str| std::fs::read_to_string(file).unwrap_or_default();
    let is_own = is_own_group(
        metadata.uid(),
        metadata.gid(),
        &read("/etc/passwd"),
        &read("/etc/group"),
    );
    Ok((!is_own).then_some(mode))
}

#[cfg(not(unix))]
pub(super) fn mode_writable_by_others(path: &Path) -> Result<Option<u32>> {
    super::host::others_write_mode(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const USERS: &str = "root:x:0:0:root:/root:/bin/sh\nann:x:1000:1000::/home/ann:/bin/sh\nbob:x:1001:100::/home/bob:/bin/sh\neve:x:1002:100::/home/eve:/bin/sh\n";

    #[test]
    fn only_a_group_of_the_owner_alone_counts_as_his_own() {
        let alone = "ann:x:1000:\nusers:x:100:\nteam:x:2000:ann,bob\n";
        assert!(is_own_group(1000, 1000, USERS, alone));
        assert!(is_own_group(1000, 1000, USERS, "ann:x:1000:ann\n"));
        assert!(!is_own_group(1000, 1000, USERS, "ann:x:1000:ann,bob\n"));
        assert!(!is_own_group(1001, 100, USERS, alone));
        assert!(!is_own_group(1000, 2000, USERS, alone));
        assert!(is_own_group(5000, 5000, USERS, alone));
        assert!(!is_own_group(5000, 6000, USERS, alone));
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_every_user_can_write_to_is_refused_as_before() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let folder = tempfile::tempdir().unwrap();
        let set = |mode| {
            std::fs::set_permissions(folder.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        for closed in [0o700, 0o755] {
            set(closed);
            assert_eq!(mode_writable_by_others(folder.path()).unwrap(), None);
        }
        for open in [0o777, 0o757, 0o702] {
            set(open);
            assert_eq!(mode_writable_by_others(folder.path()).unwrap(), Some(open));
        }
        set(0o775);
        let metadata = std::fs::metadata(folder.path()).unwrap();
        let read = |file: &str| std::fs::read_to_string(file).unwrap_or_default();
        let is_own = is_own_group(
            metadata.uid(),
            metadata.gid(),
            &read("/etc/passwd"),
            &read("/etc/group"),
        );
        assert_eq!(
            mode_writable_by_others(folder.path()).unwrap().is_none(),
            is_own
        );
    }
}
