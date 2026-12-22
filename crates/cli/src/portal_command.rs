//! `xd portal get|set`: reads and edits the Portal's portal.json directly. The
//! running Portal watches that file, so edits show up without IPC, and the
//! commands work while Xed is closed. `xd portal refresh` is the exception: it
//! asks the running app to reload, for when the watcher misses a change.

use anyhow::{Context as _, Result};
use portal_data::{
    GitInfo, PALETTE, PortalData, ProjectData, STATUS_ARGS, SectionData, WorktreeInfo, expand_path,
    parse_status, parse_worktree_list,
};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(clap::Subcommand, Debug)]
pub enum PortalCommand {
    #[command(flatten)]
    File(PortalFileCommand),
    /// Reload the Portal in every open Xed window, including git worktrees and
    /// status. Edits normally show up by themselves; use this if one doesn't.
    /// Does nothing when Xed is not running.
    Refresh,
}

/// Commands that work on portal.json, whether or not Xed is running.
#[derive(clap::Subcommand, Debug)]
pub enum PortalFileCommand {
    /// List Portal resources as JSON. Without a resource, prints the whole
    /// tree: sections, their projects, and each project's worktrees.
    Get(GetArgs),
    /// Edit a Portal resource and print it as JSON.
    #[command(subcommand)]
    Set(SetCommand),
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq)]
pub enum Resource {
    Sections,
    Projects,
    Worktrees,
}

#[derive(clap::Args, Debug)]
pub struct GetArgs {
    /// What to list. Omit for the whole tree.
    #[arg(value_enum)]
    resource: Option<Resource>,
    /// Only this section (projects, worktrees, tree).
    #[arg(long, value_name = "NAME")]
    section: Option<String>,
    /// Only this project, by path or display name (worktrees, tree).
    #[arg(long, value_name = "PATH|NAME")]
    project: Option<String>,
    /// Only pinned projects (projects).
    #[arg(long, conflicts_with = "unpinned")]
    pinned: bool,
    /// Only projects that are not pinned (projects).
    #[arg(long)]
    unpinned: bool,
    /// Only worktrees hidden in the Portal (worktrees).
    #[arg(long, conflicts_with = "visible")]
    hidden: bool,
    /// Only worktrees shown in the Portal (worktrees).
    #[arg(long)]
    visible: bool,
    /// Print a human-readable table instead of JSON.
    #[arg(long)]
    table: bool,
}

#[derive(clap::Subcommand, Debug)]
pub enum SetCommand {
    /// Create, rename, collapse, reorder or delete a section.
    Section(SetSectionArgs),
    /// Add, remove, move, rename, pin or color a project.
    Project(SetProjectArgs),
    /// Hide or show a linked worktree under its project.
    Worktree(SetWorktreeArgs),
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq)]
pub enum Direction {
    Up,
    Down,
}

#[derive(clap::Args, Debug)]
pub struct SetSectionArgs {
    /// Section name.
    name: String,
    /// Create the section if it doesn't exist.
    #[arg(long)]
    create: bool,
    /// Rename the section. Renaming onto an existing section merges the two.
    #[arg(long, value_name = "NEW_NAME")]
    rename: Option<String>,
    /// Collapse or expand the section.
    #[arg(long, value_name = "BOOL")]
    collapsed: Option<bool>,
    /// Move the section one place up or down.
    #[arg(long = "move", value_name = "DIRECTION", value_enum)]
    move_direction: Option<Direction>,
    /// Delete the section; its projects move to "Unsorted".
    #[arg(long, conflicts_with_all = ["create", "rename", "collapsed", "move_direction"])]
    delete: bool,
}

#[derive(clap::Args, Debug)]
pub struct SetProjectArgs {
    /// Project path, or display name for an existing project.
    path_or_name: String,
    /// Add the folder as a project (into --section, default "Unsorted").
    #[arg(long, conflicts_with = "remove")]
    add: bool,
    /// Remove the project from the Portal. The folder is not touched.
    #[arg(long, conflicts_with_all = ["section", "name", "clear_name", "pinned", "color", "expanded", "show_hidden"])]
    remove: bool,
    /// Move the project to this section, creating it if needed.
    #[arg(long, value_name = "NAME")]
    section: Option<String>,
    /// Display name.
    #[arg(long, conflicts_with = "clear_name")]
    name: Option<String>,
    /// Go back to showing the folder name.
    #[arg(long)]
    clear_name: bool,
    /// Pin the project to the top of its section.
    #[arg(long, value_name = "BOOL")]
    pinned: Option<bool>,
    /// Color stripe: red, orange, yellow, green, teal, blue, purple, pink, or none.
    #[arg(long)]
    color: Option<String>,
    /// Expand or collapse the project's worktree list.
    #[arg(long, value_name = "BOOL")]
    expanded: Option<bool>,
    /// Temporarily show the project's hidden worktrees.
    #[arg(long, value_name = "BOOL")]
    show_hidden: Option<bool>,
}

