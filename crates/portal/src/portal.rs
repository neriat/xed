//! xed Portal: a left sidebar listing projects grouped into user-defined
//! sections, with pinning, colour stripes, branch/dirty status and a dropdown
//! of linked git worktrees per repository.
//!
//! It plugs into [`workspace::MultiWorkspace`] through the
//! [`workspace::Sidebar`] trait, so selecting an entry activates (or opens) a
//! workspace inside the current window.

mod state;

use editor::Editor;
use fs::Fs;
use futures::StreamExt as _;
use gpui::{
    Action, App, ClipboardItem, Context, Entity, FocusHandle, Focusable, Global, Hsla,
    PathPromptOptions, Pixels, Render, SharedString, Subscription, Task, TaskExt as _, WeakEntity,
    Window, actions, px, rgb,
};
use platform_title_bar::SidebarWindowControls;
use state::{GitInfo, PALETTE, PortalData, ProjectData, compact_path};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use theme::ActiveTheme;
use ui::utils::platform_title_bar_height;
use ui::{
    ContextMenu, Disclosure, IconButton, IconName, IconSize, Label, LabelSize, ListItem,
    PopoverMenu, Tooltip, prelude::*, right_click_menu,
};
use util::{ResultExt as _, path_list::PathList};
use workspace::{
    MultiWorkspace, MultiWorkspaceEvent, OpenMode, Sidebar as WorkspaceSidebar, SidebarEvent,
    SidebarSide,
};

actions!(
    portal,
    [
        /// Adds a folder to the Portal.
        AddFolder,
        /// Adds the active project to the Portal.
        AddCurrentProject,
        /// Creates a new Portal section.
        NewSection,
        /// Reloads portal.json and refreshes git status in every window's Portal.
        Refresh,
    ]
);

const MIN_WIDTH: Pixels = px(200.);
const MAX_WIDTH: Pixels = px(640.);
const DEFAULT_WIDTH: Pixels = px(300.);
const REFRESH_INTERVAL: Duration = Duration::from_secs(10);
const WATCH_LATENCY: Duration = Duration::from_millis(100);

/// The Portal of every open window. Refreshing goes through these handles rather
/// than through the windows because the window dispatching an action can't be
/// updated again until the dispatch is over.
#[derive(Default)]
struct OpenPortals(Vec<WeakEntity<Portal>>);

impl Global for OpenPortals {}

pub fn init(cx: &mut App) {
    cx.on_action(|_: &Refresh, cx| refresh_all(cx));
}

/// Reloads portal.json and refreshes git status in every window's Portal.
pub fn refresh_all(cx: &mut App) {
    let open_portals = &mut cx.default_global::<OpenPortals>().0;
    open_portals.retain(|portal| portal.upgrade().is_some());
    for portal in open_portals.clone() {
        portal.update(cx, |portal, cx| portal.refresh(cx)).log_err();
    }
}

#[derive(Clone, Debug, PartialEq)]
enum EditTarget {
    /// Create a section; optionally move a project into it.
    NewSection {
        move_project: Option<PathBuf>,
    },
    RenameSection {
        name: String,
    },
    RenameProject {
        path: PathBuf,
    },
}

