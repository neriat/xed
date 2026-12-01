mod pdf_viewer_settings;
mod renderer;

use std::{path::PathBuf, sync::Arc};

use anyhow::{Context as _, Result};
use file_icons::FileIcons;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable,
    ListAlignment, ListOffset, ListState, MouseButton, PinchEvent, Pixels, Render, RenderImage, Subscription,
    Task, WeakEntity, Window, actions, canvas, div, img, list, px,
};
use project::{Project, ProjectEntryId, ProjectPath};
use settings::{Settings as _, SettingsStore};
use ui::{Tooltip, prelude::*};
use util::{ResultExt as _, paths::PathExt as _};
use workspace::{
    ItemId, ItemSettings, Pane, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView, Workspace,
    WorkspaceId, delete_unloaded_items,
    invalid_item_view::InvalidItemView,
    item::{Item, ItemEvent, ItemHandle, ProjectItem, SerializableItem, TabContentParams},
};

pub use crate::pdf_viewer_settings::*;
use crate::renderer::{BackendKind, DocumentInfo, RenderWorker, RenderedPage};
use persistence::PdfViewerDb;

actions!(
    pdf_viewer,
    [
        /// Zoom in on the PDF.
        ZoomIn,
        /// Zoom out of the PDF.
        ZoomOut,
        /// Reset the PDF zoom to 100%.
        ResetZoom,
        /// Fit PDF pages to the width of the view.
        FitWidth,
        /// Open the PDF in the system's default application.
        OpenInDefaultApp,
    ]
);

const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 8.0;
const ZOOM_STEP: f32 = 1.2;
const PAGE_GAP: f32 = 12.;
const HORIZONTAL_PADDING: f32 = 24.;
/// Bitmaps further than this many pages from the most recently rendered page are freed.
const KEEP_PAGE_DISTANCE: usize = 6;

pub fn init(cx: &mut App) {
    PdfViewerSettings::register(cx);
    workspace::register_project_item::<PdfView>(cx);
    workspace::register_serializable_item::<PdfView>(cx);
}

fn is_pdf_path(project: &Entity<Project>, path: &ProjectPath, cx: &App) -> bool {
    // A file opened on its own is the root of its worktree, so its relative path is empty.
    let extension = path.path.extension().map(str::to_owned).or_else(|| {
        let worktree = project.read(cx).worktree_for_id(path.worktree_id, cx)?;
        let extension = worktree.read(cx).abs_path().extension()?.to_str()?.to_owned();
        Some(extension)
    });
    extension.is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
}

pub enum PdfItemEvent {
    Reloaded,
}

/// The bytes of a PDF file in the project, reloaded whenever the file changes on disk.
pub struct PdfItem {
    project_path: ProjectPath,
    abs_path: PathBuf,
    entry_id: Option<ProjectEntryId>,
    bytes: Arc<[u8]>,
    _reload_task: Option<Task<()>>,
    _subscription: Subscription,
}

impl EventEmitter<PdfItemEvent> for PdfItem {}

impl PdfItem {
    fn open(
        project: Entity<Project>,
        project_path: ProjectPath,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let project_state = project.read(cx);
        let is_local = project_state.is_local();
        let fs = project_state.fs().clone();
        let abs_path = project_state.absolute_path(&project_path, cx);
        let entry_id = project_state
            .entry_for_path(&project_path, cx)
            .map(|entry| entry.id);
        cx.spawn(async move |cx| {
            anyhow::ensure!(is_local, "PDF preview is only available in local projects");
            let abs_path = abs_path.context("PDF file not found in the project")?;
            let bytes: Arc<[u8]> = fs
                .load_bytes(&abs_path)
                .await
                .with_context(|| format!("reading {abs_path:?}"))?
                .into();
            Ok(cx.new(|cx| {
                let subscription = cx.subscribe(&project, Self::handle_project_event);
                Self {
                    project_path,
                    abs_path,
                    entry_id,
                    bytes,
                    _reload_task: None,
                    _subscription: subscription,
                }
            }))
        })
    }

