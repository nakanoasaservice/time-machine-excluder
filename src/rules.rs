//! Rule table: "a directory called X is disposable when file Y sits beside it".

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use globset::{Glob, GlobMatcher};
use serde::Deserialize;

const BUILTIN: &str = include_str!("../rules/builtin.toml");

/// Marker file defined by the Cache Directory Tagging Specification (bford.info/cachedir).
pub const CACHEDIR_TAG: &str = "CACHEDIR.TAG";
const CACHEDIR_SIGNATURE: &[u8; 43] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// One rule as written in TOML (built-in table or `[[rules.extra]]` in the config).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleDef {
    pub dir: String,
    pub sentinels: Vec<String>,
    #[serde(default)]
    pub ecosystem: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleFile {
    rule: Vec<RuleDef>,
}

#[derive(Debug)]
struct Sentinel {
    pattern: String,
    /// `None` means a literal file name, checked with a single stat.
    glob: Option<GlobMatcher>,
}

#[derive(Debug)]
struct Rule {
    id: String,
    sentinels: Vec<Sentinel>,
}

/// A rule that matched a concrete directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleMatch {
    pub id: String,
    pub sentinel: String,
}

#[derive(Debug)]
pub struct RuleSet {
    by_dir: HashMap<String, Vec<Rule>>,
    /// literal sentinel name -> directory names it can unlock
    literal_sentinels: HashMap<String, Vec<String>>,
    glob_sentinels: Vec<(GlobMatcher, String)>,
}

fn is_glob(pattern: &str) -> bool {
    pattern.contains(['*', '?', '['])
}

impl RuleSet {
    /// Built-in rules plus `extra`, minus every rule whose id is listed in `disable`.
    pub fn load(extra: &[RuleDef], disable: &[String]) -> Result<RuleSet> {
        let builtin: RuleFile = toml::from_str(BUILTIN).context("built-in rule table is invalid")?;
        let disabled: HashSet<&str> = disable.iter().map(String::as_str).collect();
        let mut seen_ids = HashSet::new();
        let mut set = RuleSet { by_dir: HashMap::new(), literal_sentinels: HashMap::new(), glob_sentinels: Vec::new() };

        for def in builtin.rule.iter().chain(extra) {
            if def.dir.is_empty() || def.dir.contains('/') {
                bail!("rule dir {:?} must be a single directory name", def.dir);
            }
            if def.sentinels.is_empty() {
                bail!("rule for {:?} needs at least one sentinel", def.dir);
            }
            let id = format!("{}/{}", def.ecosystem.as_deref().unwrap_or("custom"), def.dir);
            seen_ids.insert(id.clone());
            if disabled.contains(id.as_str()) {
                continue;
            }
            let mut sentinels = Vec::new();
            for pattern in &def.sentinels {
                if pattern.is_empty() || pattern.contains('/') {
                    bail!("sentinel {pattern:?} of rule {id} must be a file name or glob without '/'");
                }
                let glob = if is_glob(pattern) {
                    let m = Glob::new(pattern).with_context(|| format!("bad sentinel glob {pattern:?} in rule {id}"))?.compile_matcher();
                    set.glob_sentinels.push((m.clone(), def.dir.clone()));
                    Some(m)
                } else {
                    set.literal_sentinels.entry(pattern.clone()).or_default().push(def.dir.clone());
                    None
                };
                sentinels.push(Sentinel { pattern: pattern.clone(), glob });
            }
            set.by_dir.entry(def.dir.clone()).or_default().push(Rule { id, sentinels });
        }
        if let Some(unknown) = disable.iter().find(|d| !seen_ids.contains(d.as_str())) {
            bail!("[rules] disable: no rule has the id {unknown:?} (run `time-machine-excluder rules` to list ids)");
        }
        Ok(set)
    }

    /// Is there any rule for a directory with this name?
    pub fn has_dir(&self, name: &str) -> bool {
        self.by_dir.contains_key(name)
    }

    /// Could a file called `name` be a sentinel for some rule? Allocation-free:
    /// the watcher asks this for every file event.
    pub fn is_sentinel(&self, name: &str) -> bool {
        self.literal_sentinels.contains_key(name) || self.glob_sentinels.iter().any(|(glob, _)| glob.is_match(name))
    }

