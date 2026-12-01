use crate::types::{KernelError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod loader;

pub use loader::SkillLoader;

/// A loaded skill with metadata and content
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Frontmatter `disable-model-invocation: true`: excluded from the
    /// prompt index, still loadable by name/path.
    #[serde(default)]
    pub disable_model_invocation: bool,
    pub source_path: PathBuf,
}

/// Frontmatter metadata for a skill
#[derive(Debug, Deserialize)]
struct SkillFrontmatter {
    #[serde(default)]
    description: String,
    #[serde(default, rename = "disable-model-invocation")]
    disable_model_invocation: bool,
}

/// Skill scanner that scans directories for SKILL.md files
#[derive(Debug, Clone)]
pub struct SkillScanner {
    folders: Vec<PathBuf>,
    max_depth: usize,
}

/// Directory (relative to a session's working directory) scanned for workspace skills.
pub const WORKSPACE_SKILLS_DIR: &str = ".agents/skills";

/// Default scan depth below a skill root (`Config::skill_scan_depth`): only
/// the top level is indexed (`foo/SKILL.md`). Nested SKILL.md files
/// (`suite/child/SKILL.md`) stay out of the index unless a deeper scan depth
/// is configured — by default a suite's top-level SKILL.md routes to its
/// children, which load on demand via the `skill` tool or `read`.
pub const DEFAULT_SKILL_SCAN_DEPTH: usize = 1;

/// Resolve the workspace skills directory for `cwd`, if it exists.
pub async fn workspace_skill_dir(cwd: &Path) -> Option<PathBuf> {
    let dir = cwd.join(WORKSPACE_SKILLS_DIR);
    tokio::fs::try_exists(&dir)
        .await
        .unwrap_or(false)
        .then_some(dir)
}

/// spawn 装配的目录列表：全局目录 + 工作区目录（末尾 = 最高优先级层）。
pub fn session_skill_folders(
    global_folders: &[PathBuf],
    workspace_dir: Option<PathBuf>,
) -> Vec<PathBuf> {
    let mut folders = global_folders.to_vec();
    folders.extend(workspace_dir);
    folders
}

/// Skill files are any `*SKILL.md` (e.g. `SKILL.md`, `debugging/SKILL.md`).
fn is_skill_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .ends_with("SKILL.md")
}

impl SkillScanner {
    pub const fn new(folders: Vec<PathBuf>) -> Self {
        Self {
            folders,
            max_depth: DEFAULT_SKILL_SCAN_DEPTH,
        }
    }