pub struct Portal {
    multi_workspace: WeakEntity<MultiWorkspace>,
    focus_handle: FocusHandle,
    width: Pixels,
    width_set_by_user: bool,
    data: PortalData,
    data_mtime: Option<SystemTime>,
    git: HashMap<PathBuf, GitInfo>,
    editing: Option<(EditTarget, Entity<Editor>)>,
    /// False under the test scheduler: tests must not read or overwrite the user's
    /// portal.json, nor spawn real git processes.
    uses_disk: bool,
    _refresh_task: Task<()>,
    _watch_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl Portal {
    pub fn new(
        multi_workspace: Entity<MultiWorkspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscriptions = vec![cx.subscribe_in(
            &multi_workspace,
            window,
            |this, _, event: &MultiWorkspaceEvent, _window, cx| {
                if let MultiWorkspaceEvent::WorkspaceAdded(workspace) = event {
                    // Newly opened projects show up in "Unsorted".
                    let paths = workspace.read(cx).root_paths(cx);
                    if let [path] = paths.as_slice() {
                        this.reload_if_changed(cx);
                        if this.data.find_project(path).is_none() && !this.is_known_worktree(path) {
                            this.data.add_project(path, None);
                            this.save(cx);
                            this.refresh_git(cx);
                        }
                    }
                }
                cx.notify();
            },
        )];

        let uses_disk = !cx.is_test();
        let refresh_task = if !uses_disk {
            Task::ready(())
        } else {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(REFRESH_INTERVAL).await;
                    let Ok(()) = this.update(cx, |this, cx| {
                        this.reload_if_changed(cx);
                        this.refresh_git(cx);
                    }) else {
                        break;
                    };
                }
            })
        };

        // `xd portal set` edits portal.json from outside the app; pick those
        // edits up right away instead of on the next refresh tick.
        let watch_task = if !uses_disk {
            Task::ready(())
        } else {
            let fs = <dyn Fs>::global(cx);
            cx.spawn(async move |this, cx| {
                let config_dir = paths::config_dir().clone();
                let (events, _watcher) = fs.watch(&config_dir, WATCH_LATENCY).await;
                futures::pin_mut!(events);
                while events.next().await.is_some() {
                    let Ok(()) = this.update(cx, |this, cx| this.reload_if_changed(cx)) else {
                        break;
                    };
                }
            })
        };

        let this = cx.weak_entity();
        cx.default_global::<OpenPortals>().0.push(this);

        let mut this = Self {
            multi_workspace: multi_workspace.downgrade(),
            focus_handle: cx.focus_handle(),
            width: DEFAULT_WIDTH,
            width_set_by_user: false,
            data: PortalData::default(),
            data_mtime: None,
            git: HashMap::default(),
            editing: None,
            uses_disk,
            _refresh_task: refresh_task,
            _watch_task: watch_task,
            _subscriptions: subscriptions,
        };
        this.reload(cx);
        // Make sure projects already open in this window are listed.
        let open_paths: Vec<PathBuf> = multi_workspace
            .read(cx)
            .workspaces()
            .filter_map(
                |workspace| match workspace.read(cx).root_paths(cx).as_slice() {
                    [path] => Some(path.to_path_buf()),
                    _ => None,
                },
            )
            .collect();
        let mut changed = false;
        for path in open_paths {
            if this.data.find_project(&path).is_none() && !this.is_known_worktree(&path) {
                this.data.add_project(&path, None);
                changed = true;
            }
        }
        if changed {
            this.save(cx);
        }
        this.refresh_git(cx);
        this
    }

    // ---- persistence -------------------------------------------------------

    fn mtime() -> Option<SystemTime> {
        std::fs::metadata(PortalData::file_path())
            .and_then(|meta| meta.modified())
            .ok()
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        if !self.uses_disk {
            return;
        }
        self.data = PortalData::load_from(&PortalData::file_path());
        self.data_mtime = Self::mtime();
        cx.notify();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reload(cx);
        self.refresh_git(cx);
        cx.notify();
    }

    fn reload_if_changed(&mut self, cx: &mut Context<Self>) {
        if Self::mtime() != self.data_mtime {
            self.reload(cx);
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if !self.uses_disk {
            cx.notify();
            return;
        }
        if let Err(err) = self.data.save_to(&PortalData::file_path()) {
            log::error!("portal: failed to save: {err:#}");
        }
        self.data_mtime = Self::mtime();
        cx.notify();
    }

    fn update_data(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut PortalData)) {
        // Apply the edit on top of any change made outside the app (e.g. by
        // `xd portal set`) rather than overwriting it with a stale copy.
        self.reload_if_changed(cx);
        f(&mut self.data);
        self.save(cx);
    }

    // ---- git ---------------------------------------------------------------

    fn refresh_git(&mut self, cx: &mut Context<Self>) {
        if !self.uses_disk {
            return;
        }
        // (path, whether to compute dirty status for its linked worktrees)
        let paths: Vec<(PathBuf, bool)> = self
            .data
            .sections
            .iter()
            .flat_map(|section| {
                section
                    .projects
                    .iter()
                    .map(|project| (project.abs_path(), project.expanded && !section.collapsed))
            })
            .collect();
        cx.spawn(async move |this, cx| {
            let infos = cx
                .background_spawn(async move {
                    let mut infos = HashMap::default();
                    for (path, worktree_status) in paths {
                        let info = state::query_git(&path, worktree_status).await;
                        infos.insert(path, info);
                    }
                    infos
                })
                .await;
            this.update(cx, |this, cx| {
                if this.git != infos {
                    this.git = infos;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Whether `path` is a linked worktree of a project already in the Portal.
    fn is_known_worktree(&self, path: &Path) -> bool {
        self.git
            .values()
            .any(|info| info.worktrees.iter().any(|worktree| worktree.path == path))
    }

    // ---- workspace interaction --------------------------------------------

    fn active_path(&self, cx: &App) -> Option<PathBuf> {
        let multi_workspace = self.multi_workspace.upgrade()?;
        let workspace = multi_workspace.read(cx).workspace().clone();
        let paths = workspace.read(cx).root_paths(cx);
        paths.first().map(|path| path.to_path_buf())
    }

    fn open_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let task = multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.find_or_create_local_workspace(
                PathList::new(&[path]),
                None,
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        });
        task.detach_and_log_err(cx);
    }

    /// Paths in display order, used for next/previous project.
    fn visible_paths(&self) -> Vec<PathBuf> {
        let mut result = Vec::new();
        for section in &self.data.sections {
            if section.collapsed {
                continue;
            }
            for project in PortalData::sorted_projects(section) {
                let path = project.abs_path();
                if project.expanded {
                    if let Some(info) = self.git.get(&path) {
                        result.push(path.clone());
                        for worktree in &info.worktrees {
                            if project.show_hidden || !project.is_worktree_hidden(&worktree.path) {
                                result.push(worktree.path.clone());
                            }
                        }
                        continue;
                    }
                }
                result.push(path);
            }
        }
        result
    }

    fn add_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("Add to Portal".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };
            this.update(cx, |this, cx| {
                this.update_data(cx, |data| {
                    for path in &paths {
                        data.add_project(path, None);
                    }
                });
                this.refresh_git(cx);
            })
            .ok();
        })
        .detach();
    }

    fn add_current_project(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self.active_path(cx) {
            self.update_data(cx, |data| data.add_project(&path, None));
            self.refresh_git(cx);
        }
    }

    fn open_portal_json(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = PortalData::file_path();
        if !path.exists() {
            self.save(cx);
        }
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let workspace = multi_workspace.read(cx).workspace().clone();
        workspace
            .update(cx, |workspace, cx| {
                workspace.open_abs_path(path, workspace::OpenOptions::default(), window, cx)
            })
            .detach_and_log_err(cx);
    }

    // ---- inline editor -----------------------------------------------------

    fn start_editing(&mut self, target: EditTarget, window: &mut Window, cx: &mut Context<Self>) {
        let initial = match &target {
            EditTarget::NewSection { .. } => String::new(),
            EditTarget::RenameSection { name } => name.clone(),
            EditTarget::RenameProject { path } => self
                .data
                .find_project(path)
                .map(|(s, p)| self.data.sections[s].projects[p].display_name())
                .unwrap_or_default(),
        };
        let placeholder = match &target {
            EditTarget::NewSection { .. } => "New section name…",
            EditTarget::RenameSection { .. } => "Section name…",
            EditTarget::RenameProject { .. } => "Project display name…",
        };
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(placeholder, window, cx);
            editor.set_text(initial, window, cx);
            editor.select_all(&editor::actions::SelectAll, window, cx);
            editor
        });
        window.focus(&editor.focus_handle(cx), cx);
        self.editing = Some((target, editor));
        cx.notify();
    }

    fn confirm_edit(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let Some((target, editor)) = self.editing.take() else {
            return;
        };
        let text = editor.read(cx).text(cx).trim().to_string();
        if !text.is_empty() {
            self.update_data(cx, |data| match target {
                EditTarget::NewSection { move_project } => {
                    data.ensure_section(&text);
                    if let Some(path) = move_project {
                        data.move_project(&path, &text);
                    }
                }
                EditTarget::RenameSection { name } => data.rename_section(&name, &text),
                EditTarget::RenameProject { path } => {
                    if let Some(project) = data.project_mut(&path) {
                        let default_name = path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned());
                        project.name = (Some(text.clone()) != default_name).then_some(text);
                    }
                }
            });
        }
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn cancel_edit(&mut self, _: &menu::Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.take().is_some() {
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    // ---- rendering ---------------------------------------------------------

    fn render_header(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let controls = SidebarWindowControls::new(SidebarSide::Left, window, cx);
        let weak = cx.weak_entity();
        h_flex()
            .h(platform_title_bar_height(window))
            .flex_none()
            .w_full()
            .when(controls.traffic_lights, |this| {
                this.pl(px(ui::utils::TRAFFIC_LIGHT_PADDING))
            })
            .when(!controls.traffic_lights, |this| this.pl_2())
            .pr_1()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                Label::new("Portal")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(div().flex_1())
            .child(
                PopoverMenu::new("portal-add-menu")
                    .trigger_with_tooltip(
                        IconButton::new("portal-add", IconName::Plus).icon_size(IconSize::Small),
                        Tooltip::text("Add…"),
                    )
                    .anchor(gpui::Anchor::TopRight)
                    .menu(move |window, cx| {
                        let weak = weak.clone();
                        Some(ContextMenu::build(window, cx, move |menu, _, _| {
                            let (w1, w2, w3, w4) = (weak.clone(), weak.clone(), weak.clone(), weak);
                            menu.entry(
                                "Add Folder…",
                                Some(AddFolder.boxed_clone()),
                                move |window, cx| {
                                    w1.update(cx, |this, cx| this.add_folder(window, cx)).ok();
                                },
                            )
                            .entry(
                                "Add Current Project",
                                Some(AddCurrentProject.boxed_clone()),
                                move |_, cx| {
                                    w2.update(cx, |this, cx| this.add_current_project(cx)).ok();
                                },
                            )
                            .entry(
                                "New Section…",
                                Some(NewSection.boxed_clone()),
                                move |window, cx| {
                                    w3.update(cx, |this, cx| {
                                        this.start_editing(
                                            EditTarget::NewSection { move_project: None },
                                            window,
                                            cx,
                                        )
                                    })
                                    .ok();
                                },
                            )
                            .separator()
                            .entry(
                                "Edit portal.json",
                                None,
                                move |window, cx| {
                                    w4.update(cx, |this, cx| this.open_portal_json(window, cx))
                                        .ok();
                                },
                            )
                        }))
                    }),
            )
    }

    fn render_editor(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (_, editor) = self.editing.as_ref()?;
        Some(
            div()
                .key_context("PortalEditor")
                .on_action(cx.listener(Self::confirm_edit))
                .on_action(cx.listener(Self::cancel_edit))
                .mx_2()
                .my_1()
                .px_1()
                .py_0p5()
                .border_1()
                .rounded_sm()
                .border_color(cx.theme().colors().border_focused)
                .child(editor.clone()),
        )
    }

    fn render_section(
        &self,
        section_ix: usize,
        active: Option<&Path>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let section = &self.data.sections[section_ix];
        let name = section.name.clone();
        let collapsed = section.collapsed;
        let weak = cx.weak_entity();
        let has_pinned = section.projects.iter().any(|project| project.pinned);

        let header = {
            let toggle_name = name.clone();
            ListItem::new(SharedString::from(format!("portal-section-{name}")))
                .spacing(ui::ListItemSpacing::Sparse)
                .start_slot(
                    h_flex()
                        .gap_1()
                        .child(Disclosure::new(
                            SharedString::from(format!("portal-section-disclosure-{name}")),
                            !collapsed,
                        ))
                        .child(
                            Icon::new(if collapsed {
                                IconName::Folder
                            } else {
                                IconName::FolderOpen
                            })
                            .size(IconSize::Small)
                            .color(Color::Muted),
                        ),
                )
                .child(Label::new(name.clone()).weight(gpui::FontWeight::SEMIBOLD))
                .when(has_pinned, |item| {
                    item.end_slot(
                        Icon::new(IconName::Pin)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    let name = toggle_name.clone();
                    this.update_data(cx, |data| {
                        if let Some(ix) = data.section_ix(&name) {
                            data.sections[ix].collapsed = !data.sections[ix].collapsed;
                        }
                    });
                }))
        };

        let header = right_click_menu(SharedString::from(format!("portal-section-menu-{name}")))
            .trigger(move |_, _, _| header)
            .menu({
                move |window, cx| {
                    let weak = weak.clone();
                    let name = name.clone();
                    ContextMenu::build(window, cx, move |menu, _, _| {
                        let (w1, w2, w3, w4, w5) = (
                            weak.clone(),
                            weak.clone(),
                            weak.clone(),
                            weak.clone(),
                            weak.clone(),
                        );
                        let (n1, n2, n3, n4) = (name.clone(), name.clone(), name.clone(), name);
                        menu.entry("Rename Section…", None, move |window, cx| {
                            let name = n1.clone();
                            w1.update(cx, |this, cx| {
                                this.start_editing(EditTarget::RenameSection { name }, window, cx)
                            })
                            .ok();
                        })
                        .entry("Move Up", None, move |_, cx| {
                            let name = n2.clone();
                            w2.update(cx, |this, cx| {
                                this.update_data(cx, |data| data.move_section(&name, true))
                            })
                            .ok();
                        })
                        .entry("Move Down", None, move |_, cx| {
                            let name = n3.clone();
                            w3.update(cx, |this, cx| {
                                this.update_data(cx, |data| data.move_section(&name, false))
                            })
                            .ok();
                        })
                        .entry("New Section…", None, move |window, cx| {
                            w4.update(cx, |this, cx| {
                                this.start_editing(
                                    EditTarget::NewSection { move_project: None },
                                    window,
                                    cx,
                                )
                            })
                            .ok();
                        })
                        .separator()
                        .entry("Delete Section", None, move |_, cx| {
                            let name = n4.clone();
                            w5.update(cx, |this, cx| {
                                this.update_data(cx, |data| data.delete_section(&name))
                            })
                            .ok();
                        })
                    })
                }
            });

        v_flex().w_full().child(header).when(!collapsed, |this| {
            this.children(
                PortalData::sorted_projects(section)
                    .into_iter()
                    .map(|project| self.render_project(project, active, cx)),
            )
        })
    }

    fn render_project(
        &self,
        project: &ProjectData,
        active: Option<&Path>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path = project.abs_path();
        let info = self.git.get(&path).cloned().unwrap_or_default();
        let is_active = active == Some(path.as_path());
        let exists = path.exists();
        let stripe: Hsla = project
            .color
            .as_deref()
            .and_then(state::palette_rgb)
            .map(|value| rgb(value).into())
            .unwrap_or_else(|| gpui::transparent_black());

        let visible_worktrees: Vec<_> = info
            .worktrees
            .iter()
            .filter(|worktree| project.show_hidden || !project.is_worktree_hidden(&worktree.path))
            .cloned()
            .collect();
        let hidden_count = info.worktrees.len() - visible_worktrees.len();
        let has_worktrees = !info.worktrees.is_empty();
        let expanded = project.expanded && has_worktrees;
        let id = SharedString::from(format!("portal-project-{}", path.display()));

        let branch_line = info
            .branch
            .as_ref()
            .map(|branch| format!("{branch}{}", if info.dirty { "*" } else { "" }));

        let row_body = v_flex()
            .min_w_0()
            .flex_1()
            .child(
                h_flex()
                    .gap_1()
                    .when(project.pinned, |this| {
                        this.child(
                            Icon::new(IconName::Pin)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .child(
                        Label::new(project.display_name())
                            .weight(gpui::FontWeight::SEMIBOLD)
                            .color(if exists {
                                Color::Default
                            } else {
                                Color::Disabled
                            })
                            .truncate(),
                    ),
            )
            .when_some(branch_line, |this, branch| {
                this.child(
                    h_flex()
                        .gap_1()
                        .child(
                            Icon::new(IconName::GitBranch)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                        .child(
                            Label::new(branch)
                                .size(LabelSize::Small)
                                .color(if info.dirty {
                                    Color::Modified
                                } else {
                                    Color::Muted
                                })
                                .buffer_font(cx)
                                .truncate(),
                        ),
                )
            })
            .child(
                Label::new(project.path.clone())
                    .size(LabelSize::XSmall)
                    .color(Color::Muted)
                    .buffer_font(cx)
                    .truncate(),
            );

        let open_path = path.clone();
        let toggle_path = path.clone();
        let row = ListItem::new(id.clone())
            .spacing(ui::ListItemSpacing::Sparse)
            .toggle_state(is_active)
            .indent_level(1)
            .start_slot(div().w(px(3.)).h(px(36.)).rounded_sm().bg(stripe))
            .child(row_body)
            .when(has_worktrees, |item| {
                item.end_slot(
                    Disclosure::new(SharedString::from(format!("{id}-disclosure")), expanded)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let path = toggle_path.clone();
                            this.update_data(cx, |data| {
                                if let Some(project) = data.project_mut(&path) {
                                    project.expanded = !project.expanded;
                                }
                            });
                        })),
                )
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_path(open_path.clone(), window, cx);
            }));

        let row = self.project_context_menu(project, &info, row, cx);

        v_flex()
            .w_full()
            .child(row)
            .when(expanded, |this| {
                this.children(
                    visible_worktrees
                        .iter()
                        .map(|worktree| self.render_worktree(&path, project, worktree, active, cx)),
                )
                .when(hidden_count > 0 || project.show_hidden, |this| {
                    let toggle_path = path.clone();
                    let label = if project.show_hidden {
                        "Hide hidden worktrees".to_string()
                    } else {
                        format!("Show hidden ({hidden_count})")
                    };
                    this.child(
                        ListItem::new(SharedString::from(format!("{id}-show-hidden")))
                            .indent_level(3)
                            .child(
                                Label::new(label)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let path = toggle_path.clone();
                                this.update_data(cx, |data| {
                                    if let Some(project) = data.project_mut(&path) {
                                        project.show_hidden = !project.show_hidden;
                                    }
                                });
                            })),
                    )
                })
            })
            .into_any_element()
    }

    fn render_worktree(
        &self,
        project_path: &Path,
        project: &ProjectData,
        worktree: &state::WorktreeInfo,
        active: Option<&Path>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_active = active == Some(worktree.path.as_path());
        let is_hidden = project.is_worktree_hidden(&worktree.path);
        let name = worktree
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let branch = worktree.branch.clone().unwrap_or_else(|| "?".into());
        let id = SharedString::from(format!("portal-worktree-{}", worktree.path.display()));
        let open_path = worktree.path.clone();

        let item = ListItem::new(id.clone())
            .indent_level(3)
            .toggle_state(is_active)
            .start_slot(
                Icon::new(IconName::GitWorktree)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                h_flex()
                    .w(self.width - px(84.)) // ListItem content does not shrink; bound it explicitly
                    .min_w_0()
                    .overflow_hidden()
                    .gap_1p5()
                    .child(
                        div().flex_shrink(1.).min_w_0().child(
                            Label::new(name)
                                .size(LabelSize::Small)
                                .color(if is_hidden {
                                    Color::Disabled
                                } else {
                                    Color::Default
                                })
                                .truncate(),
                        ),
                    )
                    .child(
                        div().flex_1().min_w_0().overflow_hidden().child(
                            Label::new(format!(
                                "{branch}{}",
                                if worktree.dirty { "*" } else { "" }
                            ))
                            .size(LabelSize::XSmall)
                            .color(if worktree.dirty {
                                Color::Modified
                            } else {
                                Color::Muted
                            })
                            .buffer_font(cx)
                            .truncate(),
                        ),
                    ),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_path(open_path.clone(), window, cx);
            }));

        let weak = cx.weak_entity();
        let project_path = project_path.to_path_buf();
        let worktree_path = worktree.path.clone();
        right_click_menu(SharedString::from(format!("{id}-menu")))
            .trigger(move |_, _, _| item)
            .menu(move |window, cx| {
                let weak = weak.clone();
                let project_path = project_path.clone();
                let worktree_path = worktree_path.clone();
                ContextMenu::build(window, cx, move |menu, _, _| {
                    let (w1, p1, wt1) = (weak.clone(), project_path.clone(), worktree_path.clone());
                    let wt2 = worktree_path.clone();
                    let wt3 = worktree_path.clone();
                    menu.entry(
                        if is_hidden {
                            "Unhide Worktree"
                        } else {
                            "Hide Worktree"
                        },
                        None,
                        move |_, cx| {
                            let (project_path, worktree_path) = (p1.clone(), wt1.clone());
                            w1.update(cx, |this, cx| {
                                this.update_data(cx, |data| {
                                    if let Some(project) = data.project_mut(&project_path) {
                                        let compact = compact_path(&worktree_path);
                                        if project.is_worktree_hidden(&worktree_path) {
                                            project.hidden_worktrees.retain(|hidden| {
                                                state::expand_path(hidden) != worktree_path
                                            });
                                        } else {
                                            project.hidden_worktrees.push(compact);
                                        }
                                    }
                                })
                            })
                            .ok();
                        },
                    )
                    .entry("Copy Path", None, move |_, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(wt2.display().to_string()));
                    })
                    .entry("Reveal in Finder", None, move |_, cx| {
                        cx.reveal_path(&wt3);
                    })
                })
            })
            .into_any_element()
    }

    fn project_context_menu(
        &self,
        project: &ProjectData,
        info: &GitInfo,
        row: ListItem,
        _cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let weak = _cx.weak_entity();
        let path = project.abs_path();
        let pinned = project.pinned;
        let has_worktrees = !info.worktrees.is_empty();
        let sections: Vec<String> = self
            .data
            .sections
            .iter()
            .map(|section| section.name.clone())
            .collect();
        let id = SharedString::from(format!("portal-project-menu-{}", path.display()));

        right_click_menu(id)
            .trigger(move |_, _, _| row)
            .menu(move |window, cx| {
                let weak = weak.clone();
                let path = path.clone();
                let sections = sections.clone();
                ContextMenu::build(window, cx, move |menu, _, _| {
                    let w = weak.clone();
                    let p = path.clone();
                    let mut menu = menu.entry(if pinned { "Unpin" } else { "Pin" }, None, {
                        let (w, p) = (w.clone(), p.clone());
                        move |_, cx| {
                            let path = p.clone();
                            w.update(cx, |this, cx| {
                                this.update_data(cx, |data| {
                                    if let Some(project) = data.project_mut(&path) {
                                        project.pinned = !project.pinned;
                                    }
                                })
                            })
                            .ok();
                        }
                    });

                    menu = menu.submenu("Set Colour", {
                        let (w, p) = (w.clone(), p.clone());
                        move |mut menu, _, _| {
                            for (name, _) in PALETTE.iter().copied().chain([("none", 0)]) {
                                let (w, p) = (w.clone(), p.clone());
                                menu = menu.entry(name, None, move |_, cx| {
                                    let path = p.clone();
                                    w.update(cx, |this, cx| {
                                        this.update_data(cx, |data| {
                                            if let Some(project) = data.project_mut(&path) {
                                                project.color =
                                                    (name != "none").then(|| name.to_string());
                                            }
                                        })
                                    })
                                    .ok();
                                });
                            }
                            menu
                        }
                    });

                    menu = menu.submenu("Move to Section", {
                        let (w, p, sections) = (w.clone(), p.clone(), sections.clone());
                        move |mut menu, _, _| {
                            for section in &sections {
                                let (w, p, section) = (w.clone(), p.clone(), section.clone());
                                menu = menu.entry(section.clone(), None, move |_, cx| {
                                    let (path, section) = (p.clone(), section.clone());
                                    w.update(cx, |this, cx| {
                                        this.update_data(cx, |data| {
                                            data.move_project(&path, &section)
                                        })
                                    })
                                    .ok();
                                });
                            }
                            let (w, p) = (w.clone(), p.clone());
                            menu.separator()
                                .entry("New Section…", None, move |window, cx| {
                                    let path = p.clone();
                                    w.update(cx, |this, cx| {
                                        this.start_editing(
                                            EditTarget::NewSection {
                                                move_project: Some(path),
                                            },
                                            window,
                                            cx,
                                        )
                                    })
                                    .ok();
                                })
                        }
                    });

                    if has_worktrees {
                        let (w, p) = (w.clone(), p.clone());
                        menu = menu.entry("Toggle Worktrees", None, move |_, cx| {
                            let path = p.clone();
                            w.update(cx, |this, cx| {
                                this.update_data(cx, |data| {
                                    if let Some(project) = data.project_mut(&path) {
                                        project.expanded = !project.expanded;
                                    }
                                })
                            })
                            .ok();
                        });
                    }

                    let (w1, p1) = (w.clone(), p.clone());
                    let p2 = p.clone();
                    let p3 = p.clone();
                    let (w4, p4) = (w, p);
                    menu.entry("Rename…", None, move |window, cx| {
                        let path = p1.clone();
                        w1.update(cx, |this, cx| {
                            this.start_editing(EditTarget::RenameProject { path }, window, cx)
                        })
                        .ok();
                    })
                    .separator()
                    .entry("Copy Path", None, move |_, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(p2.display().to_string()));
                    })
                    .entry("Reveal in Finder", None, move |_, cx| {
                        cx.reveal_path(&p3);
                    })
                    .separator()
                    .entry("Remove from Portal", None, move |_, cx| {
                        let path = p4.clone();
                        w4.update(cx, |this, cx| {
                            this.update_data(cx, |data| {
                                data.remove_project(&path);
                            })
                        })
                        .ok();
                    })
                })
            })
    }

    fn render_empty(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .p_4()
            .gap_2()
            .items_center()
            .child(
                Label::new("No projects yet")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                Button::new("portal-empty-add", "Add Folder…").on_click(cx.listener(
                    |this, _, window, cx| {
                        this.add_folder(window, cx);
                    },
                )),
            )
    }
}