#[derive(clap::Args, Debug)]
pub struct SetWorktreeArgs {
    /// Path of a linked worktree of a Portal project.
    path: PathBuf,
    /// Hide (true) or show (false) the worktree in the Portal.
    #[arg(long, value_name = "BOOL", required = true)]
    hidden: Option<bool>,
}

#[derive(Serialize, Debug, PartialEq)]
struct SectionSummary {
    name: String,
    collapsed: bool,
    project_count: usize,
}

#[derive(Serialize, Debug, PartialEq)]
struct SectionTree {
    name: String,
    collapsed: bool,
    projects: Vec<ProjectView>,
}

#[derive(Serialize, Debug, PartialEq)]
struct ProjectView {
    name: String,
    path: PathBuf,
    section: String,
    pinned: bool,
    color: Option<String>,
    expanded: bool,
    show_hidden: bool,
    is_repo: bool,
    branch: Option<String>,
    dirty: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    worktrees: Option<Vec<WorktreeView>>,
}

#[derive(Serialize, Debug, PartialEq)]
struct WorktreeView {
    path: PathBuf,
    branch: Option<String>,
    dirty: bool,
    hidden: bool,
    project: PathBuf,
    section: String,
}

/// Runs a portal command against `portal_file`, returning what to print.
pub fn run(command: PortalFileCommand, portal_file: &Path) -> Result<String> {
    let mut data = load(portal_file)?;
    match command {
        PortalFileCommand::Get(args) => get(&data, &args),
        PortalFileCommand::Set(command) => {
            let output = set(&mut data, command)?;
            data.save_to(portal_file)
                .with_context(|| format!("saving {}", portal_file.display()))?;
            Ok(output)
        }
    }
}

/// Unlike the app, refuses to continue on a malformed file, so a `set` never
/// replaces the user's file with an empty Portal.
fn load(portal_file: &Path) -> Result<PortalData> {
    match std::fs::read_to_string(portal_file) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("parsing {}", portal_file.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(PortalData::default()),
        Err(error) => Err(error).with_context(|| format!("reading {}", portal_file.display())),
    }
}

