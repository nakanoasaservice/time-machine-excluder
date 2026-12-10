//! Configuration: `~/.config/time-machine-excluder/config.toml`. Every key is optional.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::{env, fs};

use anyhow::{Context, Result, bail};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::Deserialize;

use crate::rules::{RuleDef, RuleSet};

/// Well-known global caches, relative to the home directory. Only used when the
/// config says `[caches] builtin = true`.
const BUILTIN_CACHES: &[&str] = &[
    ".cache",
    ".bun/install/cache",
    ".cargo/git",
    ".cargo/registry",
    ".gradle/caches",
    ".gradle/wrapper",
    ".kube/cache",
    ".kube/http-cache",
    ".m2/repository",
    ".npm/_cacache",
    ".npm/_npx",
    ".nuget/packages",
    ".pub-cache",
    ".rustup/toolchains",
    ".vagrant.d/boxes",
    "Library/pnpm/store",
    "go/pkg/mod",
];

/// Never entered, never touched, unless a root points inside one of them.
/// `~/Library` is mostly excluded by Time Machine itself and far too busy to be
/// worth walking or watching. The media folders hold the Photos, Music and TV
/// libraries: reading those makes macOS ask for access to the user's photos and
/// media, which a tool for build directories has no business requesting.
const BUILTIN_SKIP: &[&str] = &["Library", ".Trash", "Music", "Pictures", "Movies"];