    /// Directory names that a newly created file called `name` could unlock.
    pub fn dirs_for_sentinel(&self, name: &str) -> Vec<&str> {
        let mut out: Vec<&str> = self.literal_sentinels.get(name).map(|v| v.iter().map(String::as_str).collect()).unwrap_or_default();
        for (glob, dir) in &self.glob_sentinels {
            if glob.is_match(name) {
                out.push(dir);
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Does `dir` match a rule, i.e. has the right name and a sentinel beside it?
    pub fn match_dir(&self, dir: &Path) -> Option<RuleMatch> {
        let name = dir.file_name()?.to_str()?;
        let rules = self.by_dir.get(name)?;
        let parent = dir.parent()?;
        let mut siblings: Option<Vec<String>> = None;
        for rule in rules {
            for sentinel in &rule.sentinels {
                let found = match &sentinel.glob {
                    None => parent.join(&sentinel.pattern).symlink_metadata().is_ok(),
                    Some(glob) => siblings
                        .get_or_insert_with(|| {
                            fs::read_dir(parent).map(|rd| rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect()).unwrap_or_default()
                        })
                        .iter()
                        .any(|n| glob.is_match(n)),
                };
                if found {
                    return Some(RuleMatch { id: rule.id.clone(), sentinel: sentinel.pattern.clone() });
                }
            }
        }
        None
    }

    /// (id, dir, sentinels) for every active rule, sorted by id.
    pub fn describe(&self) -> Vec<(String, String, Vec<String>)> {
        let mut out: Vec<_> = self
            .by_dir
            .iter()
            .flat_map(|(dir, rules)| rules.iter().map(move |r| (r.id.clone(), dir.clone(), r.sentinels.iter().map(|s| s.pattern.clone()).collect())))
            .collect();
        out.sort();
        out
    }
}

/// Does `dir` contain a valid CACHEDIR.TAG (correct signature, regular file)?
pub fn has_cachedir_tag(dir: &Path) -> bool {
    let tag = dir.join(CACHEDIR_TAG);
    let Ok(meta) = tag.symlink_metadata() else { return false };
    if !meta.is_file() {
        return false;
    }
    let mut buf = [0u8; 43];
    fs::File::open(&tag).and_then(|mut f| f.read_exact(&mut buf)).is_ok() && &buf == CACHEDIR_SIGNATURE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules() -> RuleSet {
        RuleSet::load(&[], &[]).unwrap()
    }

    #[test]
    fn builtin_table_loads() {
        let r = rules();
        assert!(r.has_dir("node_modules"));
        assert!(!r.has_dir("src"));
        assert!(r.describe().len() > 40);
    }

    #[test]
    fn literal_sentinel_must_be_a_sibling() {
        let t = tempfile::tempdir().unwrap();
        let nm = t.path().join("app/node_modules");
        fs::create_dir_all(&nm).unwrap();
        assert_eq!(rules().match_dir(&nm), None);
        fs::write(t.path().join("app/package.json"), "{}").unwrap();
        let m = rules().match_dir(&nm).unwrap();
        assert_eq!((m.id.as_str(), m.sentinel.as_str()), ("javascript/node_modules", "package.json"));
    }

    #[test]
    fn glob_sentinel() {
        let t = tempfile::tempdir().unwrap();
        let obj = t.path().join("obj");
        fs::create_dir(&obj).unwrap();
        assert_eq!(rules().match_dir(&obj), None);
        fs::write(t.path().join("App.csproj"), "").unwrap();
        assert_eq!(rules().match_dir(&obj).unwrap().id, "dotnet/obj");
    }

    #[test]
    fn same_dir_name_in_several_ecosystems() {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::write(t.path().join("pom.xml"), "").unwrap();
        assert_eq!(rules().match_dir(&target).unwrap().id, "java/target");
    }

    #[test]
    fn sentinel_reverse_lookup() {
        let r = rules();
        let dirs = r.dirs_for_sentinel("package.json");
        assert!(dirs.contains(&"node_modules") && dirs.contains(&".next"));
        assert_eq!(r.dirs_for_sentinel("Web.csproj"), vec!["bin", "obj"]);
        assert!(r.dirs_for_sentinel("README.md").is_empty());
    }

    #[test]
    fn extra_and_disable() {
        let extra = [RuleDef { dir: "generated".into(), sentinels: vec!["codegen.yml".into()], ecosystem: None }];
        let r = RuleSet::load(&extra, &["ruby/vendor".into()]).unwrap();
        assert!(r.has_dir("generated"));
        assert!(r.describe().iter().all(|(id, ..)| id != "ruby/vendor"));
        assert!(r.describe().iter().any(|(id, ..)| id == "custom/generated"));
        assert!(RuleSet::load(&[], &["nope/nope".into()]).is_err());
    }

    #[test]
    fn cachedir_tag_needs_the_signature() {
        let t = tempfile::tempdir().unwrap();
        assert!(!has_cachedir_tag(t.path()));
        fs::write(t.path().join(CACHEDIR_TAG), "hello").unwrap();
        assert!(!has_cachedir_tag(t.path()));
        fs::write(t.path().join(CACHEDIR_TAG), "Signature: 8a477f597d28d172789f06886806bc55\n# comment").unwrap();
        assert!(has_cachedir_tag(t.path()));
    }
}