fn get(data: &PortalData, args: &GetArgs) -> Result<String> {
    let resource = args.resource;
    let check_filter = |used: bool, flag: &str, applies_to: &[Option<Resource>]| {
        anyhow::ensure!(
            !used || applies_to.contains(&resource),
            "{flag} does not apply to {}",
            resource_name(resource)
        );
        Ok(())
    };
    check_filter(
        args.section.is_some(),
        "--section",
        &[None, Some(Resource::Projects), Some(Resource::Worktrees)],
    )?;
    check_filter(
        args.project.is_some(),
        "--project",
        &[None, Some(Resource::Worktrees)],
    )?;
    check_filter(
        args.pinned || args.unpinned,
        "--pinned/--unpinned",
        &[Some(Resource::Projects)],
    )?;
    check_filter(
        args.hidden || args.visible,
        "--hidden/--visible",
        &[Some(Resource::Worktrees)],
    )?;
    if let Some(section) = &args.section {
        anyhow::ensure!(
            data.section_ix(section).is_some(),
            "no Portal section named {section}"
        );
    }
    let project_filter = args
        .project
        .as_deref()
        .map(|project| -> Result<PathBuf> {
            let (section_ix, project_ix) = data.find_project_by_path_or_name(project)?;
            Ok(data.sections[section_ix].projects[project_ix].abs_path())
        })
        .transpose()?;

    let sections = data.sections.iter().filter(|section| {
        args.section
            .as_ref()
            .is_none_or(|name| *name == section.name)
    });
    let projects: Vec<(&SectionData, &ProjectData)> = sections
        .clone()
        .flat_map(|section| {
            PortalData::sorted_projects(section)
                .into_iter()
                .map(move |project| (section, project))
        })
        .filter(|(_, project)| {
            project_filter
                .as_ref()
                .is_none_or(|path| project.abs_path() == *path)
        })
        .filter(|(_, project)| {
            (!args.pinned || project.pinned) && (!args.unpinned || !project.pinned)
        })
        .collect();

    match resource {
        Some(Resource::Sections) => {
            let summaries: Vec<SectionSummary> = sections.map(section_summary).collect();
            if args.table {
                Ok(table(
                    &["SECTION", "PROJECTS", "COLLAPSED"],
                    summaries.iter().map(|section| {
                        vec![
                            section.name.clone(),
                            section.project_count.to_string(),
                            section.collapsed.to_string(),
                        ]
                    }),
                ))
            } else {
                to_json(&summaries)
            }
        }
        Some(Resource::Projects) => {
            let git = query_all(&projects, false);
            let views: Vec<ProjectView> = projects
                .iter()
                .zip(git)
                .map(|((section, project), git)| project_view(section, project, &git, false))
                .collect();
            if args.table {
                Ok(project_table(&views))
            } else {
                to_json(&views)
            }
        }
        Some(Resource::Worktrees) => {
            let git = query_all(&projects, true);
            let worktrees: Vec<WorktreeView> = projects
                .iter()
                .zip(git)
                .flat_map(|((section, project), git)| worktree_views(section, project, &git))
                .filter(|worktree| {
                    (!args.hidden || worktree.hidden) && (!args.visible || !worktree.hidden)
                })
                .collect();
            if args.table {
                Ok(table(
                    &[
                        "WORKTREE", "BRANCH", "DIRTY", "HIDDEN", "PROJECT", "SECTION",
                    ],
                    worktrees.iter().map(|worktree| {
                        vec![
                            worktree.path.display().to_string(),
                            worktree.branch.clone().unwrap_or_default(),
                            worktree.dirty.to_string(),
                            worktree.hidden.to_string(),
                            worktree.project.display().to_string(),
                            worktree.section.clone(),
                        ]
                    }),
                ))
            } else {
                to_json(&worktrees)
            }
        }
        None => {
            let git = query_all(&projects, true);
            let mut trees: Vec<SectionTree> = sections
                .filter(|section| {
                    project_filter.is_none()
                        || projects.iter().any(|(owner, _)| owner.name == section.name)
                })
                .map(|section| SectionTree {
                    name: section.name.clone(),
                    collapsed: section.collapsed,
                    projects: Vec::new(),
                })
                .collect();
            for ((section, project), git) in projects.iter().zip(git) {
                if let Some(tree) = trees.iter_mut().find(|tree| tree.name == section.name) {
                    tree.projects
                        .push(project_view(section, project, &git, true));
                }
            }
            if args.table {
                Ok(tree_table(&trees))
            } else {
                to_json(&trees)
            }
        }
    }
}

fn set(data: &mut PortalData, command: SetCommand) -> Result<String> {
    match command {
        SetCommand::Section(args) => set_section(data, args),
        SetCommand::Project(args) => set_project(data, args),
        SetCommand::Worktree(args) => set_worktree(data, args),
    }
}

fn set_section(data: &mut PortalData, args: SetSectionArgs) -> Result<String> {
    anyhow::ensure!(
        args.create
            || args.delete
            || args.rename.is_some()
            || args.collapsed.is_some()
            || args.move_direction.is_some(),
        "nothing to change; pass --create, --rename, --collapsed, --move or --delete"
    );
    if args.create {
        data.ensure_section(&args.name);
    }
    anyhow::ensure!(
        data.section_ix(&args.name).is_some(),
        "no Portal section named {}; pass --create to add it",
        args.name
    );
    if args.delete {
        data.delete_section(&args.name);
        return to_json(
            &data
                .sections
                .iter()
                .map(section_summary)
                .collect::<Vec<_>>(),
        );
    }

    let mut name = args.name;
    if let Some(new_name) = args.rename {
        let new_name = new_name.trim().to_string();
        anyhow::ensure!(!new_name.is_empty(), "section names can't be empty");
        data.rename_section(&name, &new_name);
        name = new_name;
    }
    if let Some(collapsed) = args.collapsed
        && let Some(ix) = data.section_ix(&name)
    {
        data.sections[ix].collapsed = collapsed;
    }
    if let Some(direction) = args.move_direction {
        data.move_section(&name, direction == Direction::Up);
    }
    let section = data
        .section_ix(&name)
        .and_then(|ix| data.sections.get(ix))
        .context("section disappeared while editing")?;
    to_json(&section_summary(section))
}

