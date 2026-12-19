//! Filesystem-backed skill metadata and stable-prefix rendering.
//!
//! Skills are discovered from `SKILL.md` files, but only frontmatter metadata
//! enters the cacheable stable prefix. Full skill bodies remain available
//! through normal workspace file reads. Frontmatter is parsed as YAML by the
//! `frontmatter` submodule, which reads only `name` and `description`.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    ffi::OsString,
    fmt, fs, io,
    path::{Path, PathBuf},
};

use merry_core::host_paths::{BroadDirChecker, HostPathPolicy, canonicalize_clean};
use thiserror::Error;

use crate::text;

#[path = "skill/frontmatter.rs"]
mod frontmatter;

pub use frontmatter::FrontmatterError;

const SKILLS_INTRO: &str = "A skill is a set of local instructions stored in a `SKILL.md` file. The list below is metadata for discovery only; skill bodies stay on disk until needed.";
const SKILLS_HOW_TO_USE: &str = r#"- If the user explicitly names a skill, including with a `$skill-name` token, use it for that turn.
- If the task clearly matches a skill description, read that skill's `SKILL.md` before relying on it.
- Use `read_file` with a bounded line range to read the listed `SKILL.md`; request further ranges only when the task needs them.
- Resolve relative paths mentioned by `SKILL.md` relative to that skill directory.
- Read only the referenced files and ranges needed for the task.
- Do not carry a skill body across unrelated turns unless it remains in raw context or is re-read."#;

/// Errors raised while validating skill metadata or configured skill roots.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SkillError {
    /// A required field was blank.
    #[error("{field} must not be blank")]
    Blank {
        /// Field name.
        field: &'static str,
    },
    /// A required single-line field contained control characters or line breaks.
    #[error("{field} must be single-line text without control characters")]
    ControlCharacters {
        /// Field name.
        field: &'static str,
    },
    /// Skill paths must be relative paths to `SKILL.md`.
    #[error("skill path must be relative and must end with SKILL.md: {path}")]
    InvalidSkillPath {
        /// Rejected path.
        path: String,
    },
    /// A catalog cannot contain duplicate normalized names.
    #[error("skill {name} is duplicated at {path}")]
    Duplicate {
        /// Duplicate skill name.
        name: String,
        /// Duplicate skill path.
        path: String,
    },
    /// Configured skill root is not a directory.
    #[error("skill root is not a directory: {root}")]
    RootNotDirectory {
        /// Configured root.
        root: String,
    },
    /// Configured skill root could not be read.
    #[error("could not read skill root {root}: {message}")]
    RootRead {
        /// Configured root.
        root: String,
        /// IO error detail.
        message: String,
    },
}

/// Model-visible metadata for one skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillMetadata {
    name: String,
    description: String,
    skill_md_path: PathBuf,
    root: PathBuf,
}

impl SkillMetadata {
    /// Creates validated skill metadata.
    ///
    /// Normalization happens here so every consumer sees the same single-line
    /// values: `name` is trimmed and `description` has its whitespace
    /// collapsed. Fields that stay blank or contain control characters are
    /// rejected.
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        skill_md_path: PathBuf,
        root: PathBuf,
    ) -> Result<Self, SkillError> {
        let name = name.into();
        let name = name.trim();
        validate_single_line("skill name", name)?;
        let description = text::collapse_whitespace(&description.into());
        validate_single_line("skill description", &description)?;
        validate_skill_path(&skill_md_path)?;
        Ok(Self {
            name: name.to_owned(),
            description,
            skill_md_path,
            root,
        })
    }

    /// Skill name from `SKILL.md` frontmatter.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Skill description from `SKILL.md` frontmatter.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Workspace-readable relative path to this skill's `SKILL.md`.
    #[must_use]
    pub fn skill_md_path(&self) -> &Path {
        &self.skill_md_path
    }

    /// Configured root that owns this skill.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }
}

/// Deterministic catalog of available skill metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillCatalog {
    skills: Vec<SkillMetadata>,
    warnings: Vec<SkillLoadWarning>,
    external_symlink_dirs: Vec<PathBuf>,
    external_symlink_files: Vec<PathBuf>,
}