    fn handle_project_event(
        &mut self,
        project: Entity<Project>,
        event: &project::Event,
        cx: &mut Context<Self>,
    ) {
        let project::Event::WorktreeUpdatedEntries(worktree_id, changes) = event else {
            return;
        };
        if *worktree_id != self.project_path.worktree_id
            || !changes
                .iter()
                .any(|(path, _, _)| *path == self.project_path.path)
        {
            return;
        }
        let fs = project.read(cx).fs().clone();
        let abs_path = self.abs_path.clone();
        self._reload_task = Some(cx.spawn(async move |this, cx| {
            match fs.load_bytes(&abs_path).await {
                Ok(bytes) => {
                    this.update(cx, |this, cx| {
                        this.bytes = bytes.into();
                        cx.emit(PdfItemEvent::Reloaded);
                    })
                    .ok();
                }
                // The file is often briefly missing while a tool rewrites it; a later event
                // will pick up the new contents.
                Err(error) => log::debug!("reloading {abs_path:?} failed: {error:#}"),
            }
        }));
    }

    fn file_name(&self) -> SharedString {
        self.abs_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "PDF".to_owned())
            .into()
    }
}

impl project::ProjectItem for PdfItem {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<Result<Entity<Self>>>> {
        is_pdf_path(project, path, cx).then(|| Self::open(project.clone(), path.clone(), cx))
    }

    fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
        self.entry_id
    }

    fn project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.project_path.clone())
    }

    fn is_dirty(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Zoom {
    FitWidth,
    Fixed(f32),
}

enum DocumentState {
    Loading,
    Ready,
    Failed(SharedString),
}

struct PageBitmap {
    scale: f32,
    image: Arc<RenderImage>,
}

struct PendingRender {
    scale: f32,
    _task: Task<()>,
}

struct PageState {
    size: gpui::Size<f32>,
    bitmap: Option<PageBitmap>,
    pending: Option<PendingRender>,
}

pub struct PdfView {
    pdf_item: Entity<PdfItem>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    list_state: ListState,
    state: DocumentState,
    worker: Option<RenderWorker>,
    backend: Option<BackendKind>,
    renderer_choice: PdfRenderer,
    pages: Vec<PageState>,
    zoom: Zoom,
    effective_zoom: f32,
    viewport_width: Pixels,
    current_page: usize,
    /// Incremented on every (re)load so late results from an old worker are ignored.
    generation: usize,
    /// Bitmaps that must be released from the GPU atlas, which needs a `Window`.
    stale_images: Vec<Arc<RenderImage>>,
    _load_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl PdfView {
    fn new(
        pdf_item: Entity<PdfItem>,
        project: Entity<Project>,
        zoom: Zoom,
        cx: &mut Context<Self>,
    ) -> Self {
        let list_state = ListState::new(0, ListAlignment::Top, px(1000.));
        let this = cx.entity().downgrade();
        list_state.set_scroll_handler(move |event, _window, cx| {
            let page = event.visible_range.start;
            this.update(cx, |this, cx| {
                if this.current_page != page {
                    this.current_page = page;
                    cx.notify();
                }
            })
            .ok();
        });

        let subscriptions = vec![
            cx.subscribe(&pdf_item, |this, _, event, cx| match event {
                PdfItemEvent::Reloaded => this.load_document(cx),
            }),
            cx.observe_global::<SettingsStore>(|this, cx| {
                if PdfViewerSettings::get_global(cx).renderer != this.renderer_choice {
                    this.load_document(cx);
                }
            }),
        ];

        let mut this = Self {
            pdf_item,
            project,
            focus_handle: cx.focus_handle(),
            list_state,
            state: DocumentState::Loading,
            worker: None,
            backend: None,
            renderer_choice: PdfViewerSettings::get_global(cx).renderer,
            pages: Vec::new(),
            zoom,
            effective_zoom: 1.,
            viewport_width: px(0.),
            current_page: 0,
            generation: 0,
            stale_images: Vec::new(),
            _load_task: None,
            _subscriptions: subscriptions,
        };
        this.load_document(cx);
        this
    }

    fn load_document(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.renderer_choice = PdfViewerSettings::get_global(cx).renderer;
        let bytes = self.pdf_item.read(cx).bytes.clone();
        match RenderWorker::spawn(bytes, self.renderer_choice) {
            Ok((worker, info)) => {
                self.worker = Some(worker);
                self._load_task = Some(cx.spawn(async move |this, cx| {
                    let info = info
                        .await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("PDF render thread exited")));
                    this.update(cx, |this, cx| {
                        if this.generation == generation {
                            this.apply_document(info, cx);
                        }
                    })
                    .ok();
                }));
            }
            Err(error) => {
                self.state = DocumentState::Failed(format!("{error:#}").into());
                cx.notify();
            }
        }
    }

    fn apply_document(&mut self, info: Result<DocumentInfo>, cx: &mut Context<Self>) {
        let old_pages = std::mem::take(&mut self.pages);
        self.stale_images.extend(
            old_pages
                .into_iter()
                .filter_map(|page| page.bitmap.map(|bitmap| bitmap.image)),
        );
        match info {
            Ok(info) => {
                let scroll_top = self.list_state.logical_scroll_top();
                self.backend = Some(info.backend);
                self.pages = info
                    .page_sizes
                    .into_iter()
                    .map(|size| PageState {
                        size,
                        bitmap: None,
                        pending: None,
                    })
                    .collect();
                self.list_state.reset(self.pages.len());
                if scroll_top.item_ix < self.pages.len() {
                    self.list_state.scroll_to(scroll_top);
                }
                self.state = DocumentState::Ready;
            }
            Err(error) => {
                log::error!("failed to open PDF: {error:#}");
                self.backend = None;
                self.state = DocumentState::Failed(format!("{error:#}").into());
            }
        }
        cx.notify();
    }

    fn widest_page(&self) -> f32 {
        self.pages
            .iter()
            .map(|page| page.size.width)
            .fold(0., f32::max)
    }

    fn compute_zoom(&self) -> f32 {
        match self.zoom {
            Zoom::Fixed(zoom) => zoom,
            Zoom::FitWidth => {
                let available = f32::from(self.viewport_width) - 2. * HORIZONTAL_PADDING;
                let widest = self.widest_page();
                if available > 0. && widest > 0. {
                    (available / widest).clamp(MIN_ZOOM, MAX_ZOOM)
                } else {
                    self.effective_zoom
                }
            }
        }
    }

    fn set_zoom(&mut self, zoom: Zoom, cx: &mut Context<Self>) {
        self.zoom = match zoom {
            Zoom::Fixed(zoom) => Zoom::Fixed(zoom.clamp(MIN_ZOOM, MAX_ZOOM)),
            Zoom::FitWidth => Zoom::FitWidth,
        };
        cx.notify();
    }

    fn zoom_in(&mut self, _: &ZoomIn, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(Zoom::Fixed(self.effective_zoom * ZOOM_STEP), cx);
    }

    fn zoom_out(&mut self, _: &ZoomOut, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(Zoom::Fixed(self.effective_zoom / ZOOM_STEP), cx);
    }

    fn reset_zoom(&mut self, _: &ResetZoom, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(Zoom::Fixed(1.), cx);
    }

    fn fit_width(&mut self, _: &FitWidth, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(Zoom::FitWidth, cx);
    }

    fn handle_pinch(&mut self, event: &PinchEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(Zoom::Fixed(self.effective_zoom * (1. + event.delta)), cx);
    }

    fn open_in_default_app(&mut self, _: &OpenInDefaultApp, _: &mut Window, cx: &mut Context<Self>) {
        let abs_path = self.pdf_item.read(cx).abs_path.clone();
        cx.open_with_system(&abs_path);
    }

    /// Applies a zoom change, keeping the same spot of the current page at the top.
    fn apply_effective_zoom(&mut self) {
        let zoom = self.compute_zoom();
        if (zoom - self.effective_zoom).abs() <= f32::EPSILON {
            return;
        }
        let ratio = zoom / self.effective_zoom;
        let scroll_top = self.list_state.logical_scroll_top();
        self.effective_zoom = zoom;
        self.list_state.remeasure();
        self.list_state.scroll_to(ListOffset {
            item_ix: scroll_top.item_ix,
            offset_in_item: scroll_top.offset_in_item * ratio,
        });
    }

    fn request_page(&mut self, index: usize, scale: f32, cx: &mut Context<Self>) {
        // Quantize so tiny zoom changes reuse the current bitmap.
        let scale = ((scale * 8.).round() / 8.).max(0.125);
        let Some(worker) = self.worker.as_ref() else {
            return;
        };
        let Some(page) = self.pages.get_mut(index) else {
            return;
        };
        if page.bitmap.as_ref().is_some_and(|bitmap| bitmap.scale == scale)
            || page.pending.as_ref().is_some_and(|pending| pending.scale == scale)
        {
            return;
        }
        let render = worker.render(index, scale);
        let generation = self.generation;
        let task = cx.spawn(async move |this, cx| {
            let result = render.await;
            this.update(cx, |this, cx| {
                this.finish_render(index, scale, generation, result, cx)
            })
            .ok();
        });
        page.pending = Some(PendingRender { scale, _task: task });
    }

    fn finish_render(
        &mut self,
        index: usize,
        scale: f32,
        generation: usize,
        result: Result<RenderedPage>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            return;
        }
        let Some(page) = self.pages.get_mut(index) else {
            return;
        };
        if page
            .pending
            .as_ref()
            .is_some_and(|pending| pending.scale == scale)
        {
            page.pending = None;
        }
        let rendered = match result {
            Ok(rendered) => rendered,
            Err(error) => {
                log::error!("rendering PDF page {}: {error:#}", index + 1);
                return;
            }
        };
        let Some(buffer) = image::RgbaImage::from_raw(rendered.width, rendered.height, rendered.bgra)
        else {
            log::error!("PDF page {} produced a malformed bitmap", index + 1);
            return;
        };
        let image = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
        if let Some(previous) = page.bitmap.replace(PageBitmap { scale, image }) {
            self.stale_images.push(previous.image);
        }
        self.evict_far_pages(index);
        cx.notify();
    }

    fn evict_far_pages(&mut self, center: usize) {
        for (index, page) in self.pages.iter_mut().enumerate() {
            if index.abs_diff(center) > KEEP_PAGE_DISTANCE {
                page.pending = None;
                if let Some(bitmap) = page.bitmap.take() {
                    self.stale_images.push(bitmap.image);
                }
            }
        }
    }

    fn render_page(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(page_size) = self.pages.get(index).map(|page| page.size) else {
            return div().into_any_element();
        };
        let zoom = self.effective_zoom;
        self.request_page(index, zoom * window.scale_factor(), cx);
        let bitmap = self
            .pages
            .get(index)
            .and_then(|page| page.bitmap.as_ref())
            .map(|bitmap| bitmap.image.clone());

        div()
            .w_full()
            .flex()
            .justify_center()
            .px(px(HORIZONTAL_PADDING))
            .pt(px(if index == 0 { PAGE_GAP } else { PAGE_GAP / 2. }))
            .pb(px(PAGE_GAP / 2.))
            .child(
                div()
                    .flex_none()
                    .w(px(page_size.width * zoom))
                    .h(px(page_size.height * zoom))
                    .bg(gpui::white())
                    .shadow_md()
                    .when_some(bitmap, |this, bitmap| this.child(img(bitmap).size_full())),
            )
            .into_any_element()
    }

    fn render_message(&self, message: SharedString, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .child(Label::new(message).color(Color::Muted))
            .child(
                Button::new("open-in-default-app", "Open in Default App")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_in_default_app(&OpenInDefaultApp, window, cx)
                    })),
            )
            .into_any_element()
    }
}

