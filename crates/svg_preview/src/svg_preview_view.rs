use std::mem;
use std::path::Path;
use std::sync::Arc;

use editor::Editor;
use file_icons::FileIcons;
use gpui::{
    App, Context, Entity, EntityId, EventEmitter, FocusHandle, Focusable, Global, IntoElement,
    ParentElement, Render, RenderImage, Styled, Subscription, Task, WeakEntity, Window, div, img,
};
use language::{Buffer, BufferEvent};
use multi_buffer::MultiBuffer;
use project::{Project, ProjectPath};
use settings::Settings as _;
use std::collections::HashSet;

use anyhow::{Context as _, Result};
use ui::{Tooltip, prelude::*};
use workspace::item::{Item, ItemHandle as _, SerializableItem};
use workspace::notifications::NotifyResultExt;
use workspace::{ItemId, Pane, SaveIntent, Workspace, WorkspaceId, delete_unloaded_items};

use crate::svg_preview_settings::SvgPreviewSettings;
use crate::{CloseAndReturnToEditor, OpenFollowingPreview, OpenPreview, OpenPreviewToTheSide};

/// Editors the user switched to from a preview. Re-adding them to a pane emits
/// `ItemAdded`, which must not immediately swap them back to a preview.
#[derive(Default)]
struct SuppressedAutoPreviews(HashSet<EntityId>);

impl Global for SuppressedAutoPreviews {}

pub struct SvgPreviewView {
    mode: SvgPreviewMode,
    focus_handle: FocusHandle,
    workspace: WeakEntity<Workspace>,
    buffer: Option<Entity<Buffer>>,
    /// The editor this preview replaced, restored when switching to edit mode.
    editor: Option<Entity<Editor>>,
    current_svg: Option<Result<Arc<RenderImage>, SharedString>>,
    _refresh: Task<()>,
    _buffer_subscription: Option<Subscription>,
    _workspace_subscription: Option<Subscription>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SvgPreviewMode {
    /// The preview will always show the contents of the provided editor.
    Default,
    /// The preview will "follow" the last active editor of an SVG file.
    Follow,
}

impl SvgPreviewView {
    pub fn new(
        mode: SvgPreviewMode,
        active_buffer: Entity<MultiBuffer>,
        editor: Option<Entity<Editor>>,
        workspace_handle: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        cx.new(|cx| {
            let workspace_subscription = if mode == SvgPreviewMode::Follow
                && let Some(workspace) = workspace_handle.upgrade()
            {
                Some(Self::subscribe_to_workspace(workspace, window, cx))
            } else {
                None
            };

            let buffer = active_buffer.read_with(cx, |buffer, _cx| buffer.as_singleton());

            let subscription = buffer
                .as_ref()
                .map(|buffer| Self::create_buffer_subscription(buffer, window, cx));

            let mut this = Self {
                mode,
                focus_handle: cx.focus_handle(),
                workspace: workspace_handle,
                buffer,
                editor,
                current_svg: None,
                _buffer_subscription: subscription,
                _workspace_subscription: workspace_subscription,
                _refresh: Task::ready(()),
            };
            this.render_image(window, cx);

            this
        })
    }

    fn subscribe_to_workspace(
        workspace: Entity<Workspace>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe_in(
            &workspace,
            window,
            move |this: &mut SvgPreviewView, workspace, event: &workspace::Event, window, cx| {
                if let workspace::Event::ActiveItemChanged = event {
                    let workspace = workspace.read(cx);
                    if let Some(active_item) = workspace.active_item(cx)
                        && let Some(editor) = active_item.act_as::<Editor>(cx)
                        && Self::is_svg_editor(&editor, cx)
                    {
                        let Some(buffer) = editor.read(cx).buffer().read(cx).as_singleton() else {
                            return;
                        };
                        if this.buffer.as_ref() != Some(&buffer) {
                            this._buffer_subscription =
                                Some(Self::create_buffer_subscription(&buffer, window, cx));
                            this.buffer = Some(buffer);
                            this.editor = Some(editor);
                            this.render_image(window, cx);
                            cx.notify();
                        }
                    } else {
                        this.set_current(None, window, cx);
                    }
                }
            },
        )
    }

