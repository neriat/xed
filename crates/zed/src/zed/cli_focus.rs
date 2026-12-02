use anyhow::{Context as _, Result};
use editor::{Editor, MultiBufferSnapshot, ToPoint as _};
use git_ui::project_diff::ProjectDiff;
use gpui::{App, AsyncApp, Entity, WindowHandle};
use language::Point;
use project::{ProjectHost, ProjectPath};
use recent_projects::navigate_to_positions;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use util::paths::PathWithPosition;
use workspace::{
    AppState, MultiWorkspace, OpenMode, OpenOptions, OpenVisible, PathList, Workspace,
    WorkspaceMatching, find_existing_workspace,
};

const SELECTED_TEXT_LIMIT: usize = 4096;

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct FocusState {
    pub workspace_roots: Vec<PathBuf>,
    pub repository: Option<RepositoryState>,
    pub view: FocusView,
    pub path: Option<PathBuf>,
    pub selection: Option<SelectionState>,
    pub selected_text: Option<String>,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FocusView {
    File,
    GitDiff,
    Other,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct RepositoryState {
    pub path: PathBuf,
    pub branch: Option<String>,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct SelectionState {
    pub start: Position,
    pub end: Position,
}

/// 1-based, matching the `path:line:column` syntax the CLI accepts.
#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct Position {
    pub line: u32,
    pub column: u32,
}

impl Position {
    fn from_point(point: Point) -> Self {
        Self {
            line: point.row + 1,
            column: point.column + 1,
        }
    }
}

/// Points Xed at `target`. Returns a warning to show the CLI user when the
/// request could only be partially honored.
pub(crate) async fn focus(
    target: PathWithPosition,
    root: Option<PathBuf>,
    diff: bool,
    activate: bool,
    app_state: Arc<AppState>,
    cx: &mut AsyncApp,
) -> Result<Option<String>> {
    let target_is_dir = app_state.fs.is_dir(&target.path).await;
    let (window, workspace) =
        resolve_workspace(&target.path, target_is_dir, root, &app_state, cx).await?;

    let mut warning = None;
    if !target_is_dir {
        let diff_project_path = if diff {
            match changed_project_path(&workspace, &target.path, cx).await {
                Ok(project_path) => Some(project_path),
                Err(reason) => {
                    warning = Some(format!("{reason}; opened the file instead"));
                    None
                }
            }
        } else {
            None
        };

        if let Some(project_path) = diff_project_path {
            let point = Point::new(
                target.row.unwrap_or(1).saturating_sub(1),
                target.column.unwrap_or(1).saturating_sub(1),
            );
            window.update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    ProjectDiff::deploy_at_project_point(workspace, project_path, point, window, cx)
                })
            })?;
        } else {
            let open_item = window.update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.open_abs_path(
                        target.path.clone(),
                        OpenOptions {
                            visible: Some(OpenVisible::None),
                            focus: Some(true),
                            ..OpenOptions::default()
                        },
                        window,
                        cx,
                    )
                })
            })?;
            let item = open_item.await?;
            navigate_to_positions(&window, [Some(item)], &[target], cx);
        }
    }

    if activate {
        window.update(cx, |_, window, _| window.activate_window())?;
        cx.update(|cx| cx.activate(true));
    }
    Ok(warning)
}

/// Finds the workspace that should show `path`, activating it in its window,
/// and creates one when no open workspace contains the path.
async fn resolve_workspace(
    path: &Path,
    path_is_dir: bool,
    root: Option<PathBuf>,
    app_state: &Arc<AppState>,
    cx: &mut AsyncApp,
) -> Result<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
    if root.is_none() {
        let matching_options = OpenOptions {
            workspace_matching: WorkspaceMatching::MatchExact,
            ..OpenOptions::default()
        };
        if let Some(existing) =
            find_existing_workspace(&[path], &matching_options, &ProjectHost::Local, cx)
        {
            existing.window.update(cx, |multi_workspace, window, cx| {
                multi_workspace.activate(existing.workspace.clone(), None, window, cx)
            })?;
            return Ok((existing.window, existing.workspace));
        }
    }

    let root = match root {
        Some(root) => root,
        None => inferred_root(path, path_is_dir, app_state).await,
    };

    if let Some(window) = cx.update(front_window) {
        let workspace = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.find_or_create_local_workspace(
                    PathList::new(&[root.as_path()]),
                    None,
                    None,
                    OpenMode::Activate,
                    None,
                    window,
                    cx,
                )
            })?
            .await?;
        return Ok((window, workspace));
    }

    let opened = cx
        .update(|cx| {
            workspace::open_paths(
                &[root],
                app_state.clone(),
                OpenOptions {
                    workspace_matching: WorkspaceMatching::None,
                    ..OpenOptions::default()
                },
                cx,
            )
        })
        .await?;
    Ok((opened.window, opened.workspace))
}