impl Render for PdfView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for image in self.stale_images.drain(..) {
            window.drop_image(image).log_err();
        }
        self.apply_effective_zoom();

        let content = match &self.state {
            DocumentState::Loading => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(Label::new("Loading PDF…").color(Color::Muted))
                .into_any_element(),
            DocumentState::Failed(message) => {
                let message = format!("Could not display this PDF: {message}").into();
                self.render_message(message, cx)
            }
            DocumentState::Ready if self.pages.is_empty() => {
                self.render_message("This PDF has no pages.".into(), cx)
            }
            DocumentState::Ready => {
                let this = cx.entity().downgrade();
                list(self.list_state.clone(), move |index, window, cx| {
                    this.update(cx, |this, cx| this.render_page(index, window, cx))
                        .unwrap_or_else(|_| div().into_any_element())
                })
                .size_full()
                .into_any_element()
            }
        };

        let this = cx.entity().downgrade();
        div()
            .track_focus(&self.focus_handle)
            .key_context("PdfViewer")
            .on_action(cx.listener(Self::zoom_in))
            .on_action(cx.listener(Self::zoom_out))
            .on_action(cx.listener(Self::reset_zoom))
            .on_action(cx.listener(Self::fit_width))
            .on_action(cx.listener(Self::open_in_default_app))
            .on_pinch(cx.listener(Self::handle_pinch))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.focus_handle.focus(window, cx)),
            )
            .size_full()
            .relative()
            .bg(cx.theme().colors().editor_background)
            .child(content)
            .child(
                // Measures the viewport so fit-to-width follows window resizes.
                canvas(
                    move |bounds, _, cx| {
                        this.update(cx, |this, cx| {
                            if this.viewport_width != bounds.size.width {
                                this.viewport_width = bounds.size.width;
                                cx.notify();
                            }
                        })
                        .ok();
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
    }
}

impl Focusable for PdfView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<()> for PdfView {}

impl Item for PdfView {
    type Event = ();

    fn to_item_events(_: &Self::Event, _: &mut dyn FnMut(ItemEvent)) {}

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        f(self.pdf_item.entity_id(), self.pdf_item.read(cx))
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        Some(
            self.pdf_item
                .read(cx)
                .abs_path
                .compact()
                .to_string_lossy()
                .into_owned()
                .into(),
        )
    }

    fn tab_content(&self, params: TabContentParams, _: &Window, cx: &App) -> AnyElement {
        Label::new(self.tab_content_text(params.detail.unwrap_or_default(), cx))
            .single_line()
            .color(params.text_color())
            .when(params.preview, |this| this.italic())
            .into_any_element()
    }

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        self.pdf_item.read(cx).file_name()
    }

    fn tab_icon(&self, _: &Window, cx: &App) -> Option<Icon> {
        let path = self.pdf_item.read(cx).abs_path.clone();
        ItemSettings::get_global(cx)
            .file_icons
            .then(|| FileIcons::get_icon(&path, cx))
            .flatten()
            .map(Icon::from_path)
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        _: Option<WorkspaceId>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>> {
        let (pdf_item, project, zoom) = (self.pdf_item.clone(), self.project.clone(), self.zoom);
        Task::ready(Some(cx.new(|cx| Self::new(pdf_item, project, zoom, cx))))
    }

    fn buffer_kind(&self, _: &App) -> workspace::item::ItemBufferKind {
        workspace::item::ItemBufferKind::Singleton
    }
}