    fn render_image(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(buffer) = self.buffer.as_ref() else {
            return;
        };
        const SCALE_FACTOR: f32 = 1.0;

        let renderer = cx.svg_renderer();
        let content = buffer.read(cx).snapshot();
        let background_task = cx.background_spawn(async move {
            renderer.render_single_frame(content.text().as_bytes(), SCALE_FACTOR)
        });

        self._refresh = cx.spawn_in(window, async move |this, cx| {
            let result = background_task.await;

            this.update_in(cx, |view, window, cx| {
                let current = result.map_err(|e| e.to_string().into());
                view.set_current(Some(current), window, cx);
            })
            .ok();
        });
    }

    pub fn open_for_project_path(
        project_path: ProjectPath,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let open_buffer = workspace
            .project()
            .update(cx, |project, cx| project.open_buffer(project_path, cx));

        cx.spawn_in(window, async move |workspace, cx| {
            let Some(buffer) = open_buffer
                .await
                .notify_workspace_async_err(workspace.clone(), cx)
            else {
                return;
            };

            workspace
                .update_in(cx, |workspace, window, cx| {
                    let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx));
                    let pane = workspace.active_pane().clone();
                    Self::activate_or_add_preview(workspace, buffer, None, pane, true, window, cx);
                })
                .ok();
        })
        .detach();
    }

    fn set_current(
        &mut self,
        image: Option<Result<Arc<RenderImage>, SharedString>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(Ok(image)) = mem::replace(&mut self.current_svg, image) {
            window.drop_image(image).ok();
        }
        cx.notify();
    }

    fn find_existing_preview_item_idx(
        pane: &Pane,
        buffer: &Entity<MultiBuffer>,
        cx: &App,
    ) -> Option<usize> {
        let buffer_id = buffer.read(cx).as_singleton()?.entity_id();
        pane.items_of_type::<SvgPreviewView>()
            .find(|view| {
                view.read(cx)
                    .buffer
                    .as_ref()
                    .is_some_and(|buffer| buffer.entity_id() == buffer_id)
            })
            .and_then(|view| pane.index_for_item(&view))
    }

    pub fn resolve_active_item_as_svg_editor(
        workspace: &Workspace,
        cx: &mut Context<Workspace>,
    ) -> Option<Entity<Editor>> {
        workspace
            .active_item(cx)?
            .act_as::<Editor>(cx)
            .filter(|editor| Self::is_svg_editor(editor, cx))
    }

    fn create_svg_view(
        mode: SvgPreviewMode,
        workspace: &mut Workspace,
        buffer: Entity<MultiBuffer>,
        editor: Option<Entity<Editor>>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<SvgPreviewView> {
        let workspace_handle = workspace.weak_handle();
        SvgPreviewView::new(mode, buffer, editor, workspace_handle, window, cx)
    }

    fn create_buffer_subscription(
        buffer: &Entity<Buffer>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe_in(
            buffer,
            window,
            move |this, _buffer, event: &BufferEvent, window, cx| match event {
                BufferEvent::Edited { .. } | BufferEvent::Saved => {
                    this.render_image(window, cx);
                }
                _ => {}
            },
        )
    }

    pub fn is_svg_path(path: &Path) -> bool {
        path.extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("svg"))
    }

    pub fn is_svg_editor(editor: &Entity<Editor>, cx: &App) -> bool {
        Self::is_svg_file(editor.read(cx).buffer(), cx)
    }

    pub fn is_svg_file(buffer: &Entity<MultiBuffer>, cx: &App) -> bool {
        buffer
            .read(cx)
            .as_singleton()
            .and_then(|buffer| buffer.read(cx).file())
            .is_some_and(|file| Self::is_svg_path(Path::new(file.file_name(cx))))
    }

    /// Shows the preview in place of `editor` in `pane`. A clean editor is
    /// replaced; an editor with unsaved changes stays open next to the preview,
    /// so closing the preview can never drop those changes.
    pub fn open_preview_in_pane(
        workspace: &mut Workspace,
        editor: Entity<Editor>,
        pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let focus = editor.focus_handle(cx).contains_focused(window, cx);
        Self::replace_editor_with_preview(workspace, editor, pane, true, focus, window, cx);
    }

    pub fn open_preview_to_the_side_of_pane(
        workspace: &mut Workspace,
        editor: Entity<Editor>,
        origin_pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let buffer = editor.read(cx).buffer().clone();
        let target_pane = workspace.adjacent_pane_of(&origin_pane, window, cx);
        Self::activate_or_add_preview(
            workspace,
            buffer,
            Some(editor),
            target_pane,
            false,
            window,
            cx,
        );
    }

    fn replace_editor_with_preview(
        workspace: &mut Workspace,
        editor: Entity<Editor>,
        pane: Entity<Pane>,
        activate: bool,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let editor_id = editor.item_id();
        let replaces_editor = !editor.is_dirty(cx);
        let replaces_temporary_editor =
            replaces_editor && pane.read(cx).is_active_preview_item(editor_id);
        let buffer = editor.read(cx).buffer().clone();
        let preview = Self::activate_or_add_preview_with_focus(
            workspace,
            buffer,
            Some(editor),
            pane.clone(),
            activate,
            focus,
            window,
            cx,
        );
        if !replaces_editor {
            return;
        }
        pane.update(cx, |pane, cx| {
            if replaces_temporary_editor {
                pane.replace_preview_item_id(preview.entity_id(), window, cx);
            } else {
                pane.remove_item(editor_id, false, false, window, cx);
            }
        });
    }

    fn activate_or_add_preview(
        workspace: &mut Workspace,
        buffer: Entity<MultiBuffer>,
        editor: Option<Entity<Editor>>,
        pane: Entity<Pane>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<SvgPreviewView> {
        Self::activate_or_add_preview_with_focus(
            workspace, buffer, editor, pane, focus, focus, window, cx,
        )
    }

    fn activate_or_add_preview_with_focus(
        workspace: &mut Workspace,
        buffer: Entity<MultiBuffer>,
        editor: Option<Entity<Editor>>,
        pane: Entity<Pane>,
        activate: bool,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<SvgPreviewView> {
        let existing_view_idx = Self::find_existing_preview_item_idx(pane.read(cx), &buffer, cx);
        let view = if let Some(existing_view_idx) = existing_view_idx
            && let Some(view) = pane
                .read(cx)
                .item_for_index(existing_view_idx)
                .and_then(|item| item.downcast::<SvgPreviewView>())
        {
            pane.update(cx, |pane, cx| {
                pane.activate_item(existing_view_idx, activate, focus, window, cx);
            });
            view
        } else {
            let view = Self::create_svg_view(
                SvgPreviewMode::Default,
                workspace,
                buffer,
                editor,
                window,
                cx,
            );
            pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(view.clone()), activate, focus, None, window, cx)
            });
            view
        };
        cx.notify();
        view
    }

    pub fn register(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
        cx.default_global::<SuppressedAutoPreviews>();
        let workspace_entity = cx.entity();
        cx.subscribe_in(
            &workspace_entity,
            window,
            |workspace, _, event: &workspace::Event, window, cx| {
                let workspace::Event::ItemAdded { item } = event else {
                    return;
                };
                if !SvgPreviewSettings::get_global(cx).open_svg_files_in_preview
                    || workspace.is_restoring()
                    || cx
                        .global::<SuppressedAutoPreviews>()
                        .0
                        .contains(&item.item_id())
                {
                    return;
                }
                let Some(editor) = item.downcast::<Editor>() else {
                    return;
                };
                if !Self::is_svg_editor(&editor, cx) {
                    return;
                }
                let Some(pane) = workspace.pane_for_item_id(item.item_id()) else {
                    return;
                };
                let activate = workspace.active_pane() == &pane
                    && pane
                        .read(cx)
                        .active_item()
                        .is_some_and(|active_item| active_item.item_id() == item.item_id());
                let focus = editor.focus_handle(cx).contains_focused(window, cx);
                Self::replace_editor_with_preview(
                    workspace, editor, pane, activate, focus, window, cx,
                );
            },
        )
        .detach();

        workspace.register_action(move |workspace, _: &OpenPreview, window, cx| {
            if let Some(item) = workspace.item_for_action(window, cx)
                && let Some(editor) = item.act_as::<Editor>(cx)
                && Self::is_svg_editor(&editor, cx)
                && let Some(pane) = workspace.pane_for_item_id(item.item_id())
            {
                Self::open_preview_in_pane(workspace, editor, pane, window, cx);
            }
        });

        workspace.register_action(move |workspace, _: &OpenPreviewToTheSide, window, cx| {
            if let Some(editor) = Self::resolve_active_item_as_svg_editor(workspace, cx) {
                let pane = workspace.active_pane().clone();
                Self::open_preview_to_the_side_of_pane(workspace, editor, pane, window, cx);
            }
        });

        workspace.register_action(move |workspace, _: &OpenFollowingPreview, window, cx| {
            if let Some(editor) = Self::resolve_active_item_as_svg_editor(workspace, cx) {
                let buffer = editor.read(cx).buffer().clone();
                let view = Self::create_svg_view(
                    SvgPreviewMode::Follow,
                    workspace,
                    buffer,
                    Some(editor),
                    window,
                    cx,
                );
                workspace.active_pane().update(cx, |pane, cx| {
                    pane.add_item(Box::new(view), true, true, None, window, cx)
                });
                cx.notify();
            }
        });
    }

    fn close_and_return_to_editor(
        &mut self,
        _: &CloseAndReturnToEditor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let Some(buffer) = self.buffer.clone() else {
            return;
        };
        let editor = self.editor.clone();
        let preview_id = cx.entity_id();

        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                let Some(pane) = workspace.pane_for_item_id(preview_id) else {
                    return;
                };
                // Previews opened from the project panel never had an editor.
                let editor = editor.unwrap_or_else(|| {
                    let project = workspace.project().clone();
                    cx.new(|cx| Editor::for_buffer(buffer, Some(project), window, cx))
                });
                if !workspace.activate_item(&editor, true, true, window, cx) {
                    let editor_id = editor.entity_id();
                    cx.global_mut::<SuppressedAutoPreviews>()
                        .0
                        .insert(editor_id);
                    App::observe_release(cx, &editor, move |_, cx| {
                        cx.global_mut::<SuppressedAutoPreviews>()
                            .0
                            .remove(&editor_id);
                    })
                    .detach();
                    workspace.add_item(
                        pane.clone(),
                        Box::new(editor),
                        None,
                        true,
                        true,
                        window,
                        cx,
                    );
                }
                pane.update(cx, |pane, cx| {
                    pane.close_item_by_id(preview_id, SaveIntent::Skip, window, cx)
                })
                .detach_and_log_err(cx);
            });
        });
    }
}