impl SkillCatalog {
    /// Loads skill metadata by scanning configured roots for `SKILL.md` files.
    pub fn load_from_roots<I>(roots: I) -> Result<Self, SkillError>
    where
        I: IntoIterator<Item = PathBuf>,
    {
        Self::load_from_roots_with_policy(roots, &HostPathPolicy::new())
    }

    /// Loads skill metadata by scanning configured roots while enforcing
    /// `policy` on symlink targets and snapshotting safe external symlink
    /// targets for winning skills.
    pub fn load_from_roots_with_policy<I>(
        roots: I,
        policy: &HostPathPolicy,
    ) -> Result<Self, SkillError>
    where
        I: IntoIterator<Item = PathBuf>,
    {
        let broad_dirs = BroadDirChecker::from_env();
        Self::load_from_roots_with_policy_and_checker(roots, policy, &broad_dirs)
    }

    fn load_from_roots_with_policy_and_checker<I>(
        roots: I,
        policy: &HostPathPolicy,
        broad_dirs: &BroadDirChecker,
    ) -> Result<Self, SkillError>
    where
        I: IntoIterator<Item = PathBuf>,
    {
        let mut scanner = SkillScanner::new(policy, broad_dirs);
        for root in roots {
            scanner.scan_root(&root)?;
        }
        Ok(scanner.into_catalog())
    }

    /// Creates a deterministic catalog from metadata.
    pub fn from_metadata(skills: Vec<SkillMetadata>) -> Result<Self, SkillError> {
        let mut by_key = BTreeMap::new();
        for skill in skills {
            let key = normalized_skill_name(skill.name());
            match by_key.entry(key) {
                Entry::Vacant(entry) => {
                    entry.insert(skill);
                }
                Entry::Occupied(entry) => {
                    return Err(SkillError::Duplicate {
                        name: entry.get().name().to_owned(),
                        path: skill.skill_md_path.display().to_string(),
                    });
                }
            }
        }
        Ok(Self {
            skills: by_key.into_values().collect(),
            warnings: Vec::new(),
            external_symlink_dirs: Vec::new(),
            external_symlink_files: Vec::new(),
        })
    }

    /// Returns true when the catalog has no visible skills.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    /// Ordered skill metadata.
    #[must_use]
    pub fn skills(&self) -> &[SkillMetadata] {
        &self.skills
    }

    /// Non-fatal load warnings.
    #[must_use]
    pub fn warnings(&self) -> &[SkillLoadWarning] {
        &self.warnings
    }

    /// Sorted unique canonical external directories snapshotted from winning
    /// symlinked skills.
    #[must_use]
    pub fn external_symlink_dirs(&self) -> &[PathBuf] {
        &self.external_symlink_dirs
    }

    /// Sorted unique canonical external files snapshotted from winning
    /// symlinked skills.
    #[must_use]
    pub fn external_symlink_files(&self) -> &[PathBuf] {
        &self.external_symlink_files
    }

    /// Combined sorted unique canonical external targets (directories and files)
    /// snapshotted from winning symlinked skills.
    #[must_use]
    pub fn external_symlink_targets(&self) -> Vec<PathBuf> {
        let mut targets: Vec<PathBuf> = self
            .external_symlink_dirs
            .iter()
            .chain(&self.external_symlink_files)
            .cloned()
            .collect();
        targets.sort();
        targets.dedup();
        targets
    }

    pub(crate) fn find_by_skill_md_path(&self, path: &str) -> Option<&SkillMetadata> {
        let target = normalized_skill_path_str(path);
        self.skills
            .iter()
            .find(|skill| normalized_skill_path_display(&skill.skill_md_path) == target)
    }