impl ProjectItem for PdfView {
    type Item = PdfItem;

    fn for_project_item(
        project: Entity<Project>,
        _: Option<&Pane>,
        item: Entity<Self::Item>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(item, project, Zoom::FitWidth, cx)
    }

    fn for_broken_project_item(
        abs_path: &std::path::Path,
        is_local: bool,
        error: &anyhow::Error,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<InvalidItemView> {
        Some(InvalidItemView::new(abs_path, is_local, error, window, cx))
    }
}

impl SerializableItem for PdfView {
    fn serialized_item_kind() -> &'static str {
        "PdfView"
    }

    fn deserialize(
        project: Entity<Project>,
        _workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let db = PdfViewerDb::global(cx);
        window.spawn(cx, async move |cx| {
            let pdf_path = db
                .get_pdf_path(item_id, workspace_id)?
                .context("No PDF path found")?;
            let (worktree, relative_path) = project
                .update(cx, |project, cx| {
                    project.find_or_create_worktree(pdf_path, false, cx)
                })
                .await
                .context("Path not found")?;
            let project_path = ProjectPath {
                worktree_id: worktree.update(cx, |worktree, _| worktree.id()),
                path: relative_path,
            };
            let pdf_item = cx
                .update(|_, cx| PdfItem::open(project.clone(), project_path, cx))?
                .await?;
            cx.update(|_, cx| cx.new(|cx| PdfView::new(pdf_item, project, Zoom::FitWidth, cx)))
        })
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let db = PdfViewerDb::global(cx);
        delete_unloaded_items(alive_items, workspace_id, "pdf_viewers", &db, cx)
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let pdf_path = self.pdf_item.read(cx).abs_path.clone();
        let db = PdfViewerDb::global(cx);
        Some(cx.background_spawn(
            async move { db.save_pdf_path(item_id, workspace_id, pdf_path).await },
        ))
    }

    fn should_serialize(&self, _: &Self::Event) -> bool {
        false
    }
}

pub struct PdfViewToolbarControls {
    pdf_view: Option<WeakEntity<PdfView>>,
    _subscription: Option<Subscription>,
}

impl PdfViewToolbarControls {
    pub fn new() -> Self {
        Self {
            pdf_view: None,
            _subscription: None,
        }
    }
}

impl Default for PdfViewToolbarControls {
    fn default() -> Self {
        Self::new()
    }
}