/// Folders (relative to the home directory) that macOS guards with a permission
/// dialog the first time a background program reads them.
pub const PROMPTED: &[&str] = &["Desktop", "Documents", "Downloads"];

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Raw {
    roots: Option<Vec<String>>,
    skip: Vec<String>,
    keep: Vec<String>,
    repos_only: Option<bool>,
    keep_tracked: Option<bool>,
    git: Option<String>,
    rules: RawRules,
    caches: RawCaches,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawRules {
    disable: Vec<String>,
    extra: Vec<RuleDef>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawCaches {
    builtin: bool,
    paths: Vec<String>,
}

#[derive(Debug)]
pub struct Config {
    /// Where the config lives (whether or not the file exists).
    pub path: PathBuf,
    pub loaded_from_file: bool,
    /// What the file said when it was read (nothing, without a file).
    text: String,
    pub home: PathBuf,
    /// Existing, canonical, non-overlapping directories to scan and watch.
    pub roots: Vec<PathBuf>,
    pub missing_roots: Vec<PathBuf>,
    pub skip: Vec<PathBuf>,
    pub keep_patterns: Vec<String>,
    keep: GlobSet,
    /// Rules only apply inside git work trees. Outside of them a directory
    /// named `node_modules` is more likely part of an installed tool (an editor
    /// extension, a runtime bundle) than of a project you can rebuild.
    pub repos_only: bool,
    /// Never exclude a directory that contains files tracked by git.
    pub keep_tracked: bool,
    pub git: Option<PathBuf>,
    pub rules: RuleSet,
    /// Directories excluded outright whenever they exist (no sentinel needed).
    pub caches: Vec<PathBuf>,
    cache_set: HashSet<PathBuf>,
}

fn expand(value: &str, home: &Path, what: &str) -> Result<PathBuf> {
    let path = if value == "~" {
        home.to_path_buf()
    } else if let Some(rest) = value.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(value)
    };
    if !path.is_absolute() {
        bail!("{what} entry {value:?} must be an absolute path or start with ~/");
    }
    Ok(path)
}

fn canonical_or_same(path: PathBuf) -> PathBuf {
    fs::canonicalize(&path).unwrap_or(path)
}

/// Drop roots that live inside another root, so nothing is walked twice.
fn without_nested(mut roots: Vec<PathBuf>) -> Vec<PathBuf> {
    roots.sort();
    roots.dedup();
    let all = roots.clone();
    roots.retain(|r| !all.iter().any(|other| other != r && r.starts_with(other)));
    roots
}

impl Config {
    pub fn default_path(home: &Path) -> PathBuf {
        let base = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(".config"));
        base.join("time-machine-excluder/config.toml")
    }

    /// `explicit` (from `--config` or `TIME_MACHINE_EXCLUDER_CONFIG`) must exist; the default
    /// location may be absent, in which case the defaults apply.
    pub fn load(explicit: Option<&Path>) -> Result<Config> {
        let home = env::home_dir().context("cannot determine the home directory")?;
        let home = canonical_or_same(home);
        let (path, required) = match explicit {
            Some(p) => (p.to_path_buf(), true),
            None => (Self::default_path(&home), false),
        };
        match fs::read_to_string(&path) {
            Ok(text) => Self::from_toml(&text, &home, path.clone(), true).with_context(|| format!("in {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required => Self::from_toml("", &home, path, false),
            Err(e) => Err(e).with_context(|| format!("cannot read config {}", path.display())),
        }
    }

    pub fn from_toml(text: &str, home: &Path, path: PathBuf, loaded_from_file: bool) -> Result<Config> {
        let raw: Raw = toml::from_str(text)?;

        let mut roots = Vec::new();
        let mut missing_roots = Vec::new();
        for r in raw.roots.unwrap_or_else(|| vec!["~".into()]) {
            let p = expand(&r, home, "roots")?;
            match fs::canonicalize(&p) {
                Ok(c) if c.is_dir() => roots.push(c),
                _ => missing_roots.push(p),
            }
        }

        // Naming a root inside a built-in skip directory is a request to go there.
        let mut skip: Vec<PathBuf> = BUILTIN_SKIP.iter().map(|s| home.join(s)).filter(|s| !roots.iter().any(|r| r.starts_with(s))).collect();
        for s in &raw.skip {
            skip.push(canonical_or_same(expand(s, home, "skip")?));
        }

        let mut keep = GlobSetBuilder::new();
        for k in &raw.keep {
            let pattern = if k == "~" || k.starts_with("~/") { expand(k, home, "keep")?.to_string_lossy().into_owned() } else { k.clone() };
            if !pattern.starts_with('/') && !pattern.starts_with("**") {
                bail!("keep entry {k:?} must be an absolute path, start with ~/, or start with **/");
            }
            keep.add(GlobBuilder::new(&pattern).literal_separator(true).build().with_context(|| format!("bad keep pattern {k:?}"))?);
        }

        let mut caches: Vec<PathBuf> = Vec::new();
        if raw.caches.builtin {
            caches.extend(BUILTIN_CACHES.iter().map(|c| home.join(c)));
        }
        for c in &raw.caches.paths {
            caches.push(expand(c, home, "caches.paths")?);
        }
        let caches: Vec<PathBuf> = without_nested(caches.into_iter().map(canonical_or_same).collect());

        Ok(Config {
            path,
            loaded_from_file,
            text: text.to_string(),
            home: home.to_path_buf(),
            roots: without_nested(roots),
            missing_roots,
            skip,
            keep_patterns: raw.keep,
            keep: keep.build()?,
            repos_only: raw.repos_only.unwrap_or(true),
            keep_tracked: raw.keep_tracked.unwrap_or(true),
            git: raw.git.map(|g| expand(&g, home, "git")).transpose()?,
            rules: RuleSet::load(&raw.rules.extra, &raw.rules.disable)?,
            cache_set: caches.iter().cloned().collect(),
            caches,
        })
    }

    /// Does the file say today what it said when this config was read? A file
    /// that was only saved again, or changed and changed back, does.
    pub fn is_current(&self, today: &Config) -> bool {
        (self.loaded_from_file, &self.text) == (today.loaded_from_file, &today.text)
    }

    /// `path` itself is a skip directory.
    pub fn is_skip_dir(&self, path: &Path) -> bool {
        self.skip.iter().any(|s| s == path)
    }

    /// `path` is a skip directory or lies inside one.
    pub fn is_skipped(&self, path: &Path) -> bool {
        self.skip.iter().any(|s| path.starts_with(s))
    }

    /// A keep pattern matches `path` itself.
    pub fn keeps(&self, path: &Path) -> bool {
        !self.keep.is_empty() && self.keep.is_match(path)
    }

    /// A keep pattern matches `path` or one of its ancestors.
    pub fn keeps_deep(&self, path: &Path) -> bool {
        !self.keep.is_empty() && path.ancestors().any(|a| self.keep.is_match(a))
    }

    pub fn is_cache_path(&self, path: &Path) -> bool {
        self.cache_set.contains(path)
    }

    /// Directories whose first read can block on a macOS permission dialog when
    /// time-machine-excluder runs in the background: Desktop, Documents and Downloads inside a
    /// root, a root inside one of those, and roots on other volumes.
    pub fn permission_gates(&self) -> Vec<PathBuf> {
        let prompted: Vec<PathBuf> = PROMPTED.iter().map(|p| self.home.join(p)).collect();
        let mut gates = Vec::new();
        for root in &self.roots {
            if root.starts_with("/Volumes") || prompted.iter().any(|p| root.starts_with(p)) {
                gates.push(root.clone());
            } else {
                gates.extend(prompted.iter().filter(|p| p.starts_with(root) && p.is_dir() && !self.is_skipped(p)).cloned());
            }
        }
        gates
    }

    /// Shorten a path under the home directory to `~/...` for display.
    pub fn display(&self, path: &Path) -> String {
        match path.strip_prefix(&self.home) {
            Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.display().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str, home: &Path) -> Result<Config> {
        Config::from_toml(text, home, home.join("config.toml"), true)
    }

    #[test]
    fn defaults() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        let c = parse("", &home).unwrap();
        assert_eq!(c.roots, vec![home.clone()]);
        assert!(c.is_skip_dir(&home.join("Library")));
        assert!(c.is_skipped(&home.join("Library/Caches/x")));
        assert!(c.is_skipped(&home.join("Pictures/Photos Library.photoslibrary")), "media libraries are never entered");
        assert!(c.permission_gates().is_empty(), "no Desktop, Documents or Downloads here");
        assert!(!c.is_skipped(&home.join("code")));
        assert!(c.repos_only && c.keep_tracked);
        assert!(c.caches.is_empty());
        assert!(!c.keeps(&home.join("code")));
    }

    #[test]
    fn roots_keep_and_caches() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        fs::create_dir_all(home.join("code/inner")).unwrap();
        let c = parse(
            r#"
            roots = ["~/code", "~/code/inner", "~/gone"]
            keep = ["~/code/legacy", "**/fixtures/node_modules"]
            repos_only = false
            keep_tracked = false
            [caches]
            builtin = true
            paths = ["~/my-cache"]
            "#,
            &home,
        )
        .unwrap();
        assert_eq!(c.roots, vec![home.join("code")], "nested root is folded into its parent");
        assert_eq!(c.missing_roots, vec![home.join("gone")]);
        assert!(!c.repos_only && !c.keep_tracked);
        assert!(c.keeps(&home.join("code/legacy")));
        assert!(!c.keeps(&home.join("code/legacy/app/node_modules")));
        assert!(c.keeps_deep(&home.join("code/legacy/app/node_modules")));
        assert!(c.keeps(&home.join("code/app/fixtures/node_modules")));
        assert!(c.is_cache_path(&home.join("my-cache")));
        assert!(c.is_cache_path(&home.join(".npm/_cacache")));
        assert_eq!(c.display(&home.join("code/app")), "~/code/app");
    }

    #[test]
    fn folders_macos_asks_about_are_permission_gates() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        for dir in ["Desktop", "Documents/work", "Downloads", "Movies/edit", "code"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        let gates = |text: &str| parse(text, &home).unwrap().permission_gates();
        assert_eq!(gates(""), ["Desktop", "Documents", "Downloads"].map(|d| home.join(d)));
        assert_eq!(gates(r#"skip = ["~/Downloads"]"#), ["Desktop", "Documents"].map(|d| home.join(d)));
        assert_eq!(gates(r#"roots = ["~/code", "~/Documents/work"]"#), [home.join("Documents/work")], "a root inside one is a gate itself");
        assert!(gates(r#"roots = ["~/code"]"#).is_empty());

        // A root inside a built-in skip directory turns that skip off.
        let c = parse(r#"roots = ["~", "~/Movies/edit"]"#, &home).unwrap();
        assert!(!c.is_skipped(&home.join("Movies/edit")) && c.is_skipped(&home.join("Music")));
        assert_eq!(c.roots, vec![home.clone()]);
    }

    #[test]
    fn the_example_config_is_valid_and_matches_the_defaults() {
        let home = Path::new("/nonexistent-home");
        let example = parse(include_str!("../config.example.toml"), home).unwrap();
        let defaults = parse("", home).unwrap();
        assert_eq!((example.repos_only, example.keep_tracked), (defaults.repos_only, defaults.keep_tracked));
        assert_eq!(example.caches, defaults.caches);
        assert_eq!(example.skip, defaults.skip);
        assert_eq!(example.rules.describe(), defaults.rules.describe());
    }

    #[test]
    fn mistakes_are_reported() {
        let home = Path::new("/nonexistent-home");
        assert!(parse("rootz = []", home).is_err(), "unknown key");
        assert!(parse(r#"roots = ["relative/path"]"#, home).is_err());
        assert!(parse(r#"keep = ["node_modules"]"#, home).is_err());
        assert!(parse("[rules]\ndisable = [\"no/such\"]", home).is_err());
    }
}