    /// Renders this catalog as a cacheable stable-prefix message.
    ///
    /// The rendered text intentionally contains only metadata and usage rules.
    /// Full `SKILL.md` bodies stay out of the prefix.
    #[must_use]
    pub fn to_stable_prefix_message_text(&self) -> Option<String> {
        if self.skills.is_empty() {
            return None;
        }

        let mut lines = vec![
            "## Skills".to_owned(),
            SKILLS_INTRO.to_owned(),
            "### Available skills".to_owned(),
        ];
        for skill in &self.skills {
            lines.push(format!(
                "- {}: {} (file: {})",
                skill.name,
                skill.description,
                normalized_skill_path_display(&skill.skill_md_path)
            ));
        }
        lines.push("### How to use skills".to_owned());
        lines.push(SKILLS_HOW_TO_USE.to_owned());
        Some(lines.join("\n"))
    }
}

/// Non-fatal warning raised while loading skill roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillLoadWarning {
    path: PathBuf,
    reason: SkillLoadWarningReason,
}

impl SkillLoadWarning {
    /// Creates a skill load warning.
    #[must_use]
    pub fn new(path: PathBuf, reason: SkillLoadWarningReason) -> Self {
        Self { path, reason }
    }

    /// Path that produced the warning.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Typed reason the skill was left out of the catalog.
    #[must_use]
    pub fn reason(&self) -> &SkillLoadWarningReason {
        &self.reason
    }
}

impl fmt::Display for SkillLoadWarning {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.path.display(), self.reason)
    }
}