fn dispatch_to_view<A: gpui::Action + Clone>(
    pdf_view: &Entity<PdfView>,
    action: A,
) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static {
    let pdf_view = pdf_view.downgrade();
    move |_, window, cx| {
        if let Some(pdf_view) = pdf_view.upgrade() {
            let focus_handle = pdf_view.read(cx).focus_handle.clone();
            focus_handle.dispatch_action(&action, window, cx);
        }
    }
}

impl Render for PdfViewToolbarControls {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(pdf_view) = self.pdf_view.as_ref().and_then(|view| view.upgrade()) else {
            return div().into_any_element();
        };
        let view = pdf_view.read(cx);
        let page_label = if view.pages.is_empty() {
            String::new()
        } else {
            format!(
                "Page {} / {}",
                (view.current_page + 1).min(view.pages.len()),
                view.pages.len()
            )
        };
        let zoom_label = format!("{}%", (view.effective_zoom * 100.).round() as i32);
        let backend_label = view.backend.map(BackendKind::label);

        h_flex()
            .gap_1()
            .child(Label::new(page_label).size(LabelSize::Small).color(Color::Muted))
            .child(
                IconButton::new("pdf-zoom-out", IconName::Dash)
                    .icon_size(IconSize::Small)
                    .tooltip(|_, cx| Tooltip::for_action("Zoom Out", &ZoomOut, cx))
                    .on_click(dispatch_to_view(&pdf_view, ZoomOut)),
            )
            .child(Label::new(zoom_label).size(LabelSize::Small))
            .child(
                IconButton::new("pdf-zoom-in", IconName::Plus)
                    .icon_size(IconSize::Small)
                    .tooltip(|_, cx| Tooltip::for_action("Zoom In", &ZoomIn, cx))
                    .on_click(dispatch_to_view(&pdf_view, ZoomIn)),
            )
            .child(
                IconButton::new("pdf-fit-width", IconName::Maximize)
                    .icon_size(IconSize::Small)
                    .tooltip(|_, cx| Tooltip::for_action("Fit Width", &FitWidth, cx))
                    .on_click(dispatch_to_view(&pdf_view, FitWidth)),
            )
            .child(
                IconButton::new("pdf-open-default", IconName::ArrowUpRight)
                    .icon_size(IconSize::Small)
                    .tooltip(|_, cx| {
                        Tooltip::for_action("Open in Default App", &OpenInDefaultApp, cx)
                    })
                    .on_click(dispatch_to_view(&pdf_view, OpenInDefaultApp)),
            )
            .when_some(backend_label, |this, label| {
                this.child(
                    Label::new(label)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
            })
            .into_any_element()
    }
}

impl EventEmitter<ToolbarItemEvent> for PdfViewToolbarControls {}

impl ToolbarItemView for PdfViewToolbarControls {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.pdf_view = None;
        self._subscription = None;
        if let Some(item) = active_pane_item.and_then(|item| item.downcast::<PdfView>()) {
            self._subscription = Some(cx.observe(&item, |_, _, cx| cx.notify()));
            self.pdf_view = Some(item.downgrade());
            cx.notify();
            return ToolbarItemLocation::PrimaryRight;
        }
        ToolbarItemLocation::Hidden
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

    pub struct PdfViewerDb(ThreadSafeConnection);

    impl Domain for PdfViewerDb {
        const NAME: &str = stringify!(PdfViewerDb);

        const MIGRATIONS: &[&str] = &[sql!(
                CREATE TABLE pdf_viewers (
                    workspace_id INTEGER,
                    item_id INTEGER UNIQUE,

                    pdf_path BLOB,

                    PRIMARY KEY(workspace_id, item_id),
                    FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                    ON DELETE CASCADE
                ) STRICT;
        )];
    }

    db::static_connection!(PdfViewerDb, [WorkspaceDb]);

    impl PdfViewerDb {
        query! {
            pub async fn save_pdf_path(
                item_id: ItemId,
                workspace_id: WorkspaceId,
                pdf_path: PathBuf
            ) -> Result<()> {
                INSERT OR REPLACE INTO pdf_viewers(item_id, workspace_id, pdf_path)
                VALUES (?, ?, ?)
            }
        }

        query! {
            pub fn get_pdf_path(item_id: ItemId, workspace_id: WorkspaceId) -> Result<Option<PathBuf>> {
                SELECT pdf_path
                FROM pdf_viewers
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}