impl Render for SvgPreviewView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focus_handle = self.focus_handle(cx);
        v_flex()
            .id("SvgPreview")
            .key_context("SvgPreview")
            .track_focus(&focus_handle)
            .on_action(cx.listener(Self::close_and_return_to_editor))
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| this.focus_handle.focus(window, cx)),
            )
            .relative()
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .flex()
            .justify_center()
            .items_center()
            .map(|this| match self.current_svg.clone() {
                Some(Ok(image)) => {
                    this.child(img(image).max_w_full().max_h_full().with_fallback(|| {
                        h_flex()
                            .p_4()
                            .gap_2()
                            .child(Icon::new(IconName::Warning))
                            .child("Failed to load SVG image")
                            .into_any_element()
                    }))
                }
                Some(Err(e)) => this.child(div().p_4().child(e).into_any_element()),
                None => this.child(div().p_4().child("No SVG file selected")),
            })
            .when(self.buffer.is_some(), |this| {
                this.child(
                    div().absolute().top_2().right_2().child(
                        Button::new("svg-preview-edit", "Edit")
                            .start_icon(Icon::new(IconName::Pencil).size(IconSize::Small))
                            .style(ButtonStyle::Filled)
                            .tooltip(move |_window, cx| {
                                Tooltip::for_action_in(
                                    "Edit SVG Source",
                                    &CloseAndReturnToEditor,
                                    &focus_handle,
                                    cx,
                                )
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_and_return_to_editor(&CloseAndReturnToEditor, window, cx)
                            })),
                    ),
                )
            })
    }
}