fn set_project(data: &mut PortalData, args: SetProjectArgs) -> Result<String> {
    let changes_fields = args.section.is_some()
        || args.name.is_some()
        || args.clear_name
        || args.pinned.is_some()
        || args.color.is_some()
        || args.expanded.is_some()
        || args.show_hidden.is_some();
    anyhow::ensure!(
        args.add || args.remove || changes_fields,
        "nothing to change; pass --add, --remove, --section, --name, --clear-name, --pinned, --color, --expanded or --show-hidden"
    );
    if let Some(color) = &args.color {
        anyhow::ensure!(
            color == "none" || PALETTE.iter().any(|(name, _)| name == color),
            "unknown color {color}; use one of {}, or none",
            PALETTE
                .iter()
                .map(|(name, _)| *name)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    let path = if args.add {
        let path = expand_path(&args.path_or_name);
        let path = path
            .canonicalize()
            .with_context(|| format!("folder does not exist: {}", path.display()))?;
        anyhow::ensure!(path.is_dir(), "not a folder: {}", path.display());
        data.add_project(&path, args.section.as_deref());
        path
    } else {
        let (section_ix, project_ix) = data.find_project_by_path_or_name(&args.path_or_name)?;
        data.sections[section_ix].projects[project_ix].abs_path()
    };

    if args.remove {
        let (section_ix, _) = data
            .find_project(&path)
            .context("project disappeared while editing")?;
        let section_name = data.sections[section_ix].name.clone();
        let removed = data
            .remove_project(&path)
            .context("project disappeared while editing")?;
        let git = query_git_blocking(&removed.abs_path(), false);
        return to_json(&project_view_in(&section_name, &removed, &git));
    }

    if let Some(section) = &args.section {
        data.move_project(&path, section.trim());
    }
    let project = data
        .project_mut(&path)
        .context("project disappeared while editing")?;
    if let Some(name) = &args.name {
        project.name = Some(name.clone());
    }
    if args.clear_name {
        project.name = None;
    }
    if let Some(pinned) = args.pinned {
        project.pinned = pinned;
    }
    if let Some(color) = &args.color {
        project.color = (color != "none").then(|| color.clone());
    }
    if let Some(expanded) = args.expanded {
        project.expanded = expanded;
    }
    if let Some(show_hidden) = args.show_hidden {
        project.show_hidden = show_hidden;
    }

    let (section_ix, project_ix) = data
        .find_project(&path)
        .context("project disappeared while editing")?;
    let section = &data.sections[section_ix];
    let project = &section.projects[project_ix];
    let git = query_git_blocking(&project.abs_path(), false);
    to_json(&project_view(section, project, &git, false))
}

fn set_worktree(data: &mut PortalData, args: SetWorktreeArgs) -> Result<String> {
    let hidden = args.hidden.context("--hidden is required")?;
    let path = args
        .path
        .canonicalize()
        .with_context(|| format!("worktree does not exist: {}", args.path.display()))?;

    let projects: Vec<(&SectionData, &ProjectData)> = data
        .sections
        .iter()
        .flat_map(|section| {
            section
                .projects
                .iter()
                .map(move |project| (section, project))
        })
        .collect();
    let git = query_all(&projects, false);
    let owner = projects
        .iter()
        .zip(&git)
        .find(|(_, git)| {
            git.worktrees
                .iter()
                .any(|worktree| same_path(&worktree.path, &path))
        })
        .map(|((_, project), git)| (project.abs_path(), git.clone()));
    let Some((project_path, git)) = owner else {
        anyhow::bail!(
            "{} is not a linked worktree of any Portal project",
            path.display()
        );
    };
    // Store the path exactly as git lists it, which is what the Portal compares.
    let listed_path = git
        .worktrees
        .iter()
        .find(|worktree| same_path(&worktree.path, &path))
        .map(|worktree| worktree.path.clone())
        .unwrap_or(path);

    let project = data
        .project_mut(&project_path)
        .context("project disappeared while editing")?;
    project.set_worktree_hidden(&listed_path, hidden);
    let (section_ix, project_ix) = data
        .find_project(&project_path)
        .context("project disappeared while editing")?;
    let section = &data.sections[section_ix];
    let views = worktree_views(section, &section.projects[project_ix], &git);
    let view = views
        .into_iter()
        .find(|worktree| worktree.path == listed_path)
        .context("worktree disappeared while editing")?;
    to_json(&view)
}

fn section_summary(section: &SectionData) -> SectionSummary {
    SectionSummary {
        name: section.name.clone(),
        collapsed: section.collapsed,
        project_count: section.projects.len(),
    }
}

fn project_view(
    section: &SectionData,
    project: &ProjectData,
    git: &GitInfo,
    with_worktrees: bool,
) -> ProjectView {
    let mut view = project_view_in(&section.name, project, git);
    if with_worktrees {
        view.worktrees = Some(worktree_views(section, project, git));
    }
    view
}

fn project_view_in(section_name: &str, project: &ProjectData, git: &GitInfo) -> ProjectView {
    ProjectView {
        name: project.display_name(),
        path: project.abs_path(),
        section: section_name.to_string(),
        pinned: project.pinned,
        color: project.color.clone(),
        expanded: project.expanded,
        show_hidden: project.show_hidden,
        is_repo: git.is_repo,
        branch: git.branch.clone(),
        dirty: git.dirty,
        worktrees: None,
    }
}

fn worktree_views(
    section: &SectionData,
    project: &ProjectData,
    git: &GitInfo,
) -> Vec<WorktreeView> {
    git.worktrees
        .iter()
        .map(|worktree| WorktreeView {
            path: worktree.path.clone(),
            branch: worktree.branch.clone(),
            dirty: worktree.dirty,
            hidden: project.is_worktree_hidden(&worktree.path),
            project: project.abs_path(),
            section: section.name.clone(),
        })
        .collect()
}

fn same_path(left: &Path, right: &Path) -> bool {
    left == right || left.canonicalize().ok().as_deref() == Some(right)
}

/// Queries git for every project concurrently; a Portal can list many repos.
fn query_all(projects: &[(&SectionData, &ProjectData)], worktree_status: bool) -> Vec<GitInfo> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = projects
            .iter()
            .map(|(_, project)| {
                let path = project.abs_path();
                scope.spawn(move || query_git_blocking(&path, worktree_status))
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap_or_default())
            .collect()
    })
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Blocking counterpart of the Portal's async `query_git`, sharing its parsers.
fn query_git_blocking(dir: &Path, worktree_status: bool) -> GitInfo {
    let Some(status) = git(dir, &STATUS_ARGS) else {
        return GitInfo::default();
    };
    let (branch, dirty) = parse_status(&status);
    let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let listed = git(dir, &["worktree", "list", "--porcelain"])
        .map(|text| parse_worktree_list(&text))
        .unwrap_or_default();
    let worktrees = listed
        .into_iter()
        .filter(|(path, _)| path.canonicalize().unwrap_or_else(|_| path.clone()) != canonical)
        .map(|(path, branch)| {
            let dirty = worktree_status
                && path.exists()
                && git(&path, &STATUS_ARGS).is_some_and(|status| parse_status(&status).1);
            WorktreeInfo {
                path,
                branch,
                dirty,
            }
        })
        .collect();
    GitInfo {
        is_repo: true,
        branch,
        dirty,
        worktrees,
    }
}

fn resource_name(resource: Option<Resource>) -> &'static str {
    match resource {
        None => "the whole tree",
        Some(Resource::Sections) => "sections",
        Some(Resource::Projects) => "projects",
        Some(Resource::Worktrees) => "worktrees",
    }
}

