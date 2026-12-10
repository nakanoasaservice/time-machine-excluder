//! The only place that touches Time Machine state.
//!
//! An exclusion is an extended attribute on the directory itself, written through
//! the documented `NSURLIsExcludedFromBackupKey` resource property (the same call
//! Cargo makes for `target/`). It needs no root, travels with the directory when
//! it is moved, and disappears when the directory is deleted. That attribute is
//! the single source of truth: time-machine-excluder keeps no database of what it excluded.
//!
//! One quirk, measured on macOS 27: a few milliseconds after the call returns,
//! the API applies the attribute a second time, by path, from within the calling
//! process. Setting it twice is harmless, so nothing here depends on it, but
//! code that clears an exclusion right after setting it *in the same process*
//! (only `doctor` and tests would) cannot expect the removal to stick. Separate
//! invocations, such as `time-machine-excluder exclude` followed by `time-machine-excluder undo`, are unaffected.

use std::io;
use std::path::Path;

use anyhow::{Context, Result, bail};
use objc2_core_foundation::{CFBoolean, CFType, CFURL, kCFBooleanFalse, kCFBooleanTrue, kCFURLIsExcludedFromBackupKey};

/// What Time Machine reads.
pub const TM_XATTR: &str = "com.apple.metadata:com_apple_backup_excludeItem";
/// Written next to [`TM_XATTR`] so time-machine-excluder can tell its own exclusions from
/// anyone else's (Cargo, the user, other tools) and undo only those.
pub const MANAGED_XATTR: &str = "time-machine-excluder.managed";
/// "Leave this directory in the backup" — set by `time-machine-excluder undo`.
pub const KEEP_XATTR: &str = "time-machine-excluder.keep";

fn has_xattr(path: &Path, name: &str) -> bool {
    matches!(xattr::get(path, name), Ok(Some(_)))
}

pub fn is_excluded(path: &Path) -> bool {
    has_xattr(path, TM_XATTR)
}

/// The reason time-machine-excluder recorded when it excluded `path`, if it was time-machine-excluder.
pub fn managed_by(path: &Path) -> Option<String> {
    xattr::get(path, MANAGED_XATTR).ok().flatten().map(|v| String::from_utf8_lossy(&v).into_owned())
}

pub fn has_keep_marker(path: &Path) -> bool {
    has_xattr(path, KEEP_XATTR)
}

pub fn set_keep_marker(path: &Path, on: bool) -> io::Result<()> {
    if on {
        xattr::set(path, KEEP_XATTR, b"1")
    } else if has_keep_marker(path) {
        xattr::remove(path, KEEP_XATTR)
    } else {
        Ok(())
    }
}

/// The closest ancestor of `path` that is itself excluded, if any.
/// Time Machine skips everything below an excluded directory.
pub fn excluded_ancestor(path: &Path) -> Option<&Path> {
    path.ancestors().skip(1).find(|a| is_excluded(a))
}

fn set_backup_flag(path: &Path, excluded: bool) -> bool {
    let Some(url) = CFURL::from_directory_path(path) else { return false };
    // SAFETY: the statics are immutable CoreFoundation constants; the key is a
    // CFString and the value a CFBoolean, as the property requires.
    unsafe {
        let value: Option<&CFBoolean> = if excluded { kCFBooleanTrue } else { kCFBooleanFalse };
        let value: Option<&CFType> = value.map(|b| &**b);
        url.set_resource_property_for_key(kCFURLIsExcludedFromBackupKey, value, std::ptr::null_mut())
    }
}

fn explain_failure(path: &Path) -> &'static str {
    match path.metadata() {
        Err(_) => "the directory is not accessible",
        Ok(m) if m.permissions().readonly() => "the directory is read-only, so no attribute can be set on it",
        Ok(_) => "macOS refused to set the attribute",
    }
}

/// Exclude `path` from Time Machine and record `reason` as time-machine-excluder's provenance.
pub fn exclude(path: &Path, reason: &str) -> Result<()> {
    if !set_backup_flag(path, true) || !is_excluded(path) {
        bail!("{}", explain_failure(path));
    }
    // Provenance is best effort: the exclusion itself already succeeded.
    let _ = xattr::set(path, MANAGED_XATTR, reason.as_bytes());
    Ok(())
}