impl Focusable for SvgPreviewView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<()> for SvgPreviewView {}

impl Item for SvgPreviewView {
    type Event = ();

    fn tab_icon(&self, _window: &Window, cx: &App) -> Option<Icon> {
        self.buffer
            .as_ref()
            .and_then(|buffer| buffer.read(cx).file())
            .and_then(|file| FileIcons::get_icon(file.path().as_std_path(), cx))
            .map(Icon::from_path)
            .or_else(|| Some(Icon::new(IconName::Image)))
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        self.buffer
            .as_ref()
            .and_then(|svg_path| svg_path.read(cx).file())
            .map(|name| format!("Preview {}", name.file_name(cx)).into())
            .unwrap_or_else(|| "SVG Preview".into())
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("svg preview: open")
    }

    fn to_item_events(_event: &Self::Event, _f: &mut dyn FnMut(workspace::item::ItemEvent)) {}
}

// xed: a preview usually replaces its editor, so without serialization an open
// SVG would disappear from the pane on restart.
impl SerializableItem for SvgPreviewView {
    fn serialized_item_kind() -> &'static str {
        "SvgPreviewView"
    }

    fn deserialize(
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let db = persistence::SvgPreviewDb::global(cx);
        window.spawn(cx, async move |cx| {
            let abs_path = db
                .get_preview(item_id, workspace_id)?
                .context("no SVG preview entry found")?;
            let (worktree, path) = project
                .update(cx, |project, cx| {
                    project.find_or_create_worktree(abs_path, false, cx)
                })
                .await
                .context("SVG path not found")?;
            let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
            let buffer = project
                .update(cx, |project, cx| {
                    project.open_buffer(ProjectPath { worktree_id, path }, cx)
                })
                .await?;
            cx.update(|window, cx| {
                let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx));
                SvgPreviewView::new(SvgPreviewMode::Default, buffer, None, workspace, window, cx)
            })
        })
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let db = persistence::SvgPreviewDb::global(cx);
        delete_unloaded_items(alive_items, workspace_id, "svg_previews", &db, cx)
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        // A following preview has no file of its own to restore.
        if self.mode != SvgPreviewMode::Default {
            return None;
        }
        let workspace_id = workspace.database_id()?;
        let file = self.buffer.as_ref()?.read(cx).file()?;
        let abs_path = workspace
            .project()
            .read(cx)
            .worktree_for_id(file.worktree_id(cx), cx)?
            .read(cx)
            .absolutize(file.path());
        let db = persistence::SvgPreviewDb::global(cx);
        Some(cx.background_spawn(
            async move { db.save_preview(item_id, workspace_id, abs_path).await },
        ))
    }

    fn should_serialize(&self, _event: &Self::Event) -> bool {
        false
    }
}