fn to_json(value: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string_pretty(value)?)
}

fn table(headers: &[&str], rows: impl IntoIterator<Item = Vec<String>>) -> String {
    let rows: Vec<Vec<String>> =
        std::iter::once(headers.iter().map(|header| header.to_string()).collect())
            .chain(rows)
            .collect();
    let mut widths = vec![0; headers.len()];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    rows.iter()
        .map(|row| {
            row.iter()
                .zip(&widths)
                .map(|(cell, width)| format!("{cell:<width$}"))
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn project_table(projects: &[ProjectView]) -> String {
    table(
        &[
            "PROJECT", "PATH", "SECTION", "BRANCH", "DIRTY", "PINNED", "COLOR",
        ],
        projects.iter().map(|project| {
            vec![
                project.name.clone(),
                project.path.display().to_string(),
                project.section.clone(),
                project.branch.clone().unwrap_or_default(),
                project.dirty.to_string(),
                project.pinned.to_string(),
                project.color.clone().unwrap_or_default(),
            ]
        }),
    )
}

fn tree_table(trees: &[SectionTree]) -> String {
    let mut lines = Vec::new();
    for tree in trees {
        let collapsed = if tree.collapsed { " (collapsed)" } else { "" };
        lines.push(format!("{}{collapsed}", tree.name));
        for project in &tree.projects {
            let mut details = vec![project.path.display().to_string()];
            if let Some(branch) = &project.branch {
                details.push(branch.clone());
            }
            if project.dirty {
                details.push("dirty".to_string());
            }
            if project.pinned {
                details.push("pinned".to_string());
            }
            lines.push(format!("  {}  [{}]", project.name, details.join(", ")));
            for worktree in project.worktrees.iter().flatten() {
                let mut details = vec![worktree.branch.clone().unwrap_or_default()];
                if worktree.dirty {
                    details.push("dirty".to_string());
                }
                if worktree.hidden {
                    details.push("hidden".to_string());
                }
                lines.push(format!(
                    "    {}  [{}]",
                    worktree.path.display(),
                    details.join(", ")
                ));
            }
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(clap::Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: PortalFileCommand,
    }

    fn run_args(args: &[&str], portal_file: &Path) -> Result<String> {
        let mut full = vec!["portal"];
        full.extend_from_slice(args);
        let command = TestCli::try_parse_from(full)?.command;
        run(command, portal_file)
    }

    fn json(output: &str) -> serde_json::Value {
        serde_json::from_str(output).unwrap()
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    /// A repo `app` with linked worktrees `app-wt-one` and `app-wt-two`.
    fn repo_with_worktrees(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let repo = root.join("app");
        std::fs::create_dir_all(&repo).unwrap();
        git_ok(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("file.txt"), "hello\n").unwrap();
        git_ok(&repo, &["add", "."]);
        git_ok(&repo, &["commit", "-q", "-m", "init"]);
        let one = root.join("app-wt-one");
        let two = root.join("app-wt-two");
        git_ok(
            &repo,
            &["worktree", "add", "-q", "-b", "one", one.to_str().unwrap()],
        );
        git_ok(
            &repo,
            &["worktree", "add", "-q", "-b", "two", two.to_str().unwrap()],
        );
        std::fs::write(two.join("file.txt"), "changed\n").unwrap();
        (
            repo.canonicalize().unwrap(),
            one.canonicalize().unwrap(),
            two.canonicalize().unwrap(),
        )
    }

    #[test]
    fn sections_and_projects() {
        let root = tempfile::tempdir().unwrap();
        let portal_file = root.path().join("portal.json");
        let (repo, _, _) = repo_with_worktrees(root.path());
        let other = root.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let other = other.canonicalize().unwrap();
        let repo_arg = repo.to_str().unwrap();
        let other_arg = other.to_str().unwrap();

        let added = json(
            &run_args(
                &["set", "project", repo_arg, "--add", "--section", "Work"],
                &portal_file,
            )
            .unwrap(),
        );
        assert_eq!(added["section"], "Work");
        assert_eq!(added["branch"], "main");
        run_args(&["set", "project", other_arg, "--add"], &portal_file).unwrap();

        let sections = json(&run_args(&["get", "sections"], &portal_file).unwrap());
        assert_eq!(sections.as_array().unwrap().len(), 2);

        let edited = json(
            &run_args(
                &[
                    "set", "project", "app", "--pinned", "true", "--color", "blue", "--name", "App",
                ],
                &portal_file,
            )
            .unwrap(),
        );
        assert_eq!(edited["name"], "App");
        assert_eq!(edited["pinned"], true);
        assert_eq!(edited["color"], "blue");
        assert!(run_args(&["set", "project", "App", "--color", "beige"], &portal_file).is_err());
        assert!(
            run_args(
                &["set", "project", "missing", "--pinned", "true"],
                &portal_file
            )
            .is_err()
        );
        assert!(run_args(&["set", "project", "App"], &portal_file).is_err());

        let pinned = json(&run_args(&["get", "projects", "--pinned"], &portal_file).unwrap());
        assert_eq!(pinned.as_array().unwrap().len(), 1);
        let in_unsorted =
            json(&run_args(&["get", "projects", "--section", "Unsorted"], &portal_file).unwrap());
        assert_eq!(in_unsorted[0]["path"], other_arg);
        assert!(run_args(&["get", "sections", "--pinned"], &portal_file).is_err());
        assert!(run_args(&["get", "projects", "--section", "Nope"], &portal_file).is_err());

        run_args(
            &[
                "set",
                "section",
                "Work",
                "--rename",
                "Job",
                "--collapsed",
                "true",
            ],
            &portal_file,
        )
        .unwrap();
        let sections = json(&run_args(&["get", "sections"], &portal_file).unwrap());
        assert!(
            sections
                .as_array()
                .unwrap()
                .iter()
                .any(|section| section["name"] == "Job" && section["collapsed"] == true)
        );
        assert!(
            run_args(
                &["set", "section", "Missing", "--collapsed", "true"],
                &portal_file
            )
            .is_err()
        );
        run_args(&["set", "section", "Empty", "--create"], &portal_file).unwrap();
        run_args(&["set", "section", "Job", "--delete"], &portal_file).unwrap();
        let projects =
            json(&run_args(&["get", "projects", "--section", "Unsorted"], &portal_file).unwrap());
        assert_eq!(projects.as_array().unwrap().len(), 2);

        let removed =
            json(&run_args(&["set", "project", other_arg, "--remove"], &portal_file).unwrap());
        assert_eq!(removed["path"], other_arg);
        assert!(other.exists());
        let projects = json(&run_args(&["get", "projects"], &portal_file).unwrap());
        assert_eq!(projects.as_array().unwrap().len(), 1);
    }

    #[test]
    fn worktrees_hide_and_filter() {
        let root = tempfile::tempdir().unwrap();
        let portal_file = root.path().join("portal.json");
        let (repo, one, _two) = repo_with_worktrees(root.path());
        run_args(
            &["set", "project", repo.to_str().unwrap(), "--add"],
            &portal_file,
        )
        .unwrap();

        let worktrees = json(&run_args(&["get", "worktrees"], &portal_file).unwrap());
        let worktrees = worktrees.as_array().unwrap();
        assert_eq!(worktrees.len(), 2);
        let dirty: Vec<bool> = worktrees
            .iter()
            .map(|worktree| worktree["dirty"].as_bool().unwrap())
            .collect();
        assert_eq!(dirty, vec![false, true]);

        let hidden = json(
            &run_args(
                &["set", "worktree", one.to_str().unwrap(), "--hidden", "true"],
                &portal_file,
            )
            .unwrap(),
        );
        assert_eq!(hidden["hidden"], true);
        assert_eq!(hidden["branch"], "one");

        let only_hidden = json(&run_args(&["get", "worktrees", "--hidden"], &portal_file).unwrap());
        assert_eq!(only_hidden.as_array().unwrap().len(), 1);
        let only_visible = json(
            &run_args(
                &["get", "worktrees", "--visible", "--project", "app"],
                &portal_file,
            )
            .unwrap(),
        );
        assert_eq!(only_visible[0]["branch"], "two");

        run_args(
            &[
                "set",
                "worktree",
                one.to_str().unwrap(),
                "--hidden",
                "false",
            ],
            &portal_file,
        )
        .unwrap();
        let only_hidden = json(&run_args(&["get", "worktrees", "--hidden"], &portal_file).unwrap());
        assert!(only_hidden.as_array().unwrap().is_empty());

        assert!(
            run_args(
                &[
                    "set",
                    "worktree",
                    repo.to_str().unwrap(),
                    "--hidden",
                    "true"
                ],
                &portal_file
            )
            .is_err()
        );

        let tree = json(&run_args(&["get"], &portal_file).unwrap());
        assert_eq!(
            tree[0]["projects"][0]["worktrees"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let table = run_args(&["get", "--table"], &portal_file).unwrap();
        assert!(table.contains("app-wt-two"), "{table}");
    }

    #[test]
    fn malformed_file_is_not_overwritten() {
        let root = tempfile::tempdir().unwrap();
        let portal_file = root.path().join("portal.json");
        std::fs::write(&portal_file, "{ not json").unwrap();
        assert!(run_args(&["set", "section", "New", "--create"], &portal_file).is_err());
        assert_eq!(std::fs::read_to_string(&portal_file).unwrap(), "{ not json");
    }
}