/// The nearest enclosing git checkout (a linked worktree's `.git` is a file,
/// so any `.git` entry counts), or else the path's own directory.
async fn inferred_root(path: &Path, path_is_dir: bool, app_state: &Arc<AppState>) -> PathBuf {
    let start = if path_is_dir {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    for ancestor in start.ancestors() {
        if let Ok(Some(_)) = app_state.fs.metadata(&ancestor.join(".git")).await {
            return ancestor.to_path_buf();
        }
    }
    start.to_path_buf()
}

/// The `MultiWorkspace` window nearest the front. The platform's active window
/// is not used because Xed is usually in the background while an agent runs.
fn front_window(cx: &mut App) -> Option<WindowHandle<MultiWorkspace>> {
    let windows = cx.window_stack().unwrap_or_else(|| cx.windows());
    windows
        .into_iter()
        .find_map(|window| window.downcast::<MultiWorkspace>())
}

/// Resolves `path` to a project path that has uncommitted changes, or
/// explains why it can't be shown in the diff.
async fn changed_project_path(
    workspace: &Entity<Workspace>,
    path: &Path,
    cx: &mut AsyncApp,
) -> Result<ProjectPath, String> {
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
    project
        .read_with(cx, |project, cx| project.wait_for_initial_scan(cx))
        .await;

    let not_in_repository = || format!("{} is not in a git repository", path.display());
    let (project_path, repository) = project.read_with(cx, |project, cx| {
        let project_path = project.find_project_path(path, cx).ok_or_else(not_in_repository)?;
        let (repository, _) = project
            .git_store()
            .read(cx)
            .repository_and_path_for_project_path(&project_path, cx)
            .ok_or_else(not_in_repository)?;
        Ok::<_, String>((project_path, repository))
    })?;

    // Wait for the repository's queued jobs (including the initial status
    // scan of a just-opened workspace) before reading its status.
    repository
        .update(cx, |repository, _| repository.barrier())
        .await
        .ok();

    let git_store = project.read_with(cx, |project, _| project.git_store().clone());
    git_store.update(cx, |git_store, cx| {
        git_store.set_active_repo_for_path(&project_path, cx)
    });
    let has_changes = git_store.read_with(cx, |git_store, cx| {
        let Some((repository, repo_path)) =
            git_store.repository_and_path_for_project_path(&project_path, cx)
        else {
            return false;
        };
        repository.read(cx).status_for_path(&repo_path).is_some()
    });
    if has_changes {
        Ok(project_path)
    } else {
        Err(format!("no uncommitted changes in {}", path.display()))
    }
}

/// Describes what the front-most Xed window is showing.
pub(crate) fn query(cx: &mut App) -> Result<FocusState> {
    let window = front_window(cx).context("no Xed window is open")?;
    let workspace = window
        .read(cx)
        .context("reading the Xed window")?
        .workspace()
        .clone();
    let workspace = workspace.read(cx);
    let project = workspace.project().read(cx);

    let workspace_roots = workspace
        .root_paths(cx)
        .into_iter()
        .map(|path| path.to_path_buf())
        .collect();
    let repository = project.active_repository(cx).map(|repository| {
        let repository = repository.read(cx);
        RepositoryState {
            path: repository.work_directory_abs_path.to_path_buf(),
            branch: repository
                .branch
                .as_ref()
                .map(|branch| branch.name().to_string()),
        }
    });

    let active_item = workspace.active_item(cx);
    let (view, editor) = match &active_item {
        Some(item) => {
            if let Some(project_diff) = item.downcast::<ProjectDiff>() {
                let editor = project_diff
                    .read(cx)
                    .editor(cx)
                    .read(cx)
                    .rhs_editor()
                    .clone();
                (FocusView::GitDiff, Some(editor))
            } else if let Some(editor) = item.act_as::<Editor>(cx) {
                (FocusView::File, Some(editor))
            } else {
                (FocusView::Other, None)
            }
        }
        None => (FocusView::Other, None),
    };

    let mut state = FocusState {
        workspace_roots,
        repository,
        view,
        path: None,
        selection: None,
        selected_text: None,
    };
    if let Some(editor) = editor {
        describe_selection(&editor, &mut state, cx);
    }
    Ok(state)
}

fn describe_selection(editor: &Entity<Editor>, state: &mut FocusState, cx: &App) {
    let editor = editor.read(cx);
    let snapshot: MultiBufferSnapshot = editor.buffer().read(cx).snapshot(cx);
    let selection = editor.selections.newest_anchor();
    let start = selection.start.to_point(&snapshot);
    let end = selection.end.to_point(&snapshot);

    let Some((start_buffer, buffer_start)) = snapshot.point_to_buffer_point(start) else {
        return;
    };
    state.path = start_buffer
        .file()
        .and_then(|file| file.as_local())
        .map(|file| file.abs_path(cx));
    let buffer_end = snapshot
        .point_to_buffer_point(end)
        .filter(|(end_buffer, _)| end_buffer.remote_id() == start_buffer.remote_id())
        .map_or(buffer_start, |(_, point)| point);
    state.selection = Some(SelectionState {
        start: Position::from_point(buffer_start),
        end: Position::from_point(buffer_end),
    });

    if start != end {
        let mut text = String::new();
        for chunk in snapshot.text_for_range(start..end) {
            text.push_str(chunk);
            if text.len() > SELECTED_TEXT_LIMIT {
                break;
            }
        }
        if text.len() > SELECTED_TEXT_LIMIT {
            let mut boundary = SELECTED_TEXT_LIMIT;
            while !text.is_char_boundary(boundary) {
                boundary -= 1;
            }
            text.truncate(boundary);
        }
        state.selected_text = Some(text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zed::tests::init_test;
    use gpui::TestAppContext;
    use serde_json::json;
    use util::path;

    async fn focus_path(
        target: &str,
        diff: bool,
        app_state: &Arc<AppState>,
        cx: &mut TestAppContext,
    ) -> Option<String> {
        let target = PathWithPosition::parse_str(target);
        let app_state = app_state.clone();
        let warning = cx
            .spawn(|mut cx| async move {
                focus(target, None, diff, false, app_state, &mut cx).await
            })
            .await
            .unwrap();
        cx.run_until_parked();
        warning
    }

    fn active_root(cx: &mut TestAppContext) -> PathBuf {
        cx.update(|cx| {
            let window = front_window(cx).unwrap();
            let multi_workspace = window.read(cx).unwrap();
            multi_workspace.workspace().read(cx).root_paths(cx)[0].to_path_buf()
        })
    }

    fn workspace_count(cx: &mut TestAppContext) -> usize {
        cx.update(|cx| {
            let window = front_window(cx).unwrap();
            window.read(cx).unwrap().workspaces().count()
        })
    }

    #[gpui::test]
    async fn test_focus_file_line_and_query(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({
                    "repo": {
                        ".git": {},
                        "src": { "main.rs": "one\ntwo\nthree\nfour\n" },
                    },
                    "other": {
                        ".git": {},
                        "lib.rs": "lib\n",
                    },
                }),
            )
            .await;

        let warning = focus_path(path!("/root/repo/src/main.rs:3:2"), false, &app_state, cx).await;
        assert_eq!(warning, None);
        assert_eq!(cx.windows().len(), 1);
        assert_eq!(active_root(cx), PathBuf::from(path!("/root/repo")));

        let state = cx.update(query).unwrap();
        assert_eq!(state.view, FocusView::File);
        assert_eq!(state.workspace_roots, vec![PathBuf::from(path!("/root/repo"))]);
        assert_eq!(
            state.path,
            Some(PathBuf::from(path!("/root/repo/src/main.rs")))
        );
        assert_eq!(
            state.selection,
            Some(SelectionState {
                start: Position { line: 3, column: 2 },
                end: Position { line: 3, column: 2 },
            })
        );
        assert_eq!(state.selected_text, None);

        // A directory switches to its own workspace in the same window.
        focus_path(path!("/root/other"), false, &app_state, cx).await;
        assert_eq!(cx.windows().len(), 1);
        assert_eq!(active_root(cx), PathBuf::from(path!("/root/other")));
        let workspaces_after_switch = workspace_count(cx);

        // Focusing a file in the first repo reuses its workspace.
        focus_path(path!("/root/repo/src/main.rs:1"), false, &app_state, cx).await;
        assert_eq!(active_root(cx), PathBuf::from(path!("/root/repo")));
        assert_eq!(workspace_count(cx), workspaces_after_switch);
    }

    #[gpui::test]
    async fn test_focus_diff_without_changes_opens_file(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/repo"),
                json!({
                    ".git": {},
                    "file.txt": "unchanged\n",
                }),
            )
            .await;
        app_state.fs.as_fake().set_head_and_index_for_repo(
            Path::new(path!("/repo/.git")),
            &[("file.txt", "unchanged\n".to_string())],
        );

        let warning = focus_path(path!("/repo/file.txt:1"), true, &app_state, cx).await;
        assert!(
            warning
                .as_deref()
                .is_some_and(|warning| warning.contains("no uncommitted changes")),
            "{warning:?}"
        );
        let state = cx.update(query).unwrap();
        assert_eq!(state.view, FocusView::File);
        assert_eq!(state.path, Some(PathBuf::from(path!("/repo/file.txt"))));
    }

    #[gpui::test]
    async fn test_focus_diff_with_changes_shows_diff(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/repo"),
                json!({
                    ".git": {},
                    "file.txt": "one\nchanged\nthree\n",
                }),
            )
            .await;
        app_state.fs.as_fake().set_head_and_index_for_repo(
            Path::new(path!("/repo/.git")),
            &[("file.txt", "one\ntwo\nthree\n".to_string())],
        );

        let warning = focus_path(path!("/repo/file.txt:2"), true, &app_state, cx).await;
        assert_eq!(warning, None);
        let state = cx.update(query).unwrap();
        assert_eq!(state.view, FocusView::GitDiff);
        assert_eq!(state.path, Some(PathBuf::from(path!("/repo/file.txt"))));
        assert_eq!(
            state.selection.map(|selection| selection.start.line),
            Some(2)
        );
    }
}