/// Reason a discovered `SKILL.md` file was left out of the catalog.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SkillLoadWarningReason {
    /// The file could not be read from disk.
    #[error("failed to read file: {message}")]
    Read {
        /// IO error detail.
        message: String,
    },
    /// The frontmatter was missing or invalid.
    #[error(transparent)]
    Frontmatter(#[from] FrontmatterError),
    /// The frontmatter parsed, but the resulting metadata was rejected.
    #[error(transparent)]
    InvalidMetadata(#[from] SkillError),
    /// Another skill in the same catalog already used this name.
    #[error("duplicate skill name `{name}` was skipped")]
    DuplicateName {
        /// Duplicate skill name.
        name: String,
    },
    /// A directory symlink formed a cycle while scanning skill roots.
    #[error("symlink cycle at `{target}` was skipped")]
    SymlinkCycle {
        /// Canonical directory target that caused the cycle.
        target: String,
    },
    /// A symlink resolved to a path denied by host security policy or overly broad.
    #[error("symlink target `{target}` is denied by security policy")]
    DeniedTarget {
        /// Rejected canonical target path.
        target: String,
    },
}

fn validate_single_line(field: &'static str, value: &str) -> Result<(), SkillError> {
    if value.trim().is_empty() {
        return Err(SkillError::Blank { field });
    }
    if value.chars().any(char::is_control) {
        return Err(SkillError::ControlCharacters { field });
    }
    Ok(())
}

fn validate_skill_path(path: &Path) -> Result<(), SkillError> {
    if path.is_absolute() || path.file_name().and_then(|name| name.to_str()) != Some("SKILL.md") {
        return Err(SkillError::InvalidSkillPath {
            path: path.display().to_string(),
        });
    }
    Ok(())
}

fn normalized_skill_name(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

fn normalized_skill_path_display(path: &Path) -> String {
    normalized_skill_path_str(&path.to_string_lossy())
}

fn normalized_skill_path_str(path: &str) -> String {
    path.replace('\\', "/")
}

const SKILLS_FILENAME: &str = "SKILL.md";
const MAX_SCAN_DEPTH: usize = 6;
const MAX_SKILL_DIRS_PER_ROOT: usize = 2_000;
const MAX_EXTERNAL_TARGET_WALK_DEPTH: usize = 6;
const MAX_EXTERNAL_TARGET_WALK_ENTRIES: usize = 512;

struct SkillScanner<'a> {
    policy: &'a HostPathPolicy,
    broad_dirs: &'a BroadDirChecker,
    by_key: BTreeMap<String, SkillMetadata>,
    warnings: Vec<SkillLoadWarning>,
    external_symlink_dirs: BTreeSet<PathBuf>,
    external_symlink_files: BTreeSet<PathBuf>,
    root: PathBuf,
    canonical_root: PathBuf,
    scanned_dirs: usize,
    ancestors: Vec<PathBuf>,
}

impl<'a> SkillScanner<'a> {
    fn new(policy: &'a HostPathPolicy, broad_dirs: &'a BroadDirChecker) -> Self {
        Self {
            policy,
            broad_dirs,
            by_key: BTreeMap::new(),
            warnings: Vec::new(),
            external_symlink_dirs: BTreeSet::new(),
            external_symlink_files: BTreeSet::new(),
            root: PathBuf::new(),
            canonical_root: PathBuf::new(),
            scanned_dirs: 0,
            ancestors: Vec::new(),
        }
    }

    fn into_catalog(self) -> SkillCatalog {
        SkillCatalog {
            skills: self.by_key.into_values().collect(),
            warnings: self.warnings,
            external_symlink_dirs: self.external_symlink_dirs.into_iter().collect(),
            external_symlink_files: self.external_symlink_files.into_iter().collect(),
        }
    }

    fn warn_read(&mut self, path: PathBuf, source: impl fmt::Display) {
        self.warnings.push(SkillLoadWarning::new(
            path,
            SkillLoadWarningReason::Read {
                message: source.to_string(),
            },
        ));
    }

    fn warn_denied(&mut self, path: PathBuf, canonical: &Path) {
        self.warnings.push(SkillLoadWarning::new(
            path,
            SkillLoadWarningReason::DeniedTarget {
                target: canonical.display().to_string(),
            },
        ));
    }

    fn is_denied_dir(&self, canonical: &Path) -> bool {
        self.policy.overlaps_denied_resolved(canonical)
            || self.broad_dirs.is_overly_broad(canonical)
    }

    fn scan_root(&mut self, root: &Path) -> Result<(), SkillError> {
        let lmeta = match fs::symlink_metadata(root) {
            Ok(meta) => meta,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(source) => return Err(root_read_error(root, source)),
        };
        let root_is_symlink = lmeta.file_type().is_symlink();
        let canonical_root = match canonicalize_clean(root) {
            Ok(canonical) => canonical,
            Err(source) if root_is_symlink => {
                self.warn_read(root.to_path_buf(), source);
                return Ok(());
            }
            Err(source) => return Err(root_read_error(root, source)),
        };
        let is_dir = match target_matches(&canonical_root, &lmeta, fs::Metadata::is_dir) {
            Ok(is_dir) => is_dir,
            Err(source) => {
                self.warn_read(root.to_path_buf(), source);
                return Ok(());
            }
        };
        if !is_dir {
            return Err(SkillError::RootNotDirectory {
                root: root.display().to_string(),
            });
        }
        if self.policy.overlaps_denied_resolved(&canonical_root)
            || (root_is_symlink && self.broad_dirs.is_overly_broad(&canonical_root))
        {
            self.warn_denied(root.to_path_buf(), &canonical_root);
            return Ok(());
        }

        self.root = root.to_path_buf();
        self.canonical_root = canonical_root.clone();
        self.scanned_dirs = 0;
        self.ancestors.clear();
        self.ancestors.push(canonical_root);
        self.scan_dir(root, Path::new(""), 0)
    }

    fn scan_dir(
        &mut self,
        dir: &Path,
        relative_dir: &Path,
        depth: usize,
    ) -> Result<(), SkillError> {
        if depth > MAX_SCAN_DEPTH || self.scanned_dirs >= MAX_SKILL_DIRS_PER_ROOT {
            return Ok(());
        }
        self.scanned_dirs += 1;
        self.inspect_skill_md(dir, relative_dir);
        if depth == MAX_SCAN_DEPTH || self.scanned_dirs >= MAX_SKILL_DIRS_PER_ROOT {
            return Ok(());
        }

        let entries = match read_sorted_entries(dir) {
            Ok(entries) => entries,
            Err(err) if depth == 0 => return Err(root_read_error(&self.root, err)),
            Err(err) => {
                self.warn_read(dir.to_path_buf(), err);
                return Ok(());
            }
        };
        for (file_name, entry_path, file_type) in entries {
            if file_type.is_dir() {
                self.enter_child_dir(entry_path, &relative_dir.join(&file_name), depth, false)?;
            } else if file_type.is_symlink() && file_name != SKILLS_FILENAME {
                match fs::metadata(&entry_path) {
                    Ok(meta) if meta.is_dir() => {
                        self.enter_child_dir(
                            entry_path,
                            &relative_dir.join(&file_name),
                            depth,
                            true,
                        )?;
                    }
                    Ok(_) => {}
                    Err(source) => self.warn_read(entry_path, source),
                }
            }
        }
        Ok(())
    }

    fn enter_child_dir(
        &mut self,
        entry_path: PathBuf,
        child_relative: &Path,
        depth: usize,
        is_symlink: bool,
    ) -> Result<(), SkillError> {
        let canonical = match canonicalize_clean(&entry_path) {
            Ok(canonical) => canonical,
            Err(source) => {
                self.warn_read(entry_path, source);
                return Ok(());
            }
        };
        if is_symlink && self.is_denied_dir(&canonical) {
            self.warn_denied(entry_path, &canonical);
            return Ok(());
        }
        if self.ancestors.contains(&canonical) {
            self.warnings.push(SkillLoadWarning::new(
                entry_path,
                SkillLoadWarningReason::SymlinkCycle {
                    target: canonical.display().to_string(),
                },
            ));
            return Ok(());
        }
        self.ancestors.push(canonical);
        let result = self.scan_dir(&entry_path, child_relative, depth.saturating_add(1));
        self.ancestors.pop();
        result
    }

    fn inspect_skill_md(&mut self, dir: &Path, relative_dir: &Path) {
        let skill_md = dir.join(SKILLS_FILENAME);
        let lmeta = match fs::symlink_metadata(&skill_md) {
            Ok(meta) => meta,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return,
            Err(source) => {
                self.warn_read(skill_md, source);
                return;
            }
        };
        let canonical_skill_md = match canonicalize_clean(&skill_md) {
            Ok(canonical) => canonical,
            Err(source) => {
                self.warn_read(skill_md, source);
                return;
            }
        };
        let is_file = match target_matches(&canonical_skill_md, &lmeta, fs::Metadata::is_file) {
            Ok(is_file) => is_file,
            Err(source) => {
                self.warn_read(skill_md, source);
                return;
            }
        };
        if !is_file {
            return;
        }
        if self.policy.is_denied_for_read_resolved(&canonical_skill_md) {
            self.warn_denied(skill_md, &canonical_skill_md);
            return;
        }
        let metadata =
            match parse_skill_file(&skill_md, &relative_dir.join(SKILLS_FILENAME), &self.root) {
                Ok(metadata) => metadata,
                Err(reason) => {
                    self.warnings.push(SkillLoadWarning::new(skill_md, reason));
                    return;
                }
            };
        match self.by_key.entry(normalized_skill_name(metadata.name())) {
            Entry::Occupied(_) => self.warnings.push(SkillLoadWarning::new(
                metadata.skill_md_path,
                SkillLoadWarningReason::DuplicateName {
                    name: metadata.name,
                },
            )),
            Entry::Vacant(entry) => {
                entry.insert(metadata);
                self.snapshot_skill_external_targets(dir);
            }
        }
    }

    fn snapshot_skill_external_targets(&mut self, skill_dir: &Path) {
        let Ok(canonical_dir) = canonicalize_clean(skill_dir) else {
            return;
        };
        if !canonical_dir.starts_with(&self.canonical_root) && !self.is_denied_dir(&canonical_dir) {
            self.external_symlink_dirs.insert(canonical_dir.clone());
        }
        let pushed = if !self.ancestors.contains(&canonical_dir) {
            self.ancestors.push(canonical_dir.clone());
            true
        } else {
            false
        };
        let mut visited = 0usize;
        self.walk_skill_companions(skill_dir, &canonical_dir, 0, &mut visited);
        if pushed {
            self.ancestors.pop();
        }
    }

    fn walk_skill_companions(
        &mut self,
        current_dir: &Path,
        canonical_skill_dir: &Path,
        depth: usize,
        visited: &mut usize,
    ) {
        if depth > MAX_EXTERNAL_TARGET_WALK_DEPTH || *visited >= MAX_EXTERNAL_TARGET_WALK_ENTRIES {
            return;
        }
        let Ok(entries) = read_sorted_entries(current_dir) else {
            return;
        };
        for (_, entry_path, file_type) in entries {
            if *visited >= MAX_EXTERNAL_TARGET_WALK_ENTRIES {
                return;
            }
            *visited += 1;
            let is_external = |canon: &Path| {
                !canon.starts_with(&self.canonical_root) && !canon.starts_with(canonical_skill_dir)
            };
            if file_type.is_symlink() {
                let Ok(canon) = canonicalize_clean(&entry_path) else {
                    continue;
                };
                let Ok(meta) = fs::metadata(&canon) else {
                    continue;
                };
                if meta.is_file() {
                    if is_external(&canon) && !self.policy.is_denied_for_read_resolved(&canon) {
                        self.external_symlink_files.insert(canon);
                    }
                } else if meta.is_dir()
                    && !self.is_denied_dir(&canon)
                    && fs::symlink_metadata(entry_path.join(SKILLS_FILENAME)).is_err()
                {
                    if is_external(&canon) {
                        self.external_symlink_dirs.insert(canon.clone());
                    }
                    self.recurse_companion(&entry_path, canon, canonical_skill_dir, depth, visited);
                }
            } else if file_type.is_dir()
                && fs::symlink_metadata(entry_path.join(SKILLS_FILENAME)).is_err()
                && let Ok(canon) = canonicalize_clean(&entry_path)
            {
                self.recurse_companion(&entry_path, canon, canonical_skill_dir, depth, visited);
            }
        }
    }

    fn recurse_companion(
        &mut self,
        entry_path: &Path,
        canonical_sub: PathBuf,
        canonical_skill_dir: &Path,
        depth: usize,
        visited: &mut usize,
    ) {
        if depth < MAX_EXTERNAL_TARGET_WALK_DEPTH && !self.ancestors.contains(&canonical_sub) {
            self.ancestors.push(canonical_sub);
            self.walk_skill_companions(
                entry_path,
                canonical_skill_dir,
                depth.saturating_add(1),
                visited,
            );
            self.ancestors.pop();
        }
    }
}

fn target_matches(
    canonical: &Path,
    lmeta: &fs::Metadata,
    predicate: impl FnOnce(&fs::Metadata) -> bool,
) -> io::Result<bool> {
    if lmeta.file_type().is_symlink() {
        fs::metadata(canonical).map(|meta| predicate(&meta))
    } else {
        Ok(predicate(lmeta))
    }
}

fn read_sorted_entries(dir: &Path) -> io::Result<Vec<(OsString, PathBuf, fs::FileType)>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        entries.push((entry.file_name(), entry.path(), entry.file_type()?));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(entries)
}

fn root_read_error(root: &Path, source: io::Error) -> SkillError {
    SkillError::RootRead {
        root: root.display().to_string(),
        message: source.to_string(),
    }
}

/// Reads one skill file and turns its frontmatter into validated metadata.
///
/// `relative_skill_md` is built by the directory walk, so metadata never has to
/// re-derive a root-relative path from the absolute scan path.
fn parse_skill_file(
    skill_md: &Path,
    relative_skill_md: &Path,
    root: &Path,
) -> Result<SkillMetadata, SkillLoadWarningReason> {
    let text = fs::read_to_string(skill_md).map_err(|source| SkillLoadWarningReason::Read {
        message: source.to_string(),
    })?;
    let fields = frontmatter::parse(&text)?;
    SkillMetadata::new(
        fields.name(),
        fields.description(),
        relative_skill_md.to_path_buf(),
        root.to_path_buf(),
    )
    .map_err(SkillLoadWarningReason::InvalidMetadata)
}

#[cfg(test)]
#[path = "skill/tests.rs"]
mod tests;