impl WorkspaceSidebar for Portal {
    fn width(&self, _cx: &App) -> Pixels {
        self.width
    }

    fn set_width(&mut self, width: Option<Pixels>, cx: &mut Context<Self>) {
        self.width_set_by_user = width.is_some();
        self.width = width.unwrap_or(DEFAULT_WIDTH).clamp(MIN_WIDTH, MAX_WIDTH);
        cx.notify();
    }

    fn has_notifications(&self, _cx: &App) -> bool {
        false
    }

    fn side(&self, _cx: &App) -> SidebarSide {
        SidebarSide::Left
    }

    fn is_threads_list_view_active(&self) -> bool {
        false
    }

    fn cycle_project(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let paths = self.visible_paths();
        if paths.is_empty() {
            return;
        }
        let current = self
            .active_path(cx)
            .and_then(|active| paths.iter().position(|path| *path == active));
        let next = match (current, forward) {
            (Some(ix), true) => (ix + 1) % paths.len(),
            (Some(ix), false) => (ix + paths.len() - 1) % paths.len(),
            (None, true) => 0,
            (None, false) => paths.len() - 1,
        };
        self.open_path(paths[next].clone(), window, cx);
    }

    fn serialized_state(&self, _cx: &App) -> Option<String> {
        self.width_set_by_user
            .then(|| serde_json::json!({ "width": f32::from(self.width) }).to_string())
    }