/// Put `path` back into the backup and drop time-machine-excluder's provenance mark.
pub fn include(path: &Path) -> Result<()> {
    if is_excluded(path) && (!set_backup_flag(path, false) || is_excluded(path)) {
        // Fall back to removing the attribute directly.
        if xattr::remove(path, TM_XATTR).is_err() {
            bail!("{}", explain_failure(path));
        }
    }
    if has_xattr(path, MANAGED_XATTR) {
        let _ = xattr::remove(path, MANAGED_XATTR);
    }
    Ok(())
}

/// Check that an exclusion can be set and cleared, using two new directories
/// inside `scratch`.
pub fn self_test(scratch: &Path) -> Result<()> {
    let (set, cleared) = (scratch.join("set"), scratch.join("cleared"));
    for dir in [&set, &cleared] {
        std::fs::create_dir(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    exclude(&set, "self-test")?;
    // Clearing is checked on a second directory that carries a copy of the
    // attribute: on `set` the removal would race with the API's own late
    // second write (see the module documentation).
    let value = xattr::get(&set, TM_XATTR)?.context("the attribute vanished")?;
    xattr::set(&cleared, TM_XATTR, &value)?;
    include(&cleared)?;
    if is_excluded(&cleared) {
        bail!("the attribute could not be cleared again");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclude_then_include_round_trip() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("node_modules");
        std::fs::create_dir(&dir).unwrap();
        assert!(!is_excluded(&dir));

        exclude(&dir, "rule:javascript/node_modules").unwrap();
        assert!(is_excluded(&dir));
        assert_eq!(managed_by(&dir).as_deref(), Some("rule:javascript/node_modules"));
        // Same bytes `tmutil addexclusion` writes: a binary plist holding "com.apple.backupd".
        let raw = xattr::get(&dir, TM_XATTR).unwrap().unwrap();
        assert!(raw.starts_with(b"bplist00") && raw.windows(17).any(|w| w == b"com.apple.backupd"));

        let child = dir.join("pkg");
        std::fs::create_dir(&child).unwrap();
        assert_eq!(excluded_ancestor(&child), Some(dir.as_path()));

        // `include` is exercised on a directory whose attributes were copied
        // over, not set through the API in this process (see the module docs).
        let other = t.path().join("other");
        std::fs::create_dir_all(other.join("pkg")).unwrap();
        xattr::set(&other, TM_XATTR, &raw).unwrap();
        xattr::set(&other, MANAGED_XATTR, b"manual").unwrap();
        assert_eq!(excluded_ancestor(&other.join("pkg")), Some(other.as_path()));
        include(&other).unwrap();
        assert!(!is_excluded(&other));
        assert_eq!(managed_by(&other), None);
        assert_eq!(excluded_ancestor(&other.join("pkg")), None);
    }

    #[test]
    fn self_test_passes_and_leaves_its_directories_behind_for_the_caller() {
        let t = tempfile::tempdir().unwrap();
        self_test(t.path()).unwrap();
        assert!(is_excluded(&t.path().join("set")) && t.path().join("cleared").is_dir());
        assert!(self_test(&t.path().join("missing")).is_err());
    }

    #[test]
    fn include_is_a_no_op_on_untouched_directories() {
        let t = tempfile::tempdir().unwrap();
        include(t.path()).unwrap();
        assert!(!is_excluded(t.path()));
    }

    #[test]
    fn keep_marker() {
        let t = tempfile::tempdir().unwrap();
        assert!(!has_keep_marker(t.path()));
        set_keep_marker(t.path(), true).unwrap();
        assert!(has_keep_marker(t.path()));
        set_keep_marker(t.path(), false).unwrap();
        set_keep_marker(t.path(), false).unwrap();
        assert!(!has_keep_marker(t.path()));
    }

    #[test]
    fn missing_directory_is_an_error() {
        let t = tempfile::tempdir().unwrap();
        assert!(exclude(&t.path().join("nope"), "manual").is_err());
    }
}
