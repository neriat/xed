//! Xed Portal data model, persisted as human-editable JSON in
//! `~/.config/xed/portal.json`, plus parsers for git output. Shared by the
//! Portal sidebar and the `xd portal` CLI.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const UNSORTED_SECTION: &str = "Unsorted";

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct PortalData {
    #[serde(default)]
    pub sections: Vec<SectionData>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SectionData {
    pub name: String,
    #[serde(default)]
    pub collapsed: bool,
    #[serde(default)]
    pub projects: Vec<ProjectData>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProjectData {
    /// Absolute path, or `~/`-prefixed.
    pub path: String,
    /// Display name; defaults to the folder name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// One of [`PALETTE`]'s names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Whether the worktree list under this repo is expanded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expanded: bool,
    /// Linked worktree paths hidden from the list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_worktrees: Vec<String>,
    /// Temporarily show hidden worktrees.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub show_hidden: bool,
}

impl ProjectData {
    pub fn new(path: &Path) -> Self {
        Self {
            path: compact_path(path),
            name: None,
            pinned: false,
            color: None,
            expanded: false,
            hidden_worktrees: Vec::new(),
            show_hidden: false,
        }
    }

    pub fn abs_path(&self) -> PathBuf {
        expand_path(&self.path)
    }

    pub fn display_name(&self) -> String {
        if let Some(name) = &self.name {
            return name.clone();
        }
        let abs = self.abs_path();
        abs.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.clone())
    }

    pub fn is_worktree_hidden(&self, path: &Path) -> bool {
        self.hidden_worktrees
            .iter()
            .any(|hidden| expand_path(hidden) == path)
    }

    pub fn set_worktree_hidden(&mut self, path: &Path, hidden: bool) {
        self.hidden_worktrees
            .retain(|existing| expand_path(existing) != path);
        if hidden {
            self.hidden_worktrees.push(compact_path(path));
        }
    }
}

/// Colour stripe palette: (name, 0xRRGGBB).
pub const PALETTE: &[(&str, u32)] = &[
    ("red", 0xe5484d),
    ("orange", 0xd9792b),
    ("yellow", 0xe2b93d),
    ("green", 0x30a46c),
    ("teal", 0x12a594),
    ("blue", 0x3e8ed0),
    ("purple", 0x8e4ec6),
    ("pink", 0xd6409f),
];

pub fn palette_rgb(name: &str) -> Option<u32> {
    PALETTE
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, rgb)| *rgb)
}

impl PortalData {
    pub fn file_path() -> PathBuf {
        paths::config_dir().join("portal.json")
    }