    fn restore_serialized_state(
        &mut self,
        state: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(width) = serde_json::from_str::<serde_json::Value>(state)
            .ok()
            .and_then(|value| value.get("width")?.as_f64())
        {
            self.width = px(width as f32).clamp(MIN_WIDTH, MAX_WIDTH);
            self.width_set_by_user = true;
            cx.notify();
        }
    }
}

impl gpui::EventEmitter<SidebarEvent> for Portal {}

impl Focusable for Portal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Portal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let bg = colors.background.blend(colors.panel_background);
        let border = colors.border;
        let active = self.active_path(cx);
        let is_empty = self
            .data
            .sections
            .iter()
            .all(|section| section.projects.is_empty())
            && self.data.sections.is_empty();

        v_flex()
            .id("xed-portal")
            .key_context("Portal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &AddFolder, window, cx| this.add_folder(window, cx)))
            .on_action(
                cx.listener(|this, _: &AddCurrentProject, _, cx| this.add_current_project(cx)),
            )
            .on_action(cx.listener(|this, _: &NewSection, window, cx| {
                this.start_editing(EditTarget::NewSection { move_project: None }, window, cx)
            }))
            .size_full()
            .bg(bg)
            .border_r_1()
            .border_color(border)
            .child(self.render_header(window, cx))
            .children(self.render_editor(cx))
            .child(
                v_flex()
                    .id("xed-portal-list")
                    .flex_1()
                    .overflow_y_scroll()
                    .py_1()
                    .map(|this| {
                        if is_empty {
                            this.child(self.render_empty(cx))
                        } else {
                            let sections = (0..self.data.sections.len())
                                .map(|ix| {
                                    self.render_section(ix, active.as_deref(), cx)
                                        .into_any_element()
                                })
                                .collect::<Vec<_>>();
                            this.children(sections)
                        }
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use project::Project;
    use settings::SettingsStore;
    use std::{cell::Cell, rc::Rc};

    #[gpui::test]
    async fn test_refresh_reaches_every_window_without_portal_focus(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        let mut windows = Vec::new();
        for _ in 0..2 {
            let project = Project::test(fs.clone(), [], cx).await;
            let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
            let multi_workspace = window.root(cx).unwrap();
            let refresh_count = Rc::new(Cell::new(0));
            // `Portal::new` reads the window's root, which `window.update` would lease.
            let portal = cx
                .update_window(window.into(), |_, window, cx| {
                    cx.new(|cx| Portal::new(multi_workspace.clone(), window, cx))
                })
                .unwrap();
            window
                .update(cx, |multi_workspace, window, cx| {
                    multi_workspace.register_sidebar(portal.clone(), cx);
                    let workspace = multi_workspace.workspace().clone();
                    window.focus(&workspace.focus_handle(cx), cx);
                })
                .unwrap();
            cx.run_until_parked();
            cx.update(|cx| {
                let refresh_count = refresh_count.clone();
                cx.observe(&portal, move |_, _| {
                    refresh_count.set(refresh_count.get() + 1)
                })
                .detach();
            });
            windows.push((window, portal, refresh_count));
        }

        let (window, portal, _) = &windows[0];
        let mut window_cx = VisualTestContext::from_window((*window).into(), cx);
        window_cx.update(|window, cx| {
            assert!(!portal.focus_handle(cx).contains_focused(window, cx));
            let available_actions = window.available_actions(cx);
            assert!(
                available_actions
                    .iter()
                    .any(|action| action.partial_eq(&Refresh)),
                "the command palette should offer the refresh"
            );
        });
        window_cx.dispatch_action(Refresh);

        for (_, _, refresh_count) in &windows {
            assert_eq!(refresh_count.get(), 1);
        }
    }
}