    /// Set how many directory levels below each root may be descended into
    /// (`1` indexes `<root>/foo/SKILL.md`, `2` also indexes
    /// `<root>/group/foo/SKILL.md`, and so on).
    #[must_use]
    pub const fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }

    /// Load all skills from configured folders.
    ///
    /// Best-effort scan: a missing or unreadable folder is logged and skipped
    /// rather than failing the whole load. Results are sorted by name so the
    /// assembled system prompt is stable across spawns.
    pub async fn load_all(&self) -> Vec<Arc<Skill>> {
        let mut skills = Vec::new();

        for folder in &self.folders {
            if tokio::fs::try_exists(folder).await.unwrap_or(false) {
                self.load_from_folder(folder, &mut skills).await;
            } else {
                tracing::warn!("Skill folder does not exist: {}", folder.display());
            }
        }
        skills.sort_by(|a, b| a.name.cmp(&b.name));
        skills
    }

    /// Load skills from a single folder, descending at most `self.max_depth`
    /// directory levels below `root_folder`.
    ///
    /// Anything broken along the way (unreadable directory, failed stat,
    /// malformed SKILL.md) is logged and skipped so one bad entry cannot take
    /// down the rest.
    async fn load_from_folder(&self, root_folder: &Path, skills: &mut Vec<Arc<Skill>>) {
        // Symlinks are followed (skills are commonly linked in from dotfiles
        // repos), so a link pointing at a parent directory would otherwise
        // re-expand the same tree once per remaining depth level. A
        // canonicalized visited set bounds the walk to each real directory
        // once, whatever `max_depth` says.
        let mut visited = std::collections::HashSet::new();
        let mut stack = vec![(root_folder.to_path_buf(), 0usize)];
        match tokio::fs::canonicalize(root_folder).await {
            Ok(canonical) => {
                visited.insert(canonical);
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to canonicalize skill root {}: {}",
                    root_folder.display(),
                    e
                );
            }
        }
        while let Some((current, depth)) = stack.pop() {
            let mut entries = match tokio::fs::read_dir(&current).await {
                Ok(entries) => entries,
                Err(e) => {
                    tracing::warn!(
                        "Failed to read skill directory {}: {}",
                        current.display(),
                        e
                    );
                    continue;
                }
            };
            loop {
                let entry = match entries.next_entry().await {
                    Ok(Some(entry)) => entry,
                    Ok(None) => break,
                    Err(e) => {
                        // Stop this directory — a persistent iterator error
                        // must not spin the loop.
                        tracing::warn!("Failed to read entry in {}: {}", current.display(), e);
                        break;
                    }
                };
                let path = entry.path();
                // `metadata` (not `entry.file_type`) so symlinks are followed:
                // skills are commonly linked in from dotfiles repos. Dangling
                // links fail here and are skipped with a warning.
                let file_type = match tokio::fs::metadata(&path).await {
                    Ok(metadata) => metadata.file_type(),
                    Err(e) => {
                        tracing::warn!("Failed to stat {}: {}", path.display(), e);
                        continue;
                    }
                };

                if file_type.is_dir() {
                    if depth < self.max_depth {
                        // Dedup by canonical path: a symlink cycle (or two
                        // links to one directory) must not re-expand the same
                        // real directory under a second name.
                        match tokio::fs::canonicalize(&path).await {
                            Ok(canonical) => {
                                if visited.insert(canonical) {
                                    stack.push((path, depth + 1));
                                }
                            }
                            Err(e) => {
                                tracing::warn!("Failed to canonicalize {}: {}", path.display(), e);
                            }
                        }
                    }
                } else if file_type.is_file() && is_skill_file(&path) {
                    match Self::load_skill(&path, root_folder).await {
                        Ok(skill) => {
                            tracing::debug!(
                                "Loaded skill '{}' from {}",
                                skill.name,
                                path.display()
                            );
                            skills.push(Arc::new(skill));
                        }
                        Err(e) => {
                            tracing::warn!("Failed to load skill from {}: {}", path.display(), e);
                        }
                    }
                }
            }
        }
    }

    /// Parse the YAML frontmatter from a SKILL.md file.
    async fn parse_skill_frontmatter(path: &Path) -> Result<SkillFrontmatter> {
        use tokio::io::AsyncBufReadExt;

        let file = tokio::fs::File::open(path).await.map_err(|e| {
            KernelError::skill(format!(
                "Failed to open skill file: {}: {e}",
                path.display()
            ))
        })?;
        let mut lines = tokio::io::BufReader::new(file).lines();

        // Check if file starts with ---
        let first_line = lines.next_line().await?;
        if first_line.as_deref() != Some("---") {
            return Err(KernelError::skill(
                "Skill file must start with frontmatter delimiter ---",
            ));
        }

        // Collect frontmatter lines until second ---
        let mut yaml_lines = Vec::new();
        let mut found_end = false;

        while let Some(line) = lines.next_line().await? {
            if line == "---" {
                found_end = true;
                break;
            }
            yaml_lines.push(line);
        }

        if !found_end {
            return Err(KernelError::skill("Frontmatter end delimiter not found"));
        }

        // Parse just the frontmatter YAML
        let yaml_content = yaml_lines.join("\n");
        serde_yaml::from_str(&yaml_content)
            .map_err(|e| KernelError::skill(format!("Failed to parse skill frontmatter YAML: {e}")))
    }

    /// Load a single skill from a file
    /// Only reads the frontmatter portion for efficiency
    /// Derives skill name from relative path (e.g., `skill_dir/a/b/SKILL.md` -> a:b)
    async fn load_skill(path: &Path, root_folder: &Path) -> Result<Skill> {
        let frontmatter = Self::parse_skill_frontmatter(path).await?;
        let skill_name = Self::derive_skill_name(path, root_folder);

        Ok(Skill {
            name: skill_name,
            description: frontmatter.description,
            disable_model_invocation: frontmatter.disable_model_invocation,
            source_path: path.to_path_buf(),
        })
    }

    /// Derive skill name from relative path
    /// e.g., root/a/b/SKILL.md -> a:b
    pub fn derive_skill_name(path: &Path, root_folder: &Path) -> String {
        // Get the relative path from root
        let relative = path.strip_prefix(root_folder).unwrap_or(path);

        // Get all parent components except the file itself
        let components: Vec<_> = relative
            .parent()
            .into_iter()
            .flat_map(|p| p.components())
            .filter_map(|c| {
                if let std::path::Component::Normal(os_str) = c {
                    os_str.to_str()
                } else {
                    None
                }
            })
            .collect();

        if components.is_empty() {
            // Skill is at root level, use filename without extension
            relative
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unnamed")
                .to_string()
        } else {
            // Join components with ':'
            components.join(":")
        }
    }

    /// Find a skill file by name, searching folders from highest to lowest
    /// precedence (last folder first — same layering convention as
    /// [`crate::skill::SkillLoader`]).
    pub async fn find_skill_file(&self, name: &str) -> Option<PathBuf> {
        for folder in self.folders.iter().rev() {
            if let Some(path) = Self::resolve_skill_path(folder, name).await {
                return Some(path);
            }
        }
        None
    }

    /// Resolve skill path by name: folder/{name}/SKILL.md
    /// e.g., "debugging" -> folder/debugging/SKILL.md
    /// e.g., "superpowers:writing" -> folder/superpowers/writing/SKILL.md
    async fn resolve_skill_path(folder: &Path, name: &str) -> Option<PathBuf> {
        let parts: Vec<&str> = name.split(':').collect();
        // Reject path traversal, empty components, and platform separators
        if parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == ".." || p.contains('/') || p.contains('\\'))
        {
            return None;
        }
        let skill_path = folder
            .join(parts.iter().collect::<std::path::PathBuf>())
            .join("SKILL.md");

        // Ensure the constructed path stays under the skill folder
        if !skill_path.starts_with(folder) {
            return None;
        }

        if tokio::fs::try_exists(&skill_path).await.unwrap_or(false) {
            let canonical = tokio::fs::canonicalize(&skill_path).await.ok()?;
            let canonical_folder = tokio::fs::canonicalize(folder).await.ok()?;
            canonical
                .starts_with(&canonical_folder)
                .then_some(canonical)
        } else {
            None
        }
    }

    /// Read skill file content asynchronously
    pub async fn read_skill_content(path: &Path) -> Result<String> {
        tokio::fs::read_to_string(path).await.map_err(|e| {
            KernelError::skill(format!(
                "Failed to read skill file: {}: {e}",
                path.display()
            ))
        })
    }
}

/// Drop skills marked `disable-model-invocation` (loadable by name/path,
/// never indexed). Apply after the final merge so a later layer can disable
/// a same-named earlier one.
pub fn drop_manual_skills(skills: &mut Vec<Arc<Skill>>) {
    let before = skills.len();
    skills.retain(|s| !s.disable_model_invocation);
    if skills.len() != before {
        tracing::debug!("drop_manual_skills: {} -> {}", before, skills.len());
    }
}

#[cfg(test)]
#[path = "skill_test.rs"]
mod tests;