    pub fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|err| {
                log::error!("portal: failed to parse {}: {err}", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save_to(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Returns `(section_ix, project_ix)` for the project at `path`.
    pub fn find_project(&self, path: &Path) -> Option<(usize, usize)> {
        self.sections
            .iter()
            .enumerate()
            .find_map(|(section_ix, section)| {
                section
                    .projects
                    .iter()
                    .position(|project| project.abs_path() == path)
                    .map(|project_ix| (section_ix, project_ix))
            })
    }

    /// Finds a project by absolute path or by display name. Names must be
    /// unambiguous.
    pub fn find_project_by_path_or_name(
        &self,
        path_or_name: &str,
    ) -> anyhow::Result<(usize, usize)> {
        if let Some(found) = self.find_project(&expand_path(path_or_name)) {
            return Ok(found);
        }
        let mut matches = self
            .sections
            .iter()
            .enumerate()
            .flat_map(|(section_ix, section)| {
                section
                    .projects
                    .iter()
                    .enumerate()
                    .filter(|(_, project)| project.display_name() == path_or_name)
                    .map(move |(project_ix, _)| (section_ix, project_ix))
            });
        let found = matches
            .next()
            .ok_or_else(|| anyhow::anyhow!("no Portal project named or at {path_or_name}"))?;
        anyhow::ensure!(
            matches.next().is_none(),
            "several Portal projects are named {path_or_name}; use its path"
        );
        Ok(found)
    }

    pub fn project_mut(&mut self, path: &Path) -> Option<&mut ProjectData> {
        let (section_ix, project_ix) = self.find_project(path)?;
        Some(&mut self.sections[section_ix].projects[project_ix])
    }

    pub fn section_ix(&self, name: &str) -> Option<usize> {
        self.sections
            .iter()
            .position(|section| section.name == name)
    }

    /// Returns the index of the section named `name`, creating it if needed.
    pub fn ensure_section(&mut self, name: &str) -> usize {
        if let Some(ix) = self.section_ix(name) {
            return ix;
        }
        self.sections.push(SectionData {
            name: name.to_string(),
            collapsed: false,
            projects: Vec::new(),
        });
        self.sections.len() - 1
    }

    /// Adds a project to `section` (default: Unsorted). No-op if present.
    pub fn add_project(&mut self, path: &Path, section: Option<&str>) {
        if self.find_project(path).is_some() {
            return;
        }
        let ix = self.ensure_section(section.unwrap_or(UNSORTED_SECTION));
        self.sections[ix].projects.push(ProjectData::new(path));
    }

    pub fn remove_project(&mut self, path: &Path) -> Option<ProjectData> {
        let (section_ix, project_ix) = self.find_project(path)?;
        Some(self.sections[section_ix].projects.remove(project_ix))
    }

    pub fn move_project(&mut self, path: &Path, section: &str) {
        let Some(project) = self.remove_project(path) else {
            return;
        };
        let ix = self.ensure_section(section);
        self.sections[ix].projects.push(project);
    }

    pub fn rename_section(&mut self, from: &str, to: &str) {
        let to = to.trim();
        if to.is_empty() || from == to {
            return;
        }
        if let Some(target_ix) = self.section_ix(to) {
            // Merge into the existing section.
            if let Some(from_ix) = self.section_ix(from) {
                let moved = std::mem::take(&mut self.sections[from_ix].projects);
                self.sections[target_ix].projects.extend(moved);
                self.sections.remove(from_ix);
            }
        } else if let Some(ix) = self.section_ix(from) {
            self.sections[ix].name = to.to_string();
        }
    }

    /// Deletes a section, moving its projects to Unsorted.
    pub fn delete_section(&mut self, name: &str) {
        let Some(ix) = self.section_ix(name) else {
            return;
        };
        let section = self.sections.remove(ix);
        if section.projects.is_empty() {
            return;
        }
        let unsorted = self.ensure_section(UNSORTED_SECTION);
        self.sections[unsorted].projects.extend(section.projects);
    }

    pub fn move_section(&mut self, name: &str, up: bool) {
        let Some(ix) = self.section_ix(name) else {
            return;
        };
        let target = if up {
            ix.checked_sub(1)
        } else {
            (ix + 1 < self.sections.len()).then_some(ix + 1)
        };
        if let Some(target) = target {
            self.sections.swap(ix, target);
        }
    }

    /// Projects of a section in display order: pinned first, otherwise stable.
    pub fn sorted_projects(section: &SectionData) -> Vec<&ProjectData> {
        let mut projects: Vec<&ProjectData> = section.projects.iter().collect();
        projects.sort_by_key(|project| !project.pinned);
        projects
    }
}

pub fn expand_path(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        util::paths::home_dir().join(rest)
    } else if path == "~" {
        util::paths::home_dir().clone()
    } else {
        PathBuf::from(path)
    }
}

pub fn compact_path(path: &Path) -> String {
    let home = util::paths::home_dir();
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub dirty: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GitInfo {
    pub is_repo: bool,
    pub branch: Option<String>,
    pub dirty: bool,
    /// Linked worktrees (excluding the main one at the project path).
    pub worktrees: Vec<WorktreeInfo>,
}

/// Arguments for `git status` whose output [`parse_status`] reads.
pub const STATUS_ARGS: [&str; 4] = [
    "status",
    "--porcelain=v1",
    "--branch",
    "--ignore-submodules",
];

/// Parses `git status` run with [`STATUS_ARGS`] into `(branch, dirty)`.
pub fn parse_status(status: &str) -> (Option<String>, bool) {
    // `--branch` puts `## <branch>...` first; the rest are change lines.
    let mut lines = status.lines();
    let branch = lines.next().and_then(parse_branch_header);
    let dirty = lines.any(|line| !line.trim().is_empty());
    (branch, dirty)
}

pub fn parse_branch_header(line: &str) -> Option<String> {
    let rest = line.strip_prefix("## ")?;
    let rest = rest.strip_prefix("No commits yet on ").unwrap_or(rest);
    if rest.starts_with("HEAD (no branch)") {
        return Some("HEAD".to_string());
    }
    let name = rest.split("...").next().unwrap_or(rest);
    Some(name.split_whitespace().next().unwrap_or(name).to_string())
}

/// Parses `git worktree list --porcelain`, returning `(path, branch)` pairs.
pub fn parse_worktree_list(text: &str) -> Vec<(PathBuf, Option<String>)> {
    let mut result = Vec::new();
    for block in text.split("\n\n") {
        let mut path = None;
        let mut branch = None;
        let mut bare = false;
        for line in block.lines() {
            if let Some(rest) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(rest));
            } else if let Some(rest) = line.strip_prefix("branch ") {
                branch = Some(rest.strip_prefix("refs/heads/").unwrap_or(rest).to_string());
            } else if line == "detached" {
                branch = Some("HEAD".to_string());
            } else if line == "bare" {
                bare = true;
            }
        }
        if let (Some(path), false) = (path, bare) {
            result.push((path, branch));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_branch_headers() {
        assert_eq!(
            parse_branch_header("## main...origin/main [ahead 1]"),
            Some("main".into())
        );
        assert_eq!(
            parse_branch_header("## feature/x"),
            Some("feature/x".into())
        );
        assert_eq!(
            parse_branch_header("## No commits yet on main"),
            Some("main".into())
        );
        assert_eq!(
            parse_branch_header("## HEAD (no branch)"),
            Some("HEAD".into())
        );
    }

    #[test]
    fn parses_worktree_list() {
        let text = "worktree /repo\nHEAD abc\nbranch refs/heads/main\n\n\
                    worktree /repo-wt/feat\nHEAD def\nbranch refs/heads/feat\n\n\
                    worktree /repo-wt/det\nHEAD 123\ndetached\n";
        assert_eq!(
            parse_worktree_list(text),
            vec![
                (PathBuf::from("/repo"), Some("main".into())),
                (PathBuf::from("/repo-wt/feat"), Some("feat".into())),
                (PathBuf::from("/repo-wt/det"), Some("HEAD".into())),
            ]
        );
    }

    #[test]
    fn section_operations() {
        let mut data = PortalData::default();
        data.add_project(Path::new("/a"), None);
        data.add_project(Path::new("/b"), Some("Work"));
        data.add_project(Path::new("/a"), Some("Work")); // duplicate ignored
        assert_eq!(data.sections.len(), 2);
        assert_eq!(data.find_project(Path::new("/a")), Some((0, 0)));

        data.move_project(Path::new("/a"), "Work");
        assert_eq!(data.find_project(Path::new("/a")), Some((1, 1)));

        data.rename_section("Work", "Job");
        assert!(data.section_ix("Job").is_some());

        data.delete_section("Job");
        let unsorted = data.section_ix(UNSORTED_SECTION).unwrap();
        assert_eq!(data.sections[unsorted].projects.len(), 2);

        data.ensure_section("Z");
        data.move_section("Z", true);
        assert_eq!(data.sections[0].name, "Z");
    }

    #[test]
    fn find_project_by_path_or_name() {
        let mut data = PortalData::default();
        data.add_project(Path::new("/code/app"), None);
        data.add_project(Path::new("/other/app"), Some("Work"));
        data.add_project(Path::new("/code/lib"), Some("Work"));
        data.project_mut(Path::new("/code/lib")).unwrap().name = Some("Library".into());

        assert_eq!(data.find_project_by_path_or_name("/other/app").unwrap(), (1, 0));
        assert_eq!(data.find_project_by_path_or_name("Library").unwrap(), (1, 1));
        assert!(data.find_project_by_path_or_name("app").is_err());
        assert!(data.find_project_by_path_or_name("missing").is_err());
    }

    #[test]
    fn hide_and_unhide_worktree() {
        let mut project = ProjectData::new(Path::new("/code/app"));
        let worktree = Path::new("/code/app-wt/feature");
        project.set_worktree_hidden(worktree, true);
        project.set_worktree_hidden(worktree, true);
        assert_eq!(project.hidden_worktrees.len(), 1);
        assert!(project.is_worktree_hidden(worktree));
        project.set_worktree_hidden(worktree, false);
        assert!(!project.is_worktree_hidden(worktree));
        assert!(project.hidden_worktrees.is_empty());
    }

    #[test]
    fn pinned_first_and_json_roundtrip() {
        let mut data = PortalData::default();
        data.add_project(Path::new("/a"), None);
        data.add_project(Path::new("/b"), None);
        data.project_mut(Path::new("/b")).unwrap().pinned = true;
        let sorted = PortalData::sorted_projects(&data.sections[0]);
        assert_eq!(sorted[0].path, "/b");

        let json = serde_json::to_string(&data).unwrap();
        let back: PortalData = serde_json::from_str(&json).unwrap();
        assert_eq!(back, data);
        // Defaults keep the file small.
        assert!(!json.contains("hidden_worktrees"));
    }
}