mod persistence {
    use std::path::PathBuf;

    use db::{
        query,
        sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
        sqlez_macros::sql,
    };
    use workspace::{ItemId, WorkspaceDb, WorkspaceId};

    pub struct SvgPreviewDb(ThreadSafeConnection);

    impl Domain for SvgPreviewDb {
        const NAME: &str = stringify!(SvgPreviewDb);

        const MIGRATIONS: &[&str] = &[sql!(
            CREATE TABLE svg_previews (
                workspace_id INTEGER,
                item_id INTEGER,
                abs_path BLOB,

                PRIMARY KEY(workspace_id, item_id),
                FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                ON DELETE CASCADE
            ) STRICT;
        )];
    }

    db::static_connection!(SvgPreviewDb, [WorkspaceDb]);

    impl SvgPreviewDb {
        query! {
            pub async fn save_preview(
                item_id: ItemId,
                workspace_id: WorkspaceId,
                abs_path: PathBuf
            ) -> Result<()> {
                INSERT OR REPLACE INTO svg_previews(item_id, workspace_id, abs_path)
                VALUES (?, ?, ?)
            }
        }

        query! {
            pub fn get_preview(item_id: ItemId, workspace_id: WorkspaceId) -> Result<Option<PathBuf>> {
                SELECT abs_path
                FROM svg_previews
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::{TestAppContext, UpdateGlobal as _, VisualTestContext};
    use project::Project;
    use serde_json::json;
    use util::{path, rel_path::rel_path};
    use workspace::{AppState, MultiWorkspace};

    const SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><rect width="4" height="4"/></svg>"#;

    async fn open_svg(
        cx: &mut TestAppContext,
        open_in_preview: Option<bool>,
    ) -> (Entity<Workspace>, VisualTestContext) {
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            AppState::test(cx);
            editor::init(cx);
            crate::init(cx);
            if let Some(open_in_preview) = open_in_preview {
                settings::SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings
                            .svg_preview
                            .get_or_insert_default()
                            .open_svg_files_in_preview = Some(open_in_preview);
                    });
                });
            }
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ "icon.svg": SVG }))
            .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let worktree_id = project.read_with(&cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.open_path(
                    ProjectPath {
                        worktree_id,
                        path: rel_path("icon.svg").into(),
                    },
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();
        (workspace, cx)
    }

    fn pane_item_count(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> usize {
        workspace.read_with(cx, |workspace, cx| {
            workspace.active_pane().read(cx).items_len()
        })
    }

    #[gpui::test]
    async fn test_svg_opens_in_preview_and_toggles_edit_mode(cx: &mut TestAppContext) {
        let (workspace, mut cx) = open_svg(cx, None).await;
        let preview = workspace
            .read_with(&cx, |workspace, cx| {
                workspace.active_item_as::<SvgPreviewView>(cx)
            })
            .expect("SVG files open in the preview by default");
        assert_eq!(pane_item_count(&workspace, &mut cx), 1);

        preview.update_in(&mut cx, |preview, window, cx| {
            preview.close_and_return_to_editor(&CloseAndReturnToEditor, window, cx)
        });
        cx.run_until_parked();
        let editor = workspace
            .read_with(&cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
            .expect("edit mode shows the SVG source");
        assert_eq!(pane_item_count(&workspace, &mut cx), 1);

        workspace.update_in(&mut cx, |workspace, window, cx| {
            let pane = workspace.active_pane().clone();
            SvgPreviewView::open_preview_in_pane(workspace, editor, pane, window, cx);
        });
        cx.run_until_parked();
        assert!(
            workspace
                .read_with(&cx, |workspace, cx| workspace
                    .active_item_as::<SvgPreviewView>(cx))
                .is_some(),
            "previewing a clean SVG editor swaps it back to the preview"
        );
        assert_eq!(pane_item_count(&workspace, &mut cx), 1);
    }

    #[gpui::test]
    async fn test_svg_opens_as_text_when_preview_disabled(cx: &mut TestAppContext) {
        let (workspace, cx) = open_svg(cx, Some(false)).await;
        assert!(
            workspace
                .read_with(&cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
                .is_some()
        );
    }
}
